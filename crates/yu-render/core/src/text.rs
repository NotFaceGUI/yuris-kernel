//! 文本栅格化与合成(两条引擎文本路径共用)。
//!
//! # 路径
//!
//! 1. **`CGACT[TEXT=1]`**(ERIS 对话文本的真实路径,手册 `cg/cgact.html`
//!    例 25/26):每个绘制项在目标图层局部坐标按 `FONT` 快照绘制字符串。
//!    字符步进用字形 advance(引擎逐字符 `TextOutA`,DIV-FONT-010);
//!    `SET` 选择合成重复次数(REA `FUN_004056b8` 的 1/9/3,`Likely`)。
//! 2. **自动文本层**(`TEXT[ID]` + `WORD`/`_`/`RETURNCODE`):`gfx` 已按
//!    `_TEXT_FLAG` 逐字 `'1'/'2'` 排好版,这里只负责把每个字符栅格化到位。
//!
//! # 证据
//!
//! - 单字覆盖 = GDI `CreateFontIndirectA`+`TextOutA` 8-bit mask
//!   (REA `FUN_00445421`/`FUN_004450c0`);本实现用 `yu-font` 的 swash 覆盖,
//!   不宣称与 GDI 字节级一致(DIV-FONT-002)。
//! - `DRAWMODE=0` 覆盖含透明像素,`1` 源合成(手册 `font/font.html`)。
//! - 基线 = 单元顶边 + 字体 ascent(近似 GDI 的 `lfHeight` 单元,DIV-GFX-056)。

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use rustc_hash::FxHashMap;

use yu_font::cache::CacheLimits;
use yu_font::{
    cp932, AaMode, DrawMode, FontRenderer, FontSource, Gradation, Rgb, Rotation,
    ENGINE_DEFAULT_FAMILIES,
};
use yu_font::{StylePolicy, TextStyle as FontStyle};
use yu_format::text::{TextCodec, TextTransform, TunnelTable};
use yu_format::Codec;
use yu_gfx::{LayerId, TextDraw, TextDrawKey, TextLayoutFrame, TextureRef};

use crate::texture::Texture;
use crate::tuning::RenderTuning;

/// 表面内像素矩形(右上开区间;已裁到目标表面之内)。
///
/// 增量绘制(逐字吐字)把它交给后端做**局部上传**:只把新画到的字符
/// 区域写进 GPU 纹理,避免每个字符整层重传(那是推进剧情时的主要尖峰)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl TextRect {
    fn union(self, other: TextRect) -> TextRect {
        TextRect {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

/// 把一次字形/图像绘制覆盖的矩形并入脏区(裁到表面内)。
fn touch_rect(dirty: &mut Option<TextRect>, x: i32, y: i32, w: i32, h: i32, sw: u32, sh: u32) {
    if w <= 0 || h <= 0 || sw == 0 || sh == 0 {
        return;
    }
    let x0 = x.max(0).min(sw as i32);
    let y0 = y.max(0).min(sh as i32);
    let x1 = x.saturating_add(w).max(0).min(sw as i32);
    let y1 = y.saturating_add(h).max(0).min(sh as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let r = TextRect {
        x0: x0 as u32,
        y0: y0 as u32,
        x1: x1 as u32,
        y1: y1 as u32,
    };
    *dirty = Some(match *dirty {
        None => r,
        Some(d) => d.union(r),
    });
}

/// 增量烘焙后的内容身份:由「上一状态指纹 + 修订号 + 已画字数 + 基面身份」
/// 推进一步。
///
/// 旧实现每次逐字增量都对**整层像素**重算 `content_hash_rgba`(逐字吐字时
/// 每字符一次 O(面积) 扫描)。该哈希只用于 wgpu 的上传缓存等值判断
/// (命中/增量/重烤路径由 `compose_cache` 自己保证语义),因此增量时用
/// 结构身份即可;整体重烤仍保留像素哈希。`prev_hash` 会随结果返回,后端
/// 只有在「现存 GPU 纹理 == 上一状态」时才允许局部上传。
fn incremental_identity(prev: u64, revision: u64, visible: u64, base_key: u64) -> u64 {
    let mut h = prev ^ 0x9e37_79b9_7f4a_7c15;
    h = (h ^ revision).wrapping_mul(0x100_0000_01b3);
    h = (h ^ visible).wrapping_mul(0x100_0000_01b3);
    (h ^ base_key).wrapping_mul(0x100_0000_01b3)
}

/// 一次文本合成的统计(进 `RenderReport`)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextPaintStats {
    /// 处理的绘制项(字符串)数。
    pub draws: usize,
    /// 成功栅格化并写入的字符数。
    pub glyphs: usize,
    /// 字体缺字/不可解码字符数。
    pub missing: usize,
    /// 去重后的失败原因(稳定排序)。
    pub diags: Vec<String>,
    /// 本次调用实际改写的像素矩形(未画任何像素 = `None`)。
    pub dirty: Option<TextRect>,
}

impl TextPaintStats {
    fn note(&mut self, what: &str) {
        if !self.diags.iter().any(|d| d == what) {
            self.diags.push(what.to_string());
            self.diags.sort();
        }
    }

    fn merge(&mut self, other: TextPaintStats) {
        self.draws += other.draws;
        self.glyphs += other.glyphs;
        self.missing += other.missing;
        for d in other.diags {
            self.note(&d);
        }
    }
}

/// 文本合成器:持有字体源/栅格器/字形缓存(懒加载系统字体)。
/// 文本基面 CPU 缓存条目。
struct BaseCacheEntry {
    texture: Rc<Texture>,
    last_use: u64,
    bytes: u64,
}

/// 基面 CPU 缓存预算(整张层表面;两张全屏 3.6MB 也远低于此)。
const BASE_CACHE_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
const BASE_CACHE_MAX_ENTRIES: usize = 32;

pub struct TextComposer {
    renderer: Option<FontRenderer>,
    /// 首次初始化失败原因(`None` = 尚未尝试)。
    failure: Option<String>,
    /// 字体身份 → face 解析缓存(`FxHashMap` + 本地可哈希请求键;旧实现
    /// 每帧每个绘制项都 `format!("{request:?}")` 再查 `BTreeMap<String>`)。
    faces: FxHashMap<FaceKey, Option<(yu_font::FaceId, FaceFallback)>>,
    /// `(face, sy)` → ascent 像素(`None` = 取不到);每个绘制项每帧都要用,
    /// 而 `ascent_px` 每次都要走字体源解析。
    ascent_cache: FxHashMap<(yu_font::FaceId, u16), Option<i32>>,
    /// `(显示 codec, 源字节指纹)` → 解码结果(源字节 + 字符 + 非法字节数)。
    ///
    /// `CGACT[TEXT]` 的字符串跨帧不变,每帧重解码只是白耗 `Vec<char>` 分配;
    /// 结果与 [`Self::decode_display`] 逐项相同(纯函数,只依赖隧道表)。
    /// 命中路径不再分配 key:`u64` 指纹 + 条目内源字节逐字节复核(防碰撞)。
    decode_cache: FxHashMap<(Codec, u64), Rc<DecodedDisplay>>,
    /// 首次系统字体枚举耗时(毫秒)。只在加载后的第一帧报告一次
    /// (`text.font_init`),用于解释“第一次打开テキスト页签”的尖峰。
    load_ms: Option<u128>,
    /// 「基图 + 文本」合成结果缓存:`CGACT[TEXT]` 是跨帧持久的烘焙
    /// (DIV-GFX-058),内容没变就不该每帧重烤。键 = 层 + 文本修订号 +
    /// 基面身份;自动文本层(布局每帧变化)不进缓存。
    compose_cache: BTreeMap<LayerId, ComposeCacheEntry>,
    /// 系统字体源的摘要(face 数 + 引擎默认 family 实际落到的 face/文件)。
    /// `ensure()` 成功时填一次;日志按 `YU_LOG`/`--log-level` 的 info 级输出。
    source_summary: Option<String>,
    /// 强制字体 family(诊断/换字体用):非 `None` 时**所有** `FONT` 请求
    /// 都解析到这个 family,绕过脚本给的 `NAME`/`NO`/`BNO`。
    ///
    /// 查不到时不用引擎回退表兜底 —— 强制指定就该显式失败,否则用户会
    /// 以为换上了、其实画的还是默认字体。
    force_font: Option<String>,
    /// 宿主默认字体 family(普通 `--font`/Android 导入字体)。
    ///
    /// 与 [`Self::force_font`] 不同:只接管「脚本没指定 / 指定的是引擎默认
    /// family(ＭＳ ゴシック 等)」两种情况;脚本明确要求其它 family 时照常
    /// 解析,游戏内字体选择因此可以直接生效。
    default_font: Option<String>,
    /// `FONTINFO` 清单缓存(CP932,宿主默认名第一项);字体源或默认字体
    /// 变化时失效。
    catalog_cache: Option<Vec<Vec<u8>>>,
    /// 与 `catalog_cache` 逐项同序的代表 face(`FONT[NO]` 用)。
    catalog_faces: Option<Vec<yu_font::FaceId>>,
    /// SJIS 隧道表(`sjis_ext.bin`;补丁路线 C)。`None` = 无隧道。
    tunnel: Option<TunnelTable>,
    /// 解码后的字符映射/整串规则(UIF 等补丁)。`None` = 原样。
    transform: Option<Arc<TextTransform>>,
    /// 合成缓存当前字节占用(`ComposeCacheEntry::bytes` 之和)。
    cache_bytes: u64,
    /// 文本基面 CPU 像素缓存:键 = (层, 基面身份 `raw.hash`)。
    ///
    /// 文本每次变化都会重烤,但基面通常不变;没有这份缓存时,每个新文本
    /// 版本都要重新 `content_cpu`(资产整张拷贝或同步 GPU 读回)。语料实测
    /// 角色出场帧 2 次全屏读回 = 69ms,是文本尖峰的主项。
    base_cache: BTreeMap<(LayerId, u64), BaseCacheEntry>,
    base_cache_bytes: u64,
    /// `tuning.text_base_cache=off` 关闭基面缓存(性能 A/B 用;默认开)。
    base_cache_enabled: bool,
    /// 本实例的运行参数(基面缓存/P8 timing/字体 trace;宿主经
    /// `EngineOptions.tuning` 注入,不再读进程环境变量)。
    tuning: RenderTuning,
    /// 宿主提供的字体字节(跨平台注入口;空 = 只用系统枚举)。
    host_font_bytes: Vec<Vec<u8>>,
    /// LRU 时钟(每次合成触碰/插入时递增)。
    cache_clock: u64,
    /// 帧内合成统计(`YU_RENDER_TIMING` 诊断;`begin_frame_stats` 清零)。
    frame_stats: ComposeFrameStats,
}

/// 一帧内合成缓存路径的计数与分段耗时(诊断用)。
#[derive(Clone, Copy, Debug, Default)]
pub struct ComposeFrameStats {
    pub hits: u32,
    pub incremental: u32,
    pub full_bakes: u32,
    pub bake_ms: f64,
    pub hash_ms: f64,
    pub paint_ms: f64,
    pub base_ms: f64,
    /// 本帧最大一次 bake 的合成纹理尺寸(诊断)。
    pub max_dims: (u32, u32),
    /// 本帧文本基面 CPU 缓存命中次数(免 GPU 读回/整张拷贝)。
    pub base_cache_hits: u32,
    /// 本帧写入基面缓存的次数(诊断缓存是否在积累)。
    pub base_cache_stores: u32,
}

/// 一条合成缓存(见 [`TextComposer::compose_cache`])。
struct ComposeCacheEntry {
    revision: u64,
    base_key: u64,
    texture: Rc<Texture>,
    /// 已烘焙内容(决定能否增量:绘制集合按 `TextDrawKey` 前缀,布局按
    /// 内容代次 + 已画字数)。
    kind: CachedKind,
    /// `texture` 内容身份(命中路径零重算)。
    ///
    /// 整体重烤时是 [`content_hash_rgba`](与 wgpu `hash_rgba` 同一口径);
    /// 逐字增量时是结构身份(上一身份 + 修订号 + 已画字数 + 基面身份),
    /// 只用于上传缓存的等值判断。后端必须同时核对
    /// [`ComposedLayer::prev_hash`] 才允许局部上传。
    hash: u64,
    /// LRU 时钟(`compose_cache_clock` 递增;逐条淘汰的次序依据)。
    last_use: u64,
    /// `texture.rgba` 字节数(预算记账)。
    bytes: u64,
}

/// 合成缓存条目的内容种类。
enum CachedKind {
    /// `CGACT[TEXT]` 持久绘制集合。
    ///
    /// 官方语义是 `CGACT[TEXT]` 命令时刻直接写层表面的持久烘焙
    /// (DIV-GFX-058):已画上去的像素不会因后续命令改变。因此新绘制集合
    /// 若以它为**严格前缀追加**,就只增量画尾部 —— 与整体重烤逐位等价,
    /// 成本从 O(整页) 降到 O(新字符);这是“逐字吐字越到后面越卡”的主修。
    Draws { baked: Vec<TextDrawKey> },
    /// 自动文本布局。`header`(字体/原点/行高)不变且已画字形前缀
    /// (`prefix` = `glyphs[0..visible]` 的指纹)未变时:同 `visible` = 命中,
    /// `visible` 变大 = 只补画新露出的尾部;`reveal` 回退或前缀变动才整体重烤。
    Layout {
        header: u64,
        prefix: u64,
        visible: usize,
        stats: LayoutStats,
    },
}

/// 布局路径的累计绘制统计(缓存命中/增量时按原口径重放,诊断计数不变)。
#[derive(Clone, Default)]
struct LayoutStats {
    glyphs: usize,
    missing: usize,
    diags: Vec<String>,
}

impl LayoutStats {
    /// 从一次绘制的统计取累计值。`text.font_init` 是一次性信息诊断(只在
    /// 首次初始化那一帧出现),存进缓存后不得逐帧重放。
    fn of(stats: &TextPaintStats) -> Self {
        Self {
            glyphs: stats.glyphs,
            missing: stats.missing,
            diags: stats
                .diags
                .iter()
                .filter(|d| !d.starts_with("text.font_init: "))
                .cloned()
                .collect(),
        }
    }

    /// 还原成本次调用的统计(`draws` 始终取当前布局的字符数,与原路径一致)。
    fn paint_stats(&self, chars: usize) -> TextPaintStats {
        TextPaintStats {
            draws: chars,
            glyphs: self.glyphs,
            missing: self.missing,
            diags: self.diags.clone(),
            dirty: None,
        }
    }
}

/// 合成缓存的**字节预算**:超过时按 LRU 逐条淘汰最旧条目。
///
/// 实测语料(角色加载演示)一屏可建 480-779 个文本精灵层;旧实现
/// 「256 条超限整体清空」会让缓存彻底失效,每帧全量重烤 + 整图 FNV
/// (单帧 200-700ms 反复出现)。按字节预算逐条淘汰既不无界占内存,
/// 也不再把整屏图层全拍死。
const COMPOSE_CACHE_BUDGET_BYTES: u64 = 256 * 1024 * 1024;
/// 条目数硬上限(元数据防无界;每条还有 `bytes` 记账)。
const COMPOSE_CACHE_MAX_ENTRIES: usize = 8192;
/// 显示解码缓存条目上限(超出整体清空;只影响性能)。
const DECODE_CACHE_MAX_ENTRIES: usize = 4096;

/// 文本显示解码的缓存条目(B-01)。
///
/// 键是指纹,命中后必须用 `source` 逐字节确认:哈希碰撞时按未命中重新
/// 解码,结果与缓存前完全一致(只损失这一条缓存)。
struct DecodedDisplay {
    source: Vec<u8>,
    chars: Vec<char>,
    invalid: usize,
}

/// `decode_display_cached` 的键指纹(FNV-1a;只用于分桶,不单独判等)。
fn decode_fingerprint(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// 「宽 + 高 + RGBA 字节」的 64 位内容指纹。
///
/// wgpu 后端的 `hash_rgba` 委托到这里:单一实现,保证烘焙期算出的指纹与
/// `Override` 跨帧比对、GPU 上传缓存键的口径完全一致。
///
/// **按 8 字节一个字混合**(不是逐字节 FNV):逐字节 FNV 的乘法是串行依赖
/// (≈3 cycles/byte),1100×825 一帧光指纹就要十几毫秒 —— 实测 `MERGE`
/// 链里单条 2.7ms 的画像一半以上是它。这里用「xor 字 + 乘 + 右移」把成本
/// 压到内存带宽级;契约仍是「确定性 + 内容敏感」(仅作运行时缓存键,
/// 不做持久化,也不与外部的 SHA 指纹互换)。
#[must_use]
pub fn content_hash_rgba(width: u32, height: u32, rgba: &[u8]) -> u64 {
    const PRIME: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = 0xcbf2_9ce4_8422_2325_u64
        ^ (u64::from(width) << 32)
        ^ u64::from(height);
    let mut chunks = rgba.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("chunks_exact(8) 长度为 8"));
        h = (h ^ word).wrapping_mul(PRIME);
        h ^= h >> 32;
    }
    let rest = chunks.remainder();
    if !rest.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rest.len()].copy_from_slice(rest);
        h = (h ^ u64::from_le_bytes(tail)).wrapping_mul(PRIME);
        h ^= h >> 32;
    }
    // 终结混合(splitmix64):把差异扩散到全部 64 位。
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^= h >> 33;
    h
}

