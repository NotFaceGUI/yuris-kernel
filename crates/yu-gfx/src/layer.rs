//! 图层/混合/变换契约。
//!
//! 证据来源(详见 `docs/render-parity.md`):
//! - 手册 `cg/cg.html`(CG 参数与 MODE 0..18 名称)、`basic/layer.html`(ID/路径/Z/图层组)。
//! - 官方引擎 0.495 `yu-ris.exe`(sha256 `4f5eefa3…`)Ghidra 反编译:
//!   `FUN_00414ba4`(逐层绘制,`0x414ba4`;A 的 clamp、MODE 状态序列、FadeVal 公式)
//!   `FUN_00413dc8`(递归遍历,`0x413dc8`;E/纹理判空与子层先画)。
//! - 真实语料:ERIS 首屏 `CG` 实际参数(`docs/render-parity.md` §2 的 census)。
//!
//! **本模块只保存引擎单位与原始值**:不做颜色归一化、不做几何取整、
//! 不把 `A` 换成 0..1 浮点。后端按 `docs/render-parity.md` 的后端契约执行。

use std::collections::BTreeMap;

use yu_rt::value::Value;

/// 图层 ID / 规范化后的路径(CP932 原始字节;引擎按字节比较,大小写敏感)。
///
/// 内联 `SmallVec<[u8; 24]>`(#23):绝大多数层路径(如 `:/W0/SP/00`)不超过
/// 24 字节,克隆/建键不再各来一次堆分配;超过 24 字节自动溢出到堆,
/// 相等/排序/哈希语义与 `Vec<u8>` 逐字节一致。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LayerId(pub smallvec::SmallVec<[u8; 24]>);

impl LayerId {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(smallvec::SmallVec::from_vec(bytes.into()))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn as_str_lossy(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }

    /// 稳定显示形式:可打印 ASCII 原样,其余字节 `\xNN`。
    pub fn display(&self) -> String {
        let mut s = String::new();
        for &b in &self.0 {
            if (0x20..0x7f).contains(&b) {
                s.push(b as char);
            } else {
                s.push_str(&format!("\\x{b:02x}"));
            }
        }
        s
    }
}

/// 引擎标量(参数原值)。字符串保留 CP932 字节。
#[derive(Clone, Debug, PartialEq)]
pub enum EngineValue {
    Int(i64),
    Float(f64),
    Str(Vec<u8>),
}

impl EngineValue {
    pub fn from_value(v: &Value) -> Self {
        match v {
            Value::Int(i) => Self::Int(*i),
            Value::Float(f) => Self::Float(*f),
            Value::Str(b) => Self::Str(b.clone()),
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Float(f) if f.fract() == 0.0 => Some(*f as i64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            Self::Str(_) => None,
        }
    }

    /// 需要**整数像素**的槽读取:整数取原值,浮点四舍五入。
    ///
    /// 只用于语义上确实是整数的槽:层 `Z`(排序键)、层 `SX/SY`(纹理尺寸)。
    /// 位置类(`CG[X/Y]`、`CGACT` 源区域)一律走 `as_f64` 保留亚像素 ——
    /// 取整会把慢速移动量化成阶梯(2026-10-26 实测)。
    ///
    /// 与 `as_int()` 的区别只在这里:后者遇 `fract()!=0` 返回 `None`
    /// (调用方会当成「参数未给」),本函数把可表示的浮点规约成最近的整数。
    pub fn as_px(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Float(f) if f.is_finite() => Some(f.round() as i64),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Str(b) => Some(b),
            _ => None,
        }
    }
}

/// 引擎屏幕/离屏尺寸(像素)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeU32 {
    pub width: u32,
    pub height: u32,
}

/// 引擎整数矩形(左上 + 宽高,像素,不做半像素修正)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RectI {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

/// 纹理引用:后端句柄/资产 key,**不是像素字节或 GPU 类型**。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextureRef {
    /// 逻辑资产路径(CP932 原始字节;不在这里做扩展名探测)。
    Asset(Vec<u8>),
    /// `FILE=""`:手册 `cg/cg.html` 「1x1 サイズの黒画像生成」。
    ///
    /// 官方空串分支把 1×1 新缓冲的四个字节全写 0(REA `0x40c5f8`),所以
    /// **同一个符号有两个消费口径**:像素运算(`CGACT[SIZE/COPY/MERGE]`
    /// 的源、文本基面)读到四零透明;直接绘制/双纹理过渡取样按手册呈现
    /// 为黑。区分由渲染后端的 `resolve_ref(blank=…)` 承担,不能把符号本身
    /// 改成透明(见 DIV-GFX-085 / DIV-GFX-060 §6)。
    SolidBlack1x1,
    /// 图层组的实时离屏合成纹理(组自身不落盘)。
    Offscreen(LayerId),
    /// `CGACT[COPY/COPY2]` 或 `CGACT[TEXCOPY]` 产生的纹理快照。
    Snapshot(CopyId),
    /// `YMV[FRAME]`:影片的某一帧(颜色 + alpha 双平面),像素由资产管线
    /// 按 `(资产, 帧号)` 物化。
    ///
    /// 证据:官方 `0x45934c` 把 `YSMV` 的逐帧双段 JPEG 解到图层表面
    /// (`0x4593f4` 颜色 / `0x459964` alpha);本内核不在 gfx 里解码。
    Movie {
        /// `YMV[FILE]` 原字节(CP932;扩展名探测归渲染端资产管线)。
        asset: Vec<u8>,
        /// 已钳位的帧号(`0 ..= 帧数-1`)。
        frame: u32,
    },
    /// 尚未解析(例如只给了 `RID`/`MID` 的层)。
    None,
}

/// `YMV` 影片元数据(官方图层影片结构 `+0x00..+0x10`)。
///
/// 由 VM 解析 `YSMV` 容器后经 `GraphicsHost::note_movie` 推入 gfx
/// (gfx 不读文件);`YMVINFO` 的 `NUM/SX/SY/FPS` 直接回读这四个字段。
///
/// 类型定义在 `yu-rt`(宿主契约层),此处重导出便于 gfx 调用方使用。
pub use yu_rt::event::MovieInfo;

