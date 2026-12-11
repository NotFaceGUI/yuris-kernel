//! `CompositorFrame`:后端唯一需要执行的“画什么”契约。
//!
//! 设计约束:
//! - 字段顺序固定、无散列表迭代序、无墙钟/线程/绝对路径;
//! - 纹理是资产 key/离屏句柄,不是字节;
//! - alpha/颜色/几何保留引擎单位(`A` 0..256、`X/Y` i64、滤镜参数原值);
//! - `layers` 是完整状态快照(含不可见层),`passes` 是绘制列表。
//!
//! 证据与后端执行细节见 `docs/render-parity.md`。

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::FrameDiag;
use crate::layer::{ImageFormat, Layer, LayerId, SizeU32};
use crate::pass::Pass;
use crate::text::{TextDraw, TextLayoutFrame, TextRun};

/// 视口(引擎像素;来自工程 `yscfg` 或宿主注入)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

impl Viewport {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

/// 清屏颜色与来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clear {
    /// RGBA8,按存储值(不做线性化)。
    pub rgba: [u8; 4],
    pub source: ClearSource,
}

impl Clear {
    /// 引擎未逐帧显式清屏;D3D9 设备初始化后可见背景为不透明黑。
    /// 这是 Let-likely 决策,写入 `docs/render-parity.md` 的 divergence。
    ///
    /// TODO(DIV-GFX-010):引擎帧入口无 `Clear` 证据;官方截图/设备状态
    /// 未采集前保持 Likely。
    pub const fn default_black() -> Self {
        Self {
            rgba: [0, 0, 0, 255],
            source: ClearSource::EngineDefaultBlack,
        }
    }

    pub const fn explicit(rgba: [u8; 4]) -> Self {
        Self {
            rgba,
            source: ClearSource::Explicit,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearSource {
    /// 引擎默认背景(未在帧入口显式 Clear;旧线 01 §3 指出 Clear 只在调试分支)。
    EngineDefaultBlack,
    /// 调用方显式设定。
    Explicit,
}

/// 颜色空间。
///
/// 引擎是 D3D9 固定管线/HLSL,渲染路径未设置 `D3DRS_SRGBWRITEENABLE`
/// (反编译全树无 state 194 调用),因此混合发生在**存储值空间**(sRGB 编码值
/// 直接参与算术),不是线性空间。见 `docs/render-parity.md` §10。
///
/// TODO(DIV-GFX-009):未用官方截图逐像素验证;保持 Likely。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSpace {
    /// 8-bit sRGB 编码存储,gamma 空间混合(D3D9 默认)。
    GammaEncodedSrgb8,
}

impl ColorSpace {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GammaEncodedSrgb8 => "gamma_encoded_srgb8",
        }
    }
}

/// 引擎纹理过滤设置(`0=POINT / 1=LINEAR / 2=ANISOTROPIC`;MIP 另有 `-1=NONE`)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMode {
    Point,
    Linear,
    Anisotropic,
}

impl FilterMode {
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Point,
            1 => Self::Linear,
            2 => Self::Anisotropic,
            _ => return None,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Point => "point",
            Self::Linear => "linear",
            Self::Anisotropic => "anisotropic",
        }
    }
}

/// MIP 过滤(引擎 `-1 = NONE`)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MipFilter {
    None,
    Point,
    Linear,
    Anisotropic,
}

impl MipFilter {
    pub fn from_code(code: i8) -> Option<Self> {
        Some(match code {
            -1 => Self::None,
            0 => Self::Point,
            1 => Self::Linear,
            2 => Self::Anisotropic,
            _ => return None,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Point => "point",
            Self::Linear => "linear",
            Self::Anisotropic => "anisotropic",
        }
    }
}

/// 过滤设置来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterSource {
    /// 宿主从引擎设置注入。
    EngineSettings,
    /// 占位值(`GfxConfig::new` 默认);后端不得把它当成已取证设置。
    Placeholder,
}

impl FilterSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EngineSettings => "engine_settings",
            Self::Placeholder => "placeholder",
        }
    }
}