/// 纹理内容哈希(仅用于帧内图像加工覆盖纹理的缓存键)。
///
/// 与 [`content_hash_rgba`] 同一算法;尺寸也进指纹(两图同像素不同尺寸
/// 不得相等)。
pub fn texture_content_hash(texture: &Texture) -> u64 {
    content_hash_rgba(texture.width, texture.height, &texture.rgba)
}

/// 文本合成基面的身份哈希(资产 key / 1×1 黑 / 快照 id / 无纹理尺寸 +
/// 帧内图像加工覆盖哈希)。与 `TextDraw` 的层修订号一起做缓存键。
pub fn text_base_key(texture: &TextureRef, override_hash: Option<u64>) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64; // FNV-1a
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    };
    match texture {
        TextureRef::Asset(key) => {
            feed(b"A");
            feed(key);
        }
        TextureRef::SolidBlack1x1 => feed(b"B"),
        TextureRef::Movie { asset, frame } => {
            feed(b"Y");
            feed(asset);
            feed(&frame.to_le_bytes());
        }
        TextureRef::Snapshot(id) => {
            feed(b"S");
            feed(&id.0.to_le_bytes());
        }
        TextureRef::Offscreen(id) => {
            feed(b"O");
            feed(id.as_bytes());
        }
        TextureRef::None => feed(b"E"),
    }
    if let Some(hash) = override_hash {
        feed(b"X");
        feed(&hash.to_le_bytes());
    }
    h
}

/// 布局**头部**指纹:字体快照 / 原点 / 行高。这些字段一变,已烘焙像素的
/// 含义就变(字体/基线/位置),必须整体重烤。
fn layout_header(layout: &TextLayoutFrame) -> u64 {
    let mut hasher = rustc_hash::FxHasher::default();
    layout.origin.hash(&mut hasher);
    layout.style.hash(&mut hasher);
    layout.line_height.hash(&mut hasher);
    hasher.finish()
}

/// 布局**已画字形前缀**指纹(`glyphs[0..len]` 的像素相关字段)。
///
/// 前缀未变 ⇒ 已画上去的像素与整体重烤逐位相同,只补画尾部即可;`reveal`
/// 与 `chars` 是显示截断/审计字段,不参与(逐字显示推进不触发重烤)。
fn layout_prefix(layout: &TextLayoutFrame, len: usize) -> u64 {
    let mut hasher = rustc_hash::FxHasher::default();
    len.hash(&mut hasher);
    for glyph in layout.glyphs.iter().take(len) {
        glyph.bytes.hash(&mut hasher);
        glyph.codec.hash(&mut hasher);
        glyph.x.hash(&mut hasher);
        glyph.y.hash(&mut hasher);
        glyph.width.hash(&mut hasher);
        glyph.height.hash(&mut hasher);
        glyph.style.hash(&mut hasher);
        glyph.draw_mode.hash(&mut hasher);
        glyph.bno.hash(&mut hasher);
    }
    hasher.finish()
}

/// 字体身份解析的回落种类(`font_style` 第三项;进 `text_diags`)。
#[derive(Clone, Debug, PartialEq, Eq)]
enum FaceFallback {
    /// 正常解析。
    None,
    /// 字体名在本机不存在(或为空):按引擎回退表默认 family(DIV-GFX-059)。
    Name(Vec<u8>),
}

/// 枚举结果摘要:face 总数、耗时、引擎默认 family 实际命中的是哪一项以及
/// 它落在哪个字体文件。
///
/// 只在 `ensure()` 成功那一次生成。返回值同时进 `info` 日志和
/// [`TextComposer::source_summary`](供宿主在默认 `warn` 级别下无条件打印)。
fn font_source_summary(source: &FontSource, elapsed_ms: u128) -> String {
    let head = format!(
        "[font] system fonts: {} faces enumerated in {elapsed_ms}ms",
        source.len()
    );
    match source.default_face() {
        Ok(face) => format!(
            "{head}; engine default family \"{}\" -> {}",
            source.default_family_hit().unwrap_or("<unresolved>"),
            source.describe_face(face)
        ),
        Err(_) => format!(
            "{head}; none of the engine default families is installed: {}",
            ENGINE_DEFAULT_FAMILIES.join(", ")
        ),
    }
}

/// `FONT` 字体请求的本地可哈希键。
///
/// [`yu_gfx::TextFontRequest`] 没有派生 `Hash`(本 crate 不改 `yu-gfx`),这里
/// 按同一语义做一个镜像:解析结果只取决于 `NAME`/`NO`/缺省三态,与原文逐项
/// 相等。解析缓存的键从「`format!("{request:?}")` 的 `String`」换成本枚举后,
/// 命中路径不再格式化整段字体名(旧实现的 Debug 会把每个 CP932 字节按十进制
/// 展开),只克隆一次小 `Vec`(或零分配)。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FaceKey {
    /// 显式字体名(CP932 原始字节)。
    Name(Vec<u8>),
    /// 字体列表序号(`FONT[NO]`)。
    No(i64),
    /// 未设置 → 引擎默认 family。
    Default,
}

impl FaceKey {
    /// 从字体快照取请求身份(`TextStyle::font_request` 的同口径:NAME 优先)。
    fn of_style(style: &yu_gfx::TextStyle) -> Self {
        if let Some(name) = &style.name {
            FaceKey::Name(name.clone())
        } else if let Some(no) = style.font_no {
            FaceKey::No(no)
        } else {
            FaceKey::Default
        }
    }

    /// 把请求渲染成人读形式(日志用):`NAME="ＭＳ ゴシック"` / `NO=3` /
    /// `Default`(脚本未指定,走引擎回退表)。文案与旧实现逐字一致。
    fn describe(&self) -> String {
        match self {
            FaceKey::Name(bytes) => {
                let text: String = cp932::decode(bytes).chars.into_iter().collect();
                format!("NAME=\"{text}\"")
            }
            FaceKey::No(no) => format!("NO={no}"),
            FaceKey::Default => "Default(script gave no font)".to_string(),
        }
    }
}

impl Default for TextComposer {
    fn default() -> Self {
        Self::new()
    }
}

/// `YU_TEXT_TRACE=1`:逐条打印 `paint_one` 的样式/落点(运行时取证)。
fn text_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YU_TEXT_TRACE").is_some())
}

impl TextComposer {
    /// 懒加载:首次绘制时才枚举系统字体(标题/无文本帧零成本)。
    #[must_use]
    pub fn new() -> Self {
        Self::with_tuning(RenderTuning::default())
    }

    /// 用宿主给定的运行参数构造(引擎走这条;示例/测试可用 [`Self::new`])。
    #[must_use]
    pub fn with_tuning(tuning: RenderTuning) -> Self {
        Self {
            renderer: None,
            failure: None,
            faces: FxHashMap::default(),
            ascent_cache: FxHashMap::default(),
            decode_cache: FxHashMap::default(),
            load_ms: None,
            compose_cache: BTreeMap::new(),
            source_summary: None,
            force_font: None,
            default_font: None,
            catalog_cache: None,
            catalog_faces: None,
            tunnel: None,
            transform: None,
            cache_bytes: 0,
            base_cache: BTreeMap::new(),
            base_cache_bytes: 0,
            base_cache_enabled: tuning.text_base_cache,
            tuning,
            cache_clock: 0,
            frame_stats: ComposeFrameStats::default(),
            host_font_bytes: Vec::new(),
        }
    }

    /// 用调用方提供的字体源构造(测试/自带字体)。
    #[must_use]
    pub fn with_source(source: FontSource) -> Self {
        Self::with_source_and_tuning(source, RenderTuning::default())
    }

    /// 用调用方提供的字体源 + 运行参数构造。
    #[must_use]
    pub fn with_source_and_tuning(source: FontSource, tuning: RenderTuning) -> Self {
        let mut renderer = FontRenderer::new(source, CacheLimits::default());
        renderer.set_trace(tuning.font_trace);
        renderer.set_fallback(tuning.font_fallback);
        Self {
            renderer: Some(renderer),
            failure: None,
            faces: FxHashMap::default(),
            ascent_cache: FxHashMap::default(),
            decode_cache: FxHashMap::default(),
            load_ms: None,
            compose_cache: BTreeMap::new(),
            source_summary: None,
            force_font: None,
            default_font: None,
            catalog_cache: None,
            catalog_faces: None,
            tunnel: None,
            transform: None,
            cache_bytes: 0,
            base_cache: BTreeMap::new(),
            base_cache_bytes: 0,
            base_cache_enabled: tuning.text_base_cache,
            tuning,
            cache_clock: 0,
            frame_stats: ComposeFrameStats::default(),
            host_font_bytes: Vec::new(),
        }
    }

    /// 字体是否可用(会触发一次懒加载)。
    pub fn available(&mut self) -> bool {
        self.ensure()
    }

    /// 预枚举系统字体(桌面宿主启动时调用)。
    ///
    /// `fontdb::Database::load_system_fonts()` 在本机实测 ~130ms;不预热
    /// 的话,第一次 `CGACT[TEXT]`(設定→テキスト页签)会卡这一下。
    /// 只初始化字体源,不改变任何渲染语义。
    pub fn warm(&mut self) -> bool {
        let ok = self.ensure();
        // 预热耗时由 `Engine::new` 的 startup 日志记录;不要让它出现在
        // 第一帧的 `text_diags` 里(那会把启动成本误报成帧内成本)。
        let _ = self.load_ms.take();
        ok
    }

    /// 不可用原因(`font.missing` 等)。
    #[must_use]
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// 系统字体源摘要(face 数 + 引擎默认 family 实际落到的 face/文件)。
    ///
    /// 日志按 `YU_LOG` / `--log-level` 输出(字体诊断是 `info` 级)。
    #[must_use]
    pub fn source_summary(&self) -> Option<&str> {
        self.source_summary.as_deref()
    }

    /// 强制所有 `FONT` 请求解析到这个 family(诊断/换字体用)。
    ///
    /// 传 `None` 恢复脚本原语义。已有解析缓存会被清空 —— 否则同一 `FONT`
    /// 请求还命中旧 face,看上去像没生效。family 查不到时不用引擎回退表
    /// 兜底,解析失败并通过 `text.font_missing` 显式暴露。
    pub fn set_force_font(&mut self, family: Option<String>) {
        self.force_font = family;
        self.invalidate_font_caches(false);
    }

    /// 设置宿主默认字体(普通 `--font`/Android 导入字体)。
    ///
    /// 脚本未指定字体、或指定的是引擎默认 family 时解析到它;其它明确
    /// 字体名照常解析。`None` 恢复原语义。字体源不变,但已解析 face、
    /// 合成/基面缓存和字形缓存必须一起作废 —— 换字体不能留下旧字形。
    pub fn set_default_font(&mut self, family: Option<String>) {
        if self.default_font == family {
            return;
        }
        self.default_font = family;
        self.invalidate_font_caches(true);
    }

    /// 当前的宿主默认字体 family。
    #[must_use]
    pub fn default_font(&self) -> Option<&str> {
        self.default_font.as_deref()
    }

    /// 宿主默认字体名的 CP932 字节(注入 `FONTINFO[NAME]` 显示用)。
    #[must_use]
    pub fn host_default_cp932(&self) -> Option<Vec<u8>> {
        let name = self.default_font.as_deref()?;
        // 未安装的名字不冒充“当前字体”;渲染侧仍会按回退表兜底。
        self.renderer
            .as_ref()?
            .source()
            .find_family_prefer(name, yu_font::FaceOrigin::Embedded)?;
        yu_format::Codec::Cp932
            .encode(name, b"fontlist")
            .ok()
            .filter(|bytes| !bytes.is_empty())
    }

    /// 会话重启:清“层 → 合成纹理/基面”缓存。
    ///
    /// `GfxState` 重启后文本修订号从 0 重新计数,旧会话的 `(layer, revision)`
    /// 可能与新内容撞键;引擎 `restart` 调渲染器 `reset` 时一并清掉。字体源
    /// 与字形缓存保留(只依赖游戏数据/字体)。
    pub fn clear_text_caches(&mut self) {
        self.compose_cache.clear();
        self.base_cache.clear();
        self.cache_bytes = 0;
        self.base_cache_bytes = 0;
    }