/// `MOVIE` 全屏影片画面(宿主注入,见 `docs/divergences/DIV-GFX-074`).
///
/// `MOVIE` 不是图层:官方把它画在**所有层之上**,进入影片模式后其他层一律
/// 不显示,直到 `MOVIEEND`(手册 `movie/movie.html` 例 3)。内核因此不新建
/// 脚本可见图层,只把这个 overlay 投影成「清屏 + 一张全屏纹理」的一帧。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovieOverlay {
    /// 宿主注入的合成资产 key(像素经 `TextureStore::insert_rgba` 提供)。
    pub asset: Vec<u8>,
    /// 画面在窗口坐标系里的目标矩形(官方 `SX*win_w/movie_w` 已由宿主换算)。
    pub rect: RectI,
}

/// 图层当前挂接的影片(官方 `[层+0xa0]` 指向的 0x24 字节结构)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovieState {
    /// 影片资产 key(`YMV[FILE]` 原字节)。
    pub asset: Vec<u8>,
    /// 容器元数据。
    pub info: MovieInfo,
    /// 当前帧(已钳位)。
    pub frame: u32,
}

/// 纹理快照编号(稳定、单调;只在本帧内有效)。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CopyId(pub u64);

/// 图像格式(引擎 `yscfg` 扩展名探测码)。
///
/// 0.495 及更早:`FUN_0040c9b4`(`0x40c9b4`)按 `DAT_00801600` 的字节查表:
/// `1→".png"`、`2→".bmp"`、`3→".jpg"`、`4→".gif"`;手册 `cg/cg.html`
/// 给出默认顺序 `.PNG .BMP .JPG .GIF`。ERIS `yscfg` 的 8 字节为
/// `01 02 03 04 05 00 00 00`。
///
/// **0.500 换了码表**(2026-11-24 `<v500-relirium>` 取证):`FUN_0046fb18`
/// (`0x46fb18`,3581B)按 `yscfg+0x1c` 的码分支,`_RDATA` 里的扩展名串
/// (RVA `0x499640`)依次是 `.png/.bmp/.jpg/.gif/.ydg/.webp/.jxl/.qoi/.avif`,
/// 但分支常量是 `1→.bmp`、`2→.png`、`3→.jpg`、`4→.gif`、`5→.ydg`、
/// `6→.webp`(7/8/9 未逐条取证,保留 `Other`)。
///
/// `.webp` 不在这张码表里:它是**通用扩展名能力**,由探测链末尾追加,
/// 不参与版本门控。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Bmp,
    Jpg,
    Gif,
    /// 引擎码 5:`FUN_0040c9b4` 行 383 明写 `.psb`。
    Psb,
    /// WebP(通用扩展名能力;`image` 的 `webp` feature 解码)。
    ///
    /// 不参与 `yscfg` 扩展码表(码表保持各自版本形态),只作为探测链的
    /// 通用追加项;v555 商业包主力格式即 `.webp`。
    Webp,
    /// 0.500 码 5:`.ydg`(YU-RIS Dynamic Graphic,QOI 帧容器)。
    Ydg,
    /// 0.500 码 7:`.jxl`(JPEG XL;无解码器时按 unsupported 显式失败)。
    Jxl,
    /// 0.500 码 8:`.qoi`(Quiet OK Image;复用 `yu_format::ydg` 的 QOI 解码)。
    Qoi,
    /// 0.500 码 9:`.avif`(AVIF;无解码器时按 unsupported 显式失败)。
    Avif,
    /// 表内其他未定义码(原样保留)。
    Other(u8),
}

impl ImageFormat {
    /// 0.495 及更早的扩展码表(`1=png / 2=bmp / 3=jpg / 4=gif / 5=psb`)。
    pub fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Png,
            2 => Self::Bmp,
            3 => Self::Jpg,
            4 => Self::Gif,
            5 => Self::Psb,
            other => Self::Other(other),
        }
    }

    /// 0.500 商业分支的扩展码表(`1=bmp / 2=png / 3=jpg / 4=gif /
    /// 5=ydg / 6=webp / 7=jxl / 8=qoi / 9=avif`)。
    ///
    /// 证据:0.500 `<v500-relirium>` `FUN_0046fb18`,分支常量 1..9 与
    /// `_RDATA` 扩展名串逐项对应;`yscfg` 的 8 字节为
    /// `05 01 02 06 07 08 09 03`(ydg→bmp→png→webp→jxl→qoi→avif→jpg)。
    pub fn from_code_v500(code: u8) -> Self {
        match code {
            1 => Self::Bmp,
            2 => Self::Png,
            3 => Self::Jpg,
            4 => Self::Gif,
            5 => Self::Ydg,
            6 => Self::Webp,
            7 => Self::Jxl,
            8 => Self::Qoi,
            9 => Self::Avif,
            other => Self::Other(other),
        }
    }

    pub fn extension(self) -> Option<&'static str> {
        match self {
            Self::Png => Some(".png"),
            Self::Bmp => Some(".bmp"),
            Self::Jpg => Some(".jpg"),
            Self::Gif => Some(".gif"),
            Self::Psb => Some(".psb"),
            Self::Webp => Some(".webp"),
            Self::Ydg => Some(".ydg"),
            Self::Jxl => Some(".jxl"),
            Self::Qoi => Some(".qoi"),
            Self::Avif => Some(".avif"),
            Self::Other(_) => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Bmp => "bmp",
            Self::Jpg => "jpg",
            Self::Gif => "gif",
            Self::Psb => "psb",
            Self::Webp => "webp",
            Self::Ydg => "ydg",
            Self::Jxl => "jxl",
            Self::Qoi => "qoi",
            Self::Avif => "avif",
            Self::Other(_) => "other",
        }
    }
}

/// 手册 `cg/cg.html` 的 `MODE=0..18`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BlendMode {
    Normal,
    Add,
    Subtract,
    Multiply,
    Divide,
    Screen,
    Lighten,
    Darken,
    Difference,
    Exclusion,
    Overlay,
    ColorDodge,
    ColorBurn,
    LinearBurn,
    HardLight,
    SoftLight,
    VividLight,
    LinearLight,
    PinLight,
}

impl BlendMode {
    pub const ALL: [BlendMode; 19] = [
        BlendMode::Normal,
        BlendMode::Add,
        BlendMode::Subtract,
        BlendMode::Multiply,
        BlendMode::Divide,
        BlendMode::Screen,
        BlendMode::Lighten,
        BlendMode::Darken,
        BlendMode::Difference,
        BlendMode::Exclusion,
        BlendMode::Overlay,
        BlendMode::ColorDodge,
        BlendMode::ColorBurn,
        BlendMode::LinearBurn,
        BlendMode::HardLight,
        BlendMode::SoftLight,
        BlendMode::VividLight,
        BlendMode::LinearLight,
        BlendMode::PinLight,
    ];