/// 全局纹理过滤(来自引擎设置,逐帧下发到 stage 0/1;不是逐层属性)。
///
/// 证据:`FUN_0043cd6c`(`0x43cd6c`)帧入口对 stage 0/1 各下发
/// `D3DSAMP_MAGFILTER/MINFILTER/MIPFILTER`,值来自
/// `DAT_005b4804`(MAG)/`DAT_005b4808`(MIN)/`DAT_0080131c`(MIP)。
/// 旧线“固定 Linear”是已知 ❌,不继承。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureFilter {
    pub mag: FilterMode,
    pub min: FilterMode,
    pub mip: MipFilter,
    pub source: FilterSource,
}

impl TextureFilter {
    /// 宿主注入的引擎设置。
    pub const fn engine_settings(mag: FilterMode, min: FilterMode, mip: MipFilter) -> Self {
        Self {
            mag,
            min,
            mip,
            source: FilterSource::EngineSettings,
        }
    }

    /// 默认值未知(引擎设置工具写入);用显式“未设置”占位。
    /// 后端看到 `source=placeholder` 时不得声称已对齐过滤语义。
    pub const fn unknown() -> Self {
        Self {
            mag: FilterMode::Point,
            min: FilterMode::Point,
            mip: MipFilter::None,
            source: FilterSource::Placeholder,
        }
    }
}

/// 一个窗口的状态(手册 `window/window.html`;`NO=0` = 主窗口)。
///
/// gfx 只对**主窗口**执行 Screen 合成;`1..3` 的状态原样输出给
/// window/host 会话(DIV-GFX-018)。`X/Y/SX/SY` 是窗口几何,不是图层偏移。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowState {
    /// `NO`(0..3)。
    pub number: u8,
    /// `CGID` 指定的显示图层组;`None` = 未指定(主窗口回退到
    /// `GfxConfig::main_layer_set`)。
    pub layer_set: Option<LayerId>,
    /// `E`/`A`(β4 的 `A` 只表示显示/非显示)。
    pub visible: bool,
    /// `A` 原值 0..256。
    pub alpha: i16,
    pub x: i64,
    pub y: i64,
    /// `SX/SY`。
    pub size: Option<SizeU32>,
    /// `Z` 窗口叠放(0 前面 / 1 常前 / 2 最背 / 3 主窗口后);gfx 只记录。
    pub z: i64,
    /// `WSX/WSY`:含边框的窗口整体尺寸(REA `0x458a2a/0x458a4f` 读
    /// `GetWindowRect().right-left / bottom-top`;缺省 = 与客户区同值,
    /// 即无边框假设 —— headless 与官方单窗口一致)。
    pub outer_size: Option<SizeU32>,
    /// `DISPLAYNO`:显示器序号(REA `0x458b0a` 读 `[wnd+0x5b4]` 字节;
    /// 单窗口宿主恒 0,与官方主显示器一致)。
    pub display_no: i64,
    /// `FULLSCREEN`(REA `0x458970` 读 `[0x8015e0]`;宿主注入,缺省 0)。
    pub fullscreen: i64,
    /// `FULLSCREENBUTTON`(REA `0x458992` 读 `[0x8015dc]`;缺省 0)。
    pub fullscreen_button: i64,
    /// `MINIMIZE`(REA `0x458833..` = `IsIconic`;headless 恒 0,
    /// 桌面宿主按窗口最小化状态注入)。`WINDOW[MINIMIZE=0/1]` 是手册页
    /// 明示的切换动作(1=最小化,0=通常化),写侧落到本字段。
    pub minimized: bool,
    /// `CLOSEMODE`(手册 `window/window.html`:0..2 = 点关闭按钮时的行为;
    /// `WINDOWINFO[CLOSEMODE]` 读回同一值)。语义细节(0/1/2 各自做什么)
    /// 手册只给"挙動"未展开 ⇒ 内核只存值,行为交宿主(DIV-GFX-071)。
    /// 缺省 0 是 Likely(手册未写初值,取最小值)。
    pub close_mode: i64,
    /// `MAXMODE`(WINDOW 槽 16 / WINDOWINFO 槽 18):最大化按钮开关。
    ///
    /// 官方在**创建窗口时**按窗口状态决定 `WS_MAXIMIZEBOX`:基样式
    /// `0x02CB0000` = `WS_CLIPCHILDREN|WS_CAPTION|WS_SYSMENU|WS_MINIMIZEBOX|
    /// WS_MAXIMIZEBOX`,非主窗口改用 `0x02C80000`(去掉 `0x00010000`
    /// = MAXIMIZEBOX;REA `FUN_00457d8c` `0x457e3a..0x457e57`)。
    /// 内核不持有 Win32 窗口,只存值并供 `WINDOWINFO` 读回(DIV-GFX-037)。
    ///
    /// **缺省 1 是 Likely**:由创建样式含该按钮位推得;引擎窗口结构里该字段
    /// 的初值本身未直接读到。无脚本查询时无观察差异。
    pub max_mode: i64,
    /// `MINMODE`(WINDOW 槽 17 / WINDOWINFO 槽 19):最小化按钮开关,
    /// 与 `max_mode` 同源(基样式含 `WS_MINIMIZEBOX`)。`es_first.yst:169`
    /// 在主窗口上置 0。缺省值同为 Likely(见 `max_mode`)。
    pub min_mode: i64,
    /// `CAPTION`(REA `0x458b59` 读 `[wnd+0x14]`;字符串)。
    ///
    /// `WINDOW[CAPTION=]` 写入,`WINDOWINFO[CAPTION=1 LET=$str]` 读回。
    /// 初始值由宿主经 [`crate::GfxConfig::window_caption`] 注入(游戏
    /// 的 yscfg 标题),不是固定 `-1`;`es_First.yst:133` 在启动期
    /// `WINDOWINFO CAPTION=1 LET=$es.WindowCaption1` 依赖这个初值。
    pub caption: Vec<u8>,
}

