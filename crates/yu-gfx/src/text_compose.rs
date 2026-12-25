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
//!   (REA `FUN_00445421`/`FUN_004450c0`);本实现用 `yu-font` 的 FreeType 后端覆盖,
//!   不宣称与 GDI 字节级一致(DIV-FONT-002)。
//! - `DRAWMODE=0` 覆盖含透明像素,`1` 源合成(手册 `font/font.html`)。
//! - 基线 = 单元顶边 + 字体 ascent(近似 GDI 的 `lfHeight` 单元,DIV-GFX-056)。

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
use crate::text::{TextDraw, TextLayoutFrame};

use crate::tuning::RenderTuning;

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
}

impl TextPaintStats {
    fn note(&mut self, what: &str) {
        if !self.diags.iter().any(|d| d == what) {
            self.diags.push(what.to_string());
            self.diags.sort();
        }
    }

}

/// 字形光栅器工厂(编译期显式注入;禁止运行时后端 fallback)。
pub type RasterizerFactory =
    Box<dyn Fn() -> Box<dyn yu_font::GlyphRasterizer> + Send>;

/// 字形缓存统计(性能探针用;字段来自 `yu-font::FontRenderer` 缓存)。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub memory_bytes: u64,
}

/// 文本合成器:持有字体源/栅格器/字形缓存(懒加载系统字体)。
pub struct TextComposer {
    renderer: Option<FontRenderer>,
    /// 首次初始化失败原因(`None` = 尚未尝试)。
    failure: Option<String>,
    /// 字体身份 → face 解析缓存(`FxHashMap` + 本地可哈希请求键;旧实现
    /// 每帧每个绘制项都 `format!("{request:?}")` 再查 `BTreeMap<String>`)。
    faces: FxHashMap<FaceKey, Option<(yu_font::FaceId, FaceFallback)>>,
    /// 最近一次字体样式解析结果(同一 `FONT` 状态下逐字/逐帧大量绘制时
    /// 免 `FaceKey` 分配与字体哈希查找)。
    last_face: Option<(FaceKey, Option<(yu_font::FaceId, FaceFallback)>)>,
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
    /// 本实例的运行参数(基面缓存/文本 timing/字体 trace;宿主经
    /// `EngineOptions.tuning` 注入,不再读进程环境变量)。
    tuning: RenderTuning,
    /// 宿主提供的字体字节(跨平台注入口;空 = 只用系统枚举)。
    host_font_bytes: Vec<Vec<u8>>,
    /// 字形光栅器工厂(本机装配显式注入 FreeType 后端;无运行时 fallback)。
    rasterizer_factory: RasterizerFactory,
}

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
    /// 从 `NAME`/`NO` 三元状态构造请求键(`NAME` 优先)。
    fn from_parts(name: Option<&[u8]>, font_no: Option<i64>) -> Self {
        if let Some(name) = name {
            FaceKey::Name(name.to_vec())
        } else if let Some(no) = font_no {
            FaceKey::No(no)
        } else {
            FaceKey::Default
        }
    }

    /// 与 [`Self::from_parts`] 同口径,但直接比较样式字段,命中时零分配。
    fn matches_parts(&self, name: Option<&[u8]>, font_no: Option<i64>) -> bool {
        match self {
            FaceKey::Name(bytes) => name == Some(bytes.as_slice()),
            FaceKey::No(no) => name.is_none() && font_no == Some(*no),
            FaceKey::Default => name.is_none() && font_no.is_none(),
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

/// `YU_TEXT_TRACE=1`:逐条打印 `paint_one` 的样式/落点(运行时取证)。
fn text_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YU_TEXT_TRACE").is_some())
}

impl TextComposer {
    /// 懒加载:首次绘制时才枚举系统字体(标题/无文本帧零成本)。
    ///
    /// `factory` 是宿主/装配层显式注入的字形光栅后端工厂(例如
    /// `yu-font-freetype` 的 `FreeTypeRasterizer`);核心不内置任何默认后端,
    /// 也不做运行时后端 fallback。
    #[must_use]
    pub fn new(factory: RasterizerFactory) -> Self {
        Self::with_tuning(RenderTuning::default(), factory)
    }

    /// 用宿主给定的运行参数构造(引擎走这条;示例/测试可用 [`Self::new`])。
    #[must_use]
    pub fn with_tuning(tuning: RenderTuning, factory: RasterizerFactory) -> Self {
        Self {
            renderer: None,
            failure: None,
            faces: FxHashMap::default(),
            last_face: None,
            ascent_cache: FxHashMap::default(),
            decode_cache: FxHashMap::default(),
            load_ms: None,
            source_summary: None,
            force_font: None,
            default_font: None,
            catalog_cache: None,
            catalog_faces: None,
            tunnel: None,
            transform: None,
            tuning,
            host_font_bytes: Vec::new(),
            rasterizer_factory: factory,
        }
    }

    /// 用调用方提供的字体源构造(测试/自带字体)。
    #[must_use]
    pub fn with_source(source: FontSource, factory: RasterizerFactory) -> Self {
        Self::with_source_and_tuning(source, RenderTuning::default(), factory)
    }

    /// 用调用方提供的字体源 + 运行参数构造。
    #[must_use]
    pub fn with_source_and_tuning(
        source: FontSource,
        tuning: RenderTuning,
        factory: RasterizerFactory,
    ) -> Self {
        let mut renderer = FontRenderer::new(source, CacheLimits::default(), factory());
        renderer.set_trace(tuning.font_trace);
        renderer.set_fallback(tuning.font_fallback);
        Self {
            renderer: Some(renderer),
            failure: None,
            faces: FxHashMap::default(),
            last_face: None,
            ascent_cache: FxHashMap::default(),
            decode_cache: FxHashMap::default(),
            load_ms: None,
            source_summary: None,
            force_font: None,
            default_font: None,
            catalog_cache: None,
            catalog_faces: None,
            tunnel: None,
            transform: None,
            tuning,
            host_font_bytes: Vec::new(),
            rasterizer_factory: factory,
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

    /// 字形缓存命中/未命中/条目/内存统计(未初始化字体源时 `None`)。
    #[must_use]
    pub fn glyph_cache_stats(&self) -> Option<TextCacheStats> {
        let stats = self.renderer.as_ref()?.cache_stats();
        Some(TextCacheStats {
            hits: stats.hits,
            misses: stats.misses,
            entries: stats.entries,
            memory_bytes: stats.memory_bytes,
        })
    }

    /// 强制所有 `FONT` 请求解析到这个 family(诊断/换字体用)。
    ///
    /// 传 `None` 恢复脚本原语义。已有解析缓存会被清空 —— 否则同一 `FONT`
    /// 请求还命中旧 face,看上去像没生效。family 查不到时不用引擎回退表
    /// 兜底,解析失败并通过 `text.font_missing` 显式暴露。
    /// 更新缺字回退开关(补丁字体/翻译路线在启动后确定时同步)。
    pub fn set_font_fallback(&mut self, on: bool) {
        if self.tuning.font_fallback == on {
            return;
        }
        self.tuning.font_fallback = on;
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_fallback(on);
        }
    }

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

    /// 字体身份变化后的缓存失效。
    ///
    /// `catalog` = 默认字体名参与 `FONTINFO` 清单重建;强制家族不改变
    /// 清单,故 `set_force_font` 不必清它。
    fn invalidate_font_caches(&mut self, catalog: bool) {
        self.faces.clear();
        self.last_face = None;
        self.ascent_cache.clear();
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
        self.decode_cache.clear();
    }

    /// 注入显示文本变换(UIF 字符替换/整串规则);`None` = 关闭。
    ///
    /// 变换改变“字符 → 字形”,已合成/基面/解码缓存必须整体作废。
    pub fn set_transform(&mut self, transform: Option<Arc<TextTransform>>) {
        if self.transform == transform {
            return;
        }
        self.transform = transform;
        self.decode_cache.clear();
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
                let mut renderer = FontRenderer::new(source, CacheLimits::default(), (self.rasterizer_factory)());
                renderer.set_trace(self.tuning.font_trace);
                renderer.set_fallback(self.tuning.font_fallback);
                self.renderer = Some(renderer);
                self.failure = None;
                // 字体身份变了,已解析的字体缓存全部失效。
                self.faces.clear();
                self.last_face = None;
                self.ascent_cache.clear();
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
                let mut renderer = FontRenderer::new(source, CacheLimits::default(), (self.rasterizer_factory)());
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

    /// 针对当前绘制样式解析字体 face(最近一次结果直接复用,零分配命中)。
    fn resolve_style_face_parts(
        &mut self,
        name: Option<&[u8]>,
        font_no: Option<i64>,
    ) -> Option<(yu_font::FaceId, FaceFallback)> {
        if let Some((key, hit)) = &self.last_face {
            if key.matches_parts(name, font_no) {
                return hit.clone();
            }
        }
        let key = FaceKey::from_parts(name, font_no);
        let hit = self.resolve_face(&key);
        self.last_face = Some((key, hit.clone()));
        hit
    }

    /// gfx 字体样式字段 → `yu-font` 样式(带 face 解析)。
    ///
    /// 返回值第三项 = 是否走了 `BNO` 的“默认字体”回退(DIV-FONT-007
    /// 未取证);调用方据此发一次性报告,不静默回退。
    #[allow(clippy::too_many_arguments)]
    fn font_style_parts(
        &mut self,
        name: Option<&[u8]>,
        font_no: Option<i64>,
        color: u32,
        color2: Option<u32>,
        size_x: i64,
        size_y: i64,
        bold: bool,
        antialias: bool,
        gradation: i64,
        rotation: i64,
        draw_mode: i64,
    ) -> Option<(FontStyle, u16, FaceFallback)> {
        let (face, fallback) = self.resolve_style_face_parts(name, font_no)?;
        // SX/SY=0 → 20:引擎默认样式(`FUN_00464fac`;见
        // `docs/font-contract.md` §3.3“引擎默认 SX=SY=20”)。
        let sx = size_x.clamp(0, 0x100) as u16;
        let sy = size_y.clamp(0, 0x100) as u16;
        let sx = if sx == 0 { 20 } else { sx };
        let sy = if sy == 0 { 20 } else { sy };
        let mut s = FontStyle::engine_default(face);
        s.sx = sx;
        s.sy = sy;
        s.bold = bold;
        s.aa = if antialias {
            AaMode::Grayscale
        } else {
            AaMode::None
        };
        s.color = Rgb::from_rgb_u32(color & 0x00FF_FFFF);
        // COLOR2 缺省回退 COLOR:引擎样式字段默认 `0xffffff`
        // (`docs/font-provenance.md`:COLOR2 槽 `+0x2c`,初值 `0x5d1708`,
        // 默认 `0xffffff`);脚本未给 COLOR2 时按单色绘制。该“未给”分支
        // 本身无单独手册例,保留回退并在审计表挂账。
        s.color2 = Rgb::from_rgb_u32(color2.unwrap_or(color) & 0x00FF_FFFF);
        s.gradation =
            Gradation::from_script(gradation).unwrap_or(Gradation::Direction { octant: 1 });
        s.rotation = Rotation::from_script(rotation).unwrap_or(Rotation::None);
        s.draw_mode = if draw_mode != 0 {
            DrawMode::Blend
        } else {
            DrawMode::Replace
        };
        Some((s, sy, fallback))
    }

    /// gfx 字体快照 → `yu-font` 样式(带 face 解析)。
    fn font_style(
        &mut self,
        style: &yu_gfx::TextStyle,
    ) -> Option<(FontStyle, u16, FaceFallback)> {
        self.font_style_parts(
            style.name.as_deref(),
            style.font_no,
            style.color,
            style.color2,
            style.size_x,
            style.size_y,
            style.bold,
            style.antialias,
            style.gradation,
            style.rotation,
            style.draw_mode,
        )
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
                    }
                    if let Some(td) = td {
                        dbg_draw_ns += td.elapsed().as_nanos();
                    }
                    let step = ((image.advance as f32) / 256.0).round() as i32;
                    pen_x += step.max(0);
                    stats.glyphs += 1;
                }
                Err(diag) => {
                    stats.missing += 1;
                    stats.note(&format!("text.glyph_missing: {}", diag.code));
                }
            }
        }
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

    /// 按 `CGACT[TEXT]` 绘制项在 RGBA8 缓冲上合成(原地)。
    pub fn paint_draws(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        draws: &[TextDraw],
    ) -> TextPaintStats {
        let mut stats = TextPaintStats::default();
        if w == 0 || h == 0 || dst.len() < (w as usize) * (h as usize) * 4 {
            return stats;
        }
        for draw in draws {
            self.paint_one(dst, w, h, draw, &mut stats);
        }
        stats
    }

    /// 同 [`Self::paint_draws`],但借用绘制项(增量烘焙免深拷贝)。
    pub fn paint_draw_refs(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        draws: &[&TextDraw],
    ) -> TextPaintStats {
        let mut stats = TextPaintStats::default();
        if w == 0 || h == 0 || dst.len() < (w as usize) * (h as usize) * 4 {
            return stats;
        }
        for draw in draws {
            self.paint_one(dst, w, h, draw, &mut stats);
        }
        stats
    }

    /// 绘制单个自动文本字形(自动文本逐字路径)。
    ///
    /// 与构造只含一个 `TextGlyph` 的 [`TextLayoutFrame`] 再调 `paint_layout`
    /// 完全同语义;直接复用单字形参数,省掉 `TextLayoutFrame`/`TextGlyph`/
    /// `TextStyle` 的克隆与若干临时 Vec 分配。
    pub fn paint_glyph(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        glyph: &crate::TextGlyph,
        base_style: &yu_gfx::TextStyle,
    ) -> TextPaintStats {
        self.paint_glyph_rotation(dst, w, h, glyph, base_style.rotation)
    }

    /// 同 [`Self::paint_glyph`],只带绘制时刻 `FONT` 状态中被字形快照保留的
    /// `rotation`,省掉逐字形克隆整份 `TextStyle`。
    pub(crate) fn paint_glyph_rotation(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        glyph: &crate::TextGlyph,
        rotation: i64,
    ) -> TextPaintStats {
        let mut stats = TextPaintStats::default();
        if w == 0 || h == 0 || dst.len() < (w as usize) * (h as usize) * 4 {
            return stats;
        }
        if !self.ensure() {
            if let Some(why) = self.failure.clone() {
                stats.note(&format!("text.font_unavailable: {why}"));
            }
            return stats;
        }
        if let Some(ms) = self.load_ms.take() {
            stats.note(&format!("text.font_init: {ms}ms"));
        }
        let width = glyph.width.max(0) as u16;
        let height = glyph.height.max(0) as u16;
        // 与单字形 `TextLayoutFrame` 同口径:字形快照覆盖字体身份/字号/颜色,
        // 只有 `rotation` 等未覆盖字段沿用绘制时刻的 FONT 状态。
        let Some((font_style, sy, fallback)) = self.font_style_parts(
            glyph.font_name.as_deref(),
            glyph.font_no,
            glyph.style.fg & 0x00FF_FFFF,
            Some(glyph.style.bg & 0x00FF_FFFF),
            i64::from(width),
            i64::from(height),
            glyph.style.bold,
            glyph.style.antialias,
            i64::from(glyph.style.gradation),
            rotation,
            i64::from(glyph.draw_mode),
        ) else {
            stats.note("text.font_missing");
            return stats;
        };
        match &fallback {
            FaceFallback::None => {}
            FaceFallback::Name(bytes) => stats.note(&format!(
                "text.font.name_fallback: {}",
                String::from_utf8_lossy(bytes)
            )),
        }
        let Some(ascent) = self.ascent_px(font_style.face, sy) else {
            stats.note("text.metrics_unavailable");
            return stats;
        };
        if let Some(ch) = self.decode_display_char(glyph.codec, &glyph.bytes) {
            let blended = font_style.draw_mode == DrawMode::Blend;
            let renderer = self.renderer.as_mut().expect("ensured above");
            match renderer.render_glyph(ch, &font_style, StylePolicy::Reference) {
                Ok(image) => {
                    let gx = glyph.x as i32 + image.left;
                    let gy = glyph.y as i32 + ascent + image.top;
                    image.draw_onto(dst, w, h, gx, gy, blended);
                    stats.glyphs += 1;
                }
                Err(diag) => {
                    stats.missing += 1;
                    stats.note(&format!("text.glyph_missing: {}", diag.code));
                }
            }
        } else {
            stats.missing += 1;
            stats.note("text.decode_invalid");
        }
        stats.draws = 1;
        if text_trace() {
            log::warn!(
                target: "yu-render",
                "[layouttrace] chars=1 drawn={} missing={}",
                stats.glyphs, stats.missing
            );
            log::warn!(
                target: "yu-render",
                "[glyphtrace] i=0 bytes={:?} x={} y={} fg={:06X} bg={:06X} grad={} sx={} sy={} aa={} bold={} mode={}",
                String::from_utf8_lossy(&glyph.bytes),
                glyph.x,
                glyph.y,
                glyph.style.fg & 0x00FF_FFFF,
                glyph.style.bg & 0x00FF_FFFF,
                glyph.style.gradation,
                glyph.width,
                glyph.height,
                glyph.style.antialias,
                glyph.style.bold,
                glyph.draw_mode
            );
        }
        stats
    }

    /// 按 `gfx` 已排版的 `_TEXT_FLAG` 单元在 RGBA8 缓冲上合成(原地)。
    pub fn paint_layout(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        layout: &TextLayoutFrame,
    ) -> TextPaintStats {
        let mut stats = TextPaintStats::default();
        if w == 0 || h == 0 || dst.len() < (w as usize) * (h as usize) * 4 {
            return stats;
        }
        if !self.ensure() {
            if let Some(why) = self.failure.clone() {
                stats.note(&format!("text.font_unavailable: {why}"));
            }
            return stats;
        }
        if let Some(ms) = self.load_ms.take() {
            stats.note(&format!("text.font_init: {ms}ms"));
        }
        let base_style = &layout.style;
        // 预解析每个字形所需的字体样式:行内 `FONT` 变化时 `SX/SY/AA/BOLD`
        // 逐字不同;`FaceKey` 只按字体身份解析,按样式字段缓存唯一槽。
        // 字体名直接借用布局字形,不复制字节。
        let mut style_slots: Vec<usize> = Vec::with_capacity(layout.glyphs.len());
        let mut style_cache: Vec<(
            Option<&[u8]>,
            Option<i64>,
            u16,
            u16,
            bool,
            bool,
            FontStyle,
            i32,
        )> = Vec::new();
        let mut fallback_noted = false;
        for glyph in &layout.glyphs {
            let width = glyph.width.max(0) as u16;
            let height = glyph.height.max(0) as u16;
            if let Some(idx) = style_cache.iter().position(
                |(font_name, font_no, w, h, aa, bold, _, _)| {
                    *w == width
                        && *h == height
                        && *aa == glyph.style.antialias
                        && *bold == glyph.style.bold
                        && *font_no == glyph.font_no
                        && *font_name == glyph.font_name.as_deref()
                },
            ) {
                style_slots.push(idx);
                continue;
            }
            // 字体身份逐字快照:页内换字体只影响之后提交的字形。
            let Some((font_style, sy, fallback)) = self.font_style_parts(
                glyph.font_name.as_deref(),
                glyph.font_no,
                glyph.style.fg & 0x00FF_FFFF,
                Some(glyph.style.bg & 0x00FF_FFFF),
                i64::from(width),
                i64::from(height),
                glyph.style.bold,
                glyph.style.antialias,
                i64::from(glyph.style.gradation),
                base_style.rotation,
                i64::from(glyph.draw_mode),
            ) else {
                stats.note("text.font_missing");
                return stats;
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
                return stats;
            };
            style_cache.push((
                glyph.font_name.as_deref(),
                glyph.font_no,
                width,
                height,
                glyph.style.antialias,
                glyph.style.bold,
                font_style,
                ascent,
            ));
            style_slots.push(style_cache.len() - 1);
        }
        for (glyph, slot) in layout.glyphs.iter().zip(style_slots) {
            let (_, _, _, _, _, _, base_font_style, ascent) = &style_cache[slot];
            let mut font_style = *base_font_style;
            let ascent = *ascent;
            let Some(ch) = self.decode_display_char(glyph.codec, &glyph.bytes) else {
                stats.missing += 1;
                stats.note("text.decode_invalid");
                continue;
            };
            // 颜色/渐变/合成模式是逐字符快照(官方 `+0x4c/+0x50/+0x5c`,
            // 以及绘制时刻的 `+0x33` DRAWMODE);样式槽只缓存字体度量。
            font_style.color = Rgb::from_rgb_u32(glyph.style.fg & 0x00FF_FFFF);
            font_style.color2 = Rgb::from_rgb_u32(glyph.style.bg & 0x00FF_FFFF);
            font_style.gradation = Gradation::from_script(i64::from(glyph.style.gradation))
                .unwrap_or(Gradation::Direction { octant: 1 });
            font_style.draw_mode = if glyph.draw_mode != 0 {
                DrawMode::Blend
            } else {
                DrawMode::Replace
            };
            let blended = font_style.draw_mode == DrawMode::Blend;
            let renderer = self.renderer.as_mut().expect("ensured above");
            match renderer.render_glyph(ch, &font_style, StylePolicy::Reference) {
                Ok(image) => {
                    let gx = glyph.x as i32 + image.left;
                    let gy = glyph.y as i32 + ascent + image.top;
                    image.draw_onto(dst, w, h, gx, gy, blended);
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
            log::warn!(
                target: "yu-render",
                "[layouttrace] chars={} drawn={} missing={}",
                layout.chars, stats.glyphs, stats.missing,
            );
            for (i, g) in layout.glyphs.iter().enumerate() {
                log::warn!(
                    target: "yu-render",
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
        stats
    }

}

#[cfg(test)]
fn test_rasterizer_factory() -> RasterizerFactory {
    Box::new(|| Box::new(yu_font_freetype::FreeTypeRasterizer::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_transform_maps_carrier_chars_and_rules() {
        let mut text = TextComposer::new(test_rasterizer_factory());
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

    /// B2 共享 `TextComposer` 的配置入口:fallback/tunnel/transform 都改写
    /// 唯一实例(并让解码缓存失效);引擎与渲染器/会话共享句柄时同源。
    #[test]
    fn fallback_tunnel_transform_config_stays_on_unique_composer() {
        let mut text = TextComposer::new(test_rasterizer_factory());
        text.set_font_fallback(true);
        assert!(text.tuning.font_fallback);
        if text.warm() {
            assert!(
                text.renderer.as_ref().expect("renderer").fallback(),
                "warm 后切换 fallback 必须作用到已建 renderer"
            );
            text.set_font_fallback(false);
            assert!(!text.renderer.as_ref().expect("renderer").fallback());
        } else {
            println!("SKIP[text:no-system-font] renderer 不可用,仅验证 tuning 标志");
        }
        text.set_font_fallback(true);

        let bytes = [0xF0u8, 0x40];
        let _ = text.decode_display_cached(yu_format::Codec::Cp932, &bytes);
        assert!(!text.decode_cache.is_empty(), "解码缓存应先有内容");
        let tunnel = TunnelTable::from_pairs([([0xF0, 0x40], '甲')]).expect("tunnel");
        text.set_tunnel(Some(tunnel));
        assert!(text.tunnel.is_some());
        assert!(
            text.decode_cache.is_empty(),
            "set_tunnel 必须清空解码缓存"
        );
        let (chars, _) = text.decode_display(yu_format::Codec::Cp932, &bytes);
        assert_eq!(chars, vec!['甲']);

        let _ = text.decode_display_cached(yu_format::Codec::Cp932, &bytes);
        assert!(!text.decode_cache.is_empty());
        let transform = std::sync::Arc::new(yu_format::text::TextTransform {
            rules: vec![yu_format::text::TextRule::ReplaceChars(
                yu_format::text::CharMap::from_pairs("甲", "乙").unwrap(),
            )],
        });
        text.set_transform(Some(transform));
        assert!(text.transform.is_some());
        assert!(
            text.decode_cache.is_empty(),
            "set_transform 必须清空解码缓存"
        );
        let (chars, _) = text.decode_display(yu_format::Codec::Cp932, &bytes);
        assert_eq!(chars, vec!['乙']);
        text.set_tunnel(None);
        text.set_transform(None);
        let (chars, _) = text.decode_display(yu_format::Codec::Cp932, &bytes);
        assert_ne!(chars, vec!['甲'], "恢复默认后隧道/变换都不再生效");
    }

    fn system_composer() -> Option<TextComposer> {
        match FontSource::load_system_fonts() {
            Ok(source) => Some(TextComposer::with_source(source, test_rasterizer_factory())),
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

    #[test]
    fn paint_glyph_matches_single_glyph_layout() {
        let Some(mut text) = system_composer() else {
            return;
        };
        // 基样式的这些字段必须被字形快照覆盖;`rotation` 不被字形覆盖,
        // 走单字形直绘时仍要沿用基样式。
        let style = crate::TextStyle {
            name: Some(cp932("base ignored family")),
            font_no: Some(999),
            color: 0x00112233,
            color2: Some(0x00445566),
            size_x: 40,
            size_y: 12,
            bold: true,
            antialias: false,
            draw_mode: 0,
            gradation: 4,
            rotation: 2,
            line_spacing: Some(7),
            ..Default::default()
        };
        let glyph = crate::TextGlyph {
            bytes: smallvec::SmallVec::from_slice(b"A"),
            codec: Codec::Cp932,
            full: false,
            x: 3,
            y: 5,
            width: 24,
            height: 24,
            style: crate::text::TextGlyphStyle {
                fg: 0x00123456,
                bg: 0x00654321,
                antialias: true,
                gradation: 3,
                bold: false,
            },
            draw_mode: 1,
            bno: 0,
            font_name: None,
            font_no: None,
        };
        let layout = TextLayoutFrame {
            target: crate::LayerId::new(b"T".to_vec()),
            style: style.clone(),
            glyphs: vec![glyph.clone()],
            line_height: 24,
            chars: 1,
            flags_source: crate::TextFlagsSource::TextFlag,
        };
        let mut layout_pixels = vec![0x40u8; 64 * 64 * 4];
        let mut glyph_pixels = layout_pixels.clone();
        let layout_stats = text.paint_layout(&mut layout_pixels, 64, 64, &layout);
        let glyph_stats = text.paint_glyph(&mut glyph_pixels, 64, 64, &glyph, &style);
        assert_eq!(layout_stats, glyph_stats);
        assert_eq!(layout_pixels, glyph_pixels);
    }

    #[test]
    fn paint_layout_applies_per_glyph_color_gradation_and_draw_mode() {
        let Some(mut text) = system_composer() else {
            return;
        };
        let style = crate::TextStyle {
            size_x: 24,
            size_y: 24,
            ..Default::default()
        };
        let glyph = |x: i64, fg: u32, bg: u32, gradation: u8, draw_mode: u8| {
            crate::TextGlyph {
                bytes: smallvec::SmallVec::from_slice(b"A"),
                codec: Codec::Cp932,
                full: false,
                x,
                y: 4,
                width: 24,
                height: 24,
                style: crate::text::TextGlyphStyle {
                    fg,
                    bg,
                    antialias: true,
                    gradation,
                    bold: false,
                },
                draw_mode,
                bno: 0,
                font_name: None,
                font_no: None,
            }
        };
        // 同一字体度量槽(同宽高/AA/BOLD/字体)但逐字符颜色、渐变与
        // DRAWMODE 不同;第二次叠在同一位置,Replace/Blend 像素必不同。
        let first = glyph(3, 0x00FF0000, 0x00FFFF00, 0, 0);
        let second = glyph(3, 0x000000FF, 0x0000FF00, 4, 1);
        let layout = TextLayoutFrame {
            target: crate::LayerId::new(b"T".to_vec()),
            style: style.clone(),
            glyphs: vec![first.clone(), second.clone()],
            line_height: 24,
            chars: 2,
            flags_source: crate::TextFlagsSource::TextFlag,
        };
        let mut layout_pixels = vec![0x40u8; 64 * 64 * 4];
        let mut direct_pixels = layout_pixels.clone();
        let layout_stats = text.paint_layout(&mut layout_pixels, 64, 64, &layout);
        let rotation = style.rotation;
        let _ = text.paint_glyph_rotation(&mut direct_pixels, 64, 64, &first, rotation);
        let _ = text.paint_glyph_rotation(&mut direct_pixels, 64, 64, &second, rotation);
        assert_eq!(layout_stats.draws, 2);
        assert_eq!(layout_stats.glyphs, 2);
        assert_eq!(layout_pixels, direct_pixels);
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