    pub fn from_code(code: i64) -> Option<Self> {
        Some(match code {
            0 => Self::Normal,
            1 => Self::Add,
            2 => Self::Subtract,
            3 => Self::Multiply,
            4 => Self::Divide,
            5 => Self::Screen,
            6 => Self::Lighten,
            7 => Self::Darken,
            8 => Self::Difference,
            9 => Self::Exclusion,
            10 => Self::Overlay,
            11 => Self::ColorDodge,
            12 => Self::ColorBurn,
            13 => Self::LinearBurn,
            14 => Self::HardLight,
            15 => Self::SoftLight,
            16 => Self::VividLight,
            17 => Self::LinearLight,
            18 => Self::PinLight,
            _ => return None,
        })
    }

    pub const fn code(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Add => 1,
            Self::Subtract => 2,
            Self::Multiply => 3,
            Self::Divide => 4,
            Self::Screen => 5,
            Self::Lighten => 6,
            Self::Darken => 7,
            Self::Difference => 8,
            Self::Exclusion => 9,
            Self::Overlay => 10,
            Self::ColorDodge => 11,
            Self::ColorBurn => 12,
            Self::LinearBurn => 13,
            Self::HardLight => 14,
            Self::SoftLight => 15,
            Self::VividLight => 16,
            Self::LinearLight => 17,
            Self::PinLight => 18,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Add => "add",
            Self::Subtract => "subtract",
            Self::Multiply => "multiply",
            Self::Divide => "divide",
            Self::Screen => "screen",
            Self::Lighten => "lighten",
            Self::Darken => "darken",
            Self::Difference => "difference",
            Self::Exclusion => "exclusion",
            Self::Overlay => "overlay",
            Self::ColorDodge => "color_dodge",
            Self::ColorBurn => "color_burn",
            Self::LinearBurn => "linear_burn",
            Self::HardLight => "hard_light",
            Self::SoftLight => "soft_light",
            Self::VividLight => "vivid_light",
            Self::LinearLight => "linear_light",
            Self::PinLight => "pin_light",
        }
    }

    /// 手册日文名(只用于文档/诊断,不进 JSON 契约)。
    pub const fn manual_name(self) -> &'static str {
        match self {
            Self::Normal => "通常",
            Self::Add => "加算",
            Self::Subtract => "減算",
            Self::Multiply => "乗算",
            Self::Divide => "除算",
            Self::Screen => "スクリーン",
            Self::Lighten => "比較(明)",
            Self::Darken => "比較(暗)",
            Self::Difference => "差分",
            Self::Exclusion => "除外",
            Self::Overlay => "オーバーレイ",
            Self::ColorDodge => "覆い焼きカラー",
            Self::ColorBurn => "焼き込みカラー",
            Self::LinearBurn => "焼き込みリニア",
            Self::HardLight => "ハードライト",
            Self::SoftLight => "ソフトライト",
            Self::VividLight => "ビビッドライト",
            Self::LinearLight => "リニアライト",
            Self::PinLight => "ピンライト",
        }
    }

    /// 归约到**官方固定管线实际执行**的模式。
    ///
    /// 证据(REA 0.495 `FUN_00414ba4`,sha256 `4f5eefa3…`):绘制体按第 5 个
    /// 栈参数(MODE)走 if/else 链,分支只有 `0/1/2/3/5/6/7/9`(早期分派链
    /// `0x4155dd` 的比较集合与之相同);**`4/8/10..18` 落进最后的 `else`,
    /// 一条 D3D 纹理阶段/混合状态都不设**。手册 `cg/cg.html` 列了这些名字
    /// (除算/差分/Overlay..PinLight),但引擎没实现 —— 是
    /// `unsupported-by-official`,不是"手册缺页"。
    ///
    /// 因此内核把这 11 个值按「无模式特有状态」对齐 = 按通常路径绘制,
    /// 而不是把整层丢掉。官方那层的真实像素取决于**上一层留下的 D3D 状态**
    /// (顺序相关),不可复现也不应复现。
    pub const fn engine_effective(self) -> Self {
        match self {
            Self::Divide
            | Self::Difference
            | Self::Overlay
            | Self::ColorDodge
            | Self::ColorBurn
            | Self::LinearBurn
            | Self::HardLight
            | Self::SoftLight
            | Self::VividLight
            | Self::LinearLight
            | Self::PinLight => Self::Normal,
            other => other,
        }
    }

    /// D3D9 固定管线状态(最终状态,后写覆盖先写)。
    ///
    /// 状态序列逐条取自 `FUN_00414ba4` 对应分支;数值是 D3D9 原始枚举,
    /// 见 `docs/render-parity.md` §3。归约到
    /// [`BlendMode::engine_effective`] 之后每种模式都有状态:官方无 case 的
    /// 模式取通常路径(见该方法文档)。
    pub fn fixed_state(self) -> Option<FixedPipelineState> {
        use BlendFactor as B;
        use BlendOp as O;
        use StageArg as A;
        use StageOp as P;

        let disable = StageState::disabled();
        Some(match self.engine_effective() {
            Self::Normal => FixedPipelineState {
                stages: [
                    StageState {
                        color_op: P::SelectArg1,
                        color_arg1: Some(A::Texture),
                        color_arg2: None,
                        alpha_op: P::Modulate,
                        alpha_arg1: Some(A::Texture),
                        alpha_arg2: Some(A::TFactor),
                    },
                    StageState {
                        color_op: P::SelectArg1,
                        color_arg1: Some(A::Texture),
                        color_arg2: None,
                        // 引擎先置 MODULATE/TEXTURE,TFACTOR,最后置 ALPHAOP=DISABLE。
                        alpha_op: P::Disable,
                        alpha_arg1: None,
                        alpha_arg2: None,
                    },
                ],
                texture_factor: TextureFactorRule::AlphaGray,
                src_blend: B::SrcAlpha,
                dst_blend: B::InvSrcAlpha,
                blend_op: O::Add,
            },
            Self::Add => FixedPipelineState {
                stages: [
                    StageState {
                        color_op: P::SelectArg1,
                        color_arg1: Some(A::Texture),
                        color_arg2: None,
                        alpha_op: P::Modulate,
                        alpha_arg1: Some(A::Texture),
                        alpha_arg2: Some(A::Diffuse),
                    },
                    disable,
                ],
                texture_factor: TextureFactorRule::AlphaGray,
                src_blend: B::SrcAlpha,
                dst_blend: B::One,
                blend_op: O::Add,
            },
            Self::Subtract => FixedPipelineState {
                stages: [
                    StageState {
                        color_op: P::Modulate,
                        color_arg1: Some(A::Diffuse),
                        color_arg2: Some(A::Texture),
                        alpha_op: P::Modulate,
                        alpha_arg1: Some(A::Diffuse),
                        alpha_arg2: Some(A::Texture),
                    },
                    disable,
                ],
                texture_factor: TextureFactorRule::AlphaGray,
                src_blend: B::SrcAlpha,
                dst_blend: B::One,
                blend_op: O::RevSubtract,
            },
            Self::Multiply => FixedPipelineState {
                stages: [
                    StageState {
                        color_op: P::Modulate,
                        color_arg1: Some(A::Diffuse),
                        color_arg2: Some(A::Texture),
                        alpha_op: P::Modulate,
                        alpha_arg1: Some(A::Diffuse),
                        alpha_arg2: Some(A::Texture),
                    },
                    StageState {
                        color_op: P::ModulateAlphaAddColor,
                        color_arg1: Some(A::Current),
                        color_arg2: Some(A::Texture),
                        alpha_op: P::SelectArg1,
                        alpha_arg1: Some(A::Current),
                        alpha_arg2: None,
                    },
                ],
                texture_factor: TextureFactorRule::OpaqueWhite,
                src_blend: B::Zero,
                dst_blend: B::SrcColor,
                blend_op: O::Add,
            },
            Self::Screen => FixedPipelineState {
                stages: [
                    StageState {
                        color_op: P::Modulate,
                        color_arg1: Some(A::Texture),
                        color_arg2: Some(A::Diffuse),
                        alpha_op: P::Modulate,
                        alpha_arg1: Some(A::Texture),
                        alpha_arg2: Some(A::Diffuse),
                    },
                    StageState {
                        color_op: P::ModulateAlphaAddColor,
                        color_arg1: Some(A::Current),
                        color_arg2: Some(A::Texture),
                        alpha_op: P::SelectArg1,
                        alpha_arg1: Some(A::Current),
                        alpha_arg2: None,
                    },
                ],
                texture_factor: TextureFactorRule::AlphaGray,
                src_blend: B::InvDestColor,
                dst_blend: B::One,
                blend_op: O::Add,
            },
            Self::Lighten => FixedPipelineState {
                stages: [
                    StageState {
                        color_op: P::Modulate,
                        color_arg1: Some(A::Texture),
                        color_arg2: Some(A::Diffuse),
                        alpha_op: P::Modulate,
                        alpha_arg1: Some(A::Texture),
                        alpha_arg2: Some(A::Diffuse),
                    },
                    disable,
                ],
                texture_factor: TextureFactorRule::AlphaGray,
                src_blend: B::One,
                dst_blend: B::One,
                blend_op: O::Max,
            },
            Self::Darken => FixedPipelineState {
                stages: [
                    StageState {
                        color_op: P::Modulate,
                        color_arg1: Some(A::Texture),
                        color_arg2: Some(A::Diffuse),
                        alpha_op: P::Modulate,
                        alpha_arg1: Some(A::Texture),
                        alpha_arg2: Some(A::Diffuse),
                    },
                    StageState {
                        color_op: P::ModulateAlphaAddColor,
                        color_arg1: Some(A::Current),
                        color_arg2: Some(A::TFactor),
                        alpha_op: P::SelectArg1,
                        alpha_arg1: Some(A::Current),
                        alpha_arg2: None,
                    },
                ],
                texture_factor: TextureFactorRule::OpaqueWhite,
                src_blend: B::One,
                dst_blend: B::One,
                blend_op: O::Min,
            },
            Self::Exclusion => FixedPipelineState {
                stages: [
                    StageState {
                        color_op: P::Modulate,
                        color_arg1: Some(A::Texture),
                        color_arg2: Some(A::Diffuse),
                        alpha_op: P::Modulate,
                        alpha_arg1: Some(A::Texture),
                        alpha_arg2: Some(A::Diffuse),
                    },
                    disable,
                ],
                texture_factor: TextureFactorRule::AlphaGray,
                src_blend: B::InvDestColor,
                dst_blend: B::InvSrcColor,
                blend_op: O::Add,
            },
            _ => return None,
        })
    }

    /// 取证等级(与 `docs/render-parity.md` 的结论列一致)。
    pub const fn confidence(self) -> BlendConfidence {
        match self {
            Self::Normal => BlendConfidence::Likely,
            Self::Add | Self::Subtract => BlendConfidence::Confirmed,
            // 手册 + 引擎状态表(aux 白/黑、BCA、DIFFUSE A 灰度)一致;
            // 官方逐像素微场景因 YSCom 工具 attach 失败暂缺 ⇒ Likely。
            Self::Multiply | Self::Screen | Self::Lighten | Self::Darken | Self::Exclusion => {
                BlendConfidence::Likely
            }
            // 官方固定管线**没有 case**(绘制体 `FUN_00414ba4` 的 MODE 分支
            // 只有 0/1/2/3/5/6/7/9),手册名仅文档 ⇒ 内核按通常路径绘制
            // 对齐(见 `engine_effective`)。这不是"待对拍",是官方无实现。
            Self::Divide
            | Self::Difference
            | Self::Overlay
            | Self::ColorDodge
            | Self::ColorBurn
            | Self::LinearBurn
            | Self::HardLight
            | Self::SoftLight
            | Self::VividLight
            | Self::LinearLight
            | Self::PinLight => BlendConfidence::Unsupported,
        }
    }

    /// 是否需要着色器路径。
    ///
    /// **恒 `false`**:官方 0.495 的 3 个 ps_2_0 blob 是转场/缩放 pass
    /// (`YS_ShaderTest1` / `YS_TexDiffU` / `YS_TexSize`),不是 Photoshop
    /// 混合模式;MODE 4/8/10..18 在固定管线上也没有 case。保留本方法只为
    /// 调用点(`json.rs` 的 `"shader"/"fixed"` 字段)兼容。
    #[allow(clippy::unused_self)]
    pub const fn needs_shader(self) -> bool {
        // 目前没有任何模式走 shader;将来若有,在这里加分支。
        false
    }
}