impl WindowState {
    pub fn new(number: u8, layer_set: Option<LayerId>) -> Self {
        Self {
            number,
            layer_set,
            visible: true,
            alpha: 256,
            x: 0,
            y: 0,
            size: None,
            z: 0,
            outer_size: None,
            display_no: 0,
            fullscreen: 0,
            fullscreen_button: 0,
            minimized: false,
            close_mode: 0,
            max_mode: 1,
            min_mode: 1,
            caption: Vec::new(),
        }
    }
}

/// 一帧的合成契约。
#[derive(Clone, Debug, PartialEq)]
pub struct CompositorFrame {
    /// 逻辑帧号(来自 `VmEvent` 的 frame)。
    pub frame: u64,
    pub viewport: Viewport,
    /// 引擎 `@_DXMODE` 的宿主注入值(0 = 固定管线路径)。
    ///
    /// 注意:官方引擎没有名为 `_DXMODE` 的渲染开关;该变量只改脚本分支
    /// (`CGACT[TRANSITION]`/`TID` 与 `DXBUF`)。本字段是内核把脚本开关
    /// 映射为“请求 HLSL 转场路径”的显式契约,默认 0 不改变现有工程行为。
    /// 证据与范围见 `docs/shader-parity.md` §3/§6。
    pub dx_mode: u32,
    pub clear: Clear,
    pub color_space: ColorSpace,
    pub filter: TextureFilter,
    /// 图像扩展名探测顺序(来自 `yscfg` 的 8 字节;`Other` 保留原码)。
    pub image_probe_order: Vec<ImageFormat>,
    /// 窗口状态(按 `NO` 升序;`NO=0` 主窗口)。
    pub windows: Vec<WindowState>,
    /// 完整图层状态(含不可见层),按 `(z, seq, id)` 稳定排序。
    ///
    /// `Arc`:同一层在一帧里还出现在 `passes` 的 op 中;共享句柄让
    /// 「整帧快照 + 绘制列表」只持引用,不再每条命令克隆一份层。
    pub layers: Vec<Arc<Layer>>,
    /// 本帧**需要参与逐层规划/同步**的层子集(绘制树 + 被读层及其祖先)。
    ///
    /// `layers` 仍是完整状态表:后端用它做存活剪枝、快照保活、组尺寸查找
    /// 与诊断,所以常驻 UI 缓存层的表面/烘焙前缀不会因本帧不可见被丢弃。
    /// `active_layers` 只决定「哪些层要建索引、跑 `base_token`/`sync_base`/
    /// 内容同步」——不可见且无人读的层对输出没有贡献,不必逐帧付 O(层数)。
    ///
    /// `None` = 全量(手工构造的帧、屏幕快照重放帧);`Some` 保证覆盖本帧
    /// 所有 pass/图像/复制/文本引用到的层(含祖先),后端可直接据此建索引。
    pub active_layers: Option<Vec<Arc<Layer>>>,
    /// 绘制列表(只含可见/需要执行的 op)。
    pub passes: Vec<Pass>,
    /// 已提交到常驻图层、因而未在本帧重发的图像命令前缀终点。
    /// 只有持有同一表面的后端能从这个命令序号之后续写。
    pub image_prefixes: BTreeMap<LayerId, u64>,
    /// 本帧待显示文本(跨帧文本缓冲的快照;DIV-GFX-034)。
    pub text: Vec<TextRun>,
    /// 自动文本层排版结果(`_TEXT_FLAG` 逐字步进;缺失 ⇒ `None`)。
    pub text_layout: Option<TextLayoutFrame>,
    /// `CGACT[TEXT=1]` 绘制项(按目标层 ID 稳定排序;层内保持命令序)。
    ///
    /// `Arc<[_]>`:内容不变的帧共享同一份投影,不再逐帧克隆全部绘制项(#3)。
    pub text_draws: std::sync::Arc<[TextDraw]>,
    /// 每层 `text_draws` 修订号(`CGACT[TEXT]` 内容每次实际改动 +1)。
    ///
    /// 后端用「层 + 修订号 + 基面身份」缓存文本合成结果:官方文本烘焙
    /// 后不随帧变化(P8/DIV-GFX-058),逐帧重烤是纯浪费。
    pub text_revisions: BTreeMap<LayerId, u64>,
    /// 本帧诊断(按 `(code, command, detail)` 稳定排序)。
    pub diagnostics: Vec<FrameDiag>,
    /// `COPY ID=:/W0/` 的**命令时刻**屏幕快照(按 `CopyId`)。
    ///
    /// 官方主窗口截屏读的是窗口画布在该命令执行时的内容:同帧先后两次
    /// 截屏(`es.CGTSS` → 隐藏 UI → `es.CGSSS`)内容不同,后者是隐藏后的
    /// 画面;`es.SS.FADE` 让前一张淡出,形成「旧屏 → 新屏」的交叉叠化。
    /// 内核原先读上一呈现帧,两次截屏完全相同 ⇒ 淡出没有可见变化
    /// (消去/菜单无法隐藏)。这里保存命令时刻的绘制契约,由后端合成。
    pub screen_snapshots: BTreeMap<crate::layer::CopyId, std::sync::Arc<ScreenSnapshot>>,
}