    /// 字体身份变化后的缓存失效。
    ///
    /// `catalog` = 默认字体名参与 `FONTINFO` 清单重建;强制家族不改变
    /// 清单,故 `set_force_font` 不必清它。
    fn invalidate_font_caches(&mut self, catalog: bool) {
        self.faces.clear();
        self.ascent_cache.clear();
        self.compose_cache.clear();
        self.base_cache.clear();
        self.cache_bytes = 0;
        self.base_cache_bytes = 0;
        if catalog {
            self.catalog_cache = None;
            self.catalog_faces = None;
        }
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.clear_cache();
        }
    }

    /// 注入 SJIS 隧道表(补丁路线 C);`None` = 关闭。
    ///
    /// 隧道改变字节→字符解释,已合成/基面缓存必须整体作废。
    pub fn set_tunnel(&mut self, tunnel: Option<TunnelTable>) {
        if self.tunnel == tunnel {
            return;
        }
        self.tunnel = tunnel;
        self.compose_cache.clear();
        self.base_cache.clear();
        self.decode_cache.clear();
        self.cache_bytes = 0;
        self.base_cache_bytes = 0;
    }

    /// 注入显示文本变换(UIF 字符替换/整串规则);`None` = 关闭。
    ///
    /// 变换改变“字符 → 字形”,已合成/基面/解码缓存必须整体作废。
    pub fn set_transform(&mut self, transform: Option<Arc<TextTransform>>) {
        if self.transform == transform {
            return;
        }
        self.transform = transform;
        self.compose_cache.clear();
        self.base_cache.clear();
        self.decode_cache.clear();
        self.cache_bytes = 0;
        self.base_cache_bytes = 0;
    }

    /// 按显示 codec + 隧道解码整段文本,再应用显示变换。
    fn decode_display(&self, codec: Codec, bytes: &[u8]) -> (Vec<char>, usize) {
        let (chars, invalid) = match &self.tunnel {
            Some(tunnel) => TextCodec::with_tunnel(codec, tunnel).decode_lossy(bytes),
            None => TextCodec::new(codec).decode_lossy(bytes),
        };
        match &self.transform {
            Some(transform) => (transform.apply_chars(chars), invalid),
            None => (chars, invalid),
        }
    }

    /// 单个字形单元(1/2 字节)按显示 codec + 隧道解码,再应用逐字映射。
    ///
    /// 整串规则需要上下文,只在 [`Self::decode_display`] 的整段路径应用;
    /// 逐字路径至少保证字符替换(载体字)不会漏。
    fn decode_display_char(&self, codec: Codec, bytes: &[u8]) -> Option<char> {
        let ch = match &self.tunnel {
            Some(tunnel) => TextCodec::with_tunnel(codec, tunnel).decode_char(bytes),
            None => TextCodec::new(codec).decode_char(bytes),
        }?;
        Some(match &self.transform {
            Some(transform) => transform.map_char(ch),
            None => ch,
        })
    }

    /// [`Self::decode_display`] 的缓存版本(`(codec, 字节)` → 解码结果)。
    ///
    /// 同一字符串跨帧反复绘制时,免掉每帧一次 `Vec<char>` 分配与逐字解码。
    /// 缓存有上限,满了整体清空(只影响性能,不影响结果)。
    fn decode_display_cached(&mut self, codec: Codec, bytes: &[u8]) -> Rc<DecodedDisplay> {
        let key = (codec, decode_fingerprint(bytes));
        if let Some(hit) = self.decode_cache.get(&key) {
            // 指纹碰撞保护:源字节逐字节确认后才复用。
            if hit.source == bytes {
                return Rc::clone(hit);
            }
        }
        let (chars, invalid) = self.decode_display(codec, bytes);
        let decoded = Rc::new(DecodedDisplay {
            source: bytes.to_vec(),
            chars,
            invalid,
        });
        if self.decode_cache.len() >= DECODE_CACHE_MAX_ENTRIES {
            self.decode_cache.clear();
        }
        self.decode_cache.insert(key, Rc::clone(&decoded));
        decoded
    }

    /// `(face, sy)` 的 ascent 像素(`None` = 取不到)。
    ///
    /// 每个 `TextDraw` 每帧都要取一次;`ascent_px` 每次都要走字体源
    /// (`FontRef::from_index` 等)。face 与 sy 都是有限集合 ⇒ 缓存一次。
    fn ascent_px(&mut self, face: yu_font::FaceId, sy: u16) -> Option<i32> {
        if let Some(hit) = self.ascent_cache.get(&(face, sy)) {
            return *hit;
        }
        let value = {
            let renderer = self.renderer.as_ref().expect("ensured above");
            match renderer.source().ascent_px(face, sy) {
                Ok(a) => Some(a.round() as i32),
                Err(_) => None,
            }
        };
        self.ascent_cache.insert((face, sy), value);
        value
    }

    /// 当前的强制字体 family。
    #[must_use]
    pub fn force_font(&self) -> Option<&str> {
        self.force_font.as_deref()
    }

    /// 已安装字体族清单(CP932 字节,去重保序;与渲染器同源的 `fontdb`
    /// family 列表)。未初始化过字体源时为空 —— 调用方需要清单时先
    /// [`Self::warm`]。
    pub fn font_families(&mut self) -> Vec<Vec<u8>> {
        if !self.ensure() {
            return Vec::new();
        }
        let renderer = self.renderer.as_ref().expect("ensured above");
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for entry in renderer.source().catalog() {
            // 名字编码成 CP932 原始字节(脚本比较/写回 GSD 用的形态);
            // 编不进 CP932 的 family(罕见非日文字形名)跳过 —— 引擎的
            // EnumFontFamiliesExA 也只回报 CP932 可表达的名字。
            let Ok(bytes) = yu_format::Codec::Cp932.encode(&entry.name, b"fontlist") else {
                continue;
            };
            if seen.insert(bytes.clone()) {
                out.push(bytes);
            }
        }
        out
    }

    /// 注入游戏选择器的字体清单(CP932,缓存)。
    ///
    /// - 宿主默认字体存在时放**第一项**;目录中属于引擎默认 family 的条目
    ///   改名为宿主默认名并去重,游戏的自带列表因此显示/应用我们的字体。
    /// - 其余本机系统字体照常列出,游戏内选中后 `FONT[NAME=…]` 直接生效。
    ///
    /// 无宿主默认字体时退回完整系统目录(排序确定,不是 GDI 顺序)。
    pub fn catalog_cp932(&mut self) -> Vec<Vec<u8>> {
        if let Some(hit) = &self.catalog_cache {
            return hit.clone();
        }
        if !self.ensure() {
            return Vec::new();
        }
        let host_name = self.default_font.clone();
        let renderer = self.renderer.as_ref().expect("ensured above");
        let host_face = host_name.as_deref().and_then(|name| {
            renderer
                .source()
                .find_family_prefer(name, yu_font::FaceOrigin::Embedded)
        });
        let host_bytes = host_name.as_deref().and_then(|name| {
            // 未安装的名字不进清单:列表显示一个选不中的字体比回退引擎
            // 默认更容易误导。
            if host_face.is_none()
            {
                log::warn!(
                    target: "yu-font",
                    "[font] host default family \"{name}\" is not installed; \
                     it will not appear in the in-game font list"
                );
                return None;
            }
            match yu_format::Codec::Cp932
                .encode(name, b"fontlist")
                .ok()
                .filter(|bytes| !bytes.is_empty())
            {
                Some(bytes) => Some(bytes),
                None => {
                    log::warn!(
                        target: "yu-font",
                        "[font] host default family \"{name}\" cannot be encoded as                          CP932; it will not appear in the in-game font list"
                    );
                    None
                }
            }
        });
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        let mut faces = Vec::new();
        if let (Some(bytes), Some(face)) = (&host_bytes, host_face) {
            if seen.insert(bytes.clone()) {
                out.push(bytes.clone());
                faces.push(face);
            }
        }
        for entry in renderer.source().catalog() {
            let renamed = host_bytes.is_some()
                && renderer.source().is_engine_default_family(&entry.name);
            let bytes = if renamed {
                host_bytes.clone().expect("checked above")
            } else {
                match yu_format::Codec::Cp932.encode(&entry.name, b"fontlist") {
                    Ok(bytes) => bytes,
                    Err(_) => continue,
                }
            };
            if !bytes.is_empty() && seen.insert(bytes.clone()) {
                out.push(bytes);
                faces.push(if renamed {
                    host_face.expect("host bytes imply face")
                } else {
                    entry.face
                });
            }
        }
        debug_assert_eq!(out.len(), faces.len());
        self.catalog_cache = Some(out.clone());
        self.catalog_faces = Some(faces);
        out
    }

    /// `FONT[NO]` ↔ `FONTINFO[NAME NO]` 同序的代表 face(过滤掉 CP932
    /// 不可编码项后与清单逐项对齐)。
    fn catalog_face_at(&mut self, no: usize) -> Option<yu_font::FaceId> {
        if self.catalog_faces.is_none() {
            // 首次按 NO 解析时才建清单;缓存命中不克隆整份名字表。
            let _ = self.catalog_cp932();
        }
        self.catalog_faces.as_ref()?.get(no).copied()
    }

    /// 引擎默认 family 的 CP932 字节(fontdb 实际命中的引擎内置候选;
    /// 未初始化/未命中 = `None`)。宿主把它作为 `FONTINFO[NAME]` 的显示名:
    /// 游戏脚本请求的 `ＭＳ ゴシック` 在渲染上已映射到宿主默认字体,列表
    /// 数据也应显示宿主字体名。
    pub fn default_family_cp932(&mut self) -> Option<Vec<u8>> {
        if !self.ensure() {
            return None;
        }
        let renderer = self.renderer.as_ref().expect("ensured above");
        let name = renderer.source().default_family_hit()?;
        yu_format::Codec::Cp932
            .encode(name, b"fontlist")
            .ok()
            .filter(|b| !b.is_empty())
    }

    /// 引擎默认 family 在目录里的全部 CP932 显示名(主 family/本地化别名)。
    ///
    /// 脚本可能写 `ＭＳ ゴシック`(ERIS)也可能写 `MS Gothic`(fontdb 主名);
    /// `FONTINFO[NAME]` 的默认名改写需要把两种拼写都认出来。
    pub fn engine_default_names_cp932(&mut self) -> Vec<Vec<u8>> {
        if !self.ensure() {
            return Vec::new();
        }
        let renderer = self.renderer.as_ref().expect("ensured above");
        let source = renderer.source();
        let mut out = Vec::new();
        for entry in source.catalog() {
            if !source.is_engine_default_family(&entry.name) {
                continue;
            }
            let Ok(bytes) = yu_format::Codec::Cp932.encode(&entry.name, b"fontlist") else {
                continue;
            };
            if !bytes.is_empty() && !out.contains(&bytes) {
                out.push(bytes);
            }
        }
        out
    }

    /// 追加宿主提供的字体字节(跨平台注入口)。
    ///
    /// 必须在首次文本解析前调用:有字体源时重建它(系统字体 ∪ `extra`),
    /// 无字体源时只记下待并入 —— `ensure()` 首次枚举时一并装载。
    /// 无系统字体的目标(浏览器)只有这一条字体来源,因此这里不是锦上添花,
    /// 而是可用性前提。
    pub fn add_font_bytes(&mut self, bytes: &[Vec<u8>]) {
        self.host_font_bytes.extend(bytes.iter().cloned());
        self.rebuild_source();
    }

    /// 用注入的字体字节重建字体源(保留系统枚举结果)。
    fn rebuild_source(&mut self) {
        if self.host_font_bytes.is_empty() {
            return;
        }
        match yu_font::FontSource::load_with_extra_bytes(&self.host_font_bytes) {
            Ok(source) => {
                let summary = font_source_summary(&source, 0);
                log::info!(target: "yu-font", "{}", summary);
                self.source_summary = Some(summary);
                let mut renderer = FontRenderer::new(source, CacheLimits::default());
                renderer.set_trace(self.tuning.font_trace);
                renderer.set_fallback(self.tuning.font_fallback);
                self.renderer = Some(renderer);
                self.failure = None;
                // 字体身份变了,已解析/已合成的缓存全部失效。
                self.faces.clear();
                self.ascent_cache.clear();
                self.compose_cache.clear();
                self.base_cache.clear();
                self.cache_bytes = 0;
                self.base_cache_bytes = 0;
                self.catalog_cache = None;
                self.catalog_faces = None;
            }
            Err(diag) => {
                log::error!(
                    target: "yu-font",
                    "[font] host font bytes unusable: {} {}",
                    diag.code,
                    diag.detail
                );
                self.failure = Some(format!("{}: {}", diag.code, diag.detail));
            }
        }
    }

    fn ensure(&mut self) -> bool {
        if self.renderer.is_some() {
            return true;
        }
        if let Some(why) = &self.failure {
            let _ = why;
            return false;
        }
        let started = Instant::now();
        match FontSource::load_system_fonts() {
            Ok(source) => {
                let summary = font_source_summary(&source, started.elapsed().as_millis());
                log::info!(target: "yu-font", "{}", summary);
                self.source_summary = Some(summary);
                let mut renderer = FontRenderer::new(source, CacheLimits::default());
                renderer.set_trace(self.tuning.font_trace);
                renderer.set_fallback(self.tuning.font_fallback);
                self.renderer = Some(renderer);
                self.failure = None;
                self.load_ms = Some(started.elapsed().as_millis());
                true
            }
            Err(diag) => {
                log::error!(
                    target: "yu-font",
                    "[font] system font enumeration failed: {} {}",
                    diag.code,
                    diag.detail
                );
                self.failure = Some(format!("{}: {}", diag.code, diag.detail));
                false
            }
        }
    }

    /// 默认字体的 face:宿主默认 family(优先注入字节) → 引擎回退表。
    fn default_face_for(
        &self,
        source: &FontSource,
        host_default: Option<&str>,
    ) -> Option<yu_font::FaceId> {
        if let Some(name) = host_default {
            if let Some(face) = source.find_family_prefer(name, yu_font::FaceOrigin::Embedded) {
                return Some(face);
            }
            log::warn!(
                target: "yu-font",
                "[font] host default family \"{name}\" is not installed; \
                 falling back to the engine default family"
            );
        }
        source.default_face().ok()
    }

    /// 解析 `FONT` 字体身份请求(`NAME` → `NO` → `BNO` → 引擎默认回退表)。
    ///
    /// 设了 [`TextComposer::set_force_font`] 时整段被它短路:不管脚本要什么,
    /// 都解析到那个 family(诊断用);查不到就返回 `None` 显式失败。
    fn resolve_face(
        &mut self,
        key: &FaceKey,
    ) -> Option<(yu_font::FaceId, FaceFallback)> {
        if let Some(hit) = self.faces.get(key) {
            return hit.clone();
        }
        if !self.ensure() {
            return None;
        }
        let forced = self.force_font.clone();
        let no_face = if forced.is_none() {
            match key {
                FaceKey::No(no) if *no >= 0 => self.catalog_face_at(*no as usize),
                _ => None,
            }
        } else {
            None
        };
        let renderer = self.renderer.as_ref()?;
        let source = renderer.source();
        let host_default = self.default_font.clone();
        let face = match forced {
            Some(family) => {
                let hit = source.find_family(&family);
                if hit.is_none() {
                    log::warn!(
                        target: "yu-font",
                        "[font] forced family \"{family}\" not installed; \
                         every FONT request will fail (drop --font to restore script semantics)"
                    );
                } else if let Some(id) = hit {
                    // 脚本自己算居中(X = 框宽/2 - 字符数*SX/2),假定半角字宽
                    // 恒为 SX/2。比例字体不满足该假定 ⇒ 文本整体偏移。
                    // 这是 `--font` 的诊断代价,不是渲染缺陷,必须说清楚。
                    if !source.fullwidth_is_monospace(id) {
                        log::warn!(
                            target: "yu-font",
                            "[font] forced family \"{family}\" has PROPORTIONAL metrics; \
                             script-computed centering (X = box/2 - len*SX/2) assumes every \
                             glyph is exactly SX wide, so forced-font text will look off-centre"
                        );
                    }
                }
                hit.map(|face| (face, FaceFallback::None))
            }
            None => match key {
                FaceKey::Name(bytes) => {
                    let text: String = cp932::decode(bytes).chars.into_iter().collect();
                    if text.is_empty() {
                        // 空 NAME = 引擎默认字体,映射到宿主默认。
                        // 这是正常默认路径,不记 name-fallback 诊断。
                        self.default_face_for(source, host_default.as_deref())
                            .map(|face| (face, FaceFallback::None))
                    } else if source.is_engine_default_family(&text) {
                        // 脚本写的是引擎默认 family(启动/GSD 复位后最常见):
                        // 渲染成宿主默认字体,但不算“名字缺失”回退。
                        self.default_face_for(source, host_default.as_deref())
                            .map(|face| (face, FaceFallback::None))
                    } else {
                        match source.find_family_prefer(&text, yu_font::FaceOrigin::Embedded) {
                            Some(face) => Some((face, FaceFallback::None)),
                            // 名字查不到(本机未装):引擎按默认 family 回退表
                            // 选第一个已安装 family(`0x403b8e..0x403bdc`),不是错误。
                            None => self
                                .default_face_for(source, host_default.as_deref())
                                .map(|face| (face, FaceFallback::Name(bytes.clone()))),
                        }
                    }
                }
                FaceKey::No(no) => {
                    if *no < 0 {
                        None
                    } else {
                        // 清单已过滤 CP932 不可编码项;`NO` 必须索引同一张表,
                        // 否则列表显示与按序号选中会错位。
                        no_face.map(|face| (face, FaceFallback::None))
                    }
                }
                FaceKey::Default => self
                    .default_face_for(source, host_default.as_deref())
                    .map(|face| (face, FaceFallback::None)),
            },
        };
        self.faces.insert(key.clone(), face.clone());
        // 每个不同的 FONT 请求只在首次解析时记一条:脚本重发同一字体不刷日志。
        // 这是「游戏实际用了什么字体」的直接答案(请求 → 文件 → TTC 面)。
        let want = key.describe();
        match &face {
            Some((id, fallback)) => {
                let how = match fallback {
                    FaceFallback::None => "exact",
                    FaceFallback::Name(_) => "name-fallback",
                };
                let line = format!(
                    "[font] {want} -> {how} {}",
                    source.describe_face(*id)
                );
                if matches!(fallback, FaceFallback::None) {
                    log::info!(target: "yu-font", "{line}");
                } else {
                    log::warn!(target: "yu-font", "{line}");
                }
            }
            None => log::warn!(target: "yu-font", "[font] {want} -> unresolvable"),
        }
        face
    }

    /// gfx 字体快照 → `yu-font` 样式(带 face 解析)。
    ///
    /// 返回值第三项 = 是否走了 `BNO` 的“默认字体”回退(DIV-FONT-007
    /// 未取证);调用方据此发一次性报告,不静默回退。
    fn font_style(&mut self, style: &yu_gfx::TextStyle) -> Option<(FontStyle, u16, FaceFallback)> {
        let key = FaceKey::of_style(style);
        let (face, fallback) = self.resolve_face(&key)?;
        // SX/SY=0 → 20:引擎默认样式(`FUN_00464fac`;见
        // `docs/font-contract.md` §3.3“引擎默认 SX=SY=20”)。
        let sx = style.size_x.clamp(0, 0x100) as u16;
        let sy = style.size_y.clamp(0, 0x100) as u16;
        let sx = if sx == 0 { 20 } else { sx };
        let sy = if sy == 0 { 20 } else { sy };
        let mut s = FontStyle::engine_default(face);
        s.sx = sx;
        s.sy = sy;
        s.bold = style.bold;
        s.aa = if style.antialias {
            AaMode::Grayscale
        } else {
            AaMode::None
        };
        s.color = Rgb::from_rgb_u32(style.color & 0x00FF_FFFF);
        // COLOR2 缺省回退 COLOR:引擎样式字段默认 `0xffffff`
        // (`docs/font-provenance.md`:COLOR2 槽 `+0x2c`,初值 `0x5d1708`,
        // 默认 `0xffffff`);脚本未给 COLOR2 时按单色绘制。该“未给”分支
        // 本身无单独手册例,保留回退并在审计表挂账。
        s.color2 = Rgb::from_rgb_u32(style.color2.unwrap_or(style.color) & 0x00FF_FFFF);
        s.gradation =
            Gradation::from_script(style.gradation).unwrap_or(Gradation::Direction { octant: 1 });
        s.rotation = Rotation::from_script(style.rotation).unwrap_or(Rotation::None);
        s.draw_mode = if style.draw_mode != 0 {
            DrawMode::Blend
        } else {
            DrawMode::Replace
        };
        Some((s, sy, fallback))
    }

    /// 在 `dst`(RGBA8,`w×h`)上绘制一个 `CGACT[TEXT]` 项。
    fn paint_one(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        draw: &TextDraw,
        stats: &mut TextPaintStats,
    ) {
        // 运行时取证(`YU_TEXT_TRACE=1`):逐条打印绘制项的样式与落点。
        // 用途 = 核对官方"同一字符画两次(描边色在下、填充色在上)"的次序
        // 与配色是否被内核正确还原。
        if text_trace() {
            log::warn!(
                target: "yu-render",
                "[texttrace] bytes={:?} color={:06X} color2={:?} grad={} set={} mode={} anti={} sx={} sy={} bold={} at=({},{})",
                String::from_utf8_lossy(&draw.bytes),
                draw.style.color & 0x00FF_FFFF,
                draw.style.color2.map(|c| c & 0x00FF_FFFF),
                draw.style.gradation,
                draw.set,
                draw.style.draw_mode,
                draw.style.antialias,
                draw.style.size_x,
                draw.style.size_y,
                draw.style.bold,
                draw.x,
                draw.y
            );
        }
        if !self.ensure() {
            if let Some(why) = self.failure.clone() {
                stats.note(&format!("text.font_unavailable: {why}"));
            }
            stats.draws += 1;
            return;
        }
        if let Some(ms) = self.load_ms.take() {
            stats.note(&format!("text.font_init: {ms}ms"));
        }
        let Some((font_style, sy, fallback)) = self.font_style(&draw.style) else {
            stats.draws += 1;
            stats.note("text.font_missing");
            return;
        };
        match &fallback {
            FaceFallback::None => {}
            FaceFallback::Name(bytes) => stats.note(&format!(
                "text.font.name_fallback: {}",
                String::from_utf8_lossy(bytes)
            )),
        }
        let Some(ascent) = self.ascent_px(font_style.face, sy) else {
            stats.draws += 1;
            stats.note("text.metrics_unavailable");
            return;
        };
        let blended = font_style.draw_mode == DrawMode::Blend;
        // 引擎按 **偏移** 多次合成(3×3 邻域),不是同位置重复画
        // (REA `FUN_004056b8`;见 `TextDraw::composite_offsets`)。
        // 同位置叠 9 次会把 AA 边缘压实成实心 ⇒ 字变粗变白。
        let (offsets, passes) = draw.composite_offsets();
        let decoded = self.decode_display_cached(draw.codec, &draw.bytes);
        let (chars, invalid) = (&decoded.chars, decoded.invalid);
        if invalid > 0 {
            stats.missing += invalid;
            stats.note("text.decode_invalid");
        }
        let mut pen_x = draw.x as i32;
        let baseline = draw.y as i32 + ascent;
        // `p8_timing` 关闭时连 `Instant` 都不取(旧实现每个字形 4 次)。
        let timing = self.tuning.p8_timing;
        let renderer = self.renderer.as_mut().expect("ensured above");
        let mut drew_any = false;
        let mut dbg_glyph_ns: u128 = 0;
        let mut dbg_draw_ns: u128 = 0;
        for ch in chars {
            let tg = timing.then(Instant::now);
            let rendered = renderer.render_glyph(*ch, &font_style, StylePolicy::Reference);
            if let Some(tg) = tg {
                dbg_glyph_ns += tg.elapsed().as_nanos();
            }
            match rendered {
                Ok(image) => {
                    let gx = pen_x + image.left;
                    let gy = baseline + image.top;
                    let td = timing.then(Instant::now);
                    for &(dx, dy) in &offsets[..passes] {
                        image.draw_onto(dst, w, h, gx + dx, gy + dy, blended);
                        touch_rect(
                            &mut stats.dirty,
                            gx + dx,
                            gy + dy,
                            image.width as i32,
                            image.height as i32,
                            w,
                            h,
                        );
                    }
                    if let Some(td) = td {
                        dbg_draw_ns += td.elapsed().as_nanos();
                    }
                    let step = ((image.advance as f32) / 256.0).round() as i32;
                    pen_x += step.max(0);
                    stats.glyphs += 1;
                    drew_any = true;
                }
                Err(diag) => {
                    stats.missing += 1;
                    stats.note(&format!("text.glyph_missing: {}", diag.code));
                }
            }
        }
        let _ = drew_any;
        if timing && dbg_glyph_ns + dbg_draw_ns > 500_000 {
            log::trace!(
                target: "yu-render",
                "[p8] draw chars={} glyph={}us onto={}us passes={}",
                chars.len(),
                dbg_glyph_ns / 1000,
                dbg_draw_ns / 1000,
                passes
            );
        }
        stats.draws += 1;
    }

    /// 收集字形 placement,缺字形即整体失败。
    ///
    /// 保留给「必须整批成功」的调用方;宿主排版路径用
    /// [`Self::collect_glyphs_skipping_missing`](缺字与 CPU 路径同口径跳过)。
    pub fn collect_glyphs(&mut self, draw: &TextDraw) -> Result<Vec<GlyphPlacement>, String> {
        self.collect_glyphs_skipping_missing(draw)
            .and_then(|(items, missing)| {
                if missing > 0 {
                    Err(format!("text.glyph_missing: {missing}"))
                } else {
                    Ok(items)
                }
            })
    }

    /// 单个字形缺失是否可以让 GPU 路径**跳过该字符**继续。
    ///
    /// CPU 合成([`TextComposer::paint_one`])对缺字形只记 `stats.missing`
    /// 并继续画其余字符 —— 这是官方行为(缺字不中断整行文本)。GPU 路径
    /// 原先只要一个字形失败就整条 `Err`,于是**整层**回退到 CPU 合成,
    /// 而 CPU 回退要同步读回整层像素(简体汉化包实测 25~30ms/帧)。
    ///
    /// 这里把「缺字形」与「环境/语义失败」分开:前者跳字继续,后者
    /// (字体不可用、样式解析失败、解码非法、图像字形)仍然回退 —— 那些
    /// 情况 CPU 路径同样画不出来,回退不会损失内容。
    fn is_skippable_glyph_error(reason: &str) -> bool {
        // `FontRenderer::render_glyph` 的缺字形错误是
        // `"U+XXXX has no glyph in face N"`(见 `yu-font` 的 `glyph_index`)。
        reason.contains("has no glyph in face")
            || reason.ends_with("font.glyph_missing")
            || reason.contains("no glyph")
    }

    /// 收集一条 `CGACT[TEXT]` 的字形 placement(GPU 文本 pass 用)。
    ///
    /// 与 [`TextComposer::paint_one`] 同一套字体/样式/偏移语义;失败返回
    /// 人读原因(调用方回退 CPU 合成,由 CPU 路径补诊断)。
    ///
    /// **缺字形不整体失败**:与 CPU 路径一致,跳过该字符继续 —
    /// 否则汉化包里一个生僻字就会把整层文本从 GPU 路径打回 CPU 同步读回。
    /// 返回值第三项是跳过的字形数,调用方计入 `stats.missing`。
    pub fn collect_glyphs_skipping_missing(
        &mut self,
        draw: &TextDraw,
    ) -> Result<(Vec<GlyphPlacement>, usize), String> {
        if draw.image.is_some() {
            // 图像字形只走 CPU 合成;禁止 GPU 字形路径静默丢掉它。
            return Err("text.image_glyph_not_gpu".to_string());
        }
        if !self.ensure() {
            return Err(self
                .failure
                .clone()
                .unwrap_or_else(|| "text.font_unavailable".to_string()));
        }
        let Some((font_style, sy, _fallback)) = self.font_style(&draw.style) else {
            return Err("text.font_missing".to_string());
        };
        let Some(ascent) = self.ascent_px(font_style.face, sy) else {
            return Err("text.metrics_unavailable".to_string());
        };
        let blended = font_style.draw_mode == DrawMode::Blend;
        let (offsets, passes) = draw.composite_offsets();
        let (chars, invalid) = self.decode_display(draw.codec, &draw.bytes);
        if invalid > 0 {
            return Err("text.decode_invalid".to_string());
        }
        let mut pen_x = draw.x as i32;
        let baseline = draw.y as i32 + ascent;
        let renderer = self.renderer.as_mut().expect("ensured above");
        let mut out = Vec::new();
        let mut missing = 0usize;
        for ch in &chars {
            let image = match renderer.render_glyph(*ch, &font_style, StylePolicy::Reference) {
                Ok(image) => image,
                // 缺字形:与 CPU 路径(`paint_one`)一致 —— 跳过该字符、
                // 继续画其余。CPU 路径对同一形态只记 `stats.missing`;
                // GPU 路径若整条失败会让**整层**退回 CPU 同步读回
                // (实测 25~30ms/帧,汉化包里一个生僻字即可触发)。
                Err(d) if Self::is_skippable_glyph_error(&d.detail) => {
                    missing += 1;
                    continue;
                }
                Err(d) => return Err(d.detail.clone()),
            };
            let gx = pen_x + image.left;
            let gy = baseline + image.top;
            for &(dx, dy) in &offsets[..passes] {
                out.push(GlyphPlacement {
                    x: gx + dx,
                    y: gy + dy,
                    image: std::sync::Arc::clone(&image),
                    blend: blended,
                });
            }
            let step = ((image.advance as f32) / 256.0).round() as i32;
            pen_x += step.max(0);
        }
        Ok((out, missing))
    }

    /// 按 `CGACT[TEXT]` 绘制项在 RGBA8 缓冲上合成(原地)。
    pub fn paint_draws(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        draws: &[TextDraw],
    ) -> TextPaintStats {
        let refs: Vec<&TextDraw> = draws.iter().collect();
        self.paint_draw_refs(dst, w, h, &refs)
    }

    /// 同 [`Self::paint_draws`],但带图像字形资产(外字图)。
    pub fn paint_draws_assets(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        draws: &[TextDraw],
        images: &BTreeMap<Vec<u8>, Rc<Texture>>,
    ) -> TextPaintStats {
        let refs: Vec<&TextDraw> = draws.iter().collect();
        self.paint_draw_refs_assets(dst, w, h, &refs, images)
    }

    /// 同 [`Self::paint_draws`],但借用绘制项(增量烘焙免深拷贝)。
    pub fn paint_draw_refs(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        draws: &[&TextDraw],
    ) -> TextPaintStats {
        self.paint_draw_refs_assets(dst, w, h, draws, &BTreeMap::new())
    }

    /// 同 [`Self::paint_draw_refs`],但带图像字形资产(外字图)。
    pub fn paint_draw_refs_assets(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        draws: &[&TextDraw],
        images: &BTreeMap<Vec<u8>, Rc<Texture>>,
    ) -> TextPaintStats {
        let mut stats = TextPaintStats::default();
        if w == 0 || h == 0 || dst.len() < (w as usize) * (h as usize) * 4 {
            return stats;
        }
        for draw in draws {
            if let Some(image) = &draw.image {
                self.paint_image(dst, w, h, draw, image, images, &mut stats);
            } else {
                self.paint_one(dst, w, h, draw, &mut stats);
            }
        }
        stats
    }

    /// 画一个图像字形:按 `SIZE2` 尺寸(或 v555 抠格 `cell` 子矩形)采样、
    /// 按 `MEIDO` 着色、source-over 写到文本层表面;超出表面的部分裁剪
    /// (隐藏哨兵不会扩大表面)。
    #[allow(clippy::too_many_arguments)]
    fn paint_image(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        draw: &TextDraw,
        image: &yu_gfx::TextImage,
        images: &BTreeMap<Vec<u8>, Rc<Texture>>,
        stats: &mut TextPaintStats,
    ) {
        stats.draws += 1;
        let Some(src) = images.get(&image.asset) else {
            stats.missing += 1;
            stats.note("text.image_missing");
            log::debug!(
                target: "yu-render",
                "[text-image] 缺图像字形资产: {}",
                String::from_utf8_lossy(&image.asset)
            );
            return;
        };
        // 采样区:`None` = 整图(0.495 `SIZE2` 单字小图);`Some` = 字形页
        // 子矩形(v555 `COPY2` 抠格单元,坐标已按含端点换算成宽高)。
        // 越界部分夹到源图内,夹空 ⇒ 无可画像素。
        let (cell_x, cell_y, cell_w, cell_h) = match image.cell {
            Some((cx, cy, cw, ch)) => {
                let cw = cw.min(src.width.saturating_sub(cx));
                let ch = ch.min(src.height.saturating_sub(cy));
                (cx, cy, cw, ch)
            }
            None => (0, 0, src.width, src.height),
        };
        let tw = if image.width == 0 {
            cell_w
        } else {
            image.width
        };
        let th = if image.height == 0 {
            cell_h
        } else {
            image.height
        };
        if tw == 0 || th == 0 || cell_w == 0 || cell_h == 0 {
            stats.missing += 1;
            stats.note("text.image_size_unknown");
            return;
        }
        log::debug!(
            target: "yu-render",
            "[text-image] paint asset={} src={}x{} cell=({},{})+{}x{} dst={}x{} at ({},{}) tint={:?}",
            String::from_utf8_lossy(&image.asset),
            src.width,
            src.height,
            cell_x,
            cell_y,
            cell_w,
            cell_h,
            tw,
            th,
            draw.x,
            draw.y,
            image.tint
        );
        touch_rect(
            &mut stats.dirty,
            draw.x as i32,
            draw.y as i32,
            tw as i32,
            th as i32,
            w,
            h,
        );
        let tint = image
            .tint
            .map(|c| ((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff));
        let mut painted = false;
        for dy in 0..th as i64 {
            let y = draw.y + dy;
            if y < 0 || y >= h as i64 {
                continue;
            }
            let sy = cell_y + (dy as u64 * cell_h as u64 / th as u64) as u32;
            for dx in 0..tw as i64 {
                let x = draw.x + dx;
                if x < 0 || x >= w as i64 {
                    continue;
                }
                let sx = cell_x + (dx as u64 * cell_w as u64 / tw as u64) as u32;
                let si = ((sy as usize) * (src.width as usize) + sx as usize) * 4;
                let a = src.rgba[si + 3] as u32;
                if a == 0 {
                    continue;
                }
                let (mut r, mut g, mut b) = (
                    src.rgba[si] as u32,
                    src.rgba[si + 1] as u32,
                    src.rgba[si + 2] as u32,
                );
                if let Some((tr, tg, tb)) = tint {
                    // MEIDO:每通道 ×(byte/128);0x80=100%,0xFF≈200%。
                    r = (r * tr / 128).min(255);
                    g = (g * tg / 128).min(255);
                    b = (b * tb / 128).min(255);
                }
                let di = ((y as usize) * (w as usize) + x as usize) * 4;
                let inv = 255 - a;
                dst[di] = ((r * a + dst[di] as u32 * inv + 127) / 255) as u8;
                dst[di + 1] = ((g * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
                dst[di + 2] = ((b * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
                dst[di + 3] = (a + dst[di + 3] as u32 * inv / 255).min(255) as u8;
                painted = true;
            }
        }
        if painted {
            stats.glyphs += 1;
        } else {
            stats.note("text.image_blank");
        }
    }

    /// 按 `gfx` 已排版的 `_TEXT_FLAG` 单元在 RGBA8 缓冲上合成(原地)。
    pub fn paint_layout(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        layout: &TextLayoutFrame,
    ) -> TextPaintStats {
        self.paint_layout_with(dst, w, h, layout, None)
    }

    /// 同 [`TextComposer::paint_layout`];`blend_override` 强制覆盖/合成。
    ///
    /// 屏幕叠加(没有文本图层承载基图)必须用**合成**,否则 `DRAWMODE=0`
    /// 会把字形框内的屏幕像素写成透明(`DIV-GFX-057`)。图层内合成时用
    /// `FONT[DRAWMODE]`。
    pub fn paint_layout_with(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        layout: &TextLayoutFrame,
        blend_override: Option<bool>,
    ) -> TextPaintStats {
        let visible = layout.glyphs.len();
        match self.paint_layout_range(dst, w, h, layout, blend_override, 0, visible) {
            Ok(stats) | Err(stats) => stats,
        }
    }

    /// 合成布局中 `glyphs[from..to)` 的字形。
    ///
    /// `Ok` = 环境正常,返回本段统计;`Err` = 字体/样式/度量不可用或目标缓冲
    /// 非法(未画任何字形),统计与旧整体路径的提前返回一致。缓存路径用它做
    /// **增量补画**(只画新露出的尾部),整体路径 `from=0`。
    fn paint_layout_range(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        layout: &TextLayoutFrame,
        blend_override: Option<bool>,
        from: usize,
        to: usize,
    ) -> Result<TextPaintStats, TextPaintStats> {
        let mut stats = TextPaintStats::default();
        if w == 0 || h == 0 || dst.len() < (w as usize) * (h as usize) * 4 {
            return Err(stats);
        }
        if !self.ensure() {
            if let Some(why) = self.failure.clone() {
                stats.note(&format!("text.font_unavailable: {why}"));
            }
            return Err(stats);
        }
        if let Some(ms) = self.load_ms.take() {
            stats.note(&format!("text.font_init: {ms}ms"));
        }
        let base_style = &layout.style;
        // 预解析每个字形所需的字体样式:行内 `FONT` 变化时 `SX/SY/AA/BOLD`
        // 逐字不同;`FaceKey` 只按字体身份解析,按 (SX,SY,AA,BOLD) 缓存。
        let mut prepared: Vec<(FontStyle, i32)> = Vec::with_capacity(to.saturating_sub(from));
        let mut style_cache: Vec<((u16, u16, bool, bool), FontStyle, i32)> = Vec::new();
        let mut fallback_noted = false;
        for glyph in layout.glyphs.iter().take(to).skip(from) {
            let key = (
                glyph.width.max(0) as u16,
                glyph.height.max(0) as u16,
                glyph.style.antialias,
                glyph.style.bold,
            );
            if let Some((_, font_style, ascent)) = style_cache
                .iter()
                .find(|(cached, _, _)| *cached == key)
            {
                prepared.push((font_style.clone(), *ascent));
                continue;
            }
            let mut style = base_style.clone();
            style.size_x = i64::from(key.0);
            style.size_y = i64::from(key.1);
            style.antialias = key.2;
            style.bold = key.3;
            style.gradation = i64::from(glyph.style.gradation);
            style.color = glyph.style.fg & 0x00FF_FFFF;
            style.color2 = Some(glyph.style.bg & 0x00FF_FFFF);
            style.draw_mode = i64::from(glyph.draw_mode);
            let Some((font_style, sy, fallback)) = self.font_style(&style) else {
                stats.note("text.font_missing");
                return Err(stats);
            };
            if !fallback_noted {
                match &fallback {
                    FaceFallback::None => {}
                    FaceFallback::Name(bytes) => stats.note(&format!(
                        "text.font.name_fallback: {}",
                        String::from_utf8_lossy(bytes)
                    )),
                }
                fallback_noted = true;
            }
            let Some(ascent) = self.ascent_px(font_style.face, sy) else {
                stats.note("text.metrics_unavailable");
                return Err(stats);
            };
            style_cache.push((key, font_style.clone(), ascent));
            prepared.push((font_style, ascent));
        }
        // 先解码再取 `renderer` 的 &mut,避免和 `decode_display_char(&self)` 打架。
        let decoded: Vec<Option<char>> = layout
            .glyphs
            .iter()
            .take(to)
            .skip(from)
            .map(|glyph| self.decode_display_char(glyph.codec, &glyph.bytes))
            .collect();
        let renderer = self.renderer.as_mut().expect("ensured above");
        for ((glyph, ch), (mut font_style, ascent)) in layout
            .glyphs
            .iter()
            .take(to)
            .skip(from)
            .zip(decoded)
            .zip(prepared)
        {
            let Some(ch) = ch else {
                stats.missing += 1;
                stats.note("text.decode_invalid");
                continue;
            };
            // 颜色/渐变/合成模式是逐字符快照(官方 `+0x4c/+0x50/+0x5c`,
            // 以及绘制时刻的 `+0x33` DRAWMODE)。
            font_style.color = Rgb::from_rgb_u32(glyph.style.fg & 0x00FF_FFFF);
            font_style.color2 = Rgb::from_rgb_u32(glyph.style.bg & 0x00FF_FFFF);
            font_style.gradation = Gradation::from_script(i64::from(glyph.style.gradation))
                .unwrap_or(Gradation::Direction { octant: 1 });
            let blended = blend_override.unwrap_or(font_style.draw_mode == DrawMode::Blend);
            match renderer.render_glyph(ch, &font_style, StylePolicy::Reference) {
                Ok(image) => {
                    let gx = glyph.x as i32 + image.left;
                    let gy = glyph.y as i32 + ascent + image.top;
                    image.draw_onto(dst, w, h, gx, gy, blended);
                    touch_rect(
                        &mut stats.dirty,
                        gx,
                        gy,
                        image.width as i32,
                        image.height as i32,
                        w,
                        h,
                    );
                    stats.glyphs += 1;
                }
                Err(diag) => {
                    stats.missing += 1;
                    stats.note(&format!("text.glyph_missing: {}", diag.code));
                }
            }
        }
        stats.draws = layout.chars;
        // 运行时取证(`YU_TEXT_TRACE=1`):本段排版实际画了哪些字形。
        // 西文是比例宽(脚本逐字给 X/颜色),中文是等宽;缺字/前端丢失
        // 必须先看这份列表才知道是"字形没进列表"还是"画到框外"。
        if text_trace() {
            eprintln!(
                "[layouttrace] from={} to={} chars={} drawn={} missing={} origin=({},{})",
                from,
                to,
                layout.chars,
                stats.glyphs,
                stats.missing,
                layout.origin.0,
                layout.origin.1
            );
            for (i, g) in layout.glyphs.iter().enumerate().take(to).skip(from) {
                eprintln!(
                    "[glyphtrace] i={i} bytes={:?} x={} y={} fg={:06X} bg={:06X} grad={} sx={} sy={} aa={} bold={} mode={}",
                    String::from_utf8_lossy(&g.bytes),
                    g.x,
                    g.y,
                    g.style.fg & 0x00FF_FFFF,
                    g.style.bg & 0x00FF_FFFF,
                    g.style.gradation,
                    g.width,
                    g.height,
                    g.style.antialias,
                    g.style.bold,
                    g.draw_mode
                );
            }
        }
        Ok(stats)
    }

    /// 在**已拥有**的基面上合成自动文本布局(原地),返回纹理与统计。
    ///
    /// 缓存路径把 `resolve_base()` 的 `Rc` 唯一化(`Rc::try_unwrap`)后交给
    /// 这里,省掉 `compose_layer_refs_assets` 里 `base.clone()` 的整面复制
    /// (旧实现:先取 owned 基面,再整张拷贝一次才画字)。
    pub fn compose_layer_layout_owned(
        &mut self,
        base: Texture,
        layout: &TextLayoutFrame,
    ) -> (Texture, TextPaintStats) {
        let mut out = base;
        let stats = self.paint_layout(&mut out.rgba, out.width, out.height, layout);
        (out, stats)
    }

    /// 为图层合成"基图 + 文本"的副本。
    ///
    /// 返回 `None` 表示没有可绘制的文本;`Some` 时像素已包含文本。
    /// 图层局部坐标与基图一致(超出基图的部分被裁剪 —— 引擎写入图层像素,
    /// 同样受图层尺寸限制)。
    pub fn compose_layer(
        &mut self,
        base: &Texture,
        draws: &[TextDraw],
        layout: Option<&TextLayoutFrame>,
    ) -> (Option<Texture>, TextPaintStats) {
        self.compose_layer_assets(base, draws, layout, &BTreeMap::new())
    }

    /// 同 [`Self::compose_layer`],但带图像字形资产(外字图)。
    pub fn compose_layer_assets(
        &mut self,
        base: &Texture,
        draws: &[TextDraw],
        layout: Option<&TextLayoutFrame>,
        images: &BTreeMap<Vec<u8>, Rc<Texture>>,
    ) -> (Option<Texture>, TextPaintStats) {
        let refs: Vec<&TextDraw> = draws.iter().collect();
        self.compose_layer_refs_assets(base, &refs, layout, images)
    }

    /// 同 [`Self::compose_layer`],但借用绘制项(调用方可免去深拷贝)。
    pub fn compose_layer_refs(
        &mut self,
        base: &Texture,
        draws: &[&TextDraw],
        layout: Option<&TextLayoutFrame>,
    ) -> (Option<Texture>, TextPaintStats) {
        self.compose_layer_refs_assets(base, draws, layout, &BTreeMap::new())
    }

    /// 同 [`Self::compose_layer_refs`],但带图像字形资产(外字图)。
    pub fn compose_layer_refs_assets(
        &mut self,
        base: &Texture,
        draws: &[&TextDraw],
        layout: Option<&TextLayoutFrame>,
        images: &BTreeMap<Vec<u8>, Rc<Texture>>,
    ) -> (Option<Texture>, TextPaintStats) {
        if draws.is_empty() && layout.is_none() {
            return (None, TextPaintStats::default());
        }
        let mut out = base.clone();
        let mut stats =
            self.paint_draw_refs_assets(&mut out.rgba, out.width, out.height, draws, images);
        if let Some(layout) = layout {
            stats.merge(self.paint_layout(&mut out.rgba, out.width, out.height, layout));
        }
        (Some(out), stats)
    }

    /// 同 [`Self::compose_layer_cached`],但按「层 + 文本修订号 + 基面身份」
    /// 缓存结果并支持**增量烘焙**(P8:持久文本是烘焙语义,内容不变不重合成;
    /// 新字符只画增量,与官方“命令时刻写层表面”一致)。
    ///
    /// - `base_dims`:基图尺寸(调用方**免克隆**地窥视;命中/增量路径不碰基图)。
    /// - `resolve_base`:整体重烤/自动文本层时才调用(整图克隆只发生在真正
    ///   需要时);`Err` 原样上抛给调用方记诊断。
    /// - 返回的 [`ComposedLayer::hash`] 是上传缓存的**内容身份**:整体重烤
    ///   = 像素哈希(与 wgpu `hash_rgba` 同算法),增量 = 结构身份(由上一
    ///   身份 + 修订号 + 已画字数 + 基面身份推进一步),因此逐字吐字不再
    ///   每字符整图重算哈希;`ComposedLayer::dirty/prev_hash` 让后端只把
    ///   新增像素局部上传。
    ///
    /// `CGACT[TEXT]`(Draws)与自动文本布局(Layout)都进缓存;统计只计实际
    /// 画上的字符。
    pub fn compose_layer_cached(
        &mut self,
        layer: &LayerId,
        revision: u64,
        base_key: u64,
        base_dims: (u32, u32),
        draws: &[&TextDraw],
        layout: Option<&TextLayoutFrame>,
        resolve_base: impl FnOnce() -> Result<Rc<Texture>, String>,
    ) -> Result<(Option<ComposedLayer>, TextPaintStats), String> {
        self.compose_layer_cached_assets(
            layer,
            revision,
            base_key,
            base_dims,
            draws,
            layout,
            &BTreeMap::new(),
            resolve_base,
        )
    }

    /// 同 [`Self::compose_layer_cached`],但带图像字形资产(外字图)。
    #[allow(clippy::too_many_arguments)]
    pub fn compose_layer_cached_assets(
        &mut self,
        layer: &LayerId,
        revision: u64,
        base_key: u64,
        base_dims: (u32, u32),
        draws: &[&TextDraw],
        layout: Option<&TextLayoutFrame>,
        images: &BTreeMap<Vec<u8>, Rc<Texture>>,
        resolve_base: impl FnOnce() -> Result<Rc<Texture>, String>,
    ) -> Result<(Option<ComposedLayer>, TextPaintStats), String> {
        if layout.is_some() && !draws.is_empty() {
            // 两条流共用一个表面。布局前缀相同并不代表手动绘制项也相同，
            // 不能在上次布局上续画；按非缓存路径重放（先 draws, 后 layout）。
            self.forget_compose_cache(layer);
            let base = resolve_base()?;
            let (texture, stats) = self.compose_layer_refs_assets(&base, draws, layout, images);
            let composed = texture.map(|texture| ComposedLayer {
                hash: content_hash_rgba(texture.width, texture.height, &texture.rgba),
                texture: Rc::new(texture),
                dirty: None,
                prev_hash: None,
            });
            return Ok((composed, stats));
        }
        if let Some(layout) = layout {
            // 已提交字形是 append-only(`'P'` 换页才清);尾部增长 = 逐字
            // 吐字,只补画新增部分。
            let visible = layout.glyphs.len();
            let header = layout_header(layout);
            // 布局缓存:头部(字体/原点/行高)不变、且已画字形前缀逐项未变时,
            // 同 `visible` = 纯命中,`visible` 变大 = 只补画新露出的尾部(逐字
            // 吐字不再整页重烤);`reveal` 回退或前缀变动才从基面整体重烤。
            if let Some(hit) = self.compose_cache.remove(layer) {
                let dims_ok = hit.base_key == base_key
                    && hit.texture.width == base_dims.0
                    && hit.texture.height == base_dims.1;
                let baked_visible = match (&hit.kind, dims_ok) {
                    (
                        CachedKind::Layout {
                            header: cached_header,
                            prefix,
                            visible: baked,
                            ..
                        },
                        true,
                    ) if *cached_header == header
                        && visible >= *baked
                        && layout.glyphs.len() >= *baked
                        && layout_prefix(layout, *baked) == *prefix =>
                    {
                        Some(*baked)
                    }
                    _ => None,
                };
                match baked_visible {
                    Some(baked) if visible == baked => {
                        let mut hit = hit;
                        self.cache_clock += 1;
                        hit.last_use = self.cache_clock;
                        let CachedKind::Layout { stats, .. } = &hit.kind else {
                            unreachable!("baked_visible 只来自 Layout 条目");
                        };
                        let stats = stats.paint_stats(layout.chars);
                        self.frame_stats.hits += 1;
                        let composed = ComposedLayer {
                            texture: Rc::clone(&hit.texture),
                            hash: hit.hash,
                            dirty: None,
                            prev_hash: None,
                        };
                        self.compose_cache.insert(layer.clone(), hit);
                        return Ok((Some(composed), stats));
                    }
                    Some(baked) if visible > baked => {
                        self.frame_stats.incremental += 1;
                        let CachedKind::Layout {
                            stats: cached_stats, ..
                        } = &hit.kind
                        else {
                            unreachable!("baked_visible 只来自 Layout 条目");
                        };
                        let mut stats = cached_stats.paint_stats(layout.chars);
                        let bytes_before = hit.bytes;
                        let mut texture = match Rc::try_unwrap(hit.texture) {
                            Ok(texture) => texture,
                            Err(rc) => (*rc).clone(),
                        };
                        let t0 = Instant::now();
                        let painted = self.paint_layout_range(
                            &mut texture.rgba,
                            texture.width,
                            texture.height,
                            layout,
                            None,
                            baked,
                            visible,
                        );
                        match painted {
                            Ok(tail) => {
                                stats.glyphs += tail.glyphs;
                                stats.missing += tail.missing;
                                // 增量尾部脏区 = 本轮真正新画的像素范围。
                                stats.dirty = tail.dirty;
                                for d in tail.diags {
                                    stats.note(&d);
                                }
                                let paint_t = t0.elapsed();
                                let h0 = Instant::now();
                                // 增量只需结构身份,不再整图哈希(逐字 O(面积) 扫描)。
                                let hash = incremental_identity(
                                    hit.hash,
                                    revision,
                                    visible as u64,
                                    base_key,
                                );
                                let hash_t = h0.elapsed();
                                self.frame_stats.paint_ms += paint_t.as_secs_f64() * 1e3;
                                self.frame_stats.hash_ms += hash_t.as_secs_f64() * 1e3;
                                let bytes = texture.rgba.len() as u64;
                                let texture = Rc::new(texture);
                                self.cache_bytes = self.cache_bytes + bytes - bytes_before;
                                self.cache_clock += 1;
                                self.compose_cache.insert(
                                    layer.clone(),
                                    ComposeCacheEntry {
                                        revision,
                                        base_key,
                                        texture: texture.clone(),
                                        kind: CachedKind::Layout {
                                            header,
                                            prefix: layout_prefix(layout, visible),
                                            visible,
                                            stats: LayoutStats::of(&stats),
                                        },
                                        hash,
                                        last_use: self.cache_clock,
                                        bytes,
                                    },
                                );
                                return Ok((
                                    Some(ComposedLayer {
                                        texture,
                                        hash,
                                        dirty: stats.dirty,
                                        prev_hash: Some(hit.hash),
                                    }),
                                    stats,
                                ));
                            }
                            Err(_) => {
                                // 环境失败(字体/度量不可用):前缀不能续画,
                                // 丢弃旧条目,走整体重烤(统计按原口径重算)。
                                self.cache_bytes =
                                    self.cache_bytes.saturating_sub(bytes_before);
                            }
                        }
                    }
                    Some(_) => {
                        // `reveal` 回退:截断不是可逆增量,从基面整体重烤。
                        self.cache_bytes = self.cache_bytes.saturating_sub(hit.bytes);
                    }
                    None => {
                        // 内容/基面变了,或该层缓存属于绘制集合:丢弃重烤。
                        self.cache_bytes = self.cache_bytes.saturating_sub(hit.bytes);
                    }
                }
            }
            // 整体重烤:基面已 owned 就直接消费缓冲(省掉整面 `clone`)。
            self.frame_stats.full_bakes += 1;
            let b0 = Instant::now();
            let r0 = Instant::now();
            let base = resolve_base()?;
            self.frame_stats.base_ms += r0.elapsed().as_secs_f64() * 1e3;
            let base = match Rc::try_unwrap(base) {
                Ok(texture) => texture,
                Err(rc) => (*rc).clone(),
            };
            let (texture, stats) = self.compose_layer_layout_owned(base, layout);
            let h0 = Instant::now();
            let hash = content_hash_rgba(texture.width, texture.height, &texture.rgba);
            let hash_t = h0.elapsed();
            let bake_t = b0.elapsed();
            self.frame_stats.bake_ms += bake_t.as_secs_f64() * 1e3;
            self.frame_stats.hash_ms += hash_t.as_secs_f64() * 1e3;
            if (texture.width, texture.height) > self.frame_stats.max_dims {
                self.frame_stats.max_dims = (texture.width, texture.height);
            }
            let bytes = texture.rgba.len() as u64;
            let texture = Rc::new(texture);
            self.cache_bytes += bytes;
            self.cache_clock += 1;
            self.compose_cache.insert(
                layer.clone(),
                ComposeCacheEntry {
                    revision,
                    base_key,
                    texture: texture.clone(),
                    kind: CachedKind::Layout {
                        header,
                        prefix: layout_prefix(layout, visible),
                        visible,
                        stats: LayoutStats::of(&stats),
                    },
                    hash,
                    last_use: self.cache_clock,
                    bytes,
                },
            );
            self.evict_compose_cache();
            return Ok((Some(ComposedLayer { texture, hash, dirty: None, prev_hash: None }), stats));
        }
        if draws.is_empty() {
            return Ok((None, TextPaintStats::default()));
        }
        // 图像字形资产缺失时不写缓存:资产可能晚一帧才解析出来,缓存
        // “缺图”结果会让它永远不再重试。已在缓存里的前缀像素不受影响。
        let image_missing = draws.iter().any(|draw| {
            draw.image
                .as_ref()
                .is_some_and(|image| !images.contains_key(&image.asset))
        });
        // 命中:同修订 + 同基面身份 + 同尺寸 ⇒ 零重烤、零哈希、零克隆。
        // 修订号在同一 `GfxState` 内只要绘制集合/样式变化就会递增(见
        // `bump_text_draws`/`clear_layer_texts`);跨会话由渲染器 `reset`
        // 调 `clear_text_caches` 清空,避免新会话从 0 计数时撞旧键。
        if let Some(hit) = self.compose_cache.get_mut(layer) {
            if matches!(hit.kind, CachedKind::Draws { .. })
                && hit.revision == revision
                && hit.base_key == base_key
                && hit.texture.width == base_dims.0
                && hit.texture.height == base_dims.1
            {
                self.cache_clock += 1;
                hit.last_use = self.cache_clock;
                self.frame_stats.hits += 1;
                let composed = ComposedLayer {
                    texture: hit.texture.clone(),
                    hash: hit.hash,
                    dirty: None,
                    prev_hash: None,
                };
                return Ok((Some(composed), TextPaintStats::default()));
            }
        }
        // 增量:基面身份/尺寸未变,且新集合严格延伸已烘焙前缀 ⇒ 只画尾部。
        // 语义与整体重烤逐位等价:烘焙顺序保持绘制顺序,已画像素不再变。
        let cached = self.compose_cache.remove(layer);
        if let Some(hit) = cached {
            let extends = match &hit.kind {
                CachedKind::Draws { baked } => {
                    hit.base_key == base_key
                        && hit.texture.width == base_dims.0
                        && hit.texture.height == base_dims.1
                        && draws.len() > baked.len()
                        && draws[..baked.len()]
                            .iter()
                            .zip(baked)
                            .all(|(draw, key)| key.matches_draw(draw))
                }
                CachedKind::Layout { .. } => false,
            };
            if extends {
                self.frame_stats.incremental += 1;
                let t0 = Instant::now();
                let CachedKind::Draws { baked: old_baked } = hit.kind else {
                    unreachable!("extends 只对 Draws 成立");
                };
                let baked_len = old_baked.len();
                let mut texture = match Rc::try_unwrap(hit.texture) {
                    Ok(texture) => texture,
                    Err(rc) => (*rc).clone(),
                };
                let stats = self.paint_draw_refs_assets(
                    &mut texture.rgba,
                    texture.width,
                    texture.height,
                    &draws[baked_len..],
                    images,
                );
                let paint_t = t0.elapsed();
                let h0 = Instant::now();
                // 增量只需结构身份(旧实现每字符重算整层像素哈希)。
                let hash = incremental_identity(
                    hit.hash,
                    revision,
                    draws.len() as u64,
                    base_key,
                );
                let hash_t = h0.elapsed();
                self.frame_stats.paint_ms += paint_t.as_secs_f64() * 1e3;
                self.frame_stats.hash_ms += hash_t.as_secs_f64() * 1e3;
                // 复用已烘焙前缀的键,只为新增的尾部构造 `TextDrawKey`
                // (旧实现每次增量都重建整页键,逐字吐字时 O(n²) 深拷贝)。
                let mut baked = old_baked;
                baked.extend(draws[baked_len..].iter().map(|d| d.dedup_key()));
                let bytes = texture.rgba.len() as u64;
                let texture = Rc::new(texture);
                if image_missing {
                    self.cache_bytes = self.cache_bytes.saturating_sub(hit.bytes);
                    return Ok((Some(ComposedLayer { texture, hash, dirty: None, prev_hash: None }), stats));
                }
                self.cache_bytes = self.cache_bytes + bytes - hit.bytes;
                self.cache_clock += 1;
                self.compose_cache.insert(
                    layer.clone(),
                    ComposeCacheEntry {
                        revision,
                        base_key,
                        texture: texture.clone(),
                        kind: CachedKind::Draws { baked },
                        hash,
                        last_use: self.cache_clock,
                        bytes,
                    },
                );
                return Ok((
                    Some(ComposedLayer {
                        texture,
                        hash,
                        dirty: stats.dirty,
                        prev_hash: Some(hit.hash),
                    }),
                    stats,
                ));
            }
            // 前缀不成立(清页/中段改动/换基面):丢弃旧条目,走整体重烤。
            self.cache_bytes = self.cache_bytes.saturating_sub(hit.bytes);
        }
        self.frame_stats.full_bakes += 1;
        let b0 = Instant::now();
        let r0 = Instant::now();
        let base = resolve_base()?;
        self.frame_stats.base_ms += r0.elapsed().as_secs_f64() * 1e3;
        let (out, stats) = self.compose_layer_refs_assets(&base, draws, None, images);
        let Some(texture) = out else {
            return Ok((None, stats));
        };
        let h0 = Instant::now();
        let hash = content_hash_rgba(texture.width, texture.height, &texture.rgba);
        let hash_t = h0.elapsed();
        let bake_t = b0.elapsed();
        self.frame_stats.bake_ms += bake_t.as_secs_f64() * 1e3;
        self.frame_stats.hash_ms += hash_t.as_secs_f64() * 1e3;
        if (texture.width, texture.height) > self.frame_stats.max_dims {
            self.frame_stats.max_dims = (texture.width, texture.height);
        }
        let bytes = texture.rgba.len() as u64;
        let texture = Rc::new(texture);
        if image_missing {
            return Ok((Some(ComposedLayer { texture, hash, dirty: None, prev_hash: None }), stats));
        }
        self.cache_bytes += bytes;
        self.cache_clock += 1;
        self.compose_cache.insert(
            layer.clone(),
            ComposeCacheEntry {
                revision,
                base_key,
                texture: texture.clone(),
                kind: CachedKind::Draws {
                    baked: draws.iter().map(|d| d.dedup_key()).collect(),
                },
                hash,
                last_use: self.cache_clock,
                bytes,
            },
        );
        self.evict_compose_cache();
        Ok((Some(ComposedLayer { texture, hash, dirty: None, prev_hash: None }), stats))
    }

    /// 合成缓存超预算时的 LRU 淘汰(逐条,不再整体清空)。
    fn evict_compose_cache(&mut self) {
        while self.compose_cache.len() > COMPOSE_CACHE_MAX_ENTRIES
            || self.cache_bytes > COMPOSE_CACHE_BUDGET_BYTES
        {
            // 一次按 `last_use` 排序、淘汰最旧 1/8(至少 1 条),而不是
            // 逐条 `min_by_key` 全表扫描。旧写法在 8192 条上限附近每次
            // 淘汰都是 O(n),缓存满后逐字/逐层操作会退化成 O(n²)。
            let mut victims: Vec<(u64, LayerId)> = self
                .compose_cache
                .iter()
                .map(|(id, entry)| (entry.last_use, id.clone()))
                .collect();
            if victims.is_empty() {
                break;
            }
            victims.sort_unstable_by_key(|(last_use, _)| *last_use);
            let drop_n = (victims.len() / 8).max(1);
            for (_, id) in victims.into_iter().take(drop_n) {
                if let Some(entry) = self.compose_cache.remove(&id) {
                    self.cache_bytes = self.cache_bytes.saturating_sub(entry.bytes);
                }
            }
        }
    }

    /// 清零帧内合成统计(诊断;`YU_RENDER_TIMING` 下每帧调用)。
    pub fn begin_frame_stats(&mut self) {
        self.frame_stats = ComposeFrameStats::default();
    }

    /// 取走帧内合成统计(诊断)。
    #[must_use]
    pub fn take_frame_stats(&mut self) -> ComposeFrameStats {
        std::mem::replace(&mut self.frame_stats, ComposeFrameStats::default())
    }

    /// 丢弃一个层的合成分缓存(层删除后调用;保守清理由上限保护兜底)。
    pub fn forget_compose_cache(&mut self, layer: &LayerId) {
        if let Some(entry) = self.compose_cache.remove(layer) {
            self.cache_bytes = self.cache_bytes.saturating_sub(entry.bytes);
        }
        self.base_cache.retain(|(id, _), _| id != layer);
        self.base_cache_bytes = self.base_cache.values().map(|e| e.bytes).sum();
    }

    /// 显式开关基面缓存(测试 / 性能 A-B;默认由 `RenderTuning.text_base_cache` 决定)。
    pub fn set_base_cache_enabled(&mut self, on: bool) {
        self.base_cache_enabled = on;
    }

    /// 取文本基面 CPU 缓存(层 + 基面身份)。命中即免读回/免拷贝。
    pub fn cached_base(&mut self, layer: &LayerId, base_hash: u64) -> Option<Rc<Texture>> {
        if !self.base_cache_enabled {
            return None;
        }
        let key = (layer.clone(), base_hash);
        let entry = self.base_cache.get_mut(&key)?;
        self.cache_clock += 1;
        entry.last_use = self.cache_clock;
        self.frame_stats.base_cache_hits += 1;
        Some(Rc::clone(&entry.texture))
    }

    /// 存文本基面 CPU 缓存(按预算 LRU 淘汰)。
    pub fn store_base(&mut self, layer: &LayerId, base_hash: u64, texture: Rc<Texture>) {
        if !self.base_cache_enabled {
            return;
        }
        let bytes = texture.rgba.len() as u64;
        let key = (layer.clone(), base_hash);
        if let Some(old) = self.base_cache.remove(&key) {
            self.base_cache_bytes = self.base_cache_bytes.saturating_sub(old.bytes);
        }
        if bytes > BASE_CACHE_BUDGET_BYTES {
            return;
        }
        while self.base_cache_bytes + bytes > BASE_CACHE_BUDGET_BYTES
            || self.base_cache.len() >= BASE_CACHE_MAX_ENTRIES
        {
            let victim = self
                .base_cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_use)
                .map(|(key, _)| key.clone());
            let Some(victim) = victim else {
                break;
            };
            if let Some(old) = self.base_cache.remove(&victim) {
                self.base_cache_bytes = self.base_cache_bytes.saturating_sub(old.bytes);
            }
        }
        self.frame_stats.base_cache_stores += 1;
        self.cache_clock += 1;
        self.base_cache.insert(
            key,
            BaseCacheEntry {
                texture,
                last_use: self.cache_clock,
                bytes,
            },
        );
        self.base_cache_bytes += bytes;
    }
}

/// 一个已定位的字形绘制项(GPU 文本 pass 用):`x/y` 是目标像素左上角。
///
/// 同一字形按 `composite_offsets` 产生多个 placement,共享同一个
/// `Arc<GlyphImage>`(字形位图只上传一次)。
#[derive(Clone)]
pub struct GlyphPlacement {
    pub x: i32,
    pub y: i32,
    pub image: std::sync::Arc<yu_font::GlyphImage>,
    pub blend: bool,
}

/// [`TextComposer::compose_layer_cached`] 的输出。
#[derive(Clone)]
pub struct ComposedLayer {
    /// 合成结果(基图 + 已烘焙文本)。
    pub texture: Rc<Texture>,
    /// 内容身份(用于后端的文本上传缓存;命中路径零重算)。
    ///
    /// 整体重烤 = 整图像素哈希;增量 = 结构身份(见
    /// [`TextComposer::compose_layer_cached`] 的说明)。**不是**逐帧可比的
    /// 像素指纹,调用方不得用它做跨路径的像素相等判断。
    pub hash: u64,
    /// 本次增量新写入的像素矩形(`None` = 整体结果,后端应整张上传)。
    pub dirty: Option<TextRect>,
    /// 增量前的身份(后端据此确认现存 GPU 纹理就是被扩展的那一版)。
    pub prev_hash: Option<u64>,
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture::Texture;

    #[test]
    fn display_transform_maps_carrier_chars_and_rules() {
        let mut text = TextComposer::new();
        let map = yu_format::text::CharMap::from_pairs("abc", "甲乙丙").unwrap();
        text.set_transform(Some(std::sync::Arc::new(yu_format::text::TextTransform {
            rules: vec![
                yu_format::text::TextRule::ReplaceChars(map),
                yu_format::text::TextRule::ReplaceFull(vec![(
                    "甲乙丙".to_string(),
                    "映射成功".to_string(),
                )]),
            ],
        })));
        let bytes = yu_format::Codec::Cp932.encode("abc", b"t").unwrap();
        let (chars, invalid) = text.decode_display(yu_format::Codec::Cp932, &bytes);
        assert_eq!(invalid, 0);
        assert_eq!(chars.iter().collect::<String>(), "映射成功");
    }

    #[test]
    fn base_cache_hits_by_layer_and_hash_and_forgets() {
        let mut text = TextComposer::new();
        text.set_base_cache_enabled(true);
        let layer = LayerId::new(b"L".to_vec());
        let texture = Rc::new(Texture {
            width: 2,
            height: 1,
            rgba: vec![0; 8],
        });
        assert!(text.cached_base(&layer, 7).is_none());
        text.store_base(&layer, 7, Rc::clone(&texture));
        assert!(text.cached_base(&layer, 7).is_some());
        // 基面身份变化 ⇒ 不命中(必须重新取基面)。
        assert!(text.cached_base(&layer, 8).is_none());
        text.forget_compose_cache(&layer);
        assert!(text.cached_base(&layer, 7).is_none());
    }

    /// 布局缓存:揭示数推进只补画尾部,结果必须与整体重烤**逐字节一致**;
    /// 布局内容变化必须失效重烤(不能命中旧像素)。
    #[test]
    fn layout_cache_incremental_matches_full_rebake() {
        use yu_gfx::{TextFlagsSource, TextGlyph, TextStyle};

        fn layout_of(glyphs: &[(&[u8], i64)], visible: usize) -> TextLayoutFrame {
            let shown = glyphs.iter().take(visible).collect::<Vec<_>>();
            TextLayoutFrame {
                target: Some(LayerId::new(b"T".to_vec())),
                origin: (0, 0),
                style: TextStyle::default(),
                glyphs: shown
                    .iter()
                    .map(|(bytes, x)| TextGlyph {
                        bytes: (*bytes).to_vec().into(),
                        codec: Codec::Cp932,
                        full: true,
                        x: *x,
                        y: 0,
                        width: 20,
                        height: 20,
                        style: yu_gfx::TextGlyphStyle::default(),
                        draw_mode: 0,
                        bno: 1,
                    })
                    .collect(),
                line_height: 20,
                chars: shown.len(),
                flags_source: TextFlagsSource::TextFlag,
            }
        }

        let mut text = TextComposer::new();
        if !text.available() {
            println!("SKIP layout_cache_incremental_matches_full_rebake: no system font");
            return;
        }
        let layer = LayerId::new(b"T".to_vec());
        let base = Texture {
            width: 48,
            height: 24,
            rgba: vec![0; 48 * 24 * 4],
        };
        let base_rc = Rc::new(base.clone());
        let dims = (base.width, base.height);
        let full = layout_of(&[(b"\x82\xa0", 0), (b"\x82\xa2", 20)], 2);
        let compose = |text: &mut TextComposer, layout: &TextLayoutFrame| {
            text.compose_layer_cached_assets(
                &layer,
                1,
                42,
                dims,
                &[],
                Some(layout),
                &BTreeMap::new(),
                || Ok(Rc::clone(&base_rc)),
            )
            .expect("compose")
        };

        let (out, _stats) = compose(&mut text, &full);
        let full_pixels = out.expect("baked").texture.rgba.clone();

        // 前缀回退:字形列表变短不可逆,从基面重烤;像素不得等于全量结果。
        let one = layout_of(&[(b"\x82\xa0", 0), (b"\x82\xa2", 20)], 1);
        let (out, _) = compose(&mut text, &one);
        assert_ne!(
            out.expect("reveal 1").texture.rgba,
            full_pixels,
            "reveal=1 不得显示第二个字"
        );

        // 再推进到全量:只补画新露出的尾部,必须与首次整体重烤逐字节一致。
        let (out, stats) = compose(&mut text, &full);
        assert_eq!(
            out.expect("incremental").texture.rgba,
            full_pixels,
            "增量补画必须与整体重烤逐字节一致"
        );
        assert_eq!(stats.glyphs, 2);
        assert_eq!(stats.draws, full.chars);

        // 纯命中:同布局再合成一次,统计按缓存口径重放(计数不变)。
        let (out, stats) = compose(&mut text, &full);
        assert_eq!(out.expect("hit").texture.rgba, full_pixels);
        assert_eq!((stats.draws, stats.glyphs), (full.chars, 2));

        // 增量脏区:必须覆盖“上一状态 → 新状态”的全部差异像素;只把
        // 脏区拷进旧纹理,结果必须与整体结果逐字节一致(模拟 GPU 局部上传)。
        let (out, _) = compose(&mut text, &one);
        let reveal1 = out.expect("reveal 1 again").texture.rgba.clone();
        let (out, _) = compose(&mut text, &full);
        let inc = out.expect("incremental again");
        let rel = &inc.texture.rgba;
        let dirty = inc.dirty.expect("增量必须报告脏区");
        let mut bx0 = u32::MAX;
        let mut by0 = u32::MAX;
        let mut bx1 = 0u32;
        let mut by1 = 0u32;
        for y in 0..dims.1 {
            for x in 0..dims.0 {
                let i = ((y * dims.0 + x) * 4) as usize;
                if &rel[i..i + 4] != &reveal1[i..i + 4] {
                    bx0 = bx0.min(x);
                    by0 = by0.min(y);
                    bx1 = bx1.max(x + 1);
                    by1 = by1.max(y + 1);
                }
            }
        }
        assert!(bx1 > bx0 && by1 > by0, "两次布局必须有差异像素");
        assert!(
            dirty.x0 <= bx0 && dirty.y0 <= by0 && dirty.x1 >= bx1 && dirty.y1 >= by1,
            "脏区 {dirty:?} 未覆盖实际差异 ({bx0},{by0})..({bx1},{by1})"
        );
        let mut patched = reveal1;
        for y in dirty.y0..dirty.y1 {
            let row = (y * dims.0) as usize * 4;
            let src = &rel[row + dirty.x0 as usize * 4..row + dirty.x1 as usize * 4];
            let dst = &mut patched[row + dirty.x0 as usize * 4..row + dirty.x1 as usize * 4];
            dst.copy_from_slice(src);
        }
        assert_eq!(
            &patched, rel,
            "只应用脏区必须与整体结果逐字节一致(局部上传等价性)"
        );

        // 布局内容变化(第二个字移位)⇒ 代次失效,重烤结果与直接合成一致。
        let moved = layout_of(&[(b"\x82\xa0", 0), (b"\x82\xa2", 25)], 2);
        let (out, _) = compose(&mut text, &moved);
        let (reference, _) = text.compose_layer_layout_owned(base, &moved);
        assert_eq!(
            out.expect("moved").texture.rgba,
            reference.rgba,
            "内容变化必须重烤,且像素与直接合成一致"
        );
    }

    /// `CGACT[TEXT]` 逐字追加:增量必须报告脏区,且“只拷脏区”的局部上传
    /// 与整体重烤逐字节一致。
    #[test]
    fn draws_incremental_reports_dirty_rect_covering_changes() {
        use yu_gfx::TextStyle;

        let mut text = TextComposer::new();
        if !text.available() {
            println!("SKIP draws_incremental_reports_dirty_rect_covering_changes: no system font");
            return;
        }
        let layer = LayerId::new(b"T".to_vec());
        let base = Texture {
            width: 64,
            height: 24,
            rgba: vec![0; 64 * 24 * 4],
        };
        let base_rc = Rc::new(base.clone());
        let dims = (base.width, base.height);
        let draw = |x: i64| TextDraw {
            target: layer.clone(),
            bytes: b"\x82\xa0".to_vec(),
            codec: Codec::Cp932,
            x,
            y: 0,
            style: TextStyle::default(),
            // SET=1:推进剧情常用的 9 次偏移合成(描边/加粗)。
            set: 1,
            bno: None,
            image: None,
        };
        let d0 = draw(0);
        let d1 = draw(20);
        let compose = |text: &mut TextComposer, revision: u64, draws: &[&TextDraw]| {
            text.compose_layer_cached_assets(
                &layer,
                revision,
                7,
                dims,
                draws,
                None,
                &BTreeMap::new(),
                || Ok(Rc::clone(&base_rc)),
            )
            .expect("compose")
        };

        let (out, _) = compose(&mut text, 1, &[&d0]);
        let first = out.expect("baked");
        assert!(first.dirty.is_none(), "整体重烤不报告脏区");

        let (out, _) = compose(&mut text, 2, &[&d0, &d1]);
        let inc = out.expect("incremental");
        assert_eq!(inc.prev_hash, Some(first.hash), "增量必须携带上一状态身份");
        let dirty = inc.dirty.expect("增量必须报告脏区");
        let mut bx0 = u32::MAX;
        let mut by0 = u32::MAX;
        let mut bx1 = 0u32;
        let mut by1 = 0u32;
        for y in 0..dims.1 {
            for x in 0..dims.0 {
                let i = ((y * dims.0 + x) * 4) as usize;
                if &inc.texture.rgba[i..i + 4] != &first.texture.rgba[i..i + 4] {
                    bx0 = bx0.min(x);
                    by0 = by0.min(y);
                    bx1 = bx1.max(x + 1);
                    by1 = by1.max(y + 1);
                }
            }
        }
        assert!(bx1 > bx0 && by1 > by0, "追加字符必须产生差异像素");
        assert!(
            dirty.x0 <= bx0 && dirty.y0 <= by0 && dirty.x1 >= bx1 && dirty.y1 >= by1,
            "脏区 {dirty:?} 未覆盖实际差异 ({bx0},{by0})..({bx1},{by1})"
        );
        let mut patched = first.texture.rgba.clone();
        for y in dirty.y0..dirty.y1 {
            let row = (y * dims.0) as usize * 4;
            let src = &inc.texture.rgba[row + dirty.x0 as usize * 4..row + dirty.x1 as usize * 4];
            let dst = &mut patched[row + dirty.x0 as usize * 4..row + dirty.x1 as usize * 4];
            dst.copy_from_slice(src);
        }
        assert_eq!(
            &patched, &inc.texture.rgba,
            "只应用脏区必须与增量结果逐字节一致(局部上传等价性)"
        );
    }

    fn system_composer() -> Option<TextComposer> {
        match FontSource::load_system_fonts() {
            Ok(source) => Some(TextComposer::with_source(source)),
            Err(diag) => {
                println!("SKIP[text:host-font] {diag}");
                None
            }
        }
    }

    fn cp932(text: &str) -> Vec<u8> {
        yu_format::Codec::Cp932
            .encode(text, b"test font name")
            .expect("test font name encodes")
    }

    /// 宿主默认字体:引擎默认名/空名映射到它;显式其它 family 仍然生效;
    /// 切换默认字体必须清掉旧的 face 解析缓存。
    #[test]
    fn host_default_font_maps_engine_default_and_explicit_switch_wins() {
        let Some(mut text) = system_composer() else {
            return;
        };
        let (host, host_face, other, other_face, engine_names) = {
            let source = text.renderer.as_ref().expect("source").source();
            let catalog = source.catalog();
            let engine_names: Vec<String> = catalog
                .iter()
                .filter(|e| source.is_engine_default_family(&e.name))
                .map(|e| e.name.clone())
                .collect();
            let Some(host) = catalog
                .iter()
                .find(|e| !source.is_engine_default_family(&e.name))
                .map(|e| e.name.clone())
            else {
                println!("SKIP[text:host-font] no non-engine-default family installed");
                return;
            };
            let host_face = source
                .find_family_prefer(&host, yu_font::FaceOrigin::Embedded)
                .expect("catalog face resolves");
            let other = catalog
                .iter()
                .find(|e| e.name != host && !source.is_engine_default_family(&e.name))
                .map(|e| (e.name.clone(), e.face));
            (
                host,
                host_face,
                other.as_ref().map(|(name, _)| name.clone()),
                other.map(|(_, face)| face),
                engine_names,
            )
        };

        // 先按脚本原语义解析一次,确保缓存中有旧结果。
        let engine_key = FaceKey::Name(cp932("ＭＳ ゴシック"));
        let before = text.resolve_face(&engine_key).expect("engine default").0;
        text.set_default_font(Some(host.clone()));
        assert_eq!(text.default_font(), Some(host.as_str()));
        let after = text.resolve_face(&engine_key).expect("mapped default").0;
        assert_eq!(after, host_face, "引擎默认名必须映射到宿主默认字体");
        assert_ne!(before, after, "set_default_font 必须清掉旧的 face 缓存");

        // 空 NAME 同样是宿主默认。
        assert_eq!(
            text.resolve_face(&FaceKey::Name(Vec::new()))
                .expect("empty name")
                .0,
            host_face
        );
        // 注入清单第一项是宿主默认;`FONT[NO=0]` 必须落到同一个 face
        // (清单/NO 同序)。引擎默认条目已改名去重到这一项。
        assert_eq!(
            text.resolve_face(&FaceKey::No(0))
                .expect("host-default NO")
                .0,
            host_face
        );

        // 显式其它 family 不被默认字体短路(游戏内切换的语义基础)。
        if let (Some(other), Some(other_face)) = (other, other_face) {
            let key = FaceKey::Name(cp932(&other));
            assert_eq!(
                text.resolve_face(&key).expect("explicit family").0,
                other_face,
                "显式 family \"{other}\" 必须按原名解析"
            );
        }

        // 清单:宿主默认第一项,引擎默认条目改名后去重。
        let host_bytes = cp932(&host);
        let catalog = text.catalog_cp932();
        assert_eq!(catalog.first(), Some(&host_bytes));
        assert_eq!(
            catalog.iter().filter(|name| **name == host_bytes).count(),
            1,
            "宿主默认名只能出现一次"
        );
        // 引擎默认 family 的目录条目全部改名为宿主默认名:列表数据换成我们的。
        for name in engine_names {
            if name != host {
                assert!(
                    !catalog.contains(&cp932(&name)),
                    "引擎默认条目 {name:?} 应已改名"
                );
            }
        }
        assert_eq!(text.catalog_cp932(), catalog, "清单必须缓存且稳定");
        // 逐项对拍:FONT[NO=n] 必须与 FONTINFO 清单第 n 项同 face。
        let names = text.catalog_cp932();
        let faces = text.catalog_faces.clone().expect("catalog faces");
        assert_eq!(names.len(), faces.len());
        assert_eq!(faces[0], host_face);
        for (index, face) in faces.iter().enumerate() {
            assert_eq!(
                text.resolve_face(&FaceKey::No(index as i64))
                    .expect("catalog NO")
                    .0,
                *face,
                "清单第 {index} 项与 FONT[NO] 错位"
            );
        }
    }

    /// 未安装的宿主默认字体不能进 `FONTINFO` 清单/显示名(否则列表里
    /// 有一个选了也不生效的条目)。
    #[test]
    fn uninstalled_host_default_is_not_advertised() {
        let Some(mut text) = system_composer() else {
            return;
        };
        let name = "Definitely-Not-Installed-Font-12345";
        text.set_default_font(Some(name.to_string()));
        assert_eq!(text.default_font(), Some(name));
        assert!(text.host_default_cp932().is_none());
        assert!(
            !text
                .catalog_cp932()
                .iter()
                .any(|entry| entry == &cp932(name)),
            "未安装的宿主默认名不得出现在清单"
        );
    }
}

#[cfg(test)]
mod image_glyph_tests {
    use super::*;
    use yu_gfx::{LayerId, TextDraw, TextImage, TextStyle};

    fn image_draw(x: i64, y: i64, tint: Option<u32>) -> TextDraw {
        image_draw_with(x, y, tint, None)
    }

    fn image_draw_with(
        x: i64,
        y: i64,
        tint: Option<u32>,
        cell: Option<(u32, u32, u32, u32)>,
    ) -> TextDraw {
        TextDraw {
            target: LayerId::new(b"T".to_vec()),
            bytes: Vec::new(),
            codec: yu_format::Codec::Cp932,
            x,
            y,
            style: TextStyle::default(),
            set: 0,
            bno: None,
            image: Some(TextImage {
                asset: b"g".to_vec(),
                cell,
                width: 2,
                height: 2,
                tint,
            }),
        }
    }

    /// v555 抠格单元:`cell` 只采样字形页的指定子矩形,单元外像素不进
    /// 文本层(<v555-4> 正文 `COPY2` 30×30 单元取证)。
    #[test]
    fn image_glyph_cell_samples_subrect_only() {
        let mut composer = TextComposer::new();
        let base = Texture {
            width: 8,
            height: 8,
            rgba: vec![0; 8 * 8 * 4],
        };
        // 字形页 4×4:左上 2×2 全透明,右下 2×2 白色;cell 指向右下。
        let mut rgba = vec![0u8; 4 * 4 * 4];
        for y in 2..4 {
            for x in 2..4 {
                let i = (y * 4 + x) * 4;
                rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let sheet = Texture {
            width: 4,
            height: 4,
            rgba,
        };
        let mut assets = BTreeMap::new();
        assets.insert(b"g".to_vec(), Rc::new(sheet));
        let draw = image_draw_with(0, 0, None, Some((2, 2, 2, 2)));
        let (out, stats) = composer.compose_layer_assets(&base, &[draw], None, &assets);
        let out = out.expect("composed");
        // cell 内的白字落到 (0,0)-(1,1)。
        for y in 0..2 {
            for x in 0..2 {
                let i = (y * 8 + x) * 4;
                assert_eq!(&out.rgba[i..i + 4], &[255, 255, 255, 255], "cell 单元像素");
            }
        }
        // cell 外保持透明(2×2 单元,不扩大到整页 4×4)。
        let i = (2 * 8) * 4;
        assert_eq!(&out.rgba[i..i + 4], &[0, 0, 0, 0], "cell 外保持透明");
        assert_eq!(stats.glyphs, 1);
    }

    #[test]
    fn image_glyph_paints_and_tints() {
        let mut composer = TextComposer::new();
        let base = Texture {
            width: 8,
            height: 8,
            rgba: vec![0; 8 * 8 * 4],
        };
        let glyph = Texture {
            width: 2,
            height: 2,
            rgba: vec![255; 2 * 2 * 4],
        };
        let mut assets = BTreeMap::new();
        assets.insert(b"g".to_vec(), Rc::new(glyph));
        let (out, stats) = composer.compose_layer_assets(
            &base,
            &[image_draw(2, 2, Some(0x40_4040))],
            None,
            &assets,
        );
        let out = out.expect("composed");
        let px = &out.rgba[((2 * 8 + 2) * 4)..((2 * 8 + 2) * 4 + 4)];
        assert_eq!(px, [127, 127, 127, 255], "MEIDO 0x40 = 50%(整数除法)");
        assert_eq!(&out.rgba[0..4], [0, 0, 0, 0], "图像外保持透明");
        assert_eq!(stats.glyphs, 1);
        assert!(!stats.diags.iter().any(|d| d.contains("missing")));
    }

    #[test]
    fn mixed_layout_cache_preserves_image_prefix_across_replay() {
        let mut composer = TextComposer::new();
        let layer = LayerId::new(b"T".to_vec());
        let base = Rc::new(Texture {
            width: 8,
            height: 4,
            rgba: vec![0; 8 * 4 * 4],
        });
        // 自动布局目标已经存在但尚未提交字形,手动字形不得因此消失。
        let layout = TextLayoutFrame {
            target: Some(layer.clone()),
            origin: (4, 0),
            style: TextStyle::default(),
            glyphs: Vec::new(),
            line_height: 2,
            chars: 0,
            flags_source: yu_gfx::TextFlagsSource::TextFlag,
        };
        let images = BTreeMap::from([(
            b"g".to_vec(),
            Rc::new(Texture {
                width: 2,
                height: 2,
                rgba: [255, 255, 255, 128].repeat(4),
            }),
        )]);
        let head = image_draw(0, 0, None);
        let tail = image_draw(2, 0, Some(0x4080ff));
        let first = [&head][..].to_vec();
        let both = [&head, &tail];
        let (reference, _) =
            composer.compose_layer_refs_assets(&base, &both, Some(&layout), &images);
        let reference = reference.expect("uncached mixed surface");
        assert_eq!(reference.rgba[3], 128, "prefix fixture must have ink");
        for (rev, draws) in [(1, first.as_slice()), (2, both.as_slice()), (2, both.as_slice())] {
            let (actual, _) = composer
                .compose_layer_cached_assets(&layer, rev, 1, (8, 4), draws, Some(&layout), &images, || {
                    Ok(Rc::clone(&base))
                })
                .expect("mixed surface");
            let actual = actual.expect("baked");
            assert_eq!(actual.texture.rgba[3], 128, "prefix dropped or double-painted");
            if rev == 2 {
                assert_eq!(actual.texture.rgba, reference.rgba);
            }
        }
    }

    #[test]
    fn missing_image_is_not_cached_and_retries() {
        let mut composer = TextComposer::new();
        let base = Rc::new(Texture {
            width: 8,
            height: 8,
            rgba: vec![0; 8 * 8 * 4],
        });
        let layer = LayerId::new(b"T".to_vec());
        let draw = image_draw(2, 2, None);
        let draws = [&draw];

        // 首帧:资产未到 ⇒ 缺图诊断,不写合成缓存。
        let (out, stats) = composer
            .compose_layer_cached_assets(
                &layer,
                1,
                42,
                (8, 8),
                &draws,
                None,
                &BTreeMap::new(),
                || Ok(Rc::clone(&base)),
            )
            .expect("compose");
        assert!(out.is_some());
        assert_eq!(stats.missing, 1);
        assert!(composer.compose_cache.is_empty(), "缺图结果不得进缓存");

        // 资产晚到:下一帧必须重烤并画上,而不是命中缺图缓存。
        let mut assets = BTreeMap::new();
        assets.insert(
            b"g".to_vec(),
            Rc::new(Texture {
                width: 2,
                height: 2,
                rgba: vec![255; 2 * 2 * 4],
            }),
        );
        let (out, stats) = composer
            .compose_layer_cached_assets(
                &layer,
                1,
                42,
                (8, 8),
                &draws,
                None,
                &assets,
                || Ok(Rc::clone(&base)),
            )
            .expect("compose");
        assert_eq!(stats.glyphs, 1);
        let out = out.expect("composed");
        let px = &out.texture.rgba[((2 * 8 + 2) * 4)..((2 * 8 + 2) * 4 + 4)];
        assert_eq!(px, [255, 255, 255, 255]);
    }
}