/// 混合模式取证等级。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendConfidence {
    /// 手册 + 引擎状态 + 真实使用,语义可执行。
    Confirmed,
    /// 手册 + 引擎状态;D3D 阶段级联的可见结果仍待像素对拍。
    Likely,
    /// 固定管线状态表已取证,但辅助纹理/运算本体未取证。
    Unverified,
    /// 只有手册名;着色器本体未定位。
    Unimplemented,
    /// **官方引擎没有这个模式的实现**:手册 `cg/cg.html` 列了名字、编译器
    /// 接受该值,但绘制体(`FUN_00414ba4`)里没有对应分支。内核按通常路径
    /// 绘制对齐,不丢层。
    ///
    /// 与 `Likely` 的区别:后者是"照官方状态画、只差像素对拍";这里是
    /// "官方根本没有状态可照",归 `unsupported-by-official`。
    Unsupported,
}

impl BlendConfidence {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Likely => "likely",
            Self::Unverified => "unverified",
            Self::Unimplemented => "unimplemented",
            Self::Unsupported => "unsupported",
        }
    }
}

/// D3D9 `D3DTOP_*`(仅本引擎用到的值)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageOp {
    Disable,
    SelectArg1,
    SelectArg2,
    Modulate,
    ModulateAlphaAddColor,
}