/// 命令时刻的主窗口屏幕快照(见 `CompositorFrame::screen_snapshots`)。
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenSnapshot {
    /// 命令时刻的完整图层状态(含随后被 `CGEND` 删除的层)。
    pub layers: Vec<Arc<Layer>>,
    /// 命令时刻的组离屏 pass + 最后的屏幕 pass。
    pub passes: Vec<Pass>,
    /// 命令时刻已烘焙的 `CGACT[TEXT]` 绘制项(与帧投影共享句柄)。
    pub text_draws: std::sync::Arc<[TextDraw]>,
    /// 命令时刻的文本修订号(后端文本缓存键)。
    pub text_revisions: BTreeMap<LayerId, u64>,
    /// 命令时刻的自动文本层排版。
    pub text_layout: Option<TextLayoutFrame>,
    /// 快照 pass 里引用的快照纹理(采集时算好;帧构建每帧都要用它保住
    /// 生产者复制项,避免逐帧扫全部 op)。
    pub snapshot_textures: std::collections::BTreeSet<crate::layer::CopyId>,
    /// 快照里出现过的图层 ID(加工链保活用)。
    pub layer_ids: std::collections::BTreeSet<LayerId>,
    /// 采集时的屏幕契约指纹(同帧多次截图去重用;见 `GfxState`)。
    pub contract_key: u64,
    /// 采集时的逻辑帧号。
    ///
    /// 屏幕快照必须在**采集当帧**整链物化:后端把它冻成最终屏幕纹理后,
    /// 内部引用的复制链不再是显示依赖。`snapshot_texture_ids` 只对
    /// 采集帧(+1 帧发射宽限)返回内部纹理,避免每次开存档/菜单都把旧
    /// CGS 快照的整条复制链永久钉住(`pin_snap_tex` 随打开次数单调上涨)。
    pub frame: u64,
}