impl StageOp {
    pub const fn d3d_code(self) -> u8 {
        match self {
            Self::Disable => 1,
            Self::SelectArg1 => 2,
            Self::SelectArg2 => 3,
            Self::Modulate => 4,
            Self::ModulateAlphaAddColor => 16,
        }
    }
}

/// D3D9 `D3DTA_*`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageArg {
    Diffuse,
    Current,
    Texture,
    TFactor,
}

impl StageArg {
    pub const fn d3d_code(self) -> u8 {
        match self {
            Self::Diffuse => 0,
            Self::Current => 1,
            Self::Texture => 2,
            Self::TFactor => 3,
        }
    }
}

/// D3D9 `D3DBLEND_*`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendFactor {
    Zero,
    One,
    SrcColor,
    InvSrcColor,
    SrcAlpha,
    InvSrcAlpha,
    DestColor,
    InvDestColor,
}

impl BlendFactor {
    pub const fn d3d_code(self) -> u8 {
        match self {
            Self::Zero => 1,
            Self::One => 2,
            Self::SrcColor => 3,
            Self::InvSrcColor => 4,
            Self::SrcAlpha => 5,
            Self::InvSrcAlpha => 6,
            Self::DestColor => 9,
            Self::InvDestColor => 10,
        }
    }
}

/// D3D9 `D3DBLENDOP_*`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendOp {
    Add,
    Subtract,
    RevSubtract,
    Min,
    Max,
}

impl BlendOp {
    pub const fn d3d_code(self) -> u8 {
        match self {
            Self::Add => 1,
            Self::Subtract => 2,
            Self::RevSubtract => 3,
            Self::Min => 4,
            Self::Max => 5,
        }
    }
}

/// 一个纹理阶段(最终状态,后写覆盖先写)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageState {
    pub color_op: StageOp,
    pub color_arg1: Option<StageArg>,
    pub color_arg2: Option<StageArg>,
    pub alpha_op: StageOp,
    pub alpha_arg1: Option<StageArg>,
    pub alpha_arg2: Option<StageArg>,
}

impl StageState {
    pub const fn disabled() -> Self {
        Self {
            color_op: StageOp::Disable,
            color_arg1: None,
            color_arg2: None,
            alpha_op: StageOp::Disable,
            alpha_arg1: None,
            alpha_arg2: None,
        }
    }
}

/// `D3DRS_TEXTUREFACTOR` 的来源规则。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureFactorRule {
    /// `(A<<24)|(A<<16)|(A<<8)|A`,A = `min(max(A,0),255)`。
    AlphaGray,
    /// `0xFFFFFFFF`(MODE 3/7 分支内显式覆盖)。
    OpaqueWhite,
}

/// 固定管线最终状态(逐层每部件下发)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedPipelineState {
    pub stages: [StageState; 2],
    pub texture_factor: TextureFactorRule,
    pub src_blend: BlendFactor,
    pub dst_blend: BlendFactor,
    pub blend_op: BlendOp,
}

/// 图层的仿射/滤镜字段,逐项对应引擎 0.495 图层结构。
///
/// 绑定证据(REA 0.495 CG 处理体 `0x42a514` 的属性块;槽号 = 命令参数声明下标,
/// 处理体按 `[0x684160 + 声明下标] → slot → [slot*8 + 0x683740]` 取值):
///
/// | 参数 | 写入点 | 字段 | 类型 |
/// |---|---|---|---|
/// | `X` | `0x42aa9c` | `+0x1b0` | i64(`X*100`) |
/// | `FX` | `0x42ab3b` | `+0x1b0` | i64(直写) |
/// | `Y`/`FY` | `0x42abf0`/`0x42ac82` | `+0x1b8` | i64 |
/// | `FBX` | `0x42b10f` | `+0x1c0` | i64 |
/// | `FBY` | `0x42b16f` | `+0x1c8` | i64 |
/// | `FCX` | `0x42b394` | `+0x1d0` | i64 |
/// | `FCY` | `0x42b3f4` | `+0x1d8` | i64 |
/// | `FEX` | `0x42b454` | `+0x1e0` | i64 |
/// | `FEY` | `0x42b4b4` | `+0x1e8` | i64 |
/// | `FEZ` | `0x42b514` | `+0x1f0` | i64 |
/// | `FRX` | `0x42b1ff` | `+0x1f8` | f32 |
/// | `FRY` | `0x42b296` | `+0x1fc` | f32 |
/// | `FRZ` | `0x42b32d` | `+0x200` | f32 |
/// | `FSD` | `0x42a798` | `+0x204` | i32 |
/// | `FMD` | `0x42b583` | `+0x208` | i32 |
/// | `FQU` | `0x42b5ac` | `+0x20c` | i8 |
/// | `F` | `0x42b63a` | `+0x214` | i16 |
///
/// 绘制侧(`FUN_00414ba4` 行 117-125)把 `+0x1b0/1b8/1c0/1c8/1d0/1d8` 与
/// `+0x1f8/1fc/200` 统一 `/100.0`;`+0x1e0/1e8` 在 `0x414031/0x41403b`
/// 另按 i64 读取。
///
/// `X`/`FX`、`Y`/`FY` 两行只说明写入点:位置本身存在 `Transform::x/y`
/// (像素口径 = 引擎 `+0x68`)。`CG[X=n]` 写 `+0x68=n`、`+0x1b0=n*100`;
/// `CG[FX=n]` 写 `+0x1b0=n`、`+0x68=n/100`。本结构的其余字段一律存
/// **引擎 `+0x1xx` 原值**(百分位 / 角度×100 / 位掩码),不做换算。
#[derive(Clone, Debug, PartialEq)]
pub struct Affine {
    /// `FBX`/`FBY`:基准缩放百分位(`+0x1c0`/`+0x1c8`)。
    pub bx: f64,
    pub by: f64,
    /// `FCX`/`FCY`:旋转枢轴(`+0x1d0`/`+0x1d8`)。
    ///
    /// 普通图层网格只做 `-C/+C` 两次平移(0x415462/0x41551b),无旋转
    /// 矩阵介于其间 ⇒ 净效果为零;主窗口分支才把它当旋转/缩放中心。
    pub cx: f64,
    pub cy: f64,
    /// `FRX`/`FRY`/`FRZ`:角度原值(度×100;`+0x1f8/1fc/200`,引擎存 f32)。
    ///
    /// 0.495 全 `.text` 偏移扫描:普通图层网格(`FUN_00414ba4`)只载入
    /// `FRX/FRY` 后不再读取;`FRZ` 只在 `+0xa4==2` 主窗口分支按
    /// `*π/180/100` 旋转。见 `docs/tasks/task-end-dialog-affine.md` §3.1。
    pub rx: f64,
    pub ry: f64,
    pub rz: f64,
    /// `FEX`/`FEY`/`FEZ`:附加偏移(`+0x1e0/1e8/1f0`)。
    ///
    /// 0.495 绘制只在 `+0xa4==2` 主窗口分支读 `FEX/FEY`(`0x414031/3b`);
    /// 普通图层不读,`FEZ` 绘制不读。
    pub ex: f64,
    pub ey: f64,
    pub ez: f64,
    /// `FSD`:滤镜强度(`+0x204`)。
    pub sd: i32,
    /// `FMD`:滤镜模式(`+0x208`)。
    pub md: i32,
    /// `FQU`:滤镜质量(`+0x20c`,引擎按有符号字节存取)。
    pub qu: i8,
    /// `F`:滤镜开关位(`+0x214`,引擎按有符号字存取)。
    pub flags: i16,
}

impl Affine {
    /// 引擎层构造 `FUN_00465730` 的初值:`+0x1c0/+0x1c8` = 10000
    /// (`0x465771`/`0x46577d`,绘制侧 ÷100 = 100%),`+0x204` = 0x80
    /// (`0x465789`),`+0x208` = 0x808080(`0x465793`),其余零初始化。
    pub const fn engine_default() -> Self {
        Self {
            bx: 10000.0,
            by: 10000.0,
            cx: 0.0,
            cy: 0.0,
            rx: 0.0,
            ry: 0.0,
            rz: 0.0,
            ex: 0.0,
            ey: 0.0,
            ez: 0.0,
            sd: 0x80,
            md: 0x0080_8080,
            qu: 0,
            flags: 0,
        }
    }

    /// 是否仍是引擎初值(用于判断本层是否带仿射/滤镜)。
    pub fn is_default(&self) -> bool {
        *self == Self::engine_default()
    }

    /// 是否含**普通图层绘制未实现**的效果字段。
    ///
    /// 0.495 `FUN_00414ba4` 的普通图层网格只消费 X/Y + `FBX/FBY`;
    /// `rz`/`ex`/`ey` 属主窗口 `+0xa4==2` 分支,`sd`/`md` 属滤镜,
    /// `flags` 是 MODE 3 fade。`rx/ry` 全二进制无绘制读取,`cx/cy` 平移相消,
    /// `ez/qu` 绘制不读 ⇒ 这些不算「未实现」。
    pub fn has_unimplemented_effect_fields(&self) -> bool {
        self.rz != 0.0
            || self.ex != 0.0
            || self.ey != 0.0
            || self.sd != 0x80
            || self.md != 0x0080_8080
            || self.flags != 0
    }
}

impl Default for Affine {
    fn default() -> Self {
        Self::engine_default()
    }
}

/// 图层变换:引擎单位的位置 + 仿射/滤镜字段。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transform {
    /// `CG[X=...]` 的**原始浮点**像素位置。
    ///
    /// 引擎 D3D9 顶点是 `float`,脚本 `MATH3D` 逐帧算出的位置本身就是浮点
    /// (实测推近镜头 `X=260.71190987262014 → 261.79777521694757`,每帧
    /// 只走 1.08px)。若在写入时四舍五入成整数,0.3px/帧的位移会被量化成
    /// 「一帧不动、下一帧跳 1px」的阶梯 —— 观感就是「移动像格子一样」。
    /// 所以这里保留浮点,量化只发生在后端顶点构造(与官方一致的 float)。
    pub x: f64,
    /// `CG[Y=...]` 原始浮点像素位置(理由同 `x`)。
    pub y: f64,
    /// `FX/FBX/FRX/...` 仿射与滤镜字段(引擎 `+0x1b0..+0x214`)。
    pub affine: Affine,
}

/// 过渡状态(`CG[T=... TA=... TID=...]`)。
///
/// 默认值来自引擎层构造 `FUN_00465730`:`+0x82(T)=0x100`,
/// `+0x84(TA)` 由零初始化保持 0。`TID` 默认空 = 不配对。
#[derive(Clone, Debug, PartialEq)]
pub struct Transition {
    /// `T` 原值(手册 0..256)。
    pub t: i16,
    /// `TA` 原值(手册 0..256;`<1` 时引擎不走过渡 pass)。
    pub ta: i16,
    /// `TID` 配对图层(规范化后的路径;空串 = 无配对)。
    pub tid: Option<LayerId>,
    /// 脚本原样给的 `TID` 字符串(引擎 `+0x4c` 保存原文,CGINFO 查询返回它)。
    pub tid_raw: Option<Vec<u8>>,
    /// `TIDNO` 十进制后缀(REA CG 处理体 `0x42a8e3..0x42a936`:
    /// 先追加常量 `0x808354` = `"."`,再 `__ultoa` 基数 10)。
    /// 与 `TID` 组合成 `TID + "." + N` 后查配对层。
    pub tid_no: Option<i64>,
}

impl Default for Transition {
    fn default() -> Self {
        Self {
            t: 256,
            ta: 0,
            tid: None,
            tid_raw: None,
            tid_no: None,
        }
    }
}