impl CompositorFrame {
    pub fn new(frame: u64, viewport: Viewport) -> Self {
        Self {
            frame,
            viewport,
            dx_mode: 0,
            clear: Clear::default_black(),
            color_space: ColorSpace::GammaEncodedSrgb8,
            filter: TextureFilter::unknown(),
            image_probe_order: default_probe_order(),
            windows: Vec::new(),
            layers: Vec::new(),
            active_layers: None,
            passes: Vec::new(),
            image_prefixes: BTreeMap::new(),
            text: Vec::new(),
            text_layout: None,
            text_draws: std::sync::Arc::from(Vec::new()),
            text_revisions: BTreeMap::new(),
            diagnostics: Vec::new(),
            screen_snapshots: BTreeMap::new(),
        }
    }
}

/// 手册 `cg/cg.html` 的默认扩展名顺序 `.PNG .BMP .JPG .GIF`;
/// 真实 `yscfg` 可能覆盖(ERIS = `01 02 03 04 05`)。
pub fn default_probe_order() -> Vec<ImageFormat> {
    vec![
        ImageFormat::from_code(1),
        ImageFormat::from_code(2),
        ImageFormat::from_code(3),
        ImageFormat::from_code(4),
    ]
}

/// `yscfg` 的 8 字节 → 探测顺序。尾部 0 不计入;未知码保留为 `Other`。
pub fn probe_order_from_codes(codes: &[u8; 8]) -> Vec<ImageFormat> {
    codes
        .iter()
        .copied()
        .take_while(|&c| c != 0)
        .map(ImageFormat::from_code)
        .collect()
}

/// 0.500 商业分支:`yscfg` 的 8 字节 → 探测顺序(码表已换代)。
///
/// 0.500 的码 1/2 与 0.495 相反,5 从 `.psb` 换成 `.ydg`;证据见
/// [`ImageFormat::from_code_v500`]。
pub fn probe_order_from_codes_v500(codes: &[u8; 8]) -> Vec<ImageFormat> {
    codes
        .iter()
        .copied()
        .take_while(|&c| c != 0)
        .map(ImageFormat::from_code_v500)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0.500 扩展码表换代:5=`ydg`、1/2 互换;0.495 仍 1=png/2=bmp/5=psb。
    #[test]
    fn v500_probe_order_maps_code_five_to_ydg() {
        let order = probe_order_from_codes_v500(&[5, 1, 2, 6, 7, 8, 9, 3]);
        assert_eq!(order[0], ImageFormat::Ydg);
        assert_eq!(order[1], ImageFormat::Bmp);
        assert_eq!(order[2], ImageFormat::Png);
        assert_eq!(order[3], ImageFormat::Webp);
        assert_eq!(order[7], ImageFormat::Jpg);
        let legacy = probe_order_from_codes(&[1, 2, 5, 0, 0, 0, 0, 0]);
        assert_eq!(
            legacy,
            vec![ImageFormat::Png, ImageFormat::Bmp, ImageFormat::Psb]
        );
    }

    /// 渲染侧码表必须与 `yu_format::image_ext`(VM 尺寸探测共用表)一致。
    #[test]
    fn image_format_tables_match_shared_extension_table() {
        for code in 1..=9u8 {
            assert_eq!(
                ImageFormat::from_code_v500(code).extension(),
                yu_format::image_ext::extension(code, true),
                "v500 code {code}"
            );
        }
        for code in 1..=5u8 {
            assert_eq!(
                ImageFormat::from_code(code).extension(),
                yu_format::image_ext::extension(code, false),
                "legacy code {code}"
            );
        }
    }
}