impl Transition {
    /// 引擎 `YS_FadeVal` 公式(`FUN_00414ba4` 行 905-909):
    /// `T / (256 / (256/TA + 128)) * (1/256)`。
    ///
    /// `TA < 1` = 无过渡(引擎门控),返回 `None`。
    pub fn fade_value(&self) -> Option<f64> {
        if self.ta < 1 {
            return None;
        }
        let ta = f64::from(self.ta);
        let denom = 256.0 / (256.0 / ta + 128.0);
        Some(f64::from(self.t) / denom * (1.0 / 256.0))
    }

    /// 过渡完成(`T >= 256`)。
    ///
    /// `YS_FadeVal(256) = 0.5 + 1/TA`,psC 覆盖度
    /// `sat((fade - 0.5*mask)*TA)` 对任意 mask∈[0,1] 都恰好为 1,
    /// 不需要单独的“满覆盖”分支。
    pub fn is_complete(&self) -> bool {
        self.t >= 256
    }
}

/// 固定管线路径的层不透明度:`min(max(A,0),255)/255`。
///
/// 证据:`FUN_00414ba4` 行 116/135-140(A 存 s16,clamp 0..255)与
/// 行 149-150(TFACTOR = A 灰度复制);MODE 0/1/2/3/5/6/7/9 走此路径。
/// `A=256` 在固定管线里与 255 等值。
pub fn fixed_pipeline_alpha(a: i16) -> f64 {
    f64::from(a.clamp(0, 255)) / 255.0
}

/// 着色器路径的层不透明度:`A / 256`。
///
/// 证据:`FUN_00414ba4` 行 910-913
/// `SetFloat("YS_AlphaVal", (float)A * (1/256))`;`A=256` 恰为 1.0,
/// 不经过 clamp。两条路径不得混用同一缩放。
pub fn shader_alpha(a: i16) -> f64 {
    f64::from(a) / 256.0
}

/// 图层的一个部件(基图之外的立绘差分/叠加图)。
///
/// 引擎证据:`FUN_00414ba4` 行 155-156(`+0xa6/+0xa7` 部件计数)、
/// 行 200/219/985(`+0x130/+0xb0` 两张 int 表)、行 343-390(逐部件
/// `SetTexture(0, 基址+步进+0x21c)`)。**几何语义未取证**:`raw` 原样
/// 保存引擎整数表,`texture` 只表示部件图;非空 `parts` 的图层在
/// gfx 里标 `Unimplemented`(DIV-GFX-004)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub texture: TextureRef,
    /// 引擎部件表的原始 i32 序列(未解释)。
    pub raw: Vec<i32>,
}

/// 图层种类。
///
/// 图像层的 `size` 是引擎层矩形的 `+0x78/+0x7c`:
/// - 手册 `cg/cg.html` 说 `SX/SY` 只对图层组有效;
/// - 但真实 ERIS 用 `CG[FILE="" SX=800 SY=600]` 画全屏黑幕
///   (`es_ERIS.yst:579/600`),引擎层结构确实保存独立宽高
///   (`FUN_00465730` 默认 1,`FUN_0043772c` 按 SX/SY 写回)。
///
/// 因此 `FILE=""` + `SX/SY` 按该尺寸绘制;资源图的 SX/SY 缩放语义未取证,
/// 由 `LayerStatus::Unimplemented` 挡住。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayerKind {
    Image {
        /// 显式绘制尺寸(像素;`None` = 纹理自然尺寸)。
        size: Option<SizeU32>,
    },
    Group {
        /// `SX/SY`(手册:图层组尺寸;`None` = 未指定)。
        size: Option<SizeU32>,
    },
}

/// 图层执行状态(依赖未实现语义的图层由后端跳过)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerStatus {
    Executable,
    Unimplemented(&'static str),
}

/// 一个合成层(图像层或图层组)。
#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    /// 规范化路径(`:/W0/ABC`;组没有尾部 `/`)。
    pub id: LayerId,
    /// 创建序号(同 Z 的确定性 tie-break;手册称同 Z 不確定)。
    pub seq: u64,
    /// 引擎 Z(i64;大者在前)。
    pub z: i64,
    /// `A` 原值 0..256(不 clamp、不归一化)。
    pub alpha: i16,
    /// `MODE`。
    pub blend: BlendMode,
    /// `E`(0 = 不显示;组 = 整组不合成到父层,但子层仍可被 COPY 使用)。
    pub visible: bool,
    /// 该层资产是 `.psb`(E-mote 角色层)。
    ///
    /// 由 [`crate::PsbProbe`] 在 `CG[FILE]` 命令时刻判定;`CGINFO[TEX]`
    /// 对 E-mote 层返回 2(脚本据此进入 `EMOTE` 分支),普通图像层仍是 1。
    /// 纹理引用保持 [`TextureRef::Asset`];实时画面由宿主按图层注册给
    /// 渲染器,不新增 `Op`/帧契约字段。
    pub emote: bool,
    pub kind: LayerKind,
    pub texture: TextureRef,
    /// 显示/命中矩形的来源:`Some(id)` = 最近一次 `COPY/COPY2` 写入该层的
    /// 快照区域矩形(`CGINFO[SX/SY]` / `ONMOUSE*` 查询用它),`None` = 用
    /// 显式尺寸/纹理尺寸。
    ///
    /// **不是** `LayerKind::Image.size`:后者是绘制缩放尺寸(后端把整张
    /// 表面缩放到该尺寸),COPY 的区域矩形若写进去会把源合图压扁
    /// (DIV-GFX-077)。这里只存**来源**而不是冻结的宽高:快照区域尺寸由
    /// `GfxState::snapshot_display_size` 动态解析,资产尺寸晚到
    /// (`set_asset_size`)后仍能回填;0×0 源返回权威 0,不会回落到 COPY
    /// 前的旧 `Image.size`;直接源资产尺寸尚未注入时仍走
    /// `INFO_ASSET_SIZE` 的 VM 解析重试(DIV-GFX-024)。
    ///
    /// 失效:任何显式尺寸写入(`CG[ID SX/SY]`、`CGACT[SIZE/RESIZE]`、
    /// `CG[FILE]` 换图)与层重建都会清成 `None`;层删除随对象消失。
    /// `SWAP` 不交换矩形(官方只换纹理/位置/属性),保持原值。
    ///
    /// 证据:0.495 `FUN_0042f809` 在 COPY/COPY2 动作后无条件写目标
    /// `+0x78/+0x7c = X2-X+1 / Y2-Y+1`(0x4305f4/0x4305fe;单层路径
    /// 0x42fa0a/0x42fa14),`CGINFO[SX/SY]` 直接读该矩形(0x43d86d/0x43d87d)。
    pub display_rect: Option<CopyId>,
    /// `CG[FILE=""]` 的 1×1 符号表面被**整层** `RECTPAINT*` 改写后的实色
    /// (RGBA)。`Some` = 该层表面是均匀色,渲染器不再按 `texture` 的 1×1
    /// 黑绘制;文本基面也用这个颜色。区域填充仍走 `SurfaceCommand::Image`,不改本字段。
    ///
    /// 证据:EVID-J-04,官方 `RECTPAINT3` 把 32 位 `SET` 直接写进层表面,
    /// 之后读取的都是这块表面(手册 `cg/cgact.html`);ERIS 環境設定用
    /// `CG[FILE=""] SX/SY` + `RECTPAINT3 SET=0` 做透明样例窗。
    pub fill: Option<[u8; 4]>,
    /// 基图之外的部件(首屏为空;引擎多部件几何未取证)。
    pub parts: Vec<Part>,
    pub transform: Transform,
    /// `MID` 外部掩码层。
    pub mask: Option<LayerId>,
    /// `T/TA/TID`。
    pub transition: Option<Transition>,
    /// 范围裁剪(目前只由显式数据填充;组尺寸由离屏 RT 天然裁剪)。
    pub clip: Option<RectI>,
    /// `CG[TEX=]` 的**写入值留档**(不是 `CGINFO[TEX]` 的读回源)。
    ///
    /// REA 0.495:`CGINFO[TEX]` 分支 `0x43d962` 直接 `movsx byte [层+0xa4]`
    /// —— 读的是**图层种类**(1=图像,2=组),不是本字段。`CG[TEX=1]` 在
    /// 官方 CG 处理体 `0x42baa5` 是“把空层转成图像层”的动作,其它值无
    /// 副作用。本内核保留原值仅供 trace/JSON 审计;不要用它回答 INFO。
    pub tex: i64,
    /// 官方 `[层+0x86]`:该层像素**带需要处理的 alpha**(逐层标志)。
    ///
    /// 证据(REA 0.495):
    /// - 文本绘制体 `FUN_00406184` 入口无条件 `mov byte [edx+0x86], 1`
    ///   (`0x406196`)—— 往层里画过字,该层就有有效 alpha;
    /// - `RECTPAINT/2/3` 的处理块在参数值 `>= 2` 时置 1
    ///   (`0x42df5b` 一带:`c6 80 86 00 00 00 01`);
    /// - `RESIZE` 执行体改尺寸后置 1(`0x43c9xx`);
    /// - `CGACT` 图像动作分派 `FUN_0042f809` 把它作为第 9 个参数传给
    ///   模糊执行体(`0x430191`:`movsx ecx, byte [<层>+0x86]`),
    ///   并在收尾把它从源层复制给目标层(`0x430628`)。
    ///
    /// 对模糊族的意义:`BLUR`/`BLUR2/3/4` 在 0 时只平均 R/G/B(alpha 保留),
    /// 在 1 时四通道一起平均;`BLUR6` 在 1 时改为 alpha-only 阴影遮罩
    /// (RGB 归零);`BLUR5` 恒为遮罩、不看该位。
    ///
    /// 未设置 = 0:官方层对象零初始化,`CG[FILE=...]` 新建的层在画字/上色
    /// 之前该位为 0。
    pub alpha_aware: bool,
    /// 当前挂接的 `YMV` 影片(官方 `[层+0xa0]`;`None` = 未挂接)。
    ///
    /// 生命周期:官方 `YMV[FILE]` 解析后挂上、`YMV[FRAME]` 只换帧、
    /// `YMVEND` 释放(变回 `None`),`CGEND` 删层时随层一起消失。
    pub movie: Option<MovieState>,
    /// 有效状态(= `texture_status` 优先,否则 `param_status`)。
    pub status: LayerStatus,
    /// 纹理级状态(`CGACT` 复制/图像加工留下)。
    pub(crate) texture_status: LayerStatus,
    /// 属性级状态(`MODE`/`MID`/滤镜/部件等参数留下)。
    pub(crate) param_status: LayerStatus,
    /// 已识别但未解释/非视觉的参数(`LINT`/`LINT2`/`TEX`/...),原样保留。
    /// 非视觉参数原值留档。键用 `Rc<str>`:参数名来自启动期 ysc 表
    /// (`Rc<str>`),每条 `LINT/TSX/...` 不必再 `to_string()`(#9)。
    /// `BTreeMap<Rc<str>, _>` 的排序按字符串内容,与 `String` 键完全一致。
    pub extra: BTreeMap<std::rc::Rc<str>, EngineValue>,
}

impl Layer {
    pub fn is_group(&self) -> bool {
        matches!(self.kind, LayerKind::Group { .. })
    }

    pub fn group_size(&self) -> Option<SizeU32> {
        match self.kind {
            LayerKind::Group { size } => size,
            LayerKind::Image { .. } => None,
        }
    }

    pub fn image_size(&self) -> Option<SizeU32> {
        match self.kind {
            LayerKind::Image { size } => size,
            LayerKind::Group { .. } => None,
        }
    }

    /// 引擎普通图层的有效缩放:`FBX/10000`、`FBY/10000`。
    ///
    /// 证据:0.495 `FUN_00414ba4` 网格循环
    /// `x1 = x0 + (FBX/10000) * tileWidth`、`y1` 同型;tile 表由
    /// `FUN_0040af1c` 按层宽高(像素)切分,`FUN_0040ae99` 用
    /// `width*0.5` 写 `FCX/FCY`。默认 10000 = 1.0;0 = 零尺寸。
    /// `FRX/FRY/FRZ` 不参与普通图层绘制(§3.1 偏移扫描)。
    pub fn affine_scale(&self) -> (f64, f64) {
        (
            self.transform.affine.bx / 10000.0,
            self.transform.affine.by / 10000.0,
        )
    }

    /// 属性更新后重算有效状态。纹理级 Unimplemented 优先(后端不能跳过纹理
    /// 却执行属性)。
    pub(crate) fn refresh_status(&mut self) {
        self.status = match self.texture_status {
            LayerStatus::Executable => self.param_status,
            other => other,
        };
    }

    pub(crate) fn set_texture_status(&mut self, status: LayerStatus) {
        self.texture_status = status;
        self.refresh_status();
    }

    /// 换图/新建:纹理与属性都回到可执行基线。
    pub(crate) fn reset_status(&mut self) {
        self.texture_status = LayerStatus::Executable;
        self.param_status = LayerStatus::Executable;
        self.refresh_status();
    }
}
