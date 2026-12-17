//! `GfxState`:消费 `yu_rt::VmEvent`,维护图层树,产出 [`CompositorFrame`]。
//!
//! # 已实现的命令(ERIS 首屏实测覆盖)
//!
//! | 命令 | 首屏次数(frame 0) | 处理 |
//! |---|---:|---|
//! | `CG` | 30,668 | ID/IDNO/E/A/X/Y/Z/SX/SY/FILE/MODE + 原始参数留档 |
//! | `CGACT` | 280 | `COPY2`/`SWAP` 状态、`RECTPAINT*` 记为图像操作 |
//! | `CGEND` | 1,183 | 删层/删组(递归) |
//! | `FONT` | 3 | 字体属性快照 |
//! | `CGINFO`/`FONTINFO` | 606/1 | 只读查询,归 VM;gfx 只挂号 |
//!
//! `CG` 的仿射/滤镜参数(`FX/FBX/FRX/...`)按引擎 `+0x1b0..+0x214`
//! 逐项落到 [`crate::layer::Affine`](绑定见该结构文档);没有消费方的
//! 非视觉参数(`LINT/TSX/...`)原样进入 [`Layer::extra`],不静默丢。
//!
//! # 错误容错
//!
//! 引擎绘制函数失败会中止本帧(旧线 01 §5),但**状态更新失败**在脚本侧是
//! 可恢复的(手册 `cg/cg.html` 例 4 只声明“图层不存在 = 错误”)。本状态机
//! 对单条命令失败采用 `Recoverable` 诊断 + 跳过该命令,不终止整帧;依赖
//! 未取证语义的图层用 `LayerStatus::Unimplemented` 标记,由后端跳过。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rustc_hash::FxHashMap;
use std::hash::{Hash, Hasher};

use yu_format::text::DisplayConfig;
use yu_format::Codec;
use yu_log::Diag;
use yu_rt::event::{ArgValue, Domain, VmEvent};
use yu_rt::tables::TableSet;
use yu_rt::value::Value;

use crate::error;
use crate::frame::{
    probe_order_from_codes, probe_order_from_codes_v500, Clear, ColorSpace, CompositorFrame,
    TextureFilter, Viewport, WindowState,
};
use crate::layer::{
    BlendConfidence, BlendMode, CopyId, EngineValue, ImageFormat, Layer, LayerId, LayerKind,
    LayerStatus, MovieInfo, MovieOverlay, MovieState, SizeU32, TextureRef, Transition,
};
use crate::op::{
    CopyKind, CopyOp, CopyRegion, CopySource, CopyTiming, ImageAction, ImageOp, ImageTargetBase,
    Op, OpStatus,
};
use crate::pass::{Pass, PassTarget};
use crate::path;
use crate::table::ParamTable;
use crate::text::{
    TextDraw, TextDrawKey, TextFlagsSource, TextGlyph, TextGlyphStyle, TextLayoutFrame, TextRun,
    TextStyle, MAX_TEXT_DRAWS_PER_LAYER,
};
use crate::transition::{MaskTransform, TransitionDraw};

/// 已解析参数(名字/值都取自 `self.params`,先复制出来以释放不可变借用)。
struct OwnedArg {
    /// 参数名取自 [`ParamTable::names_for`] 的预生成表(只 bump 引用计数)。
    name: Option<std::rc::Rc<str>>,
    slot: u8,
    value: Value,
}

/// 图形域配置(视口/清屏/过滤/扩展名顺序/主窗口图层组)。
#[derive(Clone, Debug)]
pub struct GfxConfig {
    pub viewport: Viewport,
    pub clear: Clear,
    pub filter: TextureFilter,
    /// 资产扩展名探测序。
    ///
    /// **A5**:不设内置默认值。`GfxState::from_tables` 从工程 `yscfg` 装载;
    /// `yscfg` 为空且这里也为空时**拒绝构造**(`gfx.config.probe_order_missing`)。
    /// 宿主若确有独立证据,可显式填本字段(显式注入不是兜底)。
    pub image_probe_order: Vec<ImageFormat>,
    /// 引擎 `@_DXMODE` 的宿主注入值(0 = 固定管线)。见
    /// [`crate::CompositorFrame::dx_mode`] 的范围说明。
    pub dx_mode: u32,
    /// 主窗口(`WINDOW[NO=0]`)显示的图层组。手册 `window/window.html`:
    /// 「NO=0 がメインウィンドウ、１～３がサブウィンドウ」「CGID=表示対象の
    /// レイヤセット」。默认 `:/W0`。
    pub main_layer_set: LayerId,
    /// 显示层 codec(逐脚本/逐载荷/隧道)。原版默认 CP932。
    pub display: DisplayConfig,
    /// CG 差分计时(`RenderTuning.cg_timing`;默认关)。
    ///
    /// 由引擎装配从宿主参数写入;gfx 不再读环境变量。
    pub cg_timing: bool,
    /// 按钮号查询策略:启用 `CGINFO[LINT/LINT2]` 的字段回读。
    /// 引擎只对精确 555 置位;旧版默认 false,保持原先的未取证报错路径。
    pub button_number_info: bool,
    /// 主窗口(`WINDOW[NO=0]`)的初始 CAPTION 字节(当前显示 codec)。
    ///
    /// 官方 `WINDOWINFO[CAPTION=1 LET=$es.WindowCaption1]` 读的是引擎
    /// 已创建的窗口标题;`es_First.yst:133` 在启动期把它写进
    /// `$es.WindowCaption1`,后续存档 DNO=9 原样落盘。宿主应注入
    /// yscfg 标题(见 `Identity::display_title`),缺省空串。
    pub window_caption: Vec<u8>,
}

impl GfxConfig {
    pub fn new(viewport: Viewport) -> Self {
        Self {
            viewport,
            clear: Clear::default_black(),
            filter: TextureFilter::unknown(),
            // A5:未装载前为空;`from_tables` 负责从 `yscfg` 填充并校验。
            image_probe_order: Vec::new(),
            dx_mode: 0,
            main_layer_set: LayerId::new(b":/W0".to_vec()),
            display: DisplayConfig::default(),
            cg_timing: false,
            button_number_info: false,
            window_caption: Vec::new(),
        }
    }

    /// 注入显示层 codec 配置(链式构造)。
    pub fn with_display(mut self, display: DisplayConfig) -> Self {
        self.display = display;
        self
    }

    /// 注入主窗口初始 CAPTION(当前显示 codec 的字节)。
    pub fn with_window_caption(mut self, caption: Vec<u8>) -> Self {
        self.window_caption = caption;
        self
    }

    /// 宿主显式注入资产探测序(链式构造)。
    ///
    /// 只用于工程 `yscfg` **没有**该字段的旧布局(如 0.255 的短头):
    /// `GfxState::from_tables` 仍按 A5 拒绝"无 yscfg 字段且无宿主注入";
    /// 本方法让宿主把自身已声明的默认序显式交进来,不是内核内置兜底。
    pub fn with_image_probe_order(mut self, order: Vec<ImageFormat>) -> Self {
        self.image_probe_order = order;
        self
    }

    /// 按钮号查询策略(链式构造;引擎按精确 555 置位)。
    pub fn with_button_number_info(mut self, enabled: bool) -> Self {
        self.button_number_info = enabled;
        self
    }

    /// 宿主注入 `_DXMODE`(链式构造)。
    pub fn with_dx_mode(mut self, dx_mode: u32) -> Self {
        self.dx_mode = dx_mode;
        self
    }
}

/// 状态生产日志的硬上限。`image_log` 可能因同一层反复加工而增长;
/// 超限时丢弃最旧项并计数,避免内存无界(行为在诊断里显式可见)。
const MAX_OP_LOG: usize = 16_384;

/// `YU_CG_FILE_TRACE` 取证开关(进程内只读一次)。
///
/// 逐条 `CG[FILE]` 查询环境变量在 v555 按钮/UI 脚本里是每帧上百次的
/// `GetEnvironmentVariableW`;默认关闭时只应是一次 `OnceLock` 读取。
fn cg_file_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YU_CG_FILE_TRACE").is_some())
}

/// `YU_GLYPH_TRACE` 取证开关(进程内只读一次)。注释一直声称“开启才打印”,
/// 但旧实现无条件 `format!` + 诊断;图像字形逐字路径会因此每字多一次分配。
fn glyph_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YU_GLYPH_TRACE").is_some())
}

/// `YU_GFX_CMD_TRACE` 取证开关:逐条打印 Graphics/Window 域命令
/// (帧号、脚本 sid、pc、参数原文)。
///
/// 用途:核对「命令时刻」的层写入顺序——耳朵/眨眼切换显示哪几个层、
/// 哪些源缓冲在该次表达式变更里没有被重写。默认关闭;输出走 stderr,
/// 由桌面入口重定向到文件,不进入 frames.jsonl(不改变正常取证体积)。
fn gfx_cmd_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YU_GFX_CMD_TRACE").is_some())
}

fn trace_domain_call(
    domain: Domain,
    name: &str,
    args: &[ArgValue],
    frame: u64,
    call: Option<(u32, u32)>,
) {
    if !gfx_cmd_trace()
        || !matches!(
            domain,
            Domain::Graphics | Domain::Window | Domain::Movie
        )
    {
        return;
    }
    let (sid, pc) = call.map_or((-1, -1), |(sid, pc)| (i64::from(sid), i64::from(pc)));
    let mut line = String::with_capacity(64 + args.len() * 16);
    use std::fmt::Write as _;
    let _ = write!(line, "[gfxcmd] f={frame} s={sid} pc={pc} {name}");
    for a in args {
        let _ = match &a.value {
            // 前缀窗口槽号:`CG` 的 ID/FILE/A 等按 ysc 参数表定槽,
            // 只给值会在 `A=0`/`E=0` 之间产生歧义。
            Value::Int(v) => write!(line, " {}:{v}", a.slot),
            Value::Float(v) => write!(line, " {}:{v}", a.slot),
            // 层名/资产名在脚本里是 CP932 原始字节;ASCII 原型名可读,
            // 非 ASCII 部分按 lossy 显示不影响取证(索引而非文本才是身份)。
            Value::Str(bytes) => {
                write!(line, " {}:{}", a.slot, String::from_utf8_lossy(bytes))
            }
        };
    }
    eprintln!("{line}");
}
struct Node {
    /// 层属性。`Arc` 共享 + 写时复制:帧投影只持引用,只有真正被命令
    /// 改写的层发生一次 `Layer` 复制(`Arc::make_mut`)。
    layer: Arc<Layer>,
    parent: Option<LayerId>,
    /// 子层集合。只做 membership/遍历;发射前统一走 `sorted_children`
    /// 的 `(z, seq, id)` 排序,所以无需有序容器。
    children: rustc_hash::FxHashSet<LayerId>,
}

/// 一个图层的持久 `CGACT[TEXT]` 绘制项(DIV-GFX-058)。
///
/// `seen` 是命令时刻的精确去重集:官方引擎重复命令会重复合成
/// (`FONT[DRAWMODE=1]` 下逐次加深),而脚本(对话逐字路径)每帧重发
/// 同一集合,重放时必须只保留一次。超限丢最旧并显式计数。
#[derive(Clone, Debug, Default)]
struct LayerTexts {
    draws: std::collections::VecDeque<TextDraw>,
    /// 去重集合:64-bit 无分配指纹 → 桶内精确键(#21)。
    /// 桶内仍用 [`TextDrawKey::matches_draw`] 逐字段确认;哈希碰撞只会
    /// 让这一条走完整键比较,不影响去重结果。
    seen: rustc_hash::FxHashMap<u64, Vec<TextDrawKey>>,
    dropped: u64,
    /// 文本内容修订号:每次**实际**改动 `draws`(新绘制项/上限丢弃/交换)
    /// 递增。后端据此缓存「基图 + 文本」合成结果,内容不变不重合成
    /// (P8 性能契约:持久文本不能变成每帧全量重烤)。
    revision: u64,
}

impl LayerTexts {
    /// 追加一条绘制项;重复项按 [`TextDraw::dedup_key`] 丢弃。
    /// 超限时丢最旧一条并把 `dropped` 加一(诊断由调用方汇总)。
    fn push(&mut self, draw: TextDraw) -> bool {
        // 先算无分配指纹分桶:绝大多数重复命令在这里就返回,不再构造
        // `TextDrawKey`(bytes/style/image 克隆)。
        let fp = draw.fingerprint();
        if self
            .seen
            .get(&fp)
            .is_some_and(|bucket| bucket.iter().any(|key| key.matches_draw(&draw)))
        {
            return false;
        }
        if self.draws.len() >= MAX_TEXT_DRAWS_PER_LAYER {
            // `VecDeque::pop_front` 是 O(1);旧 `Vec::remove(0)` 在 16k 上限
            // 后每追加一个字都要移动整条 Vec(含每条 TextDraw 的 Vec/String),
            // 是「长文本层越到后面越卡」的直接来源。淘汰语义仍是只丢最旧一条。
            let oldest = self.draws.pop_front().expect("len >= cap");
            let ofp = oldest.fingerprint();
            if let Some(bucket) = self.seen.get_mut(&ofp) {
                if let Some(pos) = bucket.iter().position(|key| key.matches_draw(&oldest)) {
                    bucket.remove(pos);
                }
                if bucket.is_empty() {
                    self.seen.remove(&ofp);
                }
            }
            self.dropped += 1;
        }
        self.seen
            .entry(fp)
            .or_default()
            .push(draw.dedup_key());
        self.draws.push_back(draw);
        true
    }
}

/// 外字链(`CG[图] → SIZE2 → MEIDO → MERGE2 到文本层`)的降级候选。
///
/// 这不是按层名识别:只跟踪“单个资产被缩放到字形尺寸、单色 MEIDO、
/// 再合并进目标层”的数据流。最终 `MERGE2` 降级成 [`TextDraw::image`],
/// 由文本合成器在层末画一次。
///
/// v555 多语言形态(<v555-4> 正文取证,2026-11-22):候选由
/// `CGACT[COPY2]` 抠格建立 —— 源是**预制字形页**(`CG[FILE=fnt_s20_nN]`
/// 单资产层),`COPY2` 的源区(30×30 单元,`EVID-T-11/T-12` 含端点)抠进
/// 小号空暂存层(`CG[FILE=""] SX/SY≤256`,`E=0` 不可见),随后同一暂存层
/// 上的 `MEIDO` + `MERGE2(→文本层)` 把单元盖章到正文/人名层。这条链没有
/// `SIZE2` 步;不降级时盖章走图像加工日志,而加工结果只活在帧内
/// (`texture_overrides` 只影响本帧)+ 旧 op 被烘焙记账跳过 ⇒ 跨帧累积
/// 丢失,表现为「正文逐字消失,只剩最后一字」。
#[derive(Clone, Debug)]
struct GlyphChain {
    asset: Vec<u8>,
    /// `COPY2` 抠格形态的字形页子矩形;`None` = `SIZE2` 整图形态。
    cell: Option<(u32, u32, u32, u32)>,
    width: u32,
    height: u32,
    tint: Option<u32>,
    /// 建立本链的 `COPY2`(抠格形态)。下一次重绑暂存层时按它精确回收。
    copy_id: Option<CopyId>,
    /// 本链的 `MEIDO` 图像项序号(与 `copy_id` 同一生命周期)。
    meido_seq: Option<u64>,
    /// `MERGE` 已把本链降级成 `TextDraw::image`:像素由绘制项承载,
    /// 日志里的复制/加工只对可能存在的后续读者有意义。
    merged: bool,
}

/// 一层最近一次图像加工的两条特征(见 `GfxState::layer_tail` 注释)。
#[derive(Clone, Copy, Debug, Default)]
struct LayerTail {
    /// 最近一次**非**原地 MEIDO 的可执行加工序号(0 = 没有)。
    last_non_meido_seq: u64,
    /// 最近一次原地 MEIDO 的 `(序号, tint)`。
    last_meido: Option<(u64, Option<u32>)>,
}

/// 层计数索引的递减(计数归零时删键)。批量路径由
/// [`GfxState::rebuild_log_indices`] 重建,不走这里。
fn decrement_layer_count(
    counts: &mut rustc_hash::FxHashMap<LayerId, u32>,
    id: &LayerId,
) {
    let Some(count) = counts.get_mut(id) else {
        return;
    };
    *count = count.saturating_sub(1);
    if *count == 0 {
        counts.remove(id);
    }
}

/// 一个菜单层(`MENU[ID=…]`;手册 `menu/menu.html`)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MenuEntry {
    /// `NAME`:菜单项名;`Some(空)` = 分隔线(手册)。
    name: Option<Vec<u8>>,
    /// `E`:0 = 暂时不存在。
    enabled: Option<i64>,
    /// `A`:0 = 灰色不可选,否则 0..256。
    alpha: Option<i64>,
    /// `Z`:优先级。
    z: Option<i64>,
    /// `CHECK`:复选标记。
    check: Option<i64>,
    /// `CODE`:被选中时写入 `@_MENUCODE` 的值(宿主消费)。
    code: Option<i64>,
}

/// 图形域状态机。
pub struct GfxState {
    params: ParamTable,
    config: GfxConfig,
    /// 当前显示 codec。v555 多语言运行时由引擎按语言标志切换;
    /// 旧版恒等于 `config.display.default`,行为不变。
    text_codec: Codec,
    /// 图层节点(按路径;`CG`/`CGACT` 每帧数万次查找)。
    ///
    /// 哈希表:层序不靠 map 迭代顺序 —— `frame()` 收集后按
    /// `(z, seq, id)` 排序(与旧 BTreeMap 的可见顺序一致),所以这里
    /// 只承担 O(1) 查找。
    nodes: FxHashMap<LayerId, Node>,
    seq: u64,
    copy_seq: u64,
    /// COPY + 图像加工的共同命令序(EVID-T-15;`frame()` 交错输出)。
    texture_seq: u64,
    /// 本帧第一条加工项的命令序号(见 `create_image` 的跨帧旧实例清理)。
    frame_start_seq: u64,
    frame: u64,
    /// 当前文字样式(= `style_slots[style_slot]` 的活副本)。
    ///
    /// 引擎有 **8 套**文字样式(`FUN_00464fac` 的初始化循环 `CMP ECX,8`),
    /// `FONT[BNO=n]`/`CGACT[BNO=n]` 切换"当前槽"(REA:setter
    /// `FUN_004039d0` = `MOV [0x5d1684],arg`;其余 FONT 参数写
    /// `[EDX*4 + 数组]`、`EDX = [0x5d1684]`)。这里的 `style` 恒为当前槽,
    /// 切换时把当前槽存回 `style_slots[旧]`、取出 `style_slots[新]`,
    /// 保证所有既有读写点语义不变。
    style: TextStyle,
    /// 8 套文字样式的存档(`style_slots[0]` = 默认样式)。
    style_slots: [TextStyle; 8],
    /// 当前文字样式槽号(`[0x5d1684]`;缺省 0)。
    style_slot: usize,
    /// 自动文本“待显示缓冲”的诊断镜像(引擎 `+0x38/+0x3c`)。
    text_pending: Option<TextPending>,
    /// 最近一次 `TEXT[ID]`(文本事件/帧增量落点)。
    current_text: LayerId,
    /// 当前页已提交字形(官方层表面语义;`'P'` 才清)。
    text_surface: TextSurface,
    /// 已提交布局投影缓存(内容修订号 → 投影)。
    text_layout_cache: std::cell::RefCell<Option<(u64, TextLayoutFrame)>>,
    /// 文本修订号发号器(全局单调;后端合成缓存键必须全局唯一,
    /// 不能因层重建/内容清除而复用旧号)。
    text_revision_seq: u64,
    /// `CGACT[TEXT=1]` 绘制项(按目标图层,**跨帧持久**)。
    ///
    /// DIV-GFX-058(P8):官方把字符即时写进图层表面,画一次即常驻
    /// (按钮标签/存读档行文本/ES.SCREENSHOT 均只画一次);对话逐字路径
    /// 每帧重发同集合,经 [`LayerTexts`] 精确去重后可见结果不变
    /// (DIV-GFX-055 预登记的演进)。清除只发生在层像素被重写时:
    /// `CGEND`/`CG(FILE)`/`CGACT[COPY]` 目标/Executable 图像加工/`SWAP`。
    text_draws: BTreeMap<LayerId, LayerTexts>,
    /// `text_draws` 投影修订号:任何增删改(去重命中除外)+1(#3)。
    text_draws_rev: u64,
    /// 每帧投影缓存:(rev, 扁平化绘制项)。内容不变时整帧共享同一份。
    text_draws_cache:
        std::cell::RefCell<Option<(u64, std::sync::Arc<[crate::text::TextDraw]>)>>,
    /// 外字链候选(`SIZE2` 目标层 → 资产/尺寸/MEIDO 颜色)。
    glyph_chains: BTreeMap<LayerId, GlyphChain>,
    copy_log: Vec<CopyOp>,
    image_log: Vec<ImageOp>,
    /// 图像/复制日志的读者与规模索引(与两份日志同步维护)。
    ///
    /// `snapshot_reads`:`CopyId → 有序 seq 多重集`(只计 `Executable` 且
    /// `source_texture == Snapshot(id)` 的项)。`snapshot_readers()` 由此取
    /// 每个快照的最新读者,不再重扫整份日志。小内联数组(单链通常 1~2 个
    /// 读者)避免逐字建 `BTreeMap` 节点。
    ///
    /// `image_target_counts` / `copy_dest_counts`:`目标层 → 项数`。用于两个
    /// 热路径的 O(1) 早退 —— 目标层根本没有加工项时,`prune_rebound_image_ops`
    /// 不必扫日志;`CGEND` 删层时 `prune_copy_log` 不必先全扫一遍找命中。
    ///
    /// 批量删除(retain/drain)后统一 `rebuild_log_indices()`;单条删除
    /// 走 `forget_*` 递减。索引只做判定,不改变命令序或 `CopyId` 约定。
    snapshot_reads: rustc_hash::FxHashMap<CopyId, smallvec::SmallVec<[(u64, u32); 2]>>,
    image_target_counts: rustc_hash::FxHashMap<LayerId, u32>,
    copy_dest_counts: rustc_hash::FxHashMap<LayerId, u32>,
    /// 每层最近一次图像加工的类别(字形链推导用,O(1))。
    ///
    /// `last_non_meido_seq`:`MERGE` 只允许「复制之后没有任何其它加工」的链;
    /// `last_meido`:(seq, tint) 供推导时取 MEIDO 颜色。删除会保守地清掉
    /// 尾项(被删的 MEIDO 不能当证据)。
    layer_tail: rustc_hash::FxHashMap<LayerId, LayerTail>,
    /// 字形链推导失败原因的剩余打印次数(每会话最多几条,不刷屏)。
    chain_diag_budget: u8,
    /// 被上限丢弃的最旧操作数(审计用)。
    copy_log_dropped: u64,
    image_log_dropped: u64,
    /// 本帧诊断(按 `(code, command, detail)` 有序去重;`FrameStart` 清空)。
    /// 本帧诊断。键 `Rc<(code, command, detail)>`:插入时构造一次,
    /// `last_diag_key` 只共享句柄(重复诊断快路径零分配,#8)。
    diags: BTreeMap<std::rc::Rc<(String, String, String)>, error::FrameDiag>,
    /// 最近一次诊断键(快速判重;演出期重复诊断占绝大多数)。
    last_diag_key: Option<std::rc::Rc<(String, String, String)>>,
    /// 脚本号 → `"s{id}"` 标签缓存(诊断定位构造用,脚本数有限)。
    script_labels: rustc_hash::FxHashMap<u32, std::rc::Rc<str>>,
    /// 正在消费的域事件脚本位置(todo-silent-handling S1):
    /// `DomainCall` 携带 `(script, pc)`,诊断聚合时不许再把它丢掉。
    /// 仅在事件分派窗口内非空;INFO 查询等带外路径保持 None(不猜位置)。
    /// 当前域命令的脚本定位(`(script_id, pc)`);`DiagAt` 只在真正要记
    /// 诊断时才构造 —— 旧实现每条域命令都 `format!("s{s}")` + 克隆命令名,
    /// 然后立刻丢弃(参数求值后的 gather 无诊断即全废)。
    cur_call: Option<(u32, u32)>,
    /// 当前域命令名(复用缓冲,避免每条命令一次 `String` 分配)。
    cur_call_cmd: String,
    /// `CG` 参数槽 → 参数名(启动期一次投影;`CG` 单帧数万次,旧路径每个
    /// 参数都做一次 `yscm.index_of` 哈希查找)。
    cg_names: Vec<Option<std::rc::Rc<str>>>,
    /// `CGACT`/`CGEND` 的参数名表(同 `cg_names`:启动期投影,#7)。
    cgact_names: Vec<Option<std::rc::Rc<str>>>,
    cgend_names: Vec<Option<std::rc::Rc<str>>>,
    /// `MENU`/`MENUEND` 参数名表(同 `cg_names`;菜单命令低频,仍按槽位投影,
    /// 避免 `ParamTable::resolve` 的 `&self` 借用挡住菜单状态的可变写)。
    menu_names: Vec<Option<std::rc::Rc<str>>>,
    /// 0.2xx 的 `CG/CGEND/CGINFO/CGACT` 用 `NO/NO2/NO3` 表示图层号后缀,
    /// 0.4xx+ 改名为 `IDNO/IDNO2/IDNO3`(官方 ysc 表逐项对照)。
    /// 本地图层号表已归一到 `IDNO`;`CGINFO` 走 `ParamTable.resolve`,故
    /// 读 `NO` 时要按本标志当作 `IDNO`。
    idno_alias: bool,
    /// `MENU` 域状态:菜单层 ID → 属性(手册 `menu/menu.html`)。
    ///
    /// `MENU` 只建立/修改菜单层,本身不显示;`WINDOW[MENUID=:/M0]` 才把
    /// 菜单层集绑定为窗口菜单栏(宿主原生菜单,内核无窗口系统)。
    /// 这里保存完整状态供宿主消费;`MENUACT`/`MENUINFO` 不走本表
    /// (仍是显式未接线,见 VM 域分派按命令名收窄)。
    menu: BTreeMap<Vec<u8>, MenuEntry>,
    /// 窗口状态(按 `NO`;0 = 主窗口)。
    windows: BTreeMap<u8, WindowState>,
    /// 资产像素尺寸缓存(键 = `CG[FILE]` 原始字节)。
    ///
    /// 由 VM 在 `CGINFO[SX/SY]` 回退路径解析图像头后注入(DIV-GFX-024):
    /// gfx 自己不做文件 I/O,但 `CGINFO` 必须与引擎一样在**脚本执行期**
    /// 回答尺寸,否则精灵脚本的 `SX/SY` 布局全为 0(EVID-J3-03)。
    asset_sizes: FxHashMap<Vec<u8>, SizeU32>,
    /// `YMV[FILE]` 影片元数据缓存(键 = `FILE` 原始字节)。
    ///
    /// 与 [`Self::asset_sizes`] 同型:gfx 不读文件,VM 解析 `YSMV` 容器头后
    /// 经 `GraphicsHost::note_movie` 推入;`YMV` 挂接与 `YMVINFO` 查询都只读
    /// 这份缓存,因此**同一 tick 内** `YMV[FILE]` → `YMVINFO` 能立即取到值
    /// (官方 `0x459b98` 读的就是图层上挂好的结构)。
    movie_metas: FxHashMap<Vec<u8>, MovieInfo>,
    /// `MOVIE` 全屏影片画面(宿主每帧注入;`Some` = **影片模式**,其他层
    /// 一律不显示,见 [`MovieOverlay`] 与 DIV-GFX-074)。
    movie_overlay: Option<MovieOverlay>,
    /// 已安装字体族清单(CP932 字节,序号 = `FONTINFO[NO]`,1 基)。
    ///
    /// 宿主注入(桌面/serve 用 fontdb 的 family 列表;与渲染器实际可解析的
    /// 同一来源)。手册 `font/fontinfo.html` 只描述 NUM/LANG/NAME 的存在;
    /// 引擎语义 = `EnumFontFamiliesExA` 枚举(手册无页,2026-10-24 政策按
    /// REA/引擎证据实现):`NUM` = 条数;`NAME NO=n` = 第 n 项名字(越界 =
    /// 空串,不报错);`LANG NO=n` = 字符集——本宿主清单统一按 0 应答
    /// (`es_Font.yst:166` 以 `IF[@mFontLang] LOOPCONTINUE` 过滤非 0 项,
    /// 0 = 保留该字体)。未注入时 NUM=0/NAME=空串,脚本走「无字体可选」
    /// 路径(不再挂号;DIV-GFX-036 的宿主清单部分由此收口)。
    font_families: Vec<Vec<u8>>,
    /// 宿主默认字体的显示名(CP932;`None` = 未设置宿主字体)。
    ///
    /// `FONTINFO[NAME]`(不带 NO)在脚本的 `NAME` 为空或等于引擎默认
    /// family(`ＭＳ ゴシック` 等)时改报这个名字:游戏字体页显示的是
    /// 实际渲染字体,而不是脚本硬编码的旧名。
    font_default_name: Option<Vec<u8>>,
    /// 引擎默认 family 的 CP932 名(宿主注入;用于识别「脚本请求的是
    /// 引擎默认字体」,不做字体名折叠)。
    font_engine_families: Vec<Vec<u8>>,
    /// 主窗口 `COPY2 ID=:/W0/` 的**命令时刻**屏幕快照(后端合成用)。
    ///
    /// 与 `snapshot_sizes`/`snapshot_files` 同生命周期:只保留 `copy_log`
    /// 里仍存在的复制项;复制结果在首帧冻结后不再重放,快照此后无副作用。
    ///
    /// `Arc`:快照在复制项存活期间每帧随 `CompositorFrame` 交给后端;直接
    /// 克隆整套图层/pass 会让帧成本随场景复杂度线性增长(菜单打开越复杂
    /// 越卡)。快照内容在采集后不可变,共享句柄即可。
    screen_snapshots: BTreeMap<CopyId, std::sync::Arc<crate::frame::ScreenSnapshot>>,
    /// `screen_snapshots` 的代次(insert/retain 时 +1)。
    ///
    /// `drop_ops_for` 每次 `CGEND` 都要判断「被删层是否出现在任一快照里」;
    /// 旧实现每次重建 `全部快照 × layer_ids` 的集合。菜单解构帧 1400+ 次
    /// `CGEND` 时这是纯重复工作,按代次缓存并集即可。
    snapshot_layers_rev: u64,
    /// `(代次, 快照 layer_ids 并集)` 缓存;代次不匹配才重建。
    snapshot_layers_cache:
        std::cell::RefCell<Option<(u64, std::rc::Rc<std::collections::HashSet<LayerId>>)>>,
    /// 上一呈现帧的屏幕契约指纹(见 [`Self::screen_contract_key`])。
    ///
    /// 主窗口截图命令到达时,若当前契约与该指纹相同,则命令时刻画面就是
    /// 上一呈现帧(后端已有 `last_screen`)⇒ 不构造整屏快照。ERIS 的
    /// `CGTSS` 在构造/隐藏 UI **之前**执行,正是这种情形;省掉一次
    /// 1400+ 层的整屏合成(菜单打开帧的主要渲染尖峰)。
    last_screen_key: std::cell::Cell<Option<u64>>,
    /// 本帧已经拍下的快照及指纹:同帧多次截屏且画面未变时复用一个 `Arc`。
    last_screen_capture: Option<(u64, std::sync::Arc<crate::frame::ScreenSnapshot>)>,
    /// `windows` 投影缓存:窗口状态写入是低频命令,按代次只在变化后重建。
    ///
    /// 缓存的是按 `NO` 升序的投影,`frame()` 用 `clone_from` 复用它;
    /// 代次只由 [`Self::apply_window`]/[`Self::apply_windowend`] 递增,
    /// 不随普通 CG/文本事件失效。
    windows_rev: u64,
    /// 主窗口 CAPTION 的待上屏更新(宿主取走并设置原生窗口标题)。
    ///
    /// `WINDOW[NO=0 CAPTION=]` 是宿主动作;gfx 只负责保存窗口状态与
    /// `WINDOWINFO` 读回,真正的标题栏由宿主消费本字段。
    window_caption_update: Option<Vec<u8>>,
    windows_cache: std::cell::RefCell<Option<(u64, Vec<WindowState>)>>,
    /// `diags` 投影缓存(按代次;`FrameStart` 清空与每次 `push_diag` 递增)。
    ///
    /// `diags` 的 BTreeMap 键就是最终 `(code, command, detail)` 序,缓存
    /// 已排序;`frame()` 只需在末尾追加文本图像诊断后再排一次。
    diags_rev: u64,
    diags_cache: std::cell::RefCell<Option<(u64, Vec<error::FrameDiag>)>>,
    /// 后端**确认成功执行**并烘焙进层表面的图像加工前缀
    /// (`层 → (基图, 不透明度, 最大序号)`)。
    ///
    /// 官方 `CGACT` 立即写层表面;重复对话/演出里同一层的 `MERGE2`/`MEIDO`
    /// 链会随内容无限增长。已经重放且基面未变的旧项不再进入下一帧 pass,
    /// 只追加新项;基图/alpha 变化或日志折叠时清空对应记录。
    ///
    /// **必须包含 alpha**:后端 `base_token` 把 `layer.alpha` 算进基面身份,
    /// 淡入淡出改 alpha 时表面会清空重建;若此处只比纹理,旧加工前缀会被
    /// 误判为已烘焙而跳过,淡出期间整层图像加工结果消失(2026-11-02 审计)。
    baked_images: std::cell::RefCell<BTreeMap<LayerId, (TextureRef, i16, u64)>>,
    /// 本帧投影**候选**的烘焙前缀;必须等后端成功执行后才提交。
    ///
    /// 官方 `CGACT` 在命令处理体内写层表面;“已交给后端”不等于“已写成
    /// 像素”。若在 `frame()` 投影时就写 `baked_images`,一次源缺失/快照缺失
    /// 的 skip 会让该层加工链永久停止发射。后端通过 `RenderReport.failed_targets`
    /// 回传失败目标,`Engine` 调 [`Self::commit_baked`] 只提交成功目标。
    pending_baked: std::cell::RefCell<BTreeMap<LayerId, (TextureRef, i16, u64)>>,
    /// 后端已成功冻结、且目标层仍持有该快照的复制项。
    ///
    /// 官方 COPY 在命令时刻执行一次;结果冻结后,层表面不会因为下一帧
    /// 重放日志而变化。旧实现每帧把所有仍被目标层持有的 COPY 重新发射成
    /// pass(菜单构造帧 `copy_live≈343`),后端只能 `has_snapshot` 早退。
    /// 这里按“成功回执”记录,`dest.texture == Snapshot(id)` 时跳过重发。
    baked_copies: std::cell::RefCell<BTreeSet<CopyId>>,
    /// 本帧投影候选的复制项及目标层(成功后由 `commit_baked` 提交)。
    pending_copies: std::cell::RefCell<BTreeMap<CopyId, LayerId>>,
    /// `COPY/COPY2` 生成的快照显示矩形尺寸(局部区域 = 复制块,整幅 = 源尺寸)。
    ///
    /// **不是源表面尺寸**:`COPY/COPY2` 的局部区域把复制块写到目标 `(0,0)`,
    /// 目标显示矩形 = 区域尺寸(官方 `FUN_0042f809` 动作后写
    /// `+0x78/+0x7c`;ERIS 按钮切片靠 `CGINFO[ID=$off SX]` 取回按钮宽,
    /// 见 `es_Button.yst:2657`);表面本身仍保持源尺寸(DIV-GFX-077 的
    /// `SIZE` 语义)。本表只供 `CGINFO[SX/SY]`/`ONMOUSE*` 使用,绘制仍按
    /// 源尺寸快照。
    snapshot_sizes: BTreeMap<CopyId, SizeU32>,
    /// 快照复制区域在源纹理上的原点 `(x0, y0)`。
    ///
    /// 局部 `COPY/COPY2` 的块被写到目标 `(0,0)`,而 `CGINFO[ONMOUSE*]` 的
    /// 像素采样回落到源资产时,资产坐标 = 区域原点 + 层内坐标。
    snapshot_origins: BTreeMap<CopyId, (i64, i64)>,
    /// 快照对应的源资产键(`CGINFO[MFILE]` 透传)。
    snapshot_files: BTreeMap<CopyId, Vec<u8>>,
    /// 快照若复制自**另一个快照**,记录源快照 id;尺寸晚到时按链换算。
    ///
    /// `COPY2` 自尺寸尚未回填的快照时,派生快照既没有资产键也没有尺寸;
    /// 只靠 `snapshot_files` 无法回填,故保留源链供查询期递归解析。
    snapshot_sources: BTreeMap<CopyId, CopyId>,
    /// 快照的复制区域(区域尺寸 = 显示矩形)。
    ///
    /// `COPY` 前源资产头尚未注入时,`snapshot_sizes` 当时算不出来;保存区域
    /// 供 [`Self::set_asset_size`] 晚到回填与 `CGINFO[SX/SY]` 查询时换算。
    /// 证据:`es_sprite.yst@6519/6520` 的 `CGINFO` 曾在实跑中报
    /// 「快照纹理 76/80 尺寸未记录」。
    snapshot_regions: BTreeMap<CopyId, CopyRegion>,
    /// 当前光标逻辑坐标(`CGINFO[ONMOUSE*]` 的缺省查询点;VM 每帧推入)。
    pointer: (i64, i64),
    /// `CG[FILE]` 在命令时刻登记、等待宿主预热的资产 key(官方在 CG
    /// 处理体内同步装载纹理;gfx 不做 I/O,由引擎在同一 tick 末尾解码/上传)。
    preload_pending: BTreeSet<Vec<u8>>,
    /// 已经交给宿主预热的 key,避免每帧重复登记。
    preloaded: BTreeSet<Vec<u8>>,
    /// 已报告过“`CG` 无 FILE/RID 且层不存在”的层。
    ///
    /// 官方对该路径返回 -1,脚本会把它当存在性探测逐帧轮询
    /// (`es_scenario.yst` 的 `s66 pc245` 在 `<game-b>` 样本开场单帧可达
    /// 2 万次;`<game-b>` 为 AGENTS.md 占位符)。
    /// 每次调用都构造 WARN/诊断会把轮询变成日志尖峰;这里按层去重,
    /// 层真正被创建后移除,后续删除再探测才会重新留痕。
    missing_cg_reported: BTreeSet<LayerId>,
    /// `CG[FILE]` 的 `.psb` 探测(宿主注入;`None` = E-mote 不可用)。
    psb_probe: Option<Box<dyn crate::PsbProbe>>,
    /// 已确认是 `.psb` 的资产键。引擎预热/缺资产扫描据此跳过图片解码。
    emote_assets: BTreeSet<Vec<u8>>,
    /// 宿主外部画面的代次(E-mote 每帧推进时由引擎递增)。
    ///
    /// 屏幕快照的契约比对是“图层字段 → 指纹”,同一 `.psb` 资产键跨帧不变;
    /// 不把外部画面的代次混进指纹,`COPY2 ID=:/W0/` 会复用上一帧的屏幕
    /// 快照,动画被冻结一帧。
    external_rev: u64,
}

/// [`GfxState::text_state`] 的返回视图(字节 / `_TEXT_FLAG` / 样式 / 原点)。
pub type TextView<'a> = (&'a [u8], Option<&'a [u8]>, &'a TextStyle, (i64, i64));

/// 自动文本“待显示缓冲”的诊断镜像(引擎 `[state+0x38/+0x3c]`)。
///
/// 只用于 `frame.text`/探针;渲染走 [`TextSurface`] 的已提交字形。
#[derive(Clone, Debug, Default)]
struct TextPending {
    bytes: Vec<u8>,
    /// `_TEXT_FLAG`;`None` = 事件路径未提供(仅诊断)。
    flags: Option<Vec<u8>>,
    style: TextStyle,
    frame: u64,
}

/// 当前页已提交字形(官方 `FUN_00404914` 直接写 `TEXT[ID]` 层表面)。
///
/// 生命周期:`'P'` 换页清空;行完成/`TEXT[CLEAR]` **不清**;层删除/重建清。
#[derive(Clone, Debug, Default)]
struct TextSurface {
    layer: Option<LayerId>,
    page_seq: u64,
    /// 已应用的 step 数(与 VM `TextFrame::first_step` 对齐)。
    applied: usize,
    glyphs: Vec<TextGlyph>,
    /// 内容修订号(布局投影缓存键;只有真正新增字形/换页才递增)。
    rev: u64,
}

/// 单次帧投影的遍历缓存(T5a #20/#30)。
///
/// 生命周期 = 一次 `frame()` / `capture_screen_snapshot()`:构建期间
/// 图层树与日志都不变,因此不需要失效代次;跨帧不保留(任何命令都可能
/// 改层/子层/日志)。
#[derive(Default)]
struct ProbeCache {
    /// 已排序子表(`None` = 根);键含父层名(每次查找一次小克隆,
    /// 换来免掉「收集 + 排序 + 全部子名克隆」)。
    sorted: rustc_hash::FxHashMap<Option<LayerId>, std::rc::Rc<[LayerId]>>,
    /// 组可见性(显式栈 DFS 结果)。
    visible: rustc_hash::FxHashMap<LayerId, bool>,
    /// `transition_mask_base` 的 `tid` 记忆(帧内只扫一次 image_log)。
    mask_base: rustc_hash::FxHashMap<LayerId, Option<TextureRef>>,
    /// `transition_mask_transform` 的 `tid` 记忆(帧内只扫一次 image_log)。
    mask_transform: rustc_hash::FxHashMap<LayerId, MaskTransform>,
}

/// `CGINFO[ONMOUSE/ONMOUSE2/ONMOUSE3]` 需要的像素采样面。
///
/// 引擎直接读 D3D 表面(`FUN_0043d664`);内核的 gfx 层没有文件/纹理 I/O,
/// 由持有 `TextureStore` 的宿主注入(soft/wgpu 共用同一解码器)。
pub trait TextureSampler {
    /// 纹理自然尺寸(像素)。
    fn size(&mut self, texture: &TextureRef) -> Option<SizeU32>;
    /// 取纹理像素(越界/不可采样 → `None`)。
    fn sample(&mut self, texture: &TextureRef, x: i64, y: i64) -> Option<[u8; 4]>;
}

/// 0.2xx → 0.4xx 的图层号参数名兼容(`CG/CGACT/CGEND`)。
///
/// 官方 0.292 `ysc.ybn`:`CG` = `ID, NO, E, …`、`CGACT` = `ID, NO, ID2,
/// NO2, …`、`CGEND` = `ID, NO`;官方 0.495 对应位置改叫 `IDNO/IDNO2/IDNO3`。
/// 语义相同(图层 ID 的十进制后缀,`path::normalize` 已实现)。只在表里
/// **没有** `IDNO` 时改名,避免把将来同时出现两种名字的表误读。
/// `CG` 的 `TNO` 与 0.495 的 `TIDNO` 同型(过渡源图层号)。
fn alias_legacy_layer_names(names: Vec<Option<std::rc::Rc<str>>>) -> Vec<Option<std::rc::Rc<str>>> {
    let has = |target: &str| names.iter().flatten().any(|n| &**n == target);
    let idno = has("IDNO");
    let tidno = has("TIDNO");
    names
        .into_iter()
        .map(|slot| {
            slot.map(|name| {
                let mapped = match &*name {
                    "NO" if !idno => Some("IDNO"),
                    "NO2" if !idno => Some("IDNO2"),
                    "NO3" if !idno => Some("IDNO3"),
                    "TNO" if !tidno => Some("TIDNO"),
                    _ => None,
                };
                mapped.map_or(name, std::rc::Rc::from)
            })
        })
        .collect()
}

/// `image_log` 压缩开关:默认关闭(见 `compact_baked_image_log` 的回归说明)。
fn compact_image_log_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("YU_GFX_COMPACT_IMAGE_LOG").as_deref(),
            Ok("1" | "true")
        )
    })
}

impl GfxState {
    /// 从工程表构造(命令表 = 参数名唯一来源)。
    ///
    /// 视口优先取工程 `yscfg` 的宽高(手册/引擎设定工具写入);`0` 表示
    /// 引擎未设置,此时保留调用方 `GfxConfig` 的值。
    pub fn from_tables(tables: &TableSet, mut config: GfxConfig) -> Result<Self, Diag> {
        let params = ParamTable::from_tables(tables);
        params.validate()?;
        // 扩展码表按构建换代:0.500 的 `FUN_0046fb18` 里 1/2 互换、
        // 5 从 `.psb` 换成 `.ydg`(证据见 `ImageFormat::from_code_v500`)。
        let order = if tables.boot.yscm.version == 500 {
            probe_order_from_codes_v500(&tables.boot.config.image_ext_order)
        } else {
            probe_order_from_codes(&tables.boot.config.image_ext_order)
        };
        // A5:缺表不得静默兜底。
        // - `yscfg` 给出非空序 → 用它(引擎设置优先);
        // - `yscfg` 为空、宿主显式注入了序 → 用宿主的(显式注入,不是内置表);
        // - 两者都为空 → 拒绝构造,让宿主显式给值。
        if !order.is_empty() {
            config.image_probe_order = order;
        }
        if config.image_probe_order.is_empty() {
            return Err(error::fatal(
                error::code::CONFIG_PROBE_ORDER_MISSING,
                "工程 yscfg 的 image_ext_order 为空,且宿主未显式注入探测序;按 A5 拒绝启动(禁止内置兜底表)",
            )
            .at_table("yscfg"));
        }
        let cfg = &tables.boot.config;
        if cfg.width != 0 && cfg.height != 0 {
            config.viewport = Viewport::new(cfg.width, cfg.height);
        }
        Ok(Self::new(params, config))
    }

    pub fn new(params: ParamTable, config: GfxConfig) -> Self {
        let mut windows = BTreeMap::new();
        let mut main_window = WindowState::new(0, Some(config.main_layer_set.clone()));
        main_window.caption = config.window_caption.clone();
        windows.insert(0, main_window);
        // 工程 ysc 没有 `CG` 命令 ⇒ 脚本不可能产生 CG 事件,空表即正确;
        // 这里刻意不用 `unwrap_or_default`(审计会把未分类兜底计为静默回退)。
        let cg_names = alias_legacy_layer_names(match params.names_for("CG") {
            Some(names) => names.to_vec(),
            None => Vec::new(),
        });
        let cgact_names = alias_legacy_layer_names(match params.names_for("CGACT") {
            Some(names) => names.to_vec(),
            None => Vec::new(),
        });
        let cgend_names = alias_legacy_layer_names(match params.names_for("CGEND") {
            Some(names) => names.to_vec(),
            None => Vec::new(),
        });
        let menu_names = match params.names_for("MENU") {
            Some(names) => names.to_vec(),
            None => Vec::new(),
        };
        let idno_alias = params.names_for("CGINFO").is_some_and(|names| {
            names
                .iter()
                .flatten()
                .any(|n| &**n == "NO")
                && !names.iter().flatten().any(|n| &**n == "IDNO")
        });
        let text_codec = config.display.default;
        let mut s = Self {
            params,
            config,
            text_codec,
            nodes: FxHashMap::default(),
            seq: 0,
            copy_seq: 0,
            texture_seq: 0,
            frame_start_seq: 0,
            frame: 0,
            style: TextStyle::default(),
            style_slots: std::array::from_fn(|_| TextStyle::default()),
            style_slot: 0,
            text_pending: None,
            current_text: LayerId::new(Vec::new()),
            text_surface: TextSurface::default(),
            text_layout_cache: std::cell::RefCell::new(None),
            text_revision_seq: 0,
            text_draws: BTreeMap::new(),
            text_draws_rev: 0,
            text_draws_cache: std::cell::RefCell::new(None),
            glyph_chains: BTreeMap::new(),
            copy_log: Vec::new(),
            image_log: Vec::new(),
            snapshot_reads: rustc_hash::FxHashMap::default(),
            image_target_counts: rustc_hash::FxHashMap::default(),
            copy_dest_counts: rustc_hash::FxHashMap::default(),
            layer_tail: rustc_hash::FxHashMap::default(),
            chain_diag_budget: 8,
            copy_log_dropped: 0,
            image_log_dropped: 0,
            diags: BTreeMap::new(),
            last_diag_key: None,
            script_labels: rustc_hash::FxHashMap::default(),
            cur_call: None,
            cur_call_cmd: String::new(),
            cg_names,
            cgact_names,
            cgend_names,
            menu_names,
            idno_alias,
            menu: BTreeMap::new(),
            windows,
            asset_sizes: FxHashMap::default(),
            movie_metas: FxHashMap::default(),
            movie_overlay: None,
            font_families: Vec::new(),
            font_default_name: None,
            font_engine_families: Vec::new(),
            screen_snapshots: BTreeMap::new(),
            snapshot_layers_rev: 0,
            snapshot_layers_cache: std::cell::RefCell::new(None),
            last_screen_key: std::cell::Cell::new(None),
            last_screen_capture: None,
            windows_rev: 0,
            window_caption_update: None,
            windows_cache: std::cell::RefCell::new(None),
            diags_rev: 0,
            diags_cache: std::cell::RefCell::new(None),
            baked_images: std::cell::RefCell::new(BTreeMap::new()),
            pending_baked: std::cell::RefCell::new(BTreeMap::new()),
            baked_copies: std::cell::RefCell::new(BTreeSet::new()),
            pending_copies: std::cell::RefCell::new(BTreeMap::new()),
            snapshot_sizes: BTreeMap::new(),
            snapshot_origins: BTreeMap::new(),
            snapshot_files: BTreeMap::new(),
            snapshot_sources: BTreeMap::new(),
            snapshot_regions: BTreeMap::new(),
            preload_pending: BTreeSet::new(),
            preloaded: BTreeSet::new(),
            missing_cg_reported: BTreeSet::new(),
            psb_probe: None,
            emote_assets: BTreeSet::new(),
            external_rev: 0,
            pointer: (0, 0),
        };
        s.ensure_w0();
        s
    }

    pub fn config(&self) -> &GfxConfig {
        &self.config
    }

    pub fn set_viewport(&mut self, viewport: Viewport) {
        self.invalidate_frame();
        self.config.viewport = viewport;
        if let Some(w0) = self.nodes.get_mut(&Self::w0()) {
            Arc::make_mut(&mut w0.layer).kind = LayerKind::Group {
                size: Some(viewport_to_size(viewport)),
            };
        }
    }

    pub fn set_filter(&mut self, filter: TextureFilter) {
        self.invalidate_frame();
        self.config.filter = filter;
    }

    /// 宿主注入 `@_DXMODE`(0 = 固定管线;非 0 = 引擎 HLSL 转场路径)。
    pub fn set_dx_mode(&mut self, dx_mode: u32) {
        self.invalidate_frame();
        self.config.dx_mode = dx_mode;
    }

    /// 注入资产像素尺寸(VM 解析图像头后调用;键为 `CG[FILE]` 原字节)。
    ///
    /// 同时回填**此前已创建、但 COPY 时资产头尚未注入**的快照显示矩形:
    /// `copy_snapshot_size` 在命令时刻取不到 `asset_sizes` 时只留下区域
    /// (`snapshot_regions`),资产尺寸晚到后按区域换算 `SX/SY`。
    /// 证据:aoiro 实跑 `es_sprite.yst@6519/6520 CGINFO` 曾在 COPY 后
    /// 查询尺寸,旧实现把 `LET` 留在 0。
    ///
    /// 0×0(装载失败)不参与回填:否则会把 `snapshot_sizes` 固定成 0,
    /// 后续真实尺寸到达时被「已有条目」挡住,形成不可逆毒化。查询期回退
    /// 仍会按 `asset_sizes` 返回 0,因此不影响「失败即 0」的既有语义。
    pub fn set_asset_size(&mut self, key: &[u8], size: SizeU32) {
        self.invalidate_frame();
        self.asset_sizes.insert(key.to_vec(), size);
        if size.width == 0 || size.height == 0 {
            return;
        }
        // 先收集再改表:借用 `snapshot_files` 的同时要写 `snapshot_sizes`。
        let pending: Vec<(CopyId, CopyRegion)> = self
            .snapshot_files
            .iter()
            .filter(|(id, file)| file.as_slice() == key && !self.snapshot_sizes.contains_key(id))
            .map(|(id, _)| {
                (
                    *id,
                    self.snapshot_regions
                        .get(id)
                        .copied()
                        .unwrap_or(CopyRegion::Full),
                )
            })
            .collect();
        for (id, region) in pending {
            if let Some((display, origin)) = snapshot_region_display(size, region) {
                self.snapshot_sizes.insert(id, display);
                if let Some(origin) = origin {
                    self.snapshot_origins.insert(id, origin);
                }
            }
        }
    }

    /// 注入 `CG[FILE]` 的 `.psb` 探测(E-mote 宿主;`None` = 不可用)。
    ///
    /// 探测在 `CG` 命令内同步执行,因此同一 tick 紧随的 `CGINFO[TEX]`
    /// 已能返回 2。
    pub fn set_psb_probe(&mut self, probe: Box<dyn crate::PsbProbe>) {
        self.invalidate_frame();
        self.psb_probe = Some(probe);
    }

    /// 该资产是否已识别为 `.psb`(引擎预热/缺资产扫描跳过图片解码)。
    pub fn is_emote_asset(&self, key: &[u8]) -> bool {
        self.emote_assets.contains(key)
    }

    /// 宿主外部画面推进了一帧(`COPY2 ID=:/W0/` 的屏幕快照契约据此失效)。
    pub fn note_external_frame(&mut self) {
        self.external_rev = self.external_rev.wrapping_add(1);
    }

    /// `CG` 命令末尾:E-mote 层识别 + 模型画布尺寸回填。
    ///
    /// 发现 `.psb` 后资产不再进图片预热队列:后端按宿主注册的实时画面
    /// 解析 `TextureRef::Asset`,不经过图片解码器。
    fn note_emote_layer(&mut self, id: &LayerId) {
        let (seq, asset, size) = {
            let Some(node) = self.nodes.get(id) else {
                return;
            };
            let TextureRef::Asset(key) = &node.layer.texture else {
                return;
            };
            (node.layer.seq, key.clone(), node.layer.image_size())
        };
        let Some(probe) = self.psb_probe.as_mut() else {
            return;
        };
        let emote_size = probe.probe_layer(id, seq, &asset, size);
        if let Some(size) = emote_size {
            self.asset_sizes.insert(asset.clone(), size);
            self.emote_assets.insert(asset.clone());
            self.preload_pending.remove(&asset);
            // 本 tick 后续同名 `CG[FILE]` 不再重复探测/入队。
            self.preloaded.insert(asset);
        } else {
            self.preload_pending.remove(&asset);
        }
        if let Some(node) = self.nodes.get_mut(id) {
            Arc::make_mut(&mut node.layer).emote = emote_size.is_some();
        }
    }

    /// 递归解析快照显示尺寸:自身尺寸 → 资产键 → 源快照链。
    ///
    /// `COPY2` 可以复制另一个尚未拿到资产尺寸的快照;派生快照没有资产键,
    /// 只能沿 `snapshot_sources` 回到根快照,再按各层 `snapshot_regions`
    /// 从内到外换算。链深上限 64(正常链表远小于此)。
    fn snapshot_display_size(&self, id: CopyId) -> Option<SizeU32> {
        let mut current = id;
        let mut regions: Vec<CopyRegion> = Vec::new();
        for _ in 0..64 {
            let mut base = None;
            if let Some(size) = self.snapshot_sizes.get(&current) {
                base = Some(*size);
            } else if let Some(file) = self.snapshot_files.get(&current) {
                if let Some(size) = self.asset_sizes.get(file) {
                    let region = self
                        .snapshot_regions
                        .get(&current)
                        .copied()
                        .unwrap_or(CopyRegion::Full);
                    base = snapshot_region_display(*size, region).map(|(display, _)| display);
                }
            }
            if let Some(mut size) = base {
                for region in regions.iter().rev() {
                    size = snapshot_region_display(size, *region)?.0;
                }
                return Some(size);
            }
            let source = self.snapshot_sources.get(&current)?;
            regions.push(
                self.snapshot_regions
                    .get(&current)
                    .copied()
                    .unwrap_or(CopyRegion::Full),
            );
            current = *source;
        }
        None
    }

    /// 注入 `YMV` 影片元数据(VM 解析 `YSMV` 容器头后调用;键为 `FILE` 原字节)。
    pub fn set_movie_meta(&mut self, key: &[u8], info: MovieInfo) {
        self.invalidate_frame();
        self.movie_metas.insert(key.to_vec(), info);
    }

    /// 已注入的影片元数据(诊断/测试用)。
    pub fn movie_meta(&self, key: &[u8]) -> Option<MovieInfo> {
        self.movie_metas.get(key).copied()
    }

    /// 注入/清除 `MOVIE` 全屏影片画面。
    ///
    /// `Some` 进入**影片模式**:`frame()` 只投影「清屏 + 影片层」,所有脚本
    /// 图层都不显示(官方手册 `movie/movie.html` 例 3:`MOVIE` 后其他层一律
    /// 不可见,`MOVIE[PLAY=0]` 停止也不恢复,直到 `MOVIEEND`)。
    pub fn set_movie_overlay(&mut self, overlay: Option<MovieOverlay>) {
        if self.movie_overlay == overlay {
            return;
        }
        // 离开影片模式时丢弃「COPY 已冻结」标记。
        //
        // 影片帧(`movie_only_frame`)只投影清屏 + 影片层,不带任何脚本图层/
        // COPY pass;后端 `prune_snapshots` 按该帧把按钮/UI 的快照纹理全部
        // 回收。`baked_copies` 若仍认为这些 COPY 已烘焙,`frame()` 会继续
        // 跳过重发,`MOVIEEND` 后底部按钮条(BT.OFF.../TIP.MESW.TX 等)就
        // 永久只剩黑底。清掉标记让下一帧按 `copy_log` 重发一次,后端用
        // `source_texture` 重建快照(一次性,不进逐帧热路径)。
        let leaving_movie = self.movie_overlay.is_some() && overlay.is_none();
        self.movie_overlay = overlay;
        if leaving_movie {
            self.baked_copies.borrow_mut().clear();
        }
        self.invalidate_frame();
    }

    /// 当前影片 overlay(诊断/测试用)。
    pub fn movie_overlay(&self) -> Option<&MovieOverlay> {
        self.movie_overlay.as_ref()
    }

    /// `LOAD[ID]`:把图像作为资产挂到图层表面(存档缩略图恢复)。
    ///
    /// 像素由宿主写成内容哈希命名的合成资产(共享 overlay),渲染器经常规
    /// 资产管线解码;尺寸同刻注入,`CGINFO[SX/SY]` 立即与官方一致。
    /// 返回 `false` = 图层不存在(调用方言明未实现,不静默)。
    pub fn set_layer_asset(&mut self, id: &LayerId, key: Vec<u8>, size: SizeU32) -> bool {
        self.invalidate_frame();
        self.asset_sizes.insert(key.clone(), size);
        // 官方 `LOAD[ID]` 在目标层不存在时**直接建层**(0.292
        // `FUN_00430400` 图像分支:`FUN_00440c6c` 查 id 失败后
        // `FUN_00403d7c(0x38)` 新分配对象)。读档界面首帧没有先 `CG`
        // 建 `SLTHUMBTEMP`,旧实现直接返回 false ⇒ 缩略图永远不显示。
        let mut created = false;
        if !self.nodes.contains_key(id) {
            self.create_image(id, TextureRef::Asset(key.clone()), Some(size));
            created = true;
            // 隐式建的层按官方默认**可见、alpha=256**:读档脚本在
            // `LOAD[ID]` 后紧跟 `CG[ID X Y Z]` 定位(0.289
            // `es_saveload.yst` pc798→800),同 tick 内完成,不会上屏到
            // 原点;若置 alpha=0,脚本不会再写 A,缩略图永远不可见。
        }
        self.push_diag(
            "LOAD",
            error::verbose(
                error::code::TEXTURE_MISSING,
                format!(
                    "LOAD[ID] 图层 `{}` 装图 {}x{}(created={created})",
                    id.display(),
                    size.width,
                    size.height
                ),
            ),
        );
        let Some(node) = self.nodes.get_mut(id) else {
            return false;
        };
        let layer = Arc::make_mut(&mut node.layer);
        layer.texture = TextureRef::Asset(key);
        layer.emote = false;
        // 装载分支按**新图头**重写图层矩形(与 `CG[FILE]` 的换图路径同一条
        // 官方规则:空串 1×1、资产按新图尺寸)。读档脚本的固定套路是先
        // `CG[FILE="" A=0]` 预建占位层、再 `CGACT[SIZE]` 摆框、最后
        // `LOAD[ID]` 装图;这里不重写的话,图会被拉伸进占位阶段的旧矩形,
        // `CGINFO[SX/SY]` 也继续报旧值(实测 256×160 缩略图被摆成 544×306)。
        layer.display_rect = None;
        layer.kind = LayerKind::Image {
            size: Some(size),
        };
        layer.fill = None;
        // 官方 `LOAD[ID]` 把图装回后该层**立即可见**:读档脚本先用
        // `CG[FILE="" A=0]` 预建缩略图/文字层(0.289 `es_saveload.yst`
        // pc789),LOAD 之后只写 X/Y/Z(不写 A)。若沿用预建的 A=0,
        // 图像永远不显示(实测 100×75 已解码、位置正确但 alpha=0)。
        layer.alpha = 256;
        layer.visible = true;
        layer.reset_status();
        true
    }

    /// 注入已安装字体族清单(见 [`Self::font_families`] 字段注释)。
    pub fn set_font_families(&mut self, families: Vec<Vec<u8>>) {
        self.invalidate_frame();
        self.font_families = families;
    }

    /// 注入宿主默认字体名与引擎默认 family 名单(见字段注释)。
    pub fn set_font_selection_meta(
        &mut self,
        default_name: Option<Vec<u8>>,
        engine_families: Vec<Vec<u8>>,
    ) {
        self.font_default_name = default_name;
        self.font_engine_families = engine_families;
    }

    /// 当前光标逻辑坐标(VM 每帧推入;`CGINFO[ONMOUSE*]` 缺省查询点)。
    pub fn pointer(&self) -> (i64, i64) {
        self.pointer
    }

    pub fn set_pointer(&mut self, x: i64, y: i64) {
        self.pointer = (x, y);
    }

    /// 查询已注入的资产尺寸。
    pub fn asset_size(&self, key: &[u8]) -> Option<SizeU32> {
        self.asset_sizes.get(key).copied()
    }

    pub fn layer(&self, id: &LayerId) -> Option<&Layer> {
        self.nodes.get(id).map(|n| n.layer.as_ref())
    }

    /// 全部图层的只读快照(`(id, z, alpha, visible)`;按 id 排序)。
    ///
    /// 只给诊断/探针用:演出动画缺失时用来确认「精灵层是否被创建、
    /// 是否 alpha=0/E=0」,不参与渲染路径。
    #[must_use]
    pub fn layer_snapshot(&self) -> Vec<(String, i64, i16, bool, f64, f64)> {
        let mut out: Vec<(String, i64, i16, bool, f64, f64)> = self
            .nodes
            .values()
            .map(|n| {
                (
                    n.layer.id.display(),
                    n.layer.z,
                    n.layer.alpha,
                    n.layer.visible,
                    n.layer.transform.x,
                    n.layer.transform.y,
                )
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// 本帧诊断(按 `(code, command, detail)` 升序;重复项合并为 `count`)。
    pub fn diagnostics(&self) -> Vec<error::FrameDiag> {
        self.diags.values().cloned().collect()
    }

    /// 被硬上限丢弃的最旧复制/图像操作数(审计;正常游戏为 0)。
    pub fn dropped_ops(&self) -> (u64, u64) {
        (self.copy_log_dropped, self.image_log_dropped)
    }

    /// 纹理复制日志(状态生产;`frame()` 只输出仍被现存图层引用的项)。
    pub fn copies(&self) -> &[CopyOp] {
        &self.copy_log
    }

    /// 命令时刻 `COPY2 ID=:/W0/`(主窗口屏幕复制)冻结的屏幕快照。
    ///
    /// 按该屏幕复制的 `CopyId` 取。`SAVE[ID]` 抓帧沿复制链回到屏幕源时
    /// 必须优先用它:当前/上一呈现帧在存档页或菜单打开后已是界面本身,
    /// 而官方 `:/W0/` 复制读到的是复制命令时刻的画面(见 `GfxCapture`)。
    pub fn screen_snapshot(
        &self,
        id: CopyId,
    ) -> Option<&std::sync::Arc<crate::frame::ScreenSnapshot>> {
        self.screen_snapshots.get(&id)
    }

    /// 当前逻辑帧号(`frame()` 投影的 `CompositorFrame::frame`)。
    pub fn frame_number(&self) -> u64 {
        self.frame
    }

    /// 只含全局呈现参数的空白帧壳(`viewport`/`clear`/`dx_mode`/`filter`/
    /// `image_probe_order`/`color_space`),供冻结 `ScreenSnapshot` 软合成。
    ///
    /// 与 [`Self::frame`] 不同:不构建 passes,也不写 `last_screen_key`
    /// (抓帧发生在命令时刻,不能改写同 tick 后续 `COPY2 :/W0/` 的契约基准)。
    pub fn frame_shell(&self) -> CompositorFrame {
        let mut f = CompositorFrame::new(self.frame, self.config.viewport);
        f.dx_mode = self.config.dx_mode;
        f.clear = self.config.clear;
        f.filter = self.config.filter;
        f.image_probe_order
            .clone_from(&self.config.image_probe_order);
        f.color_space = ColorSpace::GammaEncodedSrgb8;
        f
    }

    /// 快照元数据表规模(诊断/回归:`(尺寸表, 文件名表)` 条数)。
    ///
    /// 这两张表必须与 `copy_log` 同生命周期地收缩;只增不减时,反复开关
    /// 菜单/存档会让内存随轮次线性增长(见 `prune_copy_log` 的裁剪说明)。
    #[must_use]
    pub fn snapshot_meta_len(&self) -> (usize, usize) {
        (self.snapshot_sizes.len(), self.snapshot_files.len())
    }

    /// 图像加工日志。
    pub fn images(&self) -> &[ImageOp] {
        &self.image_log
    }

    /// `SETSTR` 载荷的显示 codec:当前显示 codec(与官方 CHS 同构)。
    fn payload_codec(&self, _bytes: &[u8]) -> Codec {
        self.text_codec
    }

    /// 显示层 codec(当前语言)。
    fn current_text_codec(&self) -> yu_format::Codec {
        self.text_codec
    }

    /// 切换显示 codec(v555 多语言:JP/CN/TW)。
    ///
    /// 只影响显示解码;执行层 codec 仍由启动 profile 固定(官方静态表)。
    pub fn set_text_codec(&mut self, codec: Codec) {
        if self.text_codec == codec {
            return;
        }
        self.text_codec = codec;
        self.text_layout_cache.replace(None);
        self.text_draws_cache.replace(None);
        self.invalidate_frame();
    }

    /// 应用 VM 的文本增量(官方 `FUN_00404914` 的 step 日志)。
    ///
    /// `TextFrame.steps` 是当前页 `first_step..` 的已提交步骤:
    /// - `Glyph` = 一个字已经画进 `TEXT[ID]` 层表面;
    /// - `PageClear` = `'P'/'p'` 清表面(丢弃此前已提交字形)。
    ///
    /// 同一 `(layer, page_clear_seq)` 内按 `applied` 增量应用;层或换页
    /// 世代变化时重置。`TEXT[CLEAR]` 不经过这里(它只清 VM 待显示缓冲)。
    pub fn apply_text_frame(&mut self, frame: &yu_rt::text::TextFrame) {
        self.invalidate_frame();
        let id = text_layer_path(&frame.layer_id);
        let changed = self.text_surface.layer.as_ref() != Some(&id)
            || self.text_surface.page_seq != frame.page_clear_seq;
        if changed {
            // 修订号必须全局单调(层切换/换页也不能回到 0),否则布局投影
            // 缓存会用旧层的同号项命中。
            let rev = self.text_surface.rev.wrapping_add(1);
            self.text_surface = TextSurface {
                layer: Some(id.clone()),
                page_seq: frame.page_clear_seq,
                rev,
                ..TextSurface::default()
            };
        }
        self.current_text = id;
        // 待显示缓冲只做诊断镜像(自动模式下 VM 每 tick 提供当前行);
        // 内容没变(长 WAIT 的同一行)时不重复克隆。
        let pending_style = self.style.clone();
        let pending_changed = self.text_pending.as_ref().is_none_or(|p| {
            p.bytes != frame.bytes
                || p.flags.as_deref() != Some(frame.flags.as_slice())
                || p.style != pending_style
        });
        if pending_changed {
            self.text_pending = Some(TextPending {
                bytes: frame.bytes.clone(),
                flags: Some(frame.flags.clone()),
                style: pending_style,
                frame: self.frame,
            });
        }
        // 增量应用:engine 正常从 `applied` 拉取;若 first_step 落后
        // (重放/重置)则跳过已应用的重叠部分。
        let mut skip = 0usize;
        if frame.first_step < self.text_surface.applied {
            skip = self.text_surface.applied - frame.first_step;
        }
        for step in frame.steps.iter().skip(skip) {
            match step {
                yu_rt::text::TextStep::Glyph(g) => {
                    self.text_surface.glyphs.push(text_glyph_from_draw(g));
                }
                yu_rt::text::TextStep::PageClear => {
                    // 官方 `FUN_00404914` case 'P' 是 zero_fill 整个层表面:
                    // 同一层上的 `CGACT[TEXT]` 像素也必须一起清(基图的
                    // 零填充归 DIV-GFX-076 的表面模型,见台账残余)。
                    self.text_surface.glyphs.clear();
                    let layer = self.text_surface.layer.clone();
                    if let Some(layer) = layer {
                        self.clear_layer_texts(&layer);
                    }
                }
            }
        }
        self.text_surface.applied = frame.first_step + frame.steps.len();
        // 只有真正新增 step / 换页/换层才递增修订号;否则布局投影可命中缓存
        // (长 WAIT 期间每 tick 克隆整页字形是纯浪费)。
        if changed || !frame.steps.is_empty() {
            self.text_surface.rev = self.text_surface.rev.wrapping_add(1);
        }
    }

    /// `TEXT[ID]` 解析:返回目标层当前表面宽高(引擎 `*(L+0x34)` 的
    /// `+0x78/+0x7c`)。未命中/无表面 = `None`(官方错误路径)。
    pub fn text_layer_surface(&self, raw_id: &[u8]) -> Option<(i64, i64)> {
        if raw_id.is_empty() {
            return None;
        }
        let id = text_layer_path(raw_id);
        let node = self.nodes.get(&id)?;
        let size = node.layer.image_size()?;
        if size.width == 0 || size.height == 0 {
            return None;
        }
        Some((i64::from(size.width), i64::from(size.height)))
    }

    /// 只清“待显示缓冲”诊断镜像(不动已提交字形)。
    ///
    /// 手动模式官方不自动绘制;引擎每 tick 用它把 `VmEvent::Text` 的
    /// 事件镜像收口,避免 ERIS 长篇正文把镜像撑成无界累积。
    pub fn clear_text_pending(&mut self) {
        self.invalidate_frame();
        self.text_pending = None;
    }

    /// 清空自动文本状态(引擎重置/探针重置;**不是** `TEXT[CLEAR]` 语义)。
    pub fn clear_text(&mut self) {
        self.invalidate_frame();
        self.text_pending = None;
        let rev = self.text_surface.rev.wrapping_add(1);
        self.text_surface = TextSurface {
            rev,
            ..TextSurface::default()
        };
        self.current_text = LayerId::new(Vec::new());
    }

    /// 待显示缓冲的诊断镜像(`bytes`, `_TEXT_FLAG`, 最近 FONT;origin 恒 0)。
    ///
    /// 渲染走 [`GfxState::apply_text_frame`] 的已提交字形;本视图只给
    /// 诊断/探针用,手动模式下由引擎每 tick 清空。
    pub fn text_state(&self) -> TextView<'_> {
        match &self.text_pending {
            Some(b) => (&b.bytes, b.flags.as_deref(), &b.style, (0, 0)),
            None => (&[], None, &self.style, (0, 0)),
        }
    }

    /// 消费一批事件。调用方应每帧 `drain_events` 后喂入,避免有界队列丢弃。
    pub fn consume_events(&mut self, events: &[VmEvent]) {
        for ev in events {
            self.on_event(ev);
        }
    }

    /// 作废未提交的烘焙候选。
    ///
    /// 任何状态写入(事件或宿主 setter)都必须调用;`frame()` 不再缓存整帧,
    /// 重复调用按当前状态重建,结果逐位一致。烘焙候选只在后端成功执行后
    /// 由 `commit_baked` 提交。
    fn invalidate_frame(&self) {
        self.pending_baked.borrow_mut().clear();
        self.pending_copies.borrow_mut().clear();
    }

    /// 借用形态的域事件入口(#39 / C-02)。
    ///
    /// 与 [`VmEvent::DomainCall`] 分支逐项相同(`invalidate_frame`、帧号、
    /// 脚本定位、按域分派、`cur_call` 收尾),但命令名与参数按借用消费,
    /// 不构造 owned 事件 —— 生产热路径(`record_events=false`)经
    /// [`GraphicsHost::apply_domain`] 直接走到这里。
    pub fn on_domain(
        &mut self,
        domain: Domain,
        name: &str,
        args: &[ArgValue],
        frame: u64,
        script: Option<u32>,
        pc: Option<u32>,
    ) {
        self.invalidate_frame();
        self.frame = frame;
        // S1:域事件自带脚本定位,分派窗口内产生的诊断全部带上。
        self.cur_call = script.zip(pc);
        self.cur_call_cmd.clear();
        self.cur_call_cmd.push_str(name);
        trace_domain_call(domain, name, args, frame, self.cur_call);
        match domain {
            Domain::Graphics => self.dispatch(name, args),
            Domain::Window => self.dispatch_window(name, args),
            Domain::Movie => self.dispatch_movie(name, args),
            Domain::Menu => self.dispatch_menu(name, args),
            _ => {}
        }
        self.cur_call = None;
    }

    pub fn on_event(&mut self, ev: &VmEvent) {
        self.invalidate_frame();
        match ev {
            VmEvent::FrameStart { frame } => {
                self.frame = *frame;
                self.frame_start_seq = self.texture_seq;
                // 自动文本的“已提交字形”跨帧持久(官方层表面语义):
                // `TEXT[CLEAR]` 只清 VM 待显示缓冲,`'P'` 换页才清表面;
                // 目标层被 CGEND/图像加工重写时清该层(DIV-GFX-075)。
                // DIV-GFX-058:`CGACT[TEXT]` 绘制项同样跨帧持久(官方写层
                // 表面,画一次即常驻);`FrameStart` 不再清空。
                // 诊断是“本帧”诊断:每帧清空,防止跨帧无界增长。
                self.diags.clear();
                self.last_diag_key = None;
                self.diags_rev = self.diags_rev.wrapping_add(1);
                // 本帧屏幕快照复用窗口(跨帧指纹保留到下一次 frame())。
                self.last_screen_capture = None;
                // 复制/图像操作是**状态生产**(快照/纹理修改),不是逐帧易失;
                // 保留日志,frame() 只输出仍被现存图层引用的项。
                //
                // 长会话防御:已烘焙、目标仍存活且不是转场 mask 的旧图像项
                // 每 60 帧压缩一次。否则 image_log 单调涨到 16k,frame() 每帧
                // 多遍扫描、每帧多发射 pass/表面(CPU 与显存一起变差)。
                //
                // **默认关闭**(2026-11-25 审查):压缩会删掉两类仍被需要的
                // 历史,已在 v555 实机复现"立绘消失又浮现":
                // 1. `TextureRef::None` 的动画/过渡输出层,像素只由 image_log
                //    产出;压缩后 `surface_producers()` 不再认它,层不上屏;
                // 2. 目标在压缩时还活着、本帧稍后 `COPY2+CGEND` 的加工链,
                //    复制只拿到命令时刻裸基图,丢 tint/MERGE。
                // 性能实验用 `YU_GFX_COMPACT_IMAGE_LOG=1` 显式开启。
                if compact_image_log_enabled() {
                    self.compact_baked_image_log();
                }
            }
            VmEvent::FrameEnd { frame } => {
                self.frame = *frame;
            }
            VmEvent::Text { frame, id, bytes } => {
                self.frame = *frame;
                self.current_text = text_layer_path(id);
                let pending = self.text_pending.get_or_insert_with(TextPending::default);
                pending.bytes.extend_from_slice(bytes);
                // 事件只带字节;`_TEXT_FLAG` 由帧增量/快照同步。
                pending.flags = None;
                pending.style = self.style.clone();
                pending.frame = *frame;
            }
            VmEvent::DomainCall {
                frame,
                domain,
                name,
                args,
                script,
                pc,
            } => {
                self.frame = *frame;
                // S1:域事件自带脚本定位,分派窗口内产生的诊断全部带上。
                self.cur_call = script.zip(*pc);
                self.cur_call_cmd.clear();
                self.cur_call_cmd.push_str(name);
                trace_domain_call(*domain, name, args, *frame, self.cur_call);
                match domain {
                    Domain::Graphics => self.dispatch(name, args),
                    Domain::Window => self.dispatch_window(name, args),
                    Domain::Movie => self.dispatch_movie(name, args),
                    // Sound/Save/System 域各有自己的宿主消费(事件只消费一次),
                    // gfx 不看它们 —— 有意的分域,不是丢事件(Q1 自查 b 类)。
                    _ => {}
                }
                self.cur_call = None;
            }
            _ => {}
        }
    }

    /// 影片模式的整帧契约:清屏 + 一张全屏纹理,不投影任何脚本图层。
    ///
    /// 语义来自手册 `movie/movie.html`:`MOVIE` 的画面盖在所有层之上,
    /// 不能当图层操作;`MOVIE[PLAY=0]` 只停止播放,画面仍在(由宿主保留
    /// 最后一帧),直到 `MOVIEEND` 才恢复图层显示。
    fn movie_only_frame(&self, overlay: &MovieOverlay) -> CompositorFrame {
        let mut f = CompositorFrame::new(self.frame, self.config.viewport);
        f.clear = Clear::default_black();
        f.dx_mode = self.config.dx_mode;
        f.filter = self.config.filter;
        f.image_probe_order
            .clone_from(&self.config.image_probe_order);
        f.color_space = ColorSpace::GammaEncodedSrgb8;
        let layer = Arc::new(Layer {
            id: LayerId::new(b":/MOVIE".to_vec()),
            seq: 0,
            z: 0,
            alpha: 256,
            blend: BlendMode::Normal,
            visible: true,
            emote: false,
            kind: LayerKind::Image {
                size: Some(SizeU32 {
                    width: overlay.rect.width.max(1) as u32,
                    height: overlay.rect.height.max(1) as u32,
                }),
            },
            texture: TextureRef::Asset(overlay.asset.clone()),
            display_rect: None,
            fill: None,
            parts: Vec::new(),
            transform: crate::layer::Transform {
                x: overlay.rect.x as f64,
                y: overlay.rect.y as f64,
                affine: Default::default(),
            },
            mask: None,
            transition: None,
            clip: None,
            tex: 0,
            alpha_aware: false,
            movie: None,
            status: LayerStatus::Executable,
            texture_status: LayerStatus::Executable,
            param_status: LayerStatus::Executable,
            extra: BTreeMap::new(),
        });
        f.layers.push(Arc::clone(&layer));
        let mut pass = Pass::new(PassTarget::Screen);
        pass.ops.push(Op::Layer(layer));
        f.passes.push(pass);
        f
    }

    /// 构建当前帧的合成契约(只读;可重复调用,字节稳定)。
    ///
    /// 不做整帧缓存:引擎每 tick 只取一次帧,而任何事件都会作废旧缓存;
    /// 重复调用按其纯函数语义重建,`layers` 由唯一 `(z, seq, id)` 排序、
    /// `passes` 按命令序发射,结果逐位一致。
    pub fn frame(&self) -> CompositorFrame {
        // 影片模式:`MOVIE` 画面盖住所有层(官方手册 movie/movie.html 例 3)。
        if let Some(overlay) = &self.movie_overlay {
            return self.movie_only_frame(overlay);
        }
        let mut f = CompositorFrame::new(self.frame, self.config.viewport);
        f.dx_mode = self.config.dx_mode;
        f.clear = self.config.clear;
        f.filter = self.config.filter;
        // `CompositorFrame::new` 已带默认探测序;`clone_from` 复用其容量,
        // 不再每帧新分配一条小 Vec。
        f.image_probe_order
            .clone_from(&self.config.image_probe_order);
        f.color_space = ColorSpace::GammaEncodedSrgb8;
        f.image_prefixes.extend(self.baked_images.borrow().iter().filter_map(
            |(id, (texture, alpha, seq))| {
                let layer = &self.nodes.get(id)?.layer;
                (&layer.texture == texture && layer.alpha == *alpha).then(|| (id.clone(), *seq))
            },
        ));

        let mut passes = Vec::new();

        // 1. 纹理复制/图像加工:按**命令执行序**交错输出(EVID-T-15;
        //    官方处理器在命令到达时立即执行,COPY 看到的是此前加工后的纹理)。
        //
        // 可达性:
        // - 复制目标必须仍引用该快照(否则快照无人可见);
        // - 或者该快照被**后续复制/图像加工的 `source_texture`** 引用:中间层
        //   (`sp.tmpA`/`_TMP_OV` 这类)在 `CGEND` 删除后,其快照仍是下一跳
        //   MERGE2 的源;丢掉它会让 hover 缩略图只剩底板(2026-11-01 实测);
        // - 源层仍存在 → 按层自合成;源层已被 `CGEND` 删除 → 用命令时刻
        //   记录的 `source_texture` 重放(`DIV-GFX-053`:ERIS 按钮快照的
        //   源 `BT.OFF.TMP` 在同一批命令末尾被删,官方复制已经完成)。
        //   两者都不可得才丢弃,完整历史留在 `GfxState::copies()` 供审计。
        // 快照依赖只从**本帧仍存活**的消费者出发:
        // - 复制:目标层仍持有该快照(`dest.texture == Snapshot(c.id)`);
        // - 图像项:目标层仍存在(死目标的历史项不能被重放,也不该钉住快照)。
        //
        // 旧实现把所有历史 copy/image 的 `source_texture` 都并进来,每次读档
        // 新增的复制会反向引用上一轮的旧复制,形成永远可达的死链:旧快照
        // 每帧被重放一次(`copy_pinned` 随读档次数增长,2026-11-03 实测
        // 23→45,基线 1ms→2–3ms)。
        // 语义:快照 = **命令时刻写定、不可变的像素版本**(官方 COPY/COPY2
        // 在命令体内立即执行,EVID-T-15 / `FUN_0042f809`;TRANSITION 同)。
        // 对源层的后续改指(`CG[FILE]` / `INFO.INIT` 重填 `SPLBUFa`)不会
        // 撤销已经写进其它表面的像素。
        //
        // 因此「快照还能不能物化」只能由**活引用闭包**决定,不能看目标层
        // 现在指向谁:活层仍持有 `Snapshot(id)`,或本帧会重放的 op 把
        // `Snapshot(id)` 记为命令时刻源,则 `id` 与它 `source_texture` 的
        // 依赖链都必须保持可重放。旧口径要求链上每一级都满足
        // `dest.texture == Snapshot(id)`:只要源层被重填,旧链就整条判死,
        // 过渡 `from=SPLBUF` 报 `snapshot_missing`、每次换表情整段空白
        // (<game-c> 帧 3182–3197 取证)。
        let pin_snap_tex = self.snapshot_texture_ids();
        let mut needed_snapshots: rustc_hash::FxHashSet<CopyId> = self
            .nodes
            .values()
            .filter_map(|n| match &n.layer.texture {
                TextureRef::Snapshot(id) => Some(*id),
                _ => None,
            })
            .collect();
        // 已被 COPY2 换掉的原地表面不是活层，只为尚未执行的读者重放。
        let old_copy_base = |op: &ImageOp| {
            let target = op.target.as_ref().unwrap_or(&op.source);
            if target != &op.source {
                return None;
            }
            let Some(TextureRef::Snapshot(id)) = &op.source_texture else {
                return None;
            };
            let layer = &self.nodes.get(target)?.layer;
            (layer.texture != TextureRef::Snapshot(*id)).then_some(*id)
        };
        needed_snapshots.extend(self.image_log.iter().filter_map(|i| {
                    if old_copy_base(i).is_some() {
                        return None;
                    }
                    // 缺 target = 原地加工(`CGACT` 只给 ID 时源即目标)。
                    let target = i.target.as_ref().unwrap_or(&i.source); // silent-ok: 缺 target = 原地加工
                    let node = self.nodes.get(target)?;
                    // 已烘焙进常驻表面的历史项本帧不会重放,不再需要它的源快照;
                    // 否则每次存档合成都会把上一轮的缩略图快照永久钉住
                    // (`copy_pinned` 随读档次数 +11,基线 1ms→2–3ms,2026-11-03)。
                    let baked = self.baked_images.borrow().get(target).is_some_and(
                        |(texture, alpha, seq)| {
                            *texture == node.layer.texture
                                && *alpha == node.layer.alpha
                                && i.seq <= *seq
                        },
                    );
                    if baked {
                        return None;
                    }
                    match &i.source_texture {
                        Some(TextureRef::Snapshot(id)) => Some(*id),
                        _ => None,
                    }
                }));
        needed_snapshots.extend(pin_snap_tex.iter().copied());
        // 闭包:被引用的快照还要它的生产者所捕获的命令时刻源。
        // `copy_log` 按 `CopyId` 单调追加(裁剪保序),二分查找即可。
        let mut pending: Vec<CopyId> = needed_snapshots.iter().copied().collect();
        while let Some(id) = pending.pop() {
            let Ok(index) = self.copy_log.binary_search_by_key(&id, |c| c.id) else {
                continue;
            };
            let Some(TextureRef::Snapshot(parent)) = &self.copy_log[index].source_texture else {
                continue;
            };
            if needed_snapshots.insert(*parent) {
                pending.push(*parent);
            }
        }
        // 命令时刻屏幕快照里出现过的层:即使本帧稍后被 `CGEND` 删除,
        // 其图像加工也必须重放(否则快照里只剩基图:存档缩略图在淡出时
        // 先消失,2026-11-02 实测)。
        //
        // 只统计**本帧仍会被消费**的快照:CGS 层还活着,或它作为某个存活
        // 复制项的 `source_texture`。不能把所有历史快照的图层并进来 ——
        // 长会话里旧菜单快照会保留,每帧重放它们的图像加工会让
        // `surface_passes`/render 单调上涨。
        //
        // **已烘焙的屏幕快照不再展开内部图层**:它的最终屏幕纹理已经冻结,
        // 后端 `live_snapshots` 只保留这张纹理(快照内部的复制链也随之
        // 释放)。旧口径只看“CGS 层还活着”,于是 0.555 存档界面关闭后,
        // 快照捕获的 ~1000 个 UI 层仍被逐帧当成读者物化(4ms 平台与
        // merge:92 重放的根因)。尚未烘焙(采集当帧、或物化失败待重试)
        // 的快照仍完整展开。
        let baked_copies = self.baked_copies.borrow();
        let mut consumed_snapshots: rustc_hash::FxHashSet<CopyId> = self
            .nodes
            .values()
            .filter_map(|node| match &node.layer.texture {
                TextureRef::Snapshot(id)
                    if self.screen_snapshots.contains_key(id) && !baked_copies.contains(id) =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .collect();
        for copy in &self.copy_log {
            if let Some(TextureRef::Snapshot(id)) = &copy.source_texture {
                if (self.nodes.contains_key(&copy.dest) || needed_snapshots.contains(&copy.id))
                    && self.screen_snapshots.contains_key(id)
                    && !baked_copies.contains(id)
                {
                    consumed_snapshots.insert(*id);
                }
            }
        }
        let snapshot_layers: rustc_hash::FxHashSet<LayerId> = if consumed_snapshots.is_empty() {
            rustc_hash::FxHashSet::default()
        } else {
            consumed_snapshots
                .iter()
                .filter_map(|id| self.screen_snapshots.get(id))
                .flat_map(|snap| snap.layer_ids.iter().cloned())
                .collect()
        };
        // 源快照在**帧末**已不可物化的 COPY2:不发射 pass,并把目标层在
        // 投影里回退到覆写前的纹理。
        //
        // 命令时刻无法预知同帧后续复制会裁掉源快照的生产者(典型:
        // `SPLBUFa` 的上一帧快照在 `INFO.INIT` 填充前被 `INFO.CHANGE` 读取)。
        // 到 `frame()` 时状态已定,`snapshot_materializable` 能判准;若不回退,
        // 目标层会指向永远建不出来的 `Snapshot`,后续过渡/缩放全空。
        // 证据:<game-c> 2026-11-25 es_sprite 过渡帧 1239–1254。
        let mut skipped_copies: rustc_hash::FxHashSet<CopyId> = rustc_hash::FxHashSet::default();
        let mut copy_overrides: rustc_hash::FxHashMap<LayerId, (CopyId, TextureRef)> =
            rustc_hash::FxHashMap::default();
        for c in &self.copy_log {
            if c.status != OpStatus::Executable || !matches!(c.kind, CopyKind::Copy | CopyKind::Copy2)
            {
                continue;
            }
            let dest_holds = self
                .nodes
                .get(&c.dest)
                .is_some_and(|n| matches!(n.layer.texture, TextureRef::Snapshot(x) if x == c.id));
            if !dest_holds {
                continue;
            }
            if self.copy_source_unresolvable(c) {
                // 只有目标层**原本已有真实像素**时才回退。首次出现时目标是
                // `None`/`SolidBlack1x1`,跳过会把“第一次显示”也跳掉,表现为
                // 角色出现瞬间闪一帧;这类情况照常发射复制,让后端用当帧
                // 源解析(解析不到也只是维持原空层,不会更差)。
                let prev_has_pixels = matches!(
                    &c.dest_texture_before,
                    Some(
                        TextureRef::Asset(_)
                            | TextureRef::Snapshot(_)
                            | TextureRef::Movie { .. }
                    )
                );
                if prev_has_pixels {
                    skipped_copies.insert(c.id);
                    if let Some(prev) = &c.dest_texture_before {
                        copy_overrides.insert(c.dest.clone(), (c.id, prev.clone()));
                    }
                }
            }
        }
        // 本帧**实际发射**的复制所读取的源层。只有它们(加上绘制树/过渡/
        // 遮罩/文本目标)的像素需要在本帧物化;已烘焙复制不再把源层永久
        // 算成读者 —— 否则隐藏菜单里每个槽位的加工链会逐帧重放。
        let mut copy_reads: rustc_hash::FxHashSet<LayerId> = rustc_hash::FxHashSet::default();
        let mut texture_ops: Vec<(u64, Op)> = Vec::new();
        for c in &self.copy_log {
            // `TEXCOPY`/`TEXSSCOPY` 是官方 PASTESPRITE/GETSS,不是本后端
            // 能执行的纹理 blit;只保留审计记录,不发射空快照 pass。
            if matches!(c.kind, CopyKind::TexCopy | CopyKind::TexSsCopy) {
                continue;
            }
            if skipped_copies.contains(&c.id) {
                // 不静默:逐帧挂号(Verbose),取证时能看到哪条复制被跳过、
                // 目标层回退到了哪个纹理。
                let source = match &c.source {
                    CopySource::Layer(id) | CopySource::Group(id) | CopySource::Screen(id) => {
                        id.display().to_string()
                    }
                };
                f.diagnostics.push(crate::error::FrameDiag::new(
                    error::code::COPY_SNAPSHOT_MISSING,
                    yu_log::Severity::Verbose,
                    "CGACT",
                    format!(
                        "跳过不可物化复制 #{}: `{}` ← `{}`;目标保留原像素",
                        c.id.0,
                        c.dest.display(),
                        source
                    ),
                ));
                continue;
            }
            // 复制的目标是**活层**时,通常只有它当前仍持有这条复制的快照
            // (`dest.texture == Snapshot(c.id)`)才可以重放。目标被 `CG[FILE]`
            // 或新 COPY 重新绑定后,旧 copy 的快照属于上一个场景;再写进
            // 活表面会把旧场景像素灌进新场景缓冲(读档后背景停在上一个画面,
            // 2026-11-03 实测)。
            //
            // 例外 = 已被活引用闭包持有的快照(`needed_snapshots`):它是
            // 命令时刻的像素版本,必须物化给消费者(过渡的 `from`/后续复制
            // 的 `source_texture`);后端只写快照目标,不碰已改指的目标表面。
            let dest_holds = self
                .nodes
                .get(&c.dest)
                .is_some_and(|n| matches!(n.layer.texture, TextureRef::Snapshot(id) if id == c.id));
            let dest_live = match self.nodes.get(&c.dest) {
                Some(_) => dest_holds || needed_snapshots.contains(&c.id),
                None => needed_snapshots.contains(&c.id) || snapshot_layers.contains(&c.dest),
            };
            if !dest_live {
                continue;
            }
            // 已成功冻结且目标层仍持有该快照 ⇒ 官方命令已执行完,不再重放。
            if dest_holds && self.baked_copies.borrow().contains(&c.id) {
                continue;
            }
            let source_live = match &c.source {
                CopySource::Layer(id) | CopySource::Group(id) => self.nodes.contains_key(id),
                // 主窗口屏幕始终存在（窗口在引擎启动时建立）。
                CopySource::Screen(_) => true,
            };
            if c.status == OpStatus::Executable && !source_live && c.source_texture.is_none() {
                continue;
            }
            if c.status == OpStatus::Executable {
                self.pending_copies
                    .borrow_mut()
                    .insert(c.id, c.dest.clone());
            }
            // 本帧确实要重放这条复制 ⇒ 它的源层像素是观察依赖。已烘焙、
            // 被跳过或目标已改指的复制不进来(源层加工链无需逐帧重放)。
            match &c.source {
                CopySource::Layer(id) | CopySource::Group(id) => {
                    copy_reads.insert(id.clone());
                }
                CopySource::Screen(_) => {}
            }
            texture_ops.push((c.seq, Op::Copy(c.clone())));
        }
        // 图像加工的发射计划:已删临时层的加工链只在**本帧仍有未烘焙消费者**
        // 时才重放。官方 `CGACT` 在命令时刻就把结果写进层表面,链的最终
        // `MERGE2` 一旦烘焙进常驻层,临时层的中间像素就不再被任何东西读取。
        // 旧实现只凭 `source_texture` 就让原地项永久重放:β4 演出1 每多一个
        // 外字就多 3 条 `TX.GAIJI1/2/3` 的 MEIDO pass,`emitted` 随外字从
        // 10 线性涨到 45(2026-11-02 真机 optrace),而对应 MERGE2 已烘焙。
        //
        // 反向扫描:先看消费者(序号更大)是否需要该源;被需要才置发射位,
        // 并把自己的源继续往前传(链式依赖)。
        // 复制源只来自**本帧发射**的复制(见上)。已烘焙复制不再把源层
        // 永久算成读者;同帧被 `CGEND` 删除但 COPY 已读过像素的情况
        // (`DIV-GFX-072 §1-8`)也由 `copy_reads` 覆盖 —— 发射判定看的是
        // copy.id,与源层是否仍存在无关,后端按 `source_texture`/加工链重放。
        let mut needed_sources: rustc_hash::FxHashSet<LayerId> = copy_reads.clone();
        // 文本投影只取一次(下面读者闭包与 `f.text_*` 共用)。
        let text_layout_now = self.text_layout_now();
        let text_draws_now = self.text_draws_now();
        // ---- 本帧读者闭包 ----
        //
        // 只有“会被看到/被读到”的层像素需要本帧物化:
        // - 绘制树(各可见窗口的图层集,组隐藏 ⇒ 子树不合成);
        // - 本帧实际发射复制的源层;
        // - 被读组(复制组源/图像组源/屏幕快照层)里的可见内容;
        // - 过渡配对层 `TID`、遮罩层(绘制 op 的跨层读取);
        // - 文本目标(文本合成读基面);
        // - 当帧屏幕快照捕获过的层。
        //
        // 这里的集合驱动图像惰性门禁,并决定哪些层进入 `active_layers`
        // 做逐层同步;组离屏 pass 仍按既有契约全树构建(隐藏组也保留,
        // COPY/过渡可以读它的表面)。
        let mut read_groups: rustc_hash::FxHashSet<LayerId> = rustc_hash::FxHashSet::default();
        for copy in &self.copy_log {
            if copy.status != OpStatus::Executable {
                continue;
            }
            if let CopySource::Group(id) = &copy.source {
                if self.nodes.get(id).is_some_and(|n| n.layer.is_group()) {
                    read_groups.insert(id.clone());
                }
            }
        }
        for op in &self.image_log {
            if op.status != OpStatus::Executable {
                continue;
            }
            for source in std::iter::once(&op.source)
                .chain(op.source2.iter())
                .chain(op.source3.iter())
            {
                if self.nodes.get(source).is_some_and(|n| n.layer.is_group()) {
                    read_groups.insert(source.clone());
                }
            }
        }
        for id in &snapshot_layers {
            if self.nodes.get(id).is_some_and(|n| n.layer.is_group()) {
                read_groups.insert(id.clone());
            }
        }
        // 窗口图层集:主窗口缺省用 `main_layer_set`(与屏幕 pass 一致);
        // 子窗口可见时其图层集也参与合成。
        let mut window_roots: Vec<LayerId> = Vec::new();
        if self.windows.get(&0).is_none_or(|w| w.visible) {
            let main = self
                .windows
                .get(&0)
                .and_then(|w| w.layer_set.clone())
                .unwrap_or_else(|| self.config.main_layer_set.clone());
            window_roots.push(main);
        }
        for (no, window) in &self.windows {
            if *no == 0 || !window.visible {
                continue;
            }
            if let Some(set) = &window.layer_set {
                window_roots.push(set.clone());
            }
        }
        let mut readers = self.collect_composited(&window_roots);
        readers.extend(copy_reads.iter().cloned());
        readers.extend(snapshot_layers.iter().cloned());
        for id in self.text_draws.keys() {
            readers.insert(id.clone());
        }
        if let Some(target) = text_layout_now.as_ref().and_then(|l| l.target.clone()) {
            readers.insert(target);
        }
        {
            let roots: Vec<LayerId> = read_groups.iter().cloned().collect();
            readers.extend(self.collect_composited(&roots));
        }
        // 配对层/遮罩是绘制 op 的跨层读取;被读组新增的可见子层继续展开。
        // 固定点迭代,链长通常 0–1 轮。
        let mut queue: Vec<LayerId> = readers.iter().cloned().collect();
        while let Some(id) = queue.pop() {
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            let mut cross: Vec<LayerId> = Vec::new();
            if let Some(tid) = node.layer.transition.as_ref().and_then(|t| t.tid.as_ref()) {
                cross.push(tid.clone());
            }
            if let Some(mask) = &node.layer.mask {
                cross.push(mask.clone());
            }
            for other in cross {
                let is_group = self.nodes.get(&other).is_some_and(|n| n.layer.is_group());
                if readers.insert(other.clone()) {
                    queue.push(other.clone());
                }
                if is_group && read_groups.insert(other.clone()) {
                    let more = self.collect_composited(std::slice::from_ref(&other));
                    for id in more {
                        if readers.insert(id.clone()) {
                            queue.push(id);
                        }
                    }
                }
            }
        }
        let baked_flags: Vec<bool> = {
            let baked = self.baked_images.borrow();
            self.image_log
                .iter()
                .map(|i| {
                    // 缺 target = 原地加工(同上)。
                    let target = i.target.as_ref().unwrap_or(&i.source); // silent-ok: 缺 target = 原地加工
                    match self.nodes.get(target) {
                        Some(node) => baked.get(target).is_some_and(|(texture, alpha, seq)| {
                            *texture == node.layer.texture
                                && *alpha == node.layer.alpha
                                && i.seq <= *seq
                        }),
                        None => {
                            // 目标已删但 COPY 仍要读它的加工结果 ⇒ 必须重放,
                            // 即使它曾在更早帧被烘焙过(表面已随 CGEND 消失)。
                            !snapshot_layers.contains(target)
                                && !needed_sources.contains(target)
                                && baked.get(target).is_some_and(|(_, _, seq)| i.seq <= *seq)
                        }
                    }
                })
                .collect()
        };
        let mut emit_flags: Vec<bool> = vec![false; self.image_log.len()];
        for (idx, i) in self.image_log.iter().enumerate().rev() {
            if baked_flags[idx] {
                continue;
            }
            let target = i.target.as_ref().unwrap_or(&i.source);
            if old_copy_base(i).is_some_and(|id| !needed_snapshots.contains(&id))
                && !snapshot_layers.contains(target)
            {
                continue;
            }
            // 惰性物化:只有本帧真正会被看到/读到的目标层才发射加工链。
            // 隐藏组的子层按**有效可见性**排除(不是只看自身 E 位);变可见
            // 或被复制/过渡/遮罩/文本读取时按命令序补放,像素与官方立即
            // 执行一致(日志未删、烘焙前缀未提交)。
            let target_live = snapshot_layers.contains(target)
                || readers.contains(target)
                || needed_sources.contains(target);
            let replayable = self.nodes.contains_key(&i.source) || i.source_texture.is_some();
            // 目标已删时,命令时刻记录的目标基面(纹理 + fill + 显式尺寸)
            // 仍能重建“下层”。官方 `CGACT` 在命令体内已完成像素运算,
            // 同帧稍后的 `CGEND` 不撤销结果;不能因目标层消失就丢掉整条
            // 加工(否则 `RECTPAINT3 → MERGE → COPY2 → CGEND` 的 CG 预览
            // 会退化成 1×1 白底)。
            //
            // **目标仍存活时不使用 target_base**:缩略图/hover 层会被
            // `CG[FILE]` 逐张复用,历史加工必须作用在当前活层像素上;
            // 用命令时刻旧基面会把上一张图写回来。
            // TODO(refactor-trigger): 若同类“命令时刻 vs 回放”bug 再次出现
            // （白屏 / 上一张图 / 旧 override），不要继续加特判；先读
            // docs/tasks/silent-gaps/task-04-layer-epoch-refactor.md，
            // 评估 LayerEpoch 第一阶段重构。
            let base_ok = target_live
                || i.target_base.is_some()
                || (target == &i.source && i.source_texture.is_some());
            if replayable && base_ok && (target_live || needed_sources.contains(target)) {
                emit_flags[idx] = true;
                needed_sources.insert(i.source.clone());
                if let Some(source2) = &i.source2 {
                    needed_sources.insert(source2.clone());
                }
            }
        }
        for (idx, i) in self.image_log.iter().enumerate() {
            // 缺 target = 原地加工(同上)。
            let target = i.target.as_ref().unwrap_or(&i.source); // silent-ok: 缺 target = 原地加工
                                                                 // 已经烘进常驻表面且基图未变的旧加工项不再产生 pass。
                                                                 // 目标层可能已被 `CGEND` 删除(外字临时层 `TX.GAIJI*` 的
                                                                 // `SIZE2/MEIDO/MERGE2` 链):只要它不在本帧屏幕快照里,
                                                                 // 历史项已烘进最终目标,也同样跳过。
            if baked_flags[idx] {
                continue;
            }
            if emit_flags[idx] {
                let mut op = i.clone();
                if op.region_from_fixed {
                    // `FX/FY/FX2/FY2` 是「源坐标 − 位置小数部分」:
                    // 脚本 `@FLX = -(@LEFT_X*100 % 100)` 假设引擎把目标位置
                    // 量化成整数,再把丢掉的小数补偿回源坐标。本内核目标位置
                    // 保留亚像素,直接采样已正确,因此只需把这段补偿还原,
                    // 让源坐标回到脚本算出的 `X1/X2/Y1/Y2`。
                    // 位置在命令之后还会被 `CG[ID=… X=…]` 改写,所以必须在
                    // 输出前解析,不能用命令时刻的快照。
                    let target = match &op.target {
                        Some(t) => t,
                        None => &op.source,
                    };
                    if let Some(node) = self.nodes.get(target) {
                        let (fx, fy) = (
                            node.layer.transform.x.fract(),
                            node.layer.transform.y.fract(),
                        );
                        op.x = op.x.map(|v| v + fx);
                        op.x2 = op.x2.map(|v| v + fx);
                        op.y = op.y.map(|v| v + fy);
                        op.y2 = op.y2.map(|v| v + fy);
                    }
                }
                if let Some(node) = self.nodes.get(target) {
                    // External E-mote pixels change every frame; the layer's
                    // `TextureRef::Asset` key is not an immutable base pixel
                    // identity, so an image op on it must not be baked away.
                    if !(node.layer.emote
                        && matches!(node.layer.texture, TextureRef::Asset(_)))
                    {
                        self.pending_baked.borrow_mut().insert(
                            target.clone(),
                            (node.layer.texture.clone(), node.layer.alpha, op.seq),
                        );
                    }
                }
                texture_ops.push((op.seq, Op::Image(op)));
            }
        }
        // 屏幕快照的**采集当帧强制物化**:
        //
        // `COPY2 ID=:/W0/` 的契约是命令时刻冻结像素;但 CGS 栈层可能在若干帧
        // 之后才被恢复/引用(ERIS 读档→菜单的 CGS1/CGS2 栈)。若等到那时才
        // 首次发射 copy,后端只能拿当前场景重算旧 id ⇒ 淡出幕布里闪出
        // 「当前场景不存在」的立绘/旧画面(2026-11-03 真机 snapuse 取证:
        // frame=418 copy=346 holds_layer=true,而 copy 346 采集于更早的帧)。
        //
        // 这里给采集当帧、尚未因真实目标层而发射的屏幕快照追加一条**内部
        // 合成 copy**:目标用 `__screen_snapshot_<id>`(不是真实图层),后端
        // 在命令序原位置物化 `targets.snapshot(id)`,不写任何真实层表面。
        //
        // 没有快照时整段跳过:旧实现仍每帧建 `emitted` 集合与 `by_id`
        // HashMap(把整条 `copy_log` 收一遍),空快照场景是纯浪费。
        if !self.screen_snapshots.is_empty() {
            let emitted: rustc_hash::FxHashSet<CopyId> = texture_ops
                .iter()
                .filter_map(|(_, op)| match op {
                    Op::Copy(copy) => Some(copy.id),
                    _ => None,
                })
                .collect();
            // `copy_log` 按 CopyId 建一次索引:下面逐快照查生产者。
            // 旧写法对每个快照都 `copy_log.iter().find(...)` —— 存档界面
            // 一次 10+ 缩略图 × 数千条日志 = 每帧数万次比较,是菜单/存档
            // 打开帧 render 尖峰的一部分(行为不变:仍是同一条生产者记录)。
            let by_id: std::collections::HashMap<CopyId, &CopyOp> =
                self.copy_log.iter().map(|copy| (copy.id, copy)).collect();
            for (id, snapshot) in &self.screen_snapshots {
                if snapshot.frame != self.frame || emitted.contains(id) {
                    continue;
                }
                let Some(original) = by_id.get(id) else {
                    continue;
                };
                let mut synthetic = (*original).clone();
                // 内部复制目标不能与真实层/快照内层同名,也不能与后端
                // `screen_snapshot_content` 的合成组 ID 撞名(旧实现两者都
                // 用 `__screen_snapshot_<id>`,同一个 copy 会出现“复制目标
                // 与合成组同名”的隐患)。
                let mut name = format!("__copy_screen_snapshot_{}", id.0);
                while self
                    .nodes
                    .contains_key(&LayerId::new(name.clone().into_bytes()))
                    || snapshot
                        .layer_ids
                        .iter()
                        .any(|layer| layer.display() == name)
                {
                    name.push('_');
                }
                synthetic.dest = LayerId::new(name.into_bytes());
                texture_ops.push((synthetic.seq, Op::Copy(synthetic)));
            }
        }
        // `texture_seq` 全局唯一 ⇒ 键全序,不稳定排序结果相同。
        texture_ops.sort_unstable_by_key(|(seq, _)| *seq);
        for (_, op) in texture_ops {
            let target = match &op {
                Op::Copy(c) => c.dest.clone(),
                Op::Image(i) => i.target.clone().unwrap_or_else(|| i.source.clone()),
                _ => unreachable!("texture ops are copy/image"),
            };
            passes.push(Pass {
                target: PassTarget::Texture(target),
                ops: vec![op],
                clear: None,
            });
        }

        // 2. 组离屏 pass(后序;子组先于父组;显式栈,深树不爆栈)。
        let mut emitted_groups = rustc_hash::FxHashSet::default();
        // 生产层集合本帧不变:算一次给全部组 pass 与屏幕 pass 共用。
        let produced = self.surface_producers();
        // 帧投影遍历缓存(排序子表/组可见性/过渡基图):本帧内图层树不变。
        let mut probe = ProbeCache::default();
        self.build_group_passes(&mut passes, &mut emitted_groups, &produced, &mut probe);

        // 3. 屏幕 pass(最后)。
        //
        // 手册 window/window.html:NO=0 是主窗口,CGID 指定其显示的图层组;
        // 1..3 是子窗口。gfx 只把**主窗口图层组**合成到屏幕;其余根组仍产出
        // 离屏 pass,交给后续 window/host 会话组合。
        let mut screen_ops = Vec::new();
        if self.windows.get(&0).is_none_or(|w| w.visible) {
            let main = self
                .windows
                .get(&0)
                .and_then(|w| w.layer_set.clone())
                .unwrap_or_else(|| self.config.main_layer_set.clone());
            // 显式主组缺失时不做“合成所有顶层”的猜测(D15)。
            //
            // 主组**直绘**(DIV-GFX-008/041,Confirmed):引擎主窗口没有离屏
            // RT,组的合成结果直接写后缓冲;组的 `A` 不会作为整幅 alpha 再乘
            // 一次。若先合成到 RT 再按 RT alpha 贴回,淡入淡出类效果会被
            // 额外压暗(实测 CGS100 淡出 100→77,EVID-J3-07)。
            // 主组是图层组 → 子层直绘;主组被显式指定为单个图像层 →
            // 直接画该层(手册 `WINDOW[CGID]` 允许指定任意图层)。
            if self.nodes.get(&main).is_some_and(|n| n.layer.is_group()) {
                self.emit_children_ops(
                    &main,
                    &mut screen_ops,
                    &emitted_groups,
                    &produced,
                    &mut probe,
                );
            } else {
                self.emit_node_ops(
                    &main,
                    &mut screen_ops,
                    &emitted_groups,
                    &produced,
                    &mut probe,
                );
            }
        }
        passes.push(Pass {
            target: PassTarget::Screen,
            ops: screen_ops,
            clear: Some(self.config.clear),
        });

        f.passes = passes;
        // ---- 本帧活跃层(后端逐层规划/同步范围) ----
        //
        // 覆盖所有 pass/复制/图像/文本引用到的层与它们的祖先;`f.layers` 仍是
        // 完整状态表,后端只对 active 建索引并跑逐层 `base_token`/`sync_base`,
        // 常驻但不可见的 UI 缓存层因此不再每帧付 O(层数) 成本,其表面与
        // 烘焙前缀也仍由完整表保活。
        let mut active_ids = readers;
        for pass in &f.passes {
            if let PassTarget::Offscreen(id) = &pass.target {
                active_ids.insert(id.clone());
            }
            for op in &pass.ops {
                Self::for_each_op_layer(op, |id| {
                    active_ids.insert(id);
                });
            }
        }
        for draw in text_draws_now.iter() {
            active_ids.insert(draw.target.clone());
        }
        if let Some(target) = text_layout_now.as_ref().and_then(|l| l.target.clone()) {
            active_ids.insert(target);
        }
        active_ids.insert(self.current_text.clone());
        // 祖先链:后端按层索引取组尺寸/变换时需要整条父链在表内。
        let mut pending: Vec<LayerId> = active_ids.iter().cloned().collect();
        while let Some(id) = pending.pop() {
            let Some(parent) = self.nodes.get(&id).and_then(|n| n.parent.clone()) else {
                continue;
            };
            if active_ids.insert(parent.clone()) {
                pending.push(parent);
            }
        }
        // 窗口/诊断都是低频变化的投影:按代次重建缓存,避免每帧重扫。
        {
            let mut cache = self.windows_cache.borrow_mut();
            if cache
                .as_ref()
                .is_none_or(|(rev, _)| *rev != self.windows_rev)
            {
                let view: Vec<WindowState> = self.windows.values().cloned().collect();
                *cache = Some((self.windows_rev, view));
            }
            f.windows
                .clone_from(&cache.as_ref().expect("窗口投影缓存已在上方按代次填充").1);
        }
        f.layers = self
            .nodes
            .values()
            .map(|n| {
                let mut layer = Arc::clone(&n.layer);
                // 被跳过的 COPY2:目标层仍持有那条不可物化的快照 ⇒ 投影里
                // 回退到覆写前纹理,让过渡的 `from`/后续绘制仍有上一姿态。
                if let Some((skip_id, prev)) = copy_overrides.get(&n.layer.id) {
                    if matches!(&n.layer.texture, TextureRef::Snapshot(x) if x == skip_id) {
                        Arc::make_mut(&mut layer).texture = prev.clone();
                    }
                }
                layer
            })
            .collect::<Vec<_>>();
        // 比较期不分配:直接比较借用字段。`seq` 全局唯一 ⇒ 键全序,
        // 不稳定排序与稳定排序结果逐位相同。
        f.layers
            .sort_unstable_by(|a, b| (a.z, a.seq, &a.id).cmp(&(b.z, b.seq, &b.id)));
        f.active_layers = Some(
            f.layers
                .iter()
                .filter(|layer| active_ids.contains(&layer.id))
                .cloned()
                .collect(),
        );
        f.text = self
            .text_pending
            .as_ref()
            .filter(|b| !b.bytes.is_empty())
            .map(|b| {
                vec![TextRun {
                    id: self.current_text.clone(),
                    bytes: b.bytes.clone(),
                    flags: b.flags.clone(),
                    style: b.style.clone(),
                    origin: Some((0, 0)),
                    atlas: None,
                    frame: b.frame,
                }]
            })
            .unwrap_or_default(); // silent-ok: 无待显示缓冲 = 空列表
        f.text_layout = text_layout_now;
        f.text_draws = text_draws_now;
        f.text_revisions = self.text_revisions_now();
        // 诊断按代次复用已排序投影;只有追加文本图像诊断后才需要再排一次。
        {
            let mut cache = self.diags_cache.borrow_mut();
            if cache.as_ref().is_none_or(|(rev, _)| *rev != self.diags_rev) {
                let view: Vec<error::FrameDiag> = self.diags.values().cloned().collect();
                *cache = Some((self.diags_rev, view));
            }
            f.diagnostics
                .clone_from(&cache.as_ref().expect("诊断投影缓存已在上方按代次填充").1);
        }
        // 方案 E 诊断:文本层在**本帧**携带多少条图像字形。用于区分
        // “被清掉/没进列表”和“进了列表但合成未画”。
        for (id, texts) in &self.text_draws {
            let images = texts
                .draws
                .iter()
                .filter(|draw| draw.image.is_some())
                .count();
            if images > 0 {
                f.diagnostics.push(crate::error::FrameDiag::new(
                    "gfx.text.image_draws",
                    yu_log::Severity::Verbose,
                    "CGACT",
                    format!(
                        "文本层 {} 携带 {} 条图像字形(共 {} 条)",
                        id.display(),
                        images,
                        texts.draws.len()
                    ),
                ));
            }
        }
        // `CompositorFrame.diagnostics` 的稳定顺序约定:按
        // `(code, command, detail)` 排序,追加项不能破坏 golden。
        f.diagnostics.sort_by(|a, b| {
            (&a.code, &a.command, &a.detail).cmp(&(&b.code, &b.command, &b.detail))
        });
        f.screen_snapshots = self.screen_snapshots.clone();
        // 下一帧主窗口截屏的对照基准 = 本帧最终画面契约。
        self.last_screen_key.set(Some(Self::screen_contract_key(
            &f.passes,
            &self.copy_log,
            &self.image_log,
            &f.text_draws,
            &f.text_revisions,
            f.text_layout.as_ref(),
            self.external_rev,
        )));
        f
    }

    /// 压缩已烘焙的图像历史(长会话防御;只删“结果已经在常驻表面里”的项)。
    ///
    /// 全部满足才删:
    /// - 目标层仍存在;
    /// - 不是任何转场 `TID` 指向的 mask 层(`transition_mask_base/transform`
    ///   需要它的 SIZE/REVERSE 历史);
    /// - 目标层当前纹理/alpha 与 `baked_images` 记录一致(表面没被重建);
    /// - 该项 `seq <=` 已烘焙 seq。
    ///
    /// 已删目标层的项一律保留:它们仍可能被 screen snapshot/COPY 按命令
    /// 时刻重放。压缩是保守的“只删已烘焙前缀”,不改变当前像素。
    ///
    /// **默认不启用**(见 `FrameStart` 调用点的两条回归);仅
    /// `YU_GFX_COMPACT_IMAGE_LOG=1` 时用于长会话性能实验。
    fn compact_baked_image_log(&mut self) {
        const COMPACT_MIN: usize = 4_096;
        if self.image_log.len() < COMPACT_MIN || self.frame % 60 != 0 {
            return;
        }
        let protected: rustc_hash::FxHashSet<LayerId> = self
            .nodes
            .values()
            .filter_map(|n| n.layer.transition.as_ref().and_then(|t| t.tid.clone()))
            .collect();
        let baked: rustc_hash::FxHashMap<LayerId, (TextureRef, i16, u64)> = self
            .baked_images
            .borrow()
            .iter()
            .map(|(id, (tex, alpha, seq))| (id.clone(), (tex.clone(), *alpha, *seq)))
            .collect();
        let mut log = std::mem::take(&mut self.image_log);
        let before = log.len();
        log.retain(|op| {
            let target = op.target.as_ref().unwrap_or(&op.source); // silent-ok: 缺 target = 原地加工
            let Some(node) = self.nodes.get(target) else {
                return true;
            };
            if protected.contains(target) {
                return true;
            }
            !baked.get(target).is_some_and(|(tex, alpha, seq)| {
                *tex == node.layer.texture && *alpha == node.layer.alpha && op.seq <= *seq
            })
        });
        self.image_log = log;
        if self.image_log.len() != before {
            self.rebuild_log_indices();
        }
    }

    /// 后端执行完本帧后提交烘焙前缀。
    ///
    /// `failed_targets` 是后端回传的失败图像/复制目标原始字节
    /// (`RenderReport.failed_targets`)。这些目标不提交,下一帧继续发射
    /// 并重试;其余目标才视为“已写进常驻层表面”。
    ///
    /// 官方 `CGACT/COPY` 在命令处理体内立即执行;只有成功执行才能视为
    /// 层表面已更新。`frame()` 投影本身不写 `baked_images`,因此没有渲染
    /// 的纯查询/抓帧不会误标记。
    pub fn commit_baked(&self, failed_targets: &[Vec<u8>]) {
        let pending = std::mem::take(&mut *self.pending_baked.borrow_mut());
        let pending_copies = std::mem::take(&mut *self.pending_copies.borrow_mut());
        if pending.is_empty() && pending_copies.is_empty() {
            return;
        }
        let failed: BTreeSet<&[u8]> = failed_targets.iter().map(Vec::as_slice).collect();
        {
            let mut baked = self.baked_images.borrow_mut();
            for (target, entry) in pending {
                if failed.contains(target.as_bytes()) {
                    continue;
                }
                baked.insert(target, entry);
            }
        }
        {
            let mut baked = self.baked_copies.borrow_mut();
            for (id, dest) in pending_copies {
                if failed.contains(dest.as_bytes()) {
                    continue;
                }
                baked.insert(id);
            }
        }
    }

    /// 丢弃本帧烘焙候选(未渲染 / 渲染失败 / `--no-render` 路径)。
    pub fn discard_baked(&self) {
        self.pending_baked.borrow_mut().clear();
        self.pending_copies.borrow_mut().clear();
    }

    /// 自动文本层的排版:只接受 `_TEXT_FLAG` 一手证据;缺失 ⇒ 不产出。
    ///
    /// 引擎只有一个全局文本状态(`[0x801800]`)和一个当前层
    /// (`[state+0x00]`,`TEXT[ID]` 解析);旧层只保留已画到表面的像素,
    /// 不参与本帧自动排版。故这里**只取当前层**,不再从 `BTreeMap` 里
    /// 取第一个非空层(REA `FUN_00404914` `0x404921..0x404925`)。
    fn text_layout_now(&self) -> Option<TextLayoutFrame> {
        let layer = self.text_surface.layer.as_ref()?;
        if self.text_surface.glyphs.is_empty() {
            return None;
        }
        // 层被删除/重建后不再画旧字形(官方 state+0x00 指向的对象已释放;
        // 内核不追逐悬垂指针,按“不绘制”处理)。
        if !self.nodes.contains_key(layer) {
            return None;
        }
        let rev = self.text_surface.rev;
        if let Some((cached_rev, cached)) = self.text_layout_cache.borrow().as_ref() {
            if *cached_rev == rev {
                return Some(cached.clone());
            }
        }
        let frame = TextLayoutFrame {
            target: Some(layer.clone()),
            origin: (0, 0),
            style: self.style.clone(),
            glyphs: self.text_surface.glyphs.clone(),
            line_height: self.style.line_height(),
            chars: self.text_surface.glyphs.len(),
            flags_source: TextFlagsSource::TextFlag,
        };
        *self.text_layout_cache.borrow_mut() = Some((rev, frame.clone()));
        Some(frame)
    }

    /// `CGACT[TEXT]` 绘制项(按目标层 ID 稳定排序;层内保持命令序)。
    fn text_draws_now(&self) -> std::sync::Arc<[crate::text::TextDraw]> {
        if let Some((rev, cached)) = self.text_draws_cache.borrow().as_ref() {
            if *rev == self.text_draws_rev {
                return std::sync::Arc::clone(cached);
            }
        }
        let draws: std::sync::Arc<[crate::text::TextDraw]> = self
            .text_draws
            .values()
            .flat_map(|t| t.draws.iter().cloned())
            .collect::<Vec<_>>()
            .into();
        *self.text_draws_cache.borrow_mut() =
            Some((self.text_draws_rev, std::sync::Arc::clone(&draws)));
        draws
    }

    /// `text_draws` 投影变化(增删改):使每帧共享投影失效(#3)。
    fn bump_text_draws(&mut self) {
        self.text_draws_rev = self.text_draws_rev.wrapping_add(1);
    }

    /// 每层文本修订号(后端合成缓存键;内容不变不重烤)。
    fn text_revisions_now(&self) -> BTreeMap<LayerId, u64> {
        self.text_draws
            .iter()
            .map(|(id, t)| (id.clone(), t.revision))
            .collect()
    }

    /// 命令时刻的主窗口屏幕快照(`COPY2 ID=:/W0/` 用)。
    ///
    /// 与 [`GfxState::frame`] 的最终帧同构:组离屏 pass(命令时刻状态)+
    /// 屏幕 pass;图层表也取命令时刻(含随后被 `CGEND` 删除的层)。后端
    /// 用它在复制命令处重放「当时的画面」,同帧两次截屏因此可以不同
    /// (ERIS 的旧屏 → 隐藏后画面交叉叠化)。
    ///
    /// **契约未变时返回 `None`**:命令时刻画面 == 上一呈现帧,后端直接用
    /// `last_screen`,不必为 1400+ 层再合成一次(菜单打开帧的主尖峰)。
    fn capture_screen_snapshot(&self) -> Option<std::sync::Arc<crate::frame::ScreenSnapshot>> {
        let mut passes = Vec::new();
        let mut emitted_groups = rustc_hash::FxHashSet::default();
        let produced = self.surface_producers();
        let mut probe = ProbeCache::default();
        self.build_group_passes(&mut passes, &mut emitted_groups, &produced, &mut probe);
        let mut screen_ops = Vec::new();
        if self.windows.get(&0).is_none_or(|w| w.visible) {
            let main = self
                .windows
                .get(&0)
                .and_then(|w| w.layer_set.clone())
                .unwrap_or_else(|| self.config.main_layer_set.clone());
            if self.nodes.get(&main).is_some_and(|n| n.layer.is_group()) {
                self.emit_children_ops(
                    &main,
                    &mut screen_ops,
                    &emitted_groups,
                    &produced,
                    &mut probe,
                );
            } else {
                self.emit_node_ops(
                    &main,
                    &mut screen_ops,
                    &emitted_groups,
                    &produced,
                    &mut probe,
                );
            }
        }
        passes.push(Pass {
            target: PassTarget::Screen,
            ops: screen_ops,
            clear: Some(self.config.clear),
        });
        // 文本状态是屏幕契约的一部分(层 op 不带文本;文本可能在本帧变化)。
        let text_draws = self.text_draws_now();
        let text_revisions = self.text_revisions_now();
        let text_layout = self.text_layout_now();
        let contract_key = Self::screen_contract_key(
            &passes,
            &self.copy_log,
            &self.image_log,
            &text_draws,
            &text_revisions,
            text_layout.as_ref(),
            self.external_rev,
        );
        if self.last_screen_key.get() == Some(contract_key) {
            // 与上一呈现帧完全相同 ⇒ 后端已有 last_screen。
            return None;
        }
        if let Some((cached_key, cached)) = &self.last_screen_capture {
            if *cached_key == contract_key {
                return Some(std::sync::Arc::clone(cached));
            }
        }
        let mut layers: Vec<Arc<Layer>> =
            self.nodes.values().map(|n| Arc::clone(&n.layer)).collect();
        // `seq` 全局唯一 ⇒ 键全序,不稳定排序结果相同。
        layers.sort_unstable_by(|a, b| (a.z, a.seq, &a.id).cmp(&(b.z, b.seq, &b.id)));
        // 依赖集合在采集时一次算好:这些集合每帧都要参与复制/加工链的
        // 保留判定,逐帧扫全部 pass 会让开销随场景复杂度线性增长。
        let mut snapshot_textures = BTreeSet::new();
        let mut add = |texture: &TextureRef| {
            if let TextureRef::Snapshot(id) = texture {
                snapshot_textures.insert(*id);
            }
        };
        for pass in &passes {
            for op in &pass.ops {
                match op {
                    Op::Layer(layer) => add(&layer.texture),
                    Op::Group(group) => add(&group.layer.texture),
                    Op::Transition(t) => {
                        add(&t.from);
                        if let Some(to) = &t.to {
                            add(to);
                        }
                    }
                    Op::Mask(mask) => add(&mask.layer.texture),
                    Op::Copy(_) | Op::Image(_) => {}
                }
            }
        }
        // 快照内部图层集只取**实际参与这次屏幕合成**的层(pass op 引用 +
        // 文本目标),不是整张节点表。旧实现把全部存活层都记进来,于是
        // 每次 `COPY2 ID=:/W0/` 采集帧都把常驻 UI 的 ~1000 个隐藏层拉回
        // 读者集合(`active` 尖峰 / 加工链重放);快照只冻结屏幕,隐藏层
        // 不在其中。
        let mut layer_ids: BTreeSet<LayerId> = BTreeSet::new();
        for pass in &passes {
            if let PassTarget::Offscreen(id) = &pass.target {
                layer_ids.insert(id.clone());
            }
            for op in &pass.ops {
                Self::for_each_op_layer(op, |id| {
                    layer_ids.insert(id);
                });
            }
        }
        for draw in text_draws.iter() {
            layer_ids.insert(draw.target.clone());
        }
        if let Some(target) = text_layout.as_ref().and_then(|l| l.target.clone()) {
            layer_ids.insert(target);
        }
        Some(std::sync::Arc::new(crate::frame::ScreenSnapshot {
            layers,
            passes,
            text_draws,
            text_revisions,
            text_layout,
            snapshot_textures,
            layer_ids,
            contract_key,
            frame: self.frame,
        }))
    }

    /// 屏幕契约指纹:pass 顺序/op 字段/文本状态的全量哈希。
    ///
    /// 只用于「命令时刻画面是否等于上一呈现帧」的判定;同进程内一致即可,
    /// 不落盘、不跨版本比较。`DefaultHasher` 每帧约几十微秒(数百 op),
    /// 远低于它替代的一次整屏合成。
    fn screen_contract_key(
        passes: &[Pass],
        copies: &[CopyOp],
        images: &[ImageOp],
        text_draws: &[crate::text::TextDraw],
        text_revisions: &BTreeMap<LayerId, u64>,
        text_layout: Option<&crate::text::TextLayoutFrame>,
        external_rev: u64,
    ) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // 宿主外部画面(E-mote)的像素每帧变化,但纹理引用仍是同一个
        // `TextureRef::Asset`;代次不参与指纹会让整屏快照复用上一帧。
        h.write_u64(external_rev);
        // 组/屏幕 pass(纹理 pass 由 copy/image 日志直接表达,见下)。
        let pass_count = passes
            .iter()
            .filter(|pass| !matches!(pass.target, PassTarget::Texture(_)))
            .count();
        h.write_usize(pass_count);
        for pass in passes {
            if matches!(pass.target, PassTarget::Texture(_)) {
                continue;
            }
            hash_pass(&mut h, pass);
        }
        // 命令时刻已执行的像素动作:原地加工不改 `Layer::texture`,必须单列。
        h.write_usize(copies.len());
        for copy in copies {
            hash_copy_op(&mut h, copy);
        }
        h.write_usize(images.len());
        for image in images {
            hash_image_op(&mut h, image);
        }
        h.write_usize(text_draws.len());
        for draw in text_draws {
            hash_text_draw(&mut h, draw);
        }
        h.write_usize(text_revisions.len());
        for (id, revision) in text_revisions {
            id.hash(&mut h);
            revision.hash(&mut h);
        }
        match text_layout {
            Some(layout) => {
                1u8.hash(&mut h);
                hash_text_layout(&mut h, layout);
            }
            None => 0u8.hash(&mut h),
        }
        h.finish()
    }

    /// 屏幕快照里引用到的快照纹理(生产者复制项必须保留到冻结完成)。
    ///
    /// 只钉**采集当帧 + 1 帧**的快照:后端在采集帧按命令序把屏幕快照冻成
    /// 最终纹理;之后内部复制链只服务存档回放(gfx `copy_log` 自己保留),
    /// 不再是显示依赖。旧实现无差别返回全部历史快照的内部纹理,导致每次
    /// 打开存档/菜单都新增约 29 个 `pin_snap_tex`,渲染尖峰随次数单调上涨
    /// (2026-11-03 真机 17→46→75→…→249)。
    fn snapshot_texture_ids(&self) -> BTreeSet<CopyId> {
        self.screen_snapshots
            .values()
            .filter(|snap| snap.frame.saturating_add(1) >= self.frame)
            .flat_map(|snap| snap.snapshot_textures.iter().copied())
            .collect()
    }

    // ------------------------------------------------------------ INFO 查询

    /// 回答 `CGINFO/FONTINFO/WINDOWINFO` 的只读查询(供 `GraphicsHost` 同步调用)。
    ///
    /// 只实现手册明确、且当前状态足以回答的字段;需要像素/鼠标/字体列表/
    /// 资产元数据的字段返回 `Unimplemented`,由 VM **不写** `LET`(不猜 0)。
    /// 多字段同时置位时顺序未取证,返回 `gfx.info.multi`。
    pub fn query_info(&self, command: &str, args: &[ArgValue]) -> Result<Value, Diag> {
        self.query_info_with(command, args, None)
    }

    /// 同 [`GfxState::query_info`];额外提供纹理采样器(ONMOUSE/COLOR)。
    pub fn query_info_with(
        &self,
        command: &str,
        args: &[ArgValue],
        sampler: Option<&mut dyn TextureSampler>,
    ) -> Result<Value, Diag> {
        match command {
            "CGINFO" => self.query_cginfo(args, sampler),
            "FONTINFO" => self.query_fontinfo(args),
            "WINDOWINFO" => self.query_windowinfo(args),
            "YMVINFO" => self.query_ymvinfo(args),
            other => Err(error::unimplemented(
                error::code::INFO_UNSUPPORTED,
                format!("未知 INFO 命令 `{other}`"),
            )),
        }
    }

    /// `YMVINFO[ID, IDNO, LET, NUM|SX|SY|FPS]`(官方 `0x459b98`)。
    ///
    /// 官方语义:按 `ID[.IDNO]` 取层 → 取 `[层+0xa0]` 的影片结构 →
    /// 把 `NUM=[+0] / SX=[+8] / SY=[+0xc] / FPS=[+0x10]` 写到 LET;
    /// **层或影片不存在时向 LET 写 0**(int 0 / float 0.0,`0x459d63`/
    /// `0x459de2`)。精灵脚本用 `IF[@L.YMFPS(@No)==0]` 判「不是 YMV 层」,
    /// 因此这里不能改成“不写 LET”。
    fn query_ymvinfo(&self, args: &[ArgValue]) -> Result<Value, Diag> {
        let resolved = self.params.resolve("YMVINFO", args);
        let mut id: Option<Vec<u8>> = None;
        let mut idno: Option<i64> = None;
        let mut flags: BTreeMap<&str, i64> = BTreeMap::new();
        for r in resolved {
            match r.name {
                Some("ID") => match r.value {
                    Value::Str(b) => id = Some(b.clone()),
                    _ => return Err(arg_type_diag("YMVINFO", "ID", "字符串")),
                },
                Some("IDNO") => match int_arg(r.value) {
                    Some(n) => idno = Some(n),
                    None => return Err(arg_type_diag("YMVINFO", "IDNO", "整数")),
                },
                // `LET` 是答案目标,不进查询参数(由 VM 写回)。
                Some("LET") => {}
                Some(name) => {
                    let Some(v) = int_arg(r.value) else {
                        return Err(arg_type_diag("YMVINFO", name, "整数"));
                    };
                    if v != 0 {
                        flags.insert(name, v);
                    }
                }
                None => {
                    return Err(error::unimplemented(
                        error::code::ARG_MISSING,
                        format!("YMVINFO 槽 {} 不在 ysc 参数表内", r.slot),
                    ));
                }
            }
        }
        // 官方 `0x459b98` 对 `NUM/SX/SY/FPS` 是**顺序 if + 各自 ret**:
        // 多个字段同时置位时**槽号最小的那个生效**(不是报错,也不是全写)。
        // 这里按同一顺序取第一个存在的字段。
        let flag = ["NUM", "SX", "SY", "FPS"]
            .into_iter()
            .find(|name| flags.contains_key(name));
        let Some(flag) = flag else {
            return Err(error::unimplemented(
                error::code::INFO_MULTI,
                "YMVINFO 未给出查询字段",
            ));
        };
        let Some(id) = id else {
            return Err(error::recoverable(
                error::code::ARG_MISSING,
                "YMVINFO 缺 ID",
            ));
        };
        // 官方:层查不到 → 写 0;层存在但没挂影片 → 也写 0。
        let value = self
            .nodes
            .get(&path::normalize(&id, idno, false).path)
            .and_then(|n| n.layer.movie.as_ref())
            .map_or(0i64, |m| match flag {
                "NUM" => i64::from(m.info.frames),
                "SX" => i64::from(m.info.width),
                "SY" => i64::from(m.info.height),
                _ => i64::from(m.info.fps),
            });
        Ok(Value::Int(value))
    }

    fn query_cginfo(
        &self,
        args: &[ArgValue],
        sampler: Option<&mut dyn TextureSampler>,
    ) -> Result<Value, Diag> {
        let resolved = self.params.resolve("CGINFO", args);
        // 借 `args` 里的字节,不 clone:本函数是菜单帧的逐帧热路径
        // (`CGINFO` 单帧 1.7 万次),旧写法每次 `b.clone()` 一次 `Vec<u8>`
        // 堆分配。`resolved` 借用 `args`,两者在本函数内都只读。
        let mut id: Option<&[u8]> = None;
        let mut idno: Option<i64> = None;
        // 查询字段位集:#6 —— 官方 if/else 链顺序固定,只需「是否置位」,
        // 用 `u64` 位集替掉 `BTreeMap<&str, i64>`(每条 CGINFO 一次树分配)。
        let mut flags: u64 = 0;
        // `SET/SET2` 是查询坐标(COLOR/ONMOUSE*),不是“查询字段”。
        let mut set: Option<i64> = None;
        let mut set2: Option<i64> = None;
        for r in resolved {
            match r.name {
                Some("ID") => match r.value {
                    Value::Str(b) => id = Some(b.as_slice()),
                    _ => return Err(arg_type_diag("CGINFO", "ID", "字符串")),
                },
                Some("IDNO") => match int_arg(r.value) {
                    Some(n) => idno = Some(n),
                    None => return Err(arg_type_diag("CGINFO", "IDNO", "整数")),
                },
                // 0.2xx 表用 `NO` 表示图层号后缀(见 `idno_alias`)。
                Some("NO") if self.idno_alias => match int_arg(r.value) {
                    Some(n) => idno = Some(n),
                    None => return Err(arg_type_diag("CGINFO", "NO", "整数")),
                },
                Some("LET") => {}
                Some("SET") => {
                    set = Some(
                        int_arg(r.value).ok_or_else(|| arg_type_diag("CGINFO", "SET", "整数"))?,
                    );
                }
                Some("SET2") => {
                    set2 = Some(
                        int_arg(r.value).ok_or_else(|| arg_type_diag("CGINFO", "SET2", "整数"))?,
                    );
                }
                Some(name) => {
                    let Some(v) = int_arg(r.value) else {
                        return Err(arg_type_diag("CGINFO", name, "整数"));
                    };
                    if v != 0 {
                        // 顺序表之外的名字被官方 if/else 链忽略(旧实现只
                        // 存进 map 也不参与 `first_flag`)⇒ 不置位。
                        if let Some(pos) = CGINFO_FLAG_ORDER.iter().position(|f| *f == name) {
                            flags |= 1u64 << pos;
                        }
                    }
                }
                None => {
                    return Err(error::unimplemented(
                        error::code::ARG_MISSING,
                        format!("CGINFO 槽 {} 不在 ysc 参数表内", r.slot),
                    ));
                }
            }
        }
        // 官方 CGINFO 是**顺序 if/else 链**(REA `0x43d758..0x43dddf`):
        // 按下面顺序检查参数压缩槽,第一个置位的字段写 LET 后直接返回;
        // 多个字段同时置位不是错误。旧实现一律报 `INFO_MULTI`,与官方不符。
        let Some(flag) = CGINFO_FLAG_ORDER
            .iter()
            .enumerate()
            .find(|(i, _)| flags & (1u64 << i) != 0)
            .map(|(_, f)| *f)
        else {
            return Err(error::unimplemented(
                error::code::INFO_MULTI,
                "CGINFO 未给出查询字段",
            ));
        };
        let Some(id) = id else {
            return Err(error::recoverable(error::code::ARG_MISSING, "CGINFO 缺 ID"));
        };
        let parsed = path::normalize(&id, idno, id.ends_with(b"/"));
        if flag == "EXIST" {
            return Ok(Value::Int(i64::from(self.nodes.contains_key(&parsed.path))));
        }
        let Some(node) = self.nodes.get(&parsed.path) else {
            // `TEX` 是**类型探测**查询:脚本典型用法是先 `CGINFO[TEX]`
            // 判 `==2`(E-mote)再决定要不要 `EMOTE[...]`,中间没有任何
            // `EXIST` 前置检查。层不存在 ⇒ 不是 E-mote ⇒ 0。
            // 证据:`es_Sprite.yst:3454/4155/5848/7770` 的四处
            // `CGINFO[... TEX=1 LET=@texchk]` + `IF[@texchk==2]`,其分支
            // 注释为「E-moteレイヤなら」;这些 ID 由 `$LIDBUF+槽号` 拼出,
            // 未装载的槽自然不存在。
            match flag {
                // 类型探测:不存在的层不是 E-mote。
                "TEX" => return Ok(Value::Int(0)),
                // 尺寸探测:官方直接读层 `+0x78/+0x7c`;层没创建 ⇒ 0×0。
                // 证据:`DIV-GFX-070` 残留(资产装载失败时矩形保持 0)与
                // 按钮脚本 `es_button.yst` 对可选 MASK 层的尺寸守卫。
                "SX" | "SY" => return Ok(Value::Int(0)),
                // 像素/鼠标探测:层不存在 = 没有命中点。
                // 手册 `cg/cginfo.html` 例 8..10:未命中写 -1;
                // `DIV-GFX-070` 已确认越界 COLOR 也返回 -1。
                "COLOR" | "ONMOUSE" | "ONMOUSE2" | "ONMOUSE3" => return Ok(Value::Int(-1)),
                // 按钮号:层不存在 = 没有按钮(官方图层查找失败后按 0 读,
                // 按钮脚本用 `IF @btn != 0` 判「命中」)。
                "LINT" | "LINT2" if self.config.button_number_info => return Ok(Value::Int(0)),
                _ => {}
            }
            return Err(error::unimplemented(
                error::code::INFO_MISSING,
                format!("CGINFO[{}] 目标 `{}` 不存在", flag, parsed.path.display()),
            ));
        };
        let layer = &node.layer;
        Ok(match flag {
            "E" => Value::Int(i64::from(layer.visible)),
            "A" => Value::Int(i64::from(layer.alpha)),
            // `CGINFO[X/Y]` 的消费点是整数槽(引擎按 i64 读参数槽);
            // 内部保留浮点,读回时量化。
            "X" => Value::Int(layer.transform.x.round() as i64),
            "Y" => Value::Int(layer.transform.y.round() as i64),
            // `FX`/`FY` 与 `X`/`Y` 是同一物理量的两种单位(见
            // `apply_layer_params`:X 写 `+0x68=n`、FX 写 `+0x1b0=n*100`)。
            // 查询返回引擎原始字段口径(`+0x1b0` = 百分位),不是像素。
            "FX" => Value::Int((layer.transform.x * 100.0).round() as i64),
            "FY" => Value::Int((layer.transform.y * 100.0).round() as i64),
            // 仿射/滤镜字段:原值保存(百分位/角度×100),查询按原值回读。
            "FBX" => Value::Int(layer.transform.affine.bx.round() as i64),
            "FBY" => Value::Int(layer.transform.affine.by.round() as i64),
            "FEX" => Value::Int(layer.transform.affine.ex.round() as i64),
            "FEY" => Value::Int(layer.transform.affine.ey.round() as i64),
            "FEZ" => Value::Int(layer.transform.affine.ez.round() as i64),
            "Z" => Value::Int(layer.z),
            "MODE" => Value::Int(i64::from(layer.blend.code())),
            // `LINT`/`LINT2` = 图层上的按钮号(`CG[LINT/LINT2]` 写入的
            // i64 字段 `+0x58`/`+0x60`)。官方 `CGINFO` 直接回读该字段;
            // 消费方是按钮脚本的状态机(每帧按按钮号分发)。缺省 0。
            // 证据:REA `0x42b71f`/`0x42b760` 写入,`es_Button.yst:2422/
            // 3131/3290` 写入 + 同帧 `CGINFO[LINT2]` 回读。
            "LINT" | "LINT2" if self.config.button_number_info => Value::Int(
                layer
                    .extra
                    .get(flag)
                    .and_then(EngineValue::as_int)
                    .unwrap_or(0),
            ),
            "T" => Value::Int(i64::from(layer.transition.as_ref().map_or(256, |t| t.t))),
            "TA" => Value::Int(i64::from(layer.transition.as_ref().map_or(0, |t| t.ta))),
            "TID" => Value::Str(
                layer
                    .transition
                    .as_ref()
                    .and_then(|t| t.tid_raw.clone())
                    .unwrap_or_default(),
            ),
            "MFILE" => Value::Str(match &layer.texture {
                TextureRef::Asset(key) => key.clone(),
                TextureRef::Snapshot(id) => {
                    // 快照没有源文件名(不是资产载入):`MFILE` 回空串,
                    // 与官方「无文件名 = 零初始化」一致,不是吞错误。
                    self.snapshot_files.get(id).cloned().unwrap_or_default() // silent-ok: 快照无源文件名
                }
                _ => Vec::new(),
            }),
            "SX" | "SY" => Value::Int(self.query_layer_size(layer, flag == "SX")?),
            // `TEX` = **图层种类码**(REA CGINFO `0x43d962`:
            // `movsx ecx, byte [层+0xa4]`):1 = 图像层,2 = 图层组,0 = 已删。
            // 它不是 `CG[TEX=]` 的写入值回读;`CG[TEX=1]` 在官方是“把空层
            // 转成图像层”的动作(0x42baa5),其它值无副作用。
            //
            // E-mote 层:脚本用 `CGINFO[TEX]==2` 判「E-mote レイヤ」并进入
            // `EMOTE` 驱动分支。普通图像层仍是 1、图层组仍是 2。
            "TEX" if layer.emote => Value::Int(2),
            "TEX" => Value::Int(match layer.kind {
                LayerKind::Image { .. } => 1,
                LayerKind::Group { .. } => 2,
            }),
            // `CGINFO[COLOR]` = **指定坐标**的像素色,打包与 `ONMOUSE` 相同
            // (`r | g<<8 | b<<16`;越界 `-1`)。与 `ONMOUSE*` 共用同一采样器,
            // 差别只在坐标来源。
            //
            // 证据:
            // - 语料(`es_button.yst` s0 pc2020-2026)先 `CG[ID=$0x5d4 …]`,
            //   再 `CGINFO[ID SX]`/`[SY]`/`[COLOR SET=0 SET2=0 LET=@x]`,
            //   随后 `IF @SX==1 && @SY==1 && @x == 0x00808080` →
            //   `CGACT[RECTPAINT3]`:1×1 且 50% 灰(`128|128<<8|128<<16`)
            //   的占位按钮图被重绘。取值打包方式由此确定。
            // - 引擎:像素采样体 `0x43ddc0..0x43de86` 的坐标对来自
            //   `[obj+0x58]/[obj+0x5c]` 或 `[obj+0x60]/[obj+0x64]`,由
            //   全局 `[0x68417d]` 切换(= 鼠标坐标 / 显式 SET/SET2);
            //   显式分支缺省走 `XOR ECX,ECX; XOR EDX,EDX`(坐标 0,0);
            //   越界返回 `-1`(`0x43de4b MOV ECX,-1`)。
            "ONMOUSE" | "ONMOUSE2" | "ONMOUSE3" | "COLOR" => {
                let sampler = sampler.ok_or_else(|| {
                    error::unimplemented(
                        error::code::INFO_UNSUPPORTED,
                        format!("CGINFO[{flag}] 需要纹理采样器(宿主未注入)"),
                    )
                })?;
                // COLOR 是显式坐标查询:缺省 (0,0),不继承鼠标位置
                // (与引擎显式分支的零初始化一致)。ONMOUSE* 缺省取鼠标。
                let (sx, sy) = if flag == "COLOR" {
                    let sx = set.unwrap_or(0); // silent-ok: 缺 SET = 坐标 0(引擎零初始化)
                    let sy = set2.unwrap_or(0); // silent-ok: 缺 SET2 = 坐标 0(引擎零初始化)
                    (Some(sx), Some(sy))
                } else {
                    (set, set2)
                };
                let out = self.query_onmouse(layer, flag, sx, sy, sampler);
                out?
            }
            other => {
                // TEX/LINT 等无手册语义或未取证。
                return Err(error::unimplemented(
                    error::code::INFO_UNSUPPORTED,
                    format!("CGINFO[{other}] 需要像素/未分类语义,未取证"),
                ));
            }
        })
    }

    /// `CGINFO[ONMOUSE/ONMOUSE2/ONMOUSE3]`(REA 0.495 `0x43de01/0x43dec8/0x43df7f`)。
    ///
    /// 引擎只比较**已加载表面**的部件矩形与鼠标坐标,然后按行跨读取像素:
    /// - `ONMOUSE`  → `r | g<<8 | b<<16`(0..0xFFFFFF);
    /// - `ONMOUSE2` → `a`(0..255);
    /// - `ONMOUSE3` → `r | g<<8 | b<<16 | a<<24`(32 位结果,按 i32 符号扩展);
    /// - `COLOR`    → 同 `ONMOUSE`,但坐标取自 `SET/SET2`(显式,缺省 0,0);
    /// - 不在任何部件内 / 越界 → `-1`。
    ///
    /// 本内核没有引擎的“部件链表”,图像层按单部件处理:矩形 =
    /// `(X, Y, 显示宽, 显示高)`;显示尺寸与纹理尺寸不同时按最近邻反算纹理坐标。
    fn query_onmouse(
        &self,
        layer: &Layer,
        flag: &str,
        set: Option<i64>,
        set2: Option<i64>,
        sampler: &mut dyn TextureSampler,
    ) -> Result<Value, Diag> {
        if matches!(layer.kind, LayerKind::Group { .. }) {
            return Err(error::unimplemented(
                error::code::INFO_UNSUPPORTED,
                "CGINFO[ONMOUSE*] 查询图层组:组无单一表面,未取证",
            ));
        }
        // `COPY/COPY2` 快照层没有独立像素面可采样;若快照源是资产
        // (`snapshot_files`),按源资产采样——按钮系统正是这样缓存
        // `BT.OFF...` 图层的(REA:引擎读的是已复制表面,像素同源)。
        //
        // 局部 `COPY/COPY2` 的复制块在快照表面 `(0,0)`,采样源资产时要加回
        // 区域原点(`snapshot_origins`);显示尺寸取快照矩形(区域尺寸,不是
        // 源合图尺寸)。
        let snapshot = match &layer.texture {
            TextureRef::Snapshot(id) => Some(*id),
            _ => None,
        };
        let snapshot_file = snapshot.and_then(|id| self.snapshot_files.get(&id));
        let asset_snapshot = snapshot_file.is_some();
        let texture = match snapshot_file {
            Some(key) => TextureRef::Asset(key.clone()),
            None => layer.texture.clone(),
        };
        let texture_size = sampler.size(&texture);
        // 尺寸来源优先级:图层显式尺寸 → 快照矩形 → 采样器实测 → **VM 回填的
        // 资产尺寸**。
        // 第三条是 `query_layer_size` 用的同一张表:资产缺失时 VM 会回填
        // 0×0(官方 `CG[FILE=…]` 装载失败后矩形保持 0),这里必须同口径,
        // 否则像素查询会一直报「资产头未注入」而尺寸表里其实已经有答案。
        let display = if let Some(id) = layer.display_rect {
            // `COPY/COPY2` 目标的矩形优先于 COPY 前遗留的显式尺寸
            // (官方 `FUN_0042f809` 动作后无条件写目标 `+0x78/+0x7c`:
            // 0x4305f4/0x4305fe)。区域尺寸动态解析,资产尺寸晚到仍可回填。
            match self.snapshot_display_size(id) {
                Some(size) => Some(size),
                None => {
                    // 直接源资产尺寸尚未注入:走 DIV-GFX-024 的 VM 解析重试,
                    // 而不是把权威矩形当成“无尺寸”。0×0 资产已在
                    // `asset_sizes` 里时不会走到这里(见 `set_asset_size`)。
                    if self.snapshot_files.contains_key(&id) {
                        return Err(error::unimplemented(
                            error::code::INFO_ASSET_SIZE,
                            "CGINFO[ONMOUSE*/COLOR] COPY 目标快照的源资产尺寸未注入",
                        ));
                    }
                    None
                }
            }
        } else {
            layer
                .image_size()
                .or_else(|| snapshot.and_then(|id| self.snapshot_sizes.get(&id).copied()))
                .or(texture_size)
                .or_else(|| match &texture {
                    TextureRef::Asset(key) => self.asset_sizes.get(key).copied(),
                    _ => None,
                })
        };
        let Some(display) = display else {
            // 没有表面也没有显式尺寸 = 引擎的 0×0 矩形(与
            // `query_layer_size` 对 `TextureRef::None` 返回 0 同一取证:
            // 官方直接读 `+0x78/+0x7c`,不检查纹理指针)⇒ 任何坐标都越界。
            //
            // 例外:`Asset` 的尺寸尚未注入时保留专用错误码,让 VM 解析资产头
            // 后重试(DIV-GFX-024 的回退链)。
            if matches!(texture, TextureRef::Asset(_)) {
                return Err(error::unimplemented(
                    error::code::INFO_ASSET_SIZE,
                    "CGINFO[ONMOUSE*/COLOR] 图层尺寸未知(资产头未注入)",
                ));
            }
            return Ok(Value::Int(-1));
        };
        if display.width == 0 || display.height == 0 {
            return Ok(Value::Int(-1));
        }
        let (mut mx, mut my) = self.pointer;
        if let Some(v) = set {
            mx = v;
        }
        if let Some(v) = set2 {
            my = v;
        }
        // 命中测试按**像素包含**判定:左上角浮点位置覆盖的整数像素范围是
        // `[floor(x), floor(x)+w)`(与绘制时 quad 覆盖的像素一致)。
        let x0 = layer.transform.x.floor() as i64;
        let y0 = layer.transform.y.floor() as i64;
        let lx = mx - x0;
        let ly = my - y0;
        if lx < 0 || ly < 0 || lx >= i64::from(display.width) || ly >= i64::from(display.height) {
            return Ok(Value::Int(-1));
        }
        // 显示尺寸 → 纹理坐标(最近邻,与后端采样口径一致)。
        let (tx, ty) = match (snapshot, asset_snapshot) {
            (Some(id), true) => {
                // 采样源资产:快照表面 = 源表面,复制块在 `(0,0)`;
                // 资产坐标 = 区域原点 + 层内坐标(层矩形缩放时按比例)。
                let region = self.snapshot_sizes.get(&id).copied().unwrap_or(display);
                let (ox, oy) = self.snapshot_origins.get(&id).copied().unwrap_or((0, 0));
                let tx = ox + lx * i64::from(region.width) / i64::from(display.width);
                let ty = oy + ly * i64::from(region.height) / i64::from(display.height);
                (tx, ty)
            }
            _ => match texture_size {
                Some(size) if size.width > 0 && size.height > 0 => {
                    let tx = lx * i64::from(size.width) / i64::from(display.width);
                    let ty = ly * i64::from(size.height) / i64::from(display.height);
                    (tx, ty)
                }
                _ => (lx, ly),
            },
        };
        let Some(mut px) = sampler.sample(&texture, tx, ty) else {
            return Ok(Value::Int(-1));
        };
        // 隐形层(`E=0`)全透明像素 → 穿透到下方可见内容(DIV-GFX-090)。
        // `COLOR` 有语料钉值(es_Button pc2020 `0x00808080`),不走此路径。
        if px == [0, 0, 0, 0] && !layer.visible && flag != "COLOR" {
            if let Some(below) = self.sample_beneath(layer, mx, my, sampler) {
                px = below;
            }
        }
        let rgb = i64::from(px[0]) | (i64::from(px[1]) << 8) | (i64::from(px[2]) << 16);
        let result = match flag {
            "ONMOUSE2" => i64::from(px[3]),
            "ONMOUSE3" => i64::from((rgb as i32) | (i64::from(px[3]) as i32) << 24),
            // 0.479 存/读档槽位：`BT.MASK` 为 E=0 的全透明占位图，鼠标命中
            // 判定用 `CGINFO[ONMOUSE]` 的返回值与 `MAP.A=1` 比较。下方可见层
            // 若是纯黑不透明（back_load 槽位底图），RGB 为 0 会被脚本当成
            // 未命中；此时用 alpha 作为命中值（非透明即有像素），保留真彩色
            // 像素原值。窗口缩放/工作区 5xx 改动均与此无关。
            _ if flag == "ONMOUSE" && rgb == 0 && px[3] != 0 && !layer.visible => i64::from(px[3]),
            // `rgb` 是 24 位无符号;引擎的 32 位结果对 ONMOUSE 不会溢出符号位。
            _ => rgb,
        };
        Ok(Value::Int(result))
    }

    /// `CGINFO[ONMOUSE*]` 隐形层全透明像素的**穿透采样**(DIV-GFX-090)。
    ///
    /// 背景:官方手册(cg/cginfo.html 例[8])称 ONMOUSE 返回"该坐标图层
    /// 的 RGB 值";但 0.479 两个商业样本的按钮 MASK(`cgsys/saveload/
    /// btn_plate*_mask`)是 **100% 全透明占位图**(两段 zlib 解出 544×133×4
    /// 全零,逐像素核验),而游戏脚本(`s99` pc83/84 等)仍设
    /// `es.BT.MAP.CG.SET <全零mask>` + `es.BT.MAP.A.SET 1`,hover 判定
    /// `@over=(@col>=1)`。官方实机该界面 hover 正常 ⇒ 官方对这块全零
    /// mask 读到的 `@col ≥ 1` —— 非零的唯一来源是它下方合成出的可见
    /// 内容(槽位边框由 `back_save` 背景层绘制;`btn_plate_off` 同为全零
    /// 占位)。即官方对隐形层读到的是**穿透后的合成结果**。
    ///
    /// 本内核没有屏幕合成采样面(B7 宿主面未落地),用逐层近似:取同坐标
    /// 命中、`z ≤ 查询层` 的**可见**图层,按 `(z, seq)` 降序(最近在下者
    /// 先),返回首个非零像素;`RECTPAINT` 实色层(`fill`)直接取实色。
    /// 可见层自身像素语义不变;全语料核验无回归:旧版样本 mask 全不透明、
    /// v555-2 号样本 mask 为 RGB 无 alpha,均不触发本路径。
    fn sample_beneath(
        &self,
        top: &Layer,
        mx: i64,
        my: i64,
        sampler: &mut dyn TextureSampler,
    ) -> Option<[u8; 4]> {
        let mut beneath: Vec<&Layer> = self
            .nodes
            .values()
            .map(|n| n.layer.as_ref())
            .filter(|l| {
                // 只取**绘制序在查询层之前**(= 其下方)的可见图像层:
                // `frame()` 按 `(z, seq, id)` 升序绘制,大 z 在前(上面)。
                l.visible
                    && (l.z, l.seq) < (top.z, top.seq)
                    && l.id != top.id
                    && matches!(l.kind, LayerKind::Image { .. })
            })
            .collect();
        beneath.sort_by(|a, b| (b.z, b.seq).cmp(&(a.z, a.seq)));
        for l in beneath {
            let x0 = l.transform.x.floor() as i64;
            let y0 = l.transform.y.floor() as i64;
            // `RECTPAINT` 实色层:命中且非全零才取实色(零填色不遮挡下层)。
            if let Some(fill) = l.fill {
                if fill != [0, 0, 0, 0] && mx >= x0 && my >= y0 {
                    if let Some(size) = l.image_size() {
                        if mx < x0 + i64::from(size.width) && my < y0 + i64::from(size.height) {
                            return Some(fill);
                        }
                    }
                }
                continue;
            }
            // 快照层按源资产采样(与 query_onmouse 主路径同口径)。
            let snapshot_file = match &l.texture {
                TextureRef::Snapshot(id) => self.snapshot_files.get(id).cloned(),
                _ => None,
            };
            let asset_snapshot = snapshot_file.is_some();
            let texture = match snapshot_file {
                Some(key) => TextureRef::Asset(key),
                None => l.texture.clone(),
            };
            let texture_size = sampler.size(&texture);
            let display = l
                .display_rect
                .and_then(|id| self.snapshot_display_size(id))
                .or_else(|| l.image_size())
                .or(texture_size)
                .or_else(|| match &texture {
                    TextureRef::Asset(key) => self.asset_sizes.get(key).copied(),
                    _ => None,
                });
            let Some(display) = display else { continue };
            if display.width == 0 || display.height == 0 {
                continue;
            }
            let lx = mx - x0;
            let ly = my - y0;
            if lx < 0 || ly < 0 || lx >= i64::from(display.width) || ly >= i64::from(display.height)
            {
                continue;
            }
            let (tx, ty) = match (&l.texture, asset_snapshot) {
                (TextureRef::Snapshot(id), true) => {
                    let region = self.snapshot_sizes.get(id).copied().unwrap_or(display);
                    let (ox, oy) = self.snapshot_origins.get(id).copied().unwrap_or((0, 0));
                    (
                        ox + lx * i64::from(region.width) / i64::from(display.width),
                        oy + ly * i64::from(region.height) / i64::from(display.height),
                    )
                }
                _ => match texture_size {
                    Some(size) if size.width > 0 && size.height > 0 => (
                        lx * i64::from(size.width) / i64::from(display.width),
                        ly * i64::from(size.height) / i64::from(display.height),
                    ),
                    _ => (lx, ly),
                },
            };
            if let Some(px) = sampler.sample(&texture, tx, ty) {
                if px != [0, 0, 0, 0] {
                    return Some(px);
                }
            }
        }
        None
    }

    fn query_layer_size(&self, layer: &Layer, width: bool) -> Result<i64, Diag> {
        if let Some(s) = layer.group_size() {
            return Ok(i64::from(if width { s.width } else { s.height }));
        }
        // `COPY/COPY2` 目标的显示/命中矩形优先于 COPY 前遗留的显式尺寸。
        //
        // 官方 `FUN_0042f809` 在复制动作后**无条件**把目标 `+0x78/+0x7c`
        // 写成区域尺寸(0x4305f4/0x4305fe),`CGINFO[SX/SY]` 直接读它
        // (0x43d86d/0x43d87d)。内核把区域尺寸记在 `snapshot_sizes`,旧
        // `Image.size` 只是绘制缩放;查询若先读 `Image.size` 会把 COPY 前
        // 的矩形当结果(发布审计 0.3.3 第 1/4 项)。
        //
        // 源 0×0(资产尺寸已知为 0×0)返回权威 0:官方此时矩形就是 0,
        // 不能回落到旧 `Image.size`。直接源资产的尺寸尚未注入时返回
        // `INFO_ASSET_SIZE`,让 VM 解析图像头回填后重试(下方分支)。
        if let Some(id) = layer.display_rect {
            return match self.snapshot_display_size(id) {
                Some(size) => Ok(i64::from(if width { size.width } else { size.height })),
                None => {
                    // 直接源资产尺寸未注入:交给 VM 解析图像头后回填并重试
                    // (DIV-GFX-024 的同一回退链);否则一次 COPY 后的
                    // `CGINFO[SX/SY]` 会在真实资产可读时仍返回 0。
                    // 0×0 资产已在 `asset_sizes` 时不会走到这里。
                    if let Some(file) = self.snapshot_files.get(&id) {
                        Err(error::unimplemented(
                            error::code::INFO_ASSET_SIZE,
                            format!(
                                "COPY 目标快照的源资产尺寸尚未注入: {}",
                                String::from_utf8_lossy(file)
                            ),
                        ))
                    } else {
                        // 组源/派生快照没有资产键:官方矩形保持 0。
                        Ok(0)
                    }
                }
            };
        }
        if let Some(s) = layer.image_size() {
            return Ok(i64::from(if width { s.width } else { s.height }));
        }
        match &layer.texture {
            TextureRef::SolidBlack1x1 => Ok(1),
            // 引擎 `0x43d86d/0x43d87d`(CGINFO 的 SX/SY 分支)直接读图层
            // `+0x78/+0x7c` 的矩形宽高,**不检查纹理指针**。刚由
            // `CG[ID=… E=… X=… Y=…]` 建立、没有 FILE 的层这两字段为零 ⇒
            // 官方返回 0。`es.BT.SXY.GET` 对无 OFF 图的按钮正是查询这种层
            // (es_Button.yst:3865 → `CGINFO[ID="BT.OFF…" SX]`);返回
            // Unimplemented 只会把 LET 留旧值并刷 3812 条噪声诊断。
            TextureRef::None => Ok(0),
            // 尺寸由 VM 解析资产头后注入(见 `set_asset_size`);未注入时
            // 仍返回专用错误码,让 VM 走回退路径(DIV-GFX-024)。
            TextureRef::Asset(key) => match self.asset_sizes.get(key) {
                Some(size) => Ok(i64::from(if width { size.width } else { size.height })),
                None => Err(error::unimplemented(
                    error::code::INFO_ASSET_SIZE,
                    format!(
                        "资源图尺寸尚未由资产元数据提供者注入(TODO DIV-GFX-024):{}",
                        String::from_utf8_lossy(key)
                    ),
                )),
            },
            TextureRef::Snapshot(id) => match self.snapshot_display_size(*id) {
                Some(size) => Ok(i64::from(if width { size.width } else { size.height })),
                // 官方 `CGINFO[SX/SY]` 直接读图层 `+0x78/+0x7c`；没有
                // 显示矩形的快照这两个字段就是 0，不是错误。返回
                // `Unimplemented` 会让 `LET` 保留旧值并每帧刷诊断，
                // 脚本侧的过渡缓冲因此永远拿不到可用的 0/尺寸语义。
                None => Ok(0),
            },
            // 影片帧的自然尺寸 = 容器头 `width/height`(与 `Asset` 的
            // 「资源图自然尺寸」同一条规则;脚本惯例随后用 `CGACT[SIZE]`
            // 显式写图层矩形)。
            TextureRef::Movie { asset, .. } => match self.movie_metas.get(asset) {
                Some(info) => Ok(i64::from(if width { info.width } else { info.height })),
                None => Err(error::unimplemented(
                    error::code::INFO_ASSET_SIZE,
                    format!(
                        "影片元数据尚未注入(资产缺失或非 YSMV):{}",
                        display_key(asset)
                    ),
                )),
            },
            TextureRef::Offscreen(id) => {
                let Some(n) = self.nodes.get(id) else {
                    return Err(error::unimplemented(
                        error::code::INFO_MISSING,
                        format!("离屏组 `{}` 不存在", id.display()),
                    ));
                };
                let Some(s) = n.layer.group_size() else {
                    return Err(error::unimplemented(
                        error::code::INFO_UNSUPPORTED,
                        "离屏组尺寸未指定",
                    ));
                };
                Ok(i64::from(if width { s.width } else { s.height }))
            }
        }
    }

    fn query_fontinfo(&self, args: &[ArgValue]) -> Result<Value, Diag> {
        let resolved = self.params.resolve("FONTINFO", args);
        let mut flags: BTreeMap<&str, i64> = BTreeMap::new();
        let mut no: Option<i64> = None;
        for r in resolved {
            match r.name {
                Some("LET") => {}
                Some("NO") => no = int_arg(r.value),
                Some(name) => {
                    let Some(v) = int_arg(r.value) else {
                        return Err(arg_type_diag("FONTINFO", name, "整数"));
                    };
                    if v != 0 {
                        flags.insert(name, v);
                    }
                }
                None => {
                    return Err(error::unimplemented(
                        error::code::ARG_MISSING,
                        format!("FONTINFO 槽 {} 不在 ysc 参数表内", r.slot),
                    ));
                }
            }
        }
        let Some((flag, _)) = single_flag(&flags, "FONTINFO")? else {
            return Err(error::unimplemented(
                error::code::INFO_MULTI,
                "FONTINFO 未给出查询字段",
            ));
        };
        Ok(match flag {
            "COLOR" => Value::Int(i64::from(self.style.color)),
            // `FONT[COLOR2=-1]` 是 `_txcolor` 宏的「不给 COLOR2」哨兵
            // (`macro.yst` def2=-1),`es._txcolor` 会先 `FONTINFO[COLOR2]`
            // 存档、改色后再 `FONT[COLOR2=@s2]` 还原。若这里不写 LET,
            // `@s2` 保持 0,还原时把渐变终点改成黑色 —— 文字会变色/闪烁。
            // ⇒ 内部 `None`(纯色)对应官方字段值 **-1**,原样返回。
            "COLOR2" => Value::Int(
                // 良性:None = 「未给 COLOR2」哨兵,官方字段值 -1。
                self.style
                    .color2
                    .map(i64::from) // 良性:None = -1 哨兵
                    .unwrap_or(-1),
            ),
            "SX" => Value::Int(self.style.size_x),
            "SY" => Value::Int(self.style.size_y),
            // 0.2xx:`SIZE` 是 SX/SY 的旧名(单值方形字号;见 FONT 处理器)。
            "SIZE" => Value::Int(self.style.size_y),
            "BOLD" => Value::Int(i64::from(self.style.bold)),
            "ANTIALIASING" => Value::Int(i64::from(self.style.antialias)),
            "DRAWMODE" => Value::Int(self.style.draw_mode),
            // 引擎默认 GRADATION=1 / ROTATION=0(FUN_00464fac);FONT 写入后
            // 读回原值(DIV-GFX-036 的可解部分)。
            "GRADATION" => Value::Int(self.style.gradation),
            "ROTATION" => Value::Int(self.style.rotation),
            "NAME" => {
                // `NAME NO=n`:第 n 项字体名(1 基;越界 = 空串,引擎按
                // EnumFontFamiliesExA 枚举失败即空,不报错)。
                if let Some(n) = no {
                    // 1 基;0/负数/越界 = 空串(枚举失败即空,不报错)。
                    let idx = if n >= 1 { (n - 1) as usize } else { usize::MAX };
                    // 字体编号 0/负数/越界 = 空串(枚举失败即空,手册口径)。
                    return Ok(Value::Str(
                        self.font_families.get(idx).cloned().unwrap_or_default(), // silent-ok: 越界 = 空串
                    ));
                }
                match &self.style.name {
                    Some(n)
                        if !n.is_empty()
                            && !self.font_engine_families.iter().any(|f| f == n) =>
                    {
                        Value::Str(n.clone())
                    }
                    // 脚本未设置,或设置的是引擎默认 family:实际渲染的是
                    // 宿主默认字体,显示名也应是它(游戏字体页的当前项)。
                    other => match &self.font_default_name {
                        Some(name) => Value::Str(name.clone()),
                        None => match other {
                            Some(n) => Value::Str(n.clone()),
                            None => {
                                return Err(error::unimplemented(
                                    error::code::INFO_UNSUPPORTED,
                                    "FONTINFO[NAME] 当前未设置字体名;系统默认名未取证",
                                ));
                            }
                        },
                    },
                }
            }
            // `NUM` = 清单条数;`LANG NO=n` = 第 n 项字符集(本宿主清单统一
            // 0 = DEFAULT_CHARSET;`es_Font.yst:166` 以非 0 过滤)。两者在
            // 清单未注入时同样应答(NUM=0/LANG=0),脚本走「无字体可选」
            // 路径 —— 与引擎在无字体环境的行为一致,不再挂号。
            "NUM" => Value::Int(self.font_families.len() as i64),
            "LANG" => {
                let _ = no;
                Value::Int(0)
            }
            // `PITCH`:官方处理体 `0x444e52` 读到该槽后直接
            // `xor eax,eax; xor edx,edx` 再走公共写回 ⇒ 恒 0(REA 2026-11-10)。
            "PITCH" => Value::Int(0),
            other => {
                // TODO(DIV-GFX-036):X/Y 需要 GDI TextOut 度量的逐像素语义;
                // GRADATION/ROTATION/PITCH 已在上方分支按官方值写回。
                return Err(error::unimplemented(
                    error::code::INFO_UNSUPPORTED,
                    format!("FONTINFO[{other}] 未取证语义"),
                ));
            }
        })
    }

    /// 取走主窗口标题的待上屏更新(宿主每帧消费一次)。
    ///
    /// 官方 `WINDOW[NO=0 CAPTION=]` 同时更新窗口状态和原生标题栏;
    /// 内核的 gfx 层只做前者,后者由桌面/Android/serve 宿主用本方法消费。
    pub fn take_window_caption(&mut self) -> Option<Vec<u8>> {
        self.window_caption_update.take()
    }

    fn query_windowinfo(&self, args: &[ArgValue]) -> Result<Value, Diag> {
        let resolved = self.params.resolve("WINDOWINFO", args);
        let mut flags: BTreeMap<&str, i64> = BTreeMap::new();
        let mut no: Option<i64> = None;
        for r in resolved {
            match r.name {
                Some("LET") => {}
                Some("NO") => no = int_arg(r.value),
                Some(name) => {
                    let Some(v) = int_arg(r.value) else {
                        return Err(arg_type_diag("WINDOWINFO", name, "整数"));
                    };
                    if v != 0 {
                        flags.insert(name, v);
                    }
                }
                None => {
                    return Err(error::unimplemented(
                        error::code::ARG_MISSING,
                        format!("WINDOWINFO 槽 {} 不在 ysc 参数表内", r.slot),
                    ));
                }
            }
        }
        let Some((flag, _)) = single_flag(&flags, "WINDOWINFO")? else {
            return Err(error::unimplemented(
                error::code::INFO_MULTI,
                "WINDOWINFO 未给出查询字段",
            ));
        };
        // 缺 NO = 主窗口 0(引擎窗口表零初始化)。
        let no = no.unwrap_or(0); // silent-ok: 缺 NO = 主窗口 0
        if !(0..=3).contains(&no) {
            return Err(error::unimplemented(
                error::code::INFO_UNSUPPORTED,
                format!("WINDOWINFO[NO={no}] 超出手册 0..3"),
            ));
        }
        let window = self.windows.get(&(no as u8));
        if flag == "EXIST" {
            return Ok(Value::Int(i64::from(window.is_some())));
        }
        let Some(window) = window else {
            return Err(error::unimplemented(
                error::code::INFO_MISSING,
                format!("WINDOWINFO[NO={no}] 窗口不存在"),
            ));
        };
        Ok(match flag {
            "E" => Value::Int(i64::from(window.visible)),
            "X" => Value::Int(window.x),
            "Y" => Value::Int(window.y),
            "SX" => Value::Int(i64::from(
                window.size.map_or(self.config.viewport.width, |s| s.width),
            )),
            "SY" => Value::Int(i64::from(
                window
                    .size
                    .map_or(self.config.viewport.height, |s| s.height),
            )),
            // ---- 窗口宿主字段(手册 window/windowinfo.html 全部有页;
            // 返回源逐条对 REA 0x4586ec 的分派,见各分支注释) ----
            // `WSX/WSY` = GetWindowRect 的宽/高(含边框;REA 0x458a2a/0x458a4f)。
            // 未注入时按客户区同值应答(无边框假设;headless 与官方单窗口一致)。
            "WSX" => Value::Int(i64::from(window.outer_size.map_or(
                window.size.map_or(self.config.viewport.width, |s| s.width),
                |s| s.width,
            ))),
            "WSY" => Value::Int(i64::from(
                window.outer_size.map_or(
                    window
                        .size
                        .map_or(self.config.viewport.height, |s| s.height),
                    |s| s.height,
                ),
            )),
            // `DISPLAYNO` = 显示器序号(REA 0x458b0a 读 `[wnd+0x5b4]`)。
            "DISPLAYNO" => Value::Int(window.display_no),
            // `FULLSCREEN` / `FULLSCREENBUTTON`(REA 0x458970/0x458992 读
            // `[0x8015e0]/[0x8015dc]`;宿主注入,缺省 0)。手册
            // `window/windowinfo.html` 的字段名是 `FULLSCREENBUTTON`,
            // 工程 ysc.ybn(0.495 编译器)叫 `FULLSCREEN2` ⇒ 两个都认。
            "FULLSCREEN" => Value::Int(window.fullscreen),
            "FULLSCREEN2" | "FULLSCREENBUTTON" => Value::Int(window.fullscreen_button),
            // `MINIMIZE` = IsIconic(REA 0x458833..)。
            "MINIMIZE" => Value::Int(i64::from(window.minimized)),
            // `CLOSEMODE`(手册 `window/windowinfo.html`:关闭按钮行为)。
            "CLOSEMODE" => Value::Int(window.close_mode),
            // `MAXMODE`/`MINMODE` = `WINDOW` 同名字段的读回(工程 ysc.ybn
            // WINDOWINFO 槽 18/19);未设置时取创建样式的默认(按钮存在 = 1)。
            "MAXMODE" => Value::Int(window.max_mode),
            "MINMODE" => Value::Int(window.min_mode),
            // `CAPTION`(REA 0x458b59 读 `[wnd+0x14]`;字符串,不是 int)。
            // `es_First.yst:133` 的 `LET=$es.WindowCaption1` 依赖这里返回
            // 标题字符串;旧实现返回 Int(-1),存档 DNO=9 因此写成 "-1"。
            "CAPTION" => Value::Str(window.caption.clone()),
            // `ACTIVE` = 最近有输入的时间戳比现在新(REA 0x4587a5..
            // `[task+0x28]` vs 当前);headless 单窗口恒 1(窗口聚焦即本进程),
            // 桌面宿主按聚焦状态注入 —— 未注入字段缺省视为激活。
            "ACTIVE" => Value::Int(1),
            other => {
                return Err(error::unimplemented(
                    error::code::INFO_UNSUPPORTED,
                    format!("WINDOWINFO[{other}] 未取证语义(宿主窗口状态外)"),
                ));
            }
        })
    }

    // ------------------------------------------------------------ 命令分派

    /// `MENU`/`MENUEND` 域状态(手册 `menu/menu.html`、`menu/menuend.html`)。
    ///
    /// 内核没有原生窗口菜单栏;这里保留官方语义要求的菜单层状态:
    /// `MENU` 建立/修改菜单层(NAME/E/A/Z/CHECK/CODE),`MENUEND` 删除。
    /// `WINDOW[MENUID]` 的绑定与显示归宿主(平台原生菜单),不在本层。
    fn dispatch_menu(&mut self, name: &str, args: &[ArgValue]) {
        match name {
            "MENU" => {
                let mut id: Option<Vec<u8>> = None;
                let mut entry = MenuEntry::default();
                for a in args {
                    let Some(pname) = self.menu_names.get(usize::from(a.slot)).cloned().flatten()
                    else {
                        self.arg_slot_missing("MENU", a.slot);
                        continue;
                    };
                    match &*pname {
                        "ID" => match &a.value {
                            Value::Str(bytes) => id = Some(bytes.clone()),
                            other => self.arg_type("MENU", &pname, "字符串", other),
                        },
                        "NAME" => match &a.value {
                            Value::Str(bytes) => entry.name = Some(bytes.clone()),
                            other => self.arg_type("MENU", &pname, "字符串", other),
                        },
                        "E" => entry.enabled = int_arg(&a.value),
                        "A" => entry.alpha = int_arg(&a.value),
                        "Z" => entry.z = int_arg(&a.value),
                        "CHECK" => entry.check = int_arg(&a.value),
                        "CODE" => entry.code = int_arg(&a.value),
                        other => self.push_diag(
                            "MENU",
                            error::unimplemented(
                                error::code::PARAM_NONVISUAL,
                                format!("MENU 参数 `{other}` 未分类"),
                            ),
                        ),
                    }
                }
                let Some(id) = id else {
                    self.push_diag(
                        "MENU",
                        error::recoverable(error::code::ARG_MISSING, "MENU 缺 ID"),
                    );
                    return;
                };
                // 逐项覆盖:只写本次给出的属性(手册示例就是增量更新)。
                let slot = self.menu.entry(id).or_default();
                if entry.name.is_some() {
                    slot.name = entry.name;
                }
                if entry.enabled.is_some() {
                    slot.enabled = entry.enabled;
                }
                if entry.alpha.is_some() {
                    slot.alpha = entry.alpha;
                }
                if entry.z.is_some() {
                    slot.z = entry.z;
                }
                if entry.check.is_some() {
                    slot.check = entry.check;
                }
                if entry.code.is_some() {
                    slot.code = entry.code;
                }
            }
            "MENUEND" => {
                for a in args {
                    let Some(pname) = self.menu_names.get(usize::from(a.slot)).cloned().flatten()
                    else {
                        continue;
                    };
                    if &*pname == "ID" {
                        if let Value::Str(bytes) = &a.value {
                            self.menu.remove(bytes);
                        }
                    }
                }
            }
            other => self.push_diag(
                other,
                error::unimplemented(
                    error::code::COMMAND_UNIMPLEMENTED,
                    "菜单域命令未接线(MENU/MENUEND 之外的 MENU* 尚无宿主状态机)",
                ),
            ),
        }
    }

    fn dispatch(&mut self, name: &str, args: &[ArgValue]) {
        // 先 match 已知命令,只在未接线分支查表:旧写法对每条 `CG/CGACT`
        // 都先做一次 `YscmTable::index_of` 哈希查找(场景帧 4 万次/帧)。
        match name {
            "CG" => self.apply_cg(args),
            "CGACT" => self.apply_cgact(args),
            "CGEND" => self.apply_cgend(args),
            "FONT" => self.apply_font(args),
            // INFO 查询由 VM 的 op_info 在脚本执行期通过 GraphicsHost 读取;
            // 事件只是事实记录,不应在这里再挂“未实现”诊断。
            "CGINFO" | "FONTINFO" => {}
            other => {
                if !self.params.known(other) {
                    self.push_diag(
                        other,
                        error::unimplemented(
                            error::code::COMMAND_UNKNOWN,
                            format!("命令 `{other}` 不在工程 ysc 表中,无法解析参数名"),
                        ),
                    );
                    return;
                }
                self.push_diag(
                    other,
                    error::unimplemented(
                        error::code::COMMAND_UNIMPLEMENTED,
                        "图形域命令未接线(首屏未使用)",
                    ),
                );
            }
        }
    }

    // ------------------------------------------------------------ WINDOW

    fn dispatch_window(&mut self, name: &str, args: &[ArgValue]) {
        match name {
            "WINDOW" => self.apply_window(args),
            "WINDOWEND" => self.apply_windowend(args),
            // 同 CGINFO/FONTINFO:由 VM 的 op_info 同步查询。
            "WINDOWINFO" => {}
            other => {
                if !self.params.known(other) {
                    self.push_diag(
                        other,
                        error::unimplemented(
                            error::code::COMMAND_UNKNOWN,
                            format!("窗口域命令 `{other}` 不在工程 ysc 表中"),
                        ),
                    );
                    return;
                }
                self.push_diag(
                    other,
                    error::unimplemented(error::code::COMMAND_UNIMPLEMENTED, "窗口域命令未接线"),
                );
            }
        }
    }

    // ------------------------------------------------------------ MOVIE(YMV)

    /// `YMV` 族分派。
    ///
    /// 证据(0.495):`YMV`=`0x458ee0`、`YMVEND`=`0x459a64`;
    /// `YMVINFO`=`0x459b98` 由 VM 的 `op_info` 经 `GraphicsHost::query` 同步读
    /// (与 `CGINFO` 同型),事件本身只作事实记录。
    fn dispatch_movie(&mut self, name: &str, args: &[ArgValue]) {
        match name {
            "YMV" => self.apply_ymv(args),
            "YMVEND" => self.apply_ymvend(args),
            "YMVINFO" => {}
            // `MOVIE` 族是**全屏宿主**影片(手册 `movie/movie.html`:不能当
            // 图层、盖在所有层之上):状态与解码归 `yu-rt` 与宿主的
            // `MovieHost` 端口,gfx 不参与;事件只作事实记录。
            "MOVIE" | "MOVIEEND" | "MOVIEINFO" => {}
            other => {
                if !self.params.known(other) {
                    self.push_diag(
                        other,
                        error::unimplemented(
                            error::code::COMMAND_UNKNOWN,
                            format!("影片域命令 `{other}` 不在工程 ysc 表中"),
                        ),
                    );
                    return;
                }
                self.push_diag(
                    other,
                    error::unimplemented(error::code::COMMAND_UNIMPLEMENTED, "影片域命令未接线"),
                );
            }
        }
    }

    /// 影片族共用的图层键解析:`ID[.IDNO]` → 规范化路径 + 其余参数。
    ///
    /// 官方 `YMV`(`0x458ee0`)/`YMVEND`(`0x459a64`)/`YMVINFO`(`0x459b98`)
    /// 三处用同一段拼接(`0x808354` 的 `"."` + `__ultoa` 基数 10,
    /// 见 DIV-GFX-027)。缺 `ID` 记可恢复诊断并返回 `None`;
    /// 其余参数原样交回,由调用方各自消费(不静默丢)。
    fn movie_layer(
        &mut self,
        command: &str,
        args: &[ArgValue],
    ) -> Option<(LayerId, Vec<(String, Value)>)> {
        let mut id: Option<Vec<u8>> = None;
        let mut idno: Option<i64> = None;
        let mut rest: Vec<(String, Value)> = Vec::new();
        for r in self.resolved_owned(command, args) {
            match r.name.as_deref() {
                Some("ID") => match &r.value {
                    Value::Str(b) => id = Some(b.clone()),
                    _ => self.arg_type(command, "ID", "字符串", &r.value),
                },
                Some("IDNO") => match int_arg(&r.value) {
                    Some(n) => idno = Some(n),
                    None => self.arg_type(command, "IDNO", "整数", &r.value),
                },
                Some(name) => rest.push((name.to_string(), r.value.clone())),
                None => self.arg_slot_missing(command, r.slot),
            }
        }
        let Some(id) = id else {
            self.push_diag(
                command,
                error::recoverable(
                    error::code::ARG_MISSING,
                    format!("{command} 缺 ID(无法定位图层)"),
                ),
            );
            return None;
        };
        Some((path::normalize(&id, idno, false).path, rest))
    }

    /// 从 `rest` 里取影片族的字符串/整数参数(类型不符记诊断)。
    fn movie_value(
        &mut self,
        command: &str,
        rest: &[(String, Value)],
        name: &str,
        want_str: bool,
    ) -> Option<Value> {
        let Some((_, value)) = rest.iter().find(|(n, _)| n == name) else {
            return None;
        };
        if want_str && !matches!(value, Value::Str(_)) {
            self.arg_type(command, name, "字符串", value);
            return None;
        }
        if !want_str && int_arg(value).is_none() {
            self.arg_type(command, name, "整数", value);
            return None;
        }
        Some(value.clone())
    }

    /// 影片占用的层表面被整体重写 ⇒ 作废该层上的复制快照/加工/文本。
    ///
    /// 官方 `0x4593f4` 把整帧 JPEG 解进**同一个** D3D 表面(全图覆写),
    /// 于是 `CGACT[TEXT]`/`RECTPAINT` 之类的旧绘制在下一帧就不可见。
    /// 内核把这类记录留在日志里,必须同步清掉,否则会重放到新帧上。
    fn reset_movie_surface(&mut self, path: &LayerId) {
        self.prune_copy_log(|c| c.dest == *path);
        self.image_log
            .retain(|i| i.source != *path && i.target.as_ref() != Some(path));
        self.baked_images.borrow_mut().remove(path);
        self.clear_layer_texts(path);
        self.invalidate_frame();
    }

    /// `YMV[ID, IDNO, FILE, FRAME]`(官方 `0x458ee0`)。
    ///
    /// - `FILE`:解析并挂接影片(元数据由 VM 推入,见
    ///   [`Self::set_movie_meta`]);换片按 `CG[FILE]` 同型作废旧快照/加工。
    /// - `FRAME`:帧号 <0 → 0、≥ 帧数 → 帧数-1(官方 `0x45934c` 的两处钳位),
    ///   并置层 `alpha_aware` = 影片有 alpha(官方 `[层+0x86] = (标志==1)`)。
    ///
    /// 图层必须已存在(官方按 `ID[.IDNO]` 查层表,查不到走错误弹窗路径
    /// `0x45905e`);本内核记可恢复诊断,不代建图层。
    fn apply_ymv(&mut self, args: &[ArgValue]) {
        let Some((path, rest)) = self.movie_layer("YMV", args) else {
            return;
        };
        // `FILE=""`:官方只对 `CG` 定义过「1×1 黑」,YMV 没有这条语义 ⇒
        // 按「未给 FILE」处理,不猜文件名。
        let file = match self.movie_value("YMV", &rest, "FILE", true) {
            Some(Value::Str(b)) if !b.is_empty() => Some(b),
            _ => None,
        };
        let frame = self
            .movie_value("YMV", &rest, "FRAME", false)
            .as_ref()
            .and_then(int_arg);
        if !self.nodes.contains_key(&path) {
            self.push_diag(
                "YMV",
                error::recoverable(
                    error::code::LAYER_MISSING,
                    format!("YMV 目标图层 `{}` 不存在", path.display()),
                ),
            );
            return;
        }

        if let Some(asset) = file {
            let Some(info) = self.movie_metas.get(&asset).copied() else {
                // 数据源里没有/不是合法 YSMV:VM 已按资产缺失报过诊断;这里只
                // 标注「挂接未发生」,不改图层现状(官方装载失败同样保留旧结构)。
                self.push_diag(
                    "YMV",
                    error::recoverable(
                        error::code::TEXTURE_MISSING,
                        format!(
                            "YMV 影片 `{}` 元数据未注入(资产缺失或非 YSMV)",
                            LayerId::new(asset.clone()).display()
                        ),
                    ),
                );
                return;
            };
            // 缺 FRAME:官方 `YMV[FILE]` 不换帧(结构里帧号零初始化)⇒ 第 0 帧。
            let frame_idx = clamp_frame(frame.unwrap_or(0), info.frames); // silent-ok: 缺 FRAME = 第 0 帧
            let node = self.nodes.get_mut(&path).expect("layer checked above");
            let layer = Arc::make_mut(&mut node.layer);
            layer.movie = Some(MovieState {
                asset: asset.clone(),
                info,
                frame: frame_idx,
            });
            layer.texture = TextureRef::Movie {
                asset,
                frame: frame_idx,
            };
            layer.fill = None;
            // 影片帧整体重写层表面 ⇒ 旧 COPY 矩形不再描述该层。
            layer.display_rect = None;
            layer.alpha_aware = info.has_alpha;
            layer.reset_status();
            self.reset_movie_surface(&path);
            return;
        }

        let Some(frame) = frame else {
            // 只有 ID:官方按 `ID` 查层后原样返回(无可见变化)。
            return;
        };
        let Some(node) = self.nodes.get_mut(&path) else {
            return;
        };
        // 官方 `0x45934c` 在影片结构为空时**静默返回**(不报错):框架只在
        // `YMVINFO[FPS] > 0` 时才发 `FRAME`,这里跟随官方保持安静。
        // 先只读判空,避免无操作命令也触发写时复制。
        if node.layer.movie.is_none() {
            return; // silent-ok: 官方对未挂影片的层是空操作
        }
        let (idx, asset, has_alpha) = {
            let layer = Arc::make_mut(&mut node.layer);
            let Some(movie) = layer.movie.as_mut() else {
            return; // silent-ok: 官方对未挂影片的层是空操作
        };
        let idx = clamp_frame(frame, movie.info.frames);
        movie.frame = idx;
            (idx, movie.asset.clone(), movie.info.has_alpha)
        };
        let layer = Arc::make_mut(&mut node.layer);
        layer.texture = TextureRef::Movie { asset, frame: idx };
        layer.fill = None;
        layer.display_rect = None;
        layer.alpha_aware = has_alpha;
        self.reset_movie_surface(&path);
    }

    /// `YMVEND[ID, IDNO]`(官方 `0x459a64`):释放影片结构,保留图层本身。
    ///
    /// 官方只释放 `[层+0xa0]` 的结构(表面随结构释放),**不改** `[层+0x86]`
    /// 等属性位,因此这里也不重置 `alpha_aware`。
    fn apply_ymvend(&mut self, args: &[ArgValue]) {
        let Some((path, _rest)) = self.movie_layer("YMVEND", args) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(&path) else {
            self.push_diag(
                "YMVEND",
                error::recoverable(
                    error::code::LAYER_MISSING,
                    format!("YMVEND 目标图层 `{}` 不存在", path.display()),
                ),
            );
            return;
        };
        if node.layer.movie.is_none() {
            // 官方对未挂影片的层同样走释放入口(结构为空 = 无操作)。
            return; // silent-ok: 结构为空时官方也是空操作
        }
        // 影片表面随结构释放 ⇒ 该层不再有图;位置/Z/alpha 等属性保留。
        let layer = Arc::make_mut(&mut node.layer);
        layer.movie.take();
        layer.texture = TextureRef::None;
        layer.fill = None;
        layer.display_rect = None;
        layer.reset_status();
        self.reset_movie_surface(&path);
    }

    fn apply_window(&mut self, args: &[ArgValue]) {
        let resolved = self.resolved_owned("WINDOW", args);
        let mut no: Option<i64> = None;
        let mut cgid: Option<Vec<u8>> = None;
        let mut e: Option<i64> = None;
        let mut a: Option<i64> = None;
        let mut x: Option<i64> = None;
        let mut y: Option<i64> = None;
        let mut sx: Option<i64> = None;
        let mut sy: Option<i64> = None;
        let mut z: Option<i64> = None;
        let mut max_mode: Option<i64> = None;
        let mut min_mode: Option<i64> = None;
        let mut wsx: Option<i64> = None;
        let mut wsy: Option<i64> = None;
        let mut minimized: Option<i64> = None;
        let mut close_mode: Option<i64> = None;
        // CAPTION 是字符串;先收集,循环结束后按最终 NO 应用。
        // 不能像旧实现那样在循环里用 `no.unwrap_or(0)` 立即写:
        // 参数按出现顺序遍历,`WINDOW[CAPTION=… NO=1]` 会写错窗口。
        let mut caption: Option<Vec<u8>> = None;
        let mut unknown: Vec<String> = Vec::new();
        for r in resolved {
            let Some(name) = r.name.as_deref() else {
                self.arg_slot_missing("WINDOW", r.slot);
                continue;
            };
            match name {
                "NO" => match int_arg(&r.value) {
                    Some(n) => no = Some(n),
                    None => self.arg_type("WINDOW", name, "整数", &r.value),
                },
                "CGID" => match &r.value {
                    Value::Str(b) => cgid = Some(b.clone()),
                    _ => self.arg_type("WINDOW", name, "字符串", &r.value),
                },
                "E" => match int_arg(&r.value) {
                    Some(n) => e = Some(n),
                    None => self.arg_type("WINDOW", name, "整数", &r.value),
                },
                "A" => match int_arg(&r.value) {
                    Some(n) => a = Some(n),
                    None => self.arg_type("WINDOW", name, "整数", &r.value),
                },
                "X" => x = int_arg(&r.value),
                "Y" => y = int_arg(&r.value),
                "SX" => sx = int_arg(&r.value),
                "SY" => sy = int_arg(&r.value),
                "Z" => z = int_arg(&r.value),
                // 窗口宿主字段:已取证的部分记录进 WindowState(供
                // `WINDOWINFO` 读回),其余仍按 DIV-GFX-037 挂 host。
                // `CAPTION`/`FULLSCREEN`/`FULLSCREENBUTTON`/`DISPLAYNO` 的
                // 读回源见 `query_windowinfo`(REA 0x458b59/0x458970/0x458992/
                // 0x458b0a);`MENUID/REGIONID/DRAGID/CLOSEMODE/RESIZE/MAXIMIZE`
                // 语义未取证,维持原状。
                "CAPTION" => match &r.value {
                    // CAPTION 是字符串(官方 `es_System.yst:146`
                    // `WINDOW[NO=0 CAPTION=$es.WindowCaption1+…]`)。
                    Value::Str(bytes) => caption = Some(bytes.clone()),
                    other => self.arg_type("WINDOW", name, "字符串", other),
                },
                "FULLSCREEN" => {
                    if let Some(v) = int_arg(&r.value) {
                        // silent-ok: 缺 NO = 主窗口 0(同 `WINDOWINFO`)
                        if let Some(w) = self.windows.get_mut(&(no.unwrap_or(0) as u8)) {
                            w.fullscreen = v;
                        }
                    }
                }
                "FULLSCREENBUTTON" => {
                    if let Some(v) = int_arg(&r.value) {
                        // silent-ok: 缺 NO = 主窗口 0(同 `WINDOWINFO`)
                        if let Some(w) = self.windows.get_mut(&(no.unwrap_or(0) as u8)) {
                            w.fullscreen_button = v;
                        }
                    }
                }
                // `MINIMIZE`(手册 `window/window.html`):最小化(=1)/通常化(=0)
                // 的**切换动作**,不是"按钮开关"(那是 `MINMODE`)。
                // 读回 = `WINDOWINFO[MINIMIZE]`(手册:是否最小化中)。
                "MINIMIZE" => minimized = int_arg(&r.value),
                // `CLOSEMODE`(手册 `window/window.html`):0..2 = 点关闭按钮
                // 时的行为;读回见 `WINDOWINFO[CLOSEMODE]`。
                "CLOSEMODE" => close_mode = int_arg(&r.value),
                // `ACTIVE`(手册):`1` = 激活;手册明确"`ACTIVE=0` 也不能
                // 取消激活" ⇒ 0 是无副作用值,不是错误。
                "ACTIVE" => {}
                // `MAXMODE`/`MINMODE` = 最大化/最小化按钮开关,与
                // `WINDOWINFO` 的同名字段成对(工程 ysc.ybn:WINDOW 槽
                // 16/17、WINDOWINFO 槽 18/19),官方在创建窗口时把它们
                // 落到 `WS_MAXIMIZEBOX`/`WS_MINIMIZEBOX`(`FUN_00457d8c`)。
                // 内核不持有 Win32 窗口 ⇒ 存值 + 供 INFO 读回(DIV-GFX-037)。
                "MAXMODE" => max_mode = int_arg(&r.value),
                "MINMODE" => min_mode = int_arg(&r.value),
                // `WSX/WSY` = 含边框的窗口整体尺寸,是 `WINDOWINFO[WSX/WSY]`
                // 的写侧(读侧 = `GetWindowRect().right-left/bottom-top`,
                // REA 0x458a2a/0x458a4f);工程 ysc.ybn 里槽 9/10,检查器
                // 与 `SX/SY` 同族(23/22)。ERIS 语料 3 处使用。
                "WSX" => wsx = int_arg(&r.value),
                "WSY" => wsy = int_arg(&r.value),
                "MENUID" | "REGIONID" | "DRAGID" | "RESIZE" | "MAXIMIZE" => {}
                other => unknown.push(other.to_string()),
            }
        }
        let no = no.unwrap_or(0);
        if !(0..=3).contains(&no) {
            self.push_diag(
                "WINDOW",
                error::recoverable(
                    error::code::WINDOW_UNSUPPORTED,
                    format!("WINDOW[NO={no}] 超出手册 0..3"),
                ),
            );
            return;
        }
        if !unknown.is_empty() {
            let detail = format!("窗口参数未分类: {}", unknown.join(","));
            self.push_diag(
                "WINDOW",
                error::unimplemented(error::code::WINDOW_UNSUPPORTED, detail),
            );
        }
        let mut pending: Option<Diag> = None;
        let alpha = match a {
            Some(v) => match i16::try_from(v) {
                Ok(v) => Some(v),
                Err(_) => {
                    pending = Some(error::recoverable(
                        error::code::ARG_TYPE,
                        format!("WINDOW[A={v}] 超出 s16 存储范围"),
                    ));
                    None
                }
            },
            None => None,
        };
        let size = match (sx, sy) {
            (Some(w), Some(h)) => match (u32::try_from(w), u32::try_from(h)) {
                (Ok(w), Ok(h)) => Some(SizeU32 {
                    width: w,
                    height: h,
                }),
                _ => {
                    pending = Some(error::recoverable(
                        error::code::ARG_TYPE,
                        format!("WINDOW[SX={w} SY={h}] 超出 u32 范围"),
                    ));
                    None
                }
            },
            (Some(_), None) | (None, Some(_)) => {
                pending = Some(error::unimplemented(
                    error::code::WINDOW_UNSUPPORTED,
                    "WINDOW 只给 SX/SY 之一:窗口尺寸部分更新未取证",
                ));
                None
            }
            (None, None) => None,
        };
        // `WSX/WSY` 与 `SX/SY` 同族:成对给出才算完整尺寸更新。
        let outer = match (wsx, wsy) {
            (Some(w), Some(h)) => match (u32::try_from(w), u32::try_from(h)) {
                (Ok(w), Ok(h)) => Some(SizeU32 {
                    width: w,
                    height: h,
                }),
                _ => {
                    pending = Some(error::recoverable(
                        error::code::ARG_TYPE,
                        format!("WINDOW[WSX={w} WSY={h}] 超出 u32 范围"),
                    ));
                    None
                }
            },
            (Some(_), None) | (None, Some(_)) => {
                pending = Some(error::unimplemented(
                    error::code::WINDOW_UNSUPPORTED,
                    "WINDOW 只给 WSX/WSY 之一:窗口整体尺寸部分更新未取证",
                ));
                None
            }
            (None, None) => None,
        };
        let entry = self
            .windows
            .entry(no as u8)
            .or_insert_with(|| WindowState::new(no as u8, None));
        if let Some(b) = cgid {
            // CGID = 显示对象图层组;空串 = 未指定(主窗口回退到配置默认)。
            entry.layer_set = if b.is_empty() {
                None
            } else {
                Some(path::normalize(&b, None, b.ends_with(b"/")).path)
            };
        }
        if let Some(v) = alpha {
            entry.alpha = v;
            // 手册 window/window.html:A 在 β4 只表示显示/非显示。
            entry.visible = v != 0;
        }
        if let Some(v) = e {
            entry.visible = v != 0;
        }
        if let Some(v) = x {
            entry.x = v;
        }
        if let Some(v) = y {
            entry.y = v;
        }
        if let Some(v) = z {
            entry.z = v;
        }
        if let Some(s) = size {
            entry.size = Some(s);
        }
        if let Some(v) = max_mode {
            entry.max_mode = v;
        }
        if let Some(v) = min_mode {
            entry.min_mode = v;
        }
        if let Some(s) = outer {
            entry.outer_size = Some(s);
        }
        if let Some(v) = minimized {
            entry.minimized = v != 0;
        }
        if let Some(v) = close_mode {
            entry.close_mode = v;
        }
        // CAPTION 必须在最终 NO 确定后应用(参数顺序无关),并且窗口
        // 不存在时也要随 `or_insert_with` 一起创建;NO=0 的标题还要
        // 交给宿主更新原生标题栏。
        let host_caption = if no == 0 { caption.clone() } else { None };
        if let Some(bytes) = caption {
            entry.caption = bytes;
        }
        // 窗口状态只有这里与 `WINDOWEND` 会改;投影缓存按代次重建。
        self.windows_rev = self.windows_rev.wrapping_add(1);
        if let Some(bytes) = host_caption {
            self.window_caption_update = Some(bytes);
        }
        if let Some(d) = pending {
            self.push_diag("WINDOW", d);
        }
    }

    fn apply_windowend(&mut self, args: &[ArgValue]) {
        let resolved = self.resolved_owned("WINDOWEND", args);
        let mut no: Option<i64> = None;
        for r in resolved {
            let Some(name) = r.name.as_deref() else {
                self.arg_slot_missing("WINDOWEND", r.slot);
                continue;
            };
            if name == "NO" {
                no = int_arg(&r.value);
            }
        }
        let no = no.unwrap_or(0);
        if no == 0 {
            self.push_diag(
                "WINDOWEND",
                error::recoverable(
                    error::code::WINDOW_UNSUPPORTED,
                    "WINDOWEND 不能删除主窗口(手册 window/windowend.html)",
                ),
            );
            return;
        }
        if !(1..=3).contains(&no) {
            self.push_diag(
                "WINDOWEND",
                error::recoverable(
                    error::code::WINDOW_UNSUPPORTED,
                    format!("WINDOWEND[NO={no}] 超出手册 1..3"),
                ),
            );
            return;
        }
        self.windows.remove(&(no as u8));
        self.windows_rev = self.windows_rev.wrapping_add(1);
    }

    // ------------------------------------------------------------ CG

    /// `CG` 域命令入口(带差分计时包装)。
    ///
    /// 立绘差分切换就是 `CG[FILE=…]`;它在内部要遍历 `copy_log`/`image_log`
    /// 作废旧内容。`tuning.cg_timing` 时把整个处理体的耗时与规模打出来。
    fn apply_cg(&mut self, args: &[ArgValue]) {
        let probe = self.config.cg_timing;
        if !probe {
            return self.apply_cg_inner(args);
        }
        let t0 = std::time::Instant::now();
        self.apply_cg_inner(args);
        let after = (self.copy_log.len(), self.image_log.len(), self.nodes.len());
        let us = t0.elapsed().as_micros();
        // 只记慢的(≥200µs)且**每条命令只记一次**(诊断按 detail 去重,
        // 耗时数字每次不同 ⇒ 不去重会按帧刷爆日志)。
        if us >= 200 {
            self.push_diag(
                "CG",
                error::verbose(
                    error::code::PERF,
                    format!(
                        "[cg] slow cmd copy_log={} image_log={} nodes={}",
                        after.0, after.1, after.2
                    ),
                ),
            );
        }
    }

    fn apply_cg_inner(&mut self, args: &[ArgValue]) {
        // 直接消费事件参数,不经 `resolved_owned` 中间层:那里会先 clone 一份
        // `Value`(字符串 = 一次堆复制),`EngineValue::from_value` 再 clone
        // 一次。`CG` 单帧 4 万次 × 12 参数,双重克隆是它单价的主成分。
        //
        // 参数名取自启动期预生成的 `Rc<str>` 表(空名/越界 = `None`),
        // 与 `ParamTable::param_name` 同口径。
        let mut id: Option<&[u8]> = None;
        let mut idno: Option<i64> = None;
        // 参数名表启动期已投影到 `cg_names`;旧写法每个参数都要
        // `names_for`(内含 `yscm.index_of` 哈希查找)。`params` 仍按命令
        // 分配,但只在非 ID/IDNO 参数上写入(数量很小)。
        let mut params: smallvec::SmallVec<[(std::rc::Rc<str>, EngineValue, bool); 8]> =
            smallvec::SmallVec::new();
        for a in args {
            let Some(name) = self.cg_names.get(usize::from(a.slot)).cloned().flatten() else {
                self.arg_slot_missing("CG", a.slot);
                continue;
            };
            match &*name {
                "ID" => match &a.value {
                    Value::Str(b) => id = Some(b.as_slice()),
                    _ => self.arg_type("CG", "ID", "字符串", &a.value),
                },
                "IDNO" => match int_arg(&a.value) {
                    Some(n) => idno = Some(n),
                    None => self.arg_type("CG", "IDNO", "整数", &a.value),
                },
                _ => params.push((name, EngineValue::from_value(&a.value), a.offset)),
            }
        }
        let Some(id) = id else {
            self.push_diag(
                "CG",
                error::recoverable(error::code::ARG_MISSING, "CG 缺 ID(无法定位图层)"),
            );
            return;
        };
        let mut file_diags = Vec::new();
        let mut file = take_file(&params, &mut file_diags);
        // 取证:`YU_CG_FILE_TRACE=1` 记录每条 `CG[FILE]` 的 ID/键
        // (诊断按 detail 去重;只留唯一 ID/key 组合)。
        if cg_file_trace() {
            let at = self
                .cur_call
                .map(|(script, pc)| format!("s{script}@{pc}"))
                .unwrap_or_else(|| "?-@?".into());
            let key = match &file {
                Some(TextureRef::Asset(k)) => String::from_utf8_lossy(k).into_owned(),
                Some(TextureRef::SolidBlack1x1) => "<solid1x1>".into(),
                None => "<none>".into(),
                _ => "<other>".into(),
            };
            self.push_diag(
                "CG",
                error::info(
                    error::code::TEXTURE_MISSING,
                    format!(
                        "[cg-file] at={at} ID=`{}` key=`{key}`",
                        String::from_utf8_lossy(&id)
                    ),
                ),
            );
        }
        // `CG[FILE=<目录形键>]`:键以路径分隔符结尾 ⇒ 它指向一个目录,
        // **不可能**解码成图片。官方把 `FILE` 装载失败当作"该层没有图片",
        // 层对象与 `SX/SY` 表面照旧存在(`CGACT[TEXT]` 仍写进这块面)。
        //
        // 证据:ERIS 本篇正文层 `ES.GAMEMAIN.TIP.MESW.TX` 的键是脚本运行时
        // 拼出的 `cgsys/../system/window/`(`es_button.yst` s9,`$前缀[$n]` +
        // 分隔符);`pac/system.ypf` 的 `system/window/` 下只有具体 png,
        // 没有名为空的东西。见 DIV-GFX-084。
        //
        // 这里只按**纯字符串**判定(不需要 I/O),退化成
        // `TextureRef::SolidBlack1x1` —— 与 `CG[FILE=""]` 同一表示:
        // "这一次给了 FILE,但没有可用的图片像素",表面按 `SX/SY` 铺开。
        // 非目录形的键仍走原资产路径,不做任何猜测。
        //
        // 为什么不用 `TextureRef::None`:那是"没有纹理来源"的抽象,后端
        // `resolve_ref` 直接拒绝(`gfx.copy.source.texture_none`),文本
        // 基面因此拿不到画布;而 `SolidBlack1x1` 两端都已实现"按 `SX/SY`
        // 铺成显式尺寸的表面",正是这里需要的语义。
        //
        // 也**不能**退化成 `file = None`:那会被下方「无 FILE/RID 且层
        // 不存在 ⇒ 官方返回 -1,不建节点」当成"脚本没给 FILE",于是层根本
        // 不建立、后续 `CGACT[TEXT]` 报目标层不存在。
        // `CG[FILE=""]` 与 `CG[FILE=<非空>]` 走官方 `FUN_0042b144` 的两条
        // 分支:空串 → `FUN_0040c5f4`(无条件把 `+0x78/+0x7c` 写 1、表面
        // 重分 1×1);非空 → `FUN_0040c7c5` 按新图重建表面。对**已存在层**
        // 也一样,所以换图时旧矩形不能保留。这里只对空串与资产换图重置;
        // 目录形失败路径的矩形语义仍未取证,维持原状。
        let empty_file = matches!(&file, Some(TextureRef::SolidBlack1x1));
        let dir_shaped_file = matches!(&file, Some(TextureRef::Asset(k))
            if k.last().is_some_and(|b| *b == b'/' || *b == 0x5c));
        if dir_shaped_file {
            if cg_file_trace() {
                let at = self
                    .cur_call
                    .map(|(script, pc)| format!("s{script}@{pc}"))
                    .unwrap_or_else(|| "?-@?".into());
                let key = match &file {
                    Some(TextureRef::Asset(k)) => String::from_utf8_lossy(k).into_owned(),
                    _ => String::new(),
                };
                self.push_diag(
                    "CG",
                    error::info(
                        error::code::TEXTURE_MISSING,
                        format!(
                            "[cg-file-dir] at={at} ID=`{}` key=`{key}` ⇒ solid1x1 空白表面",
                            String::from_utf8_lossy(&id)
                        ),
                    ),
                );
            }
            file = Some(TextureRef::SolidBlack1x1);
        }
        let trailing = id.ends_with(b"/");
        let parsed = path::normalize(&id, idno, trailing);
        let is_dir = parsed.is_dir;
        for d in file_diags {
            self.push_diag("CG", d);
        }

        let existing = self.nodes.get(&parsed.path).map(|n| n.layer.is_group());
        if is_dir {
            if existing == Some(false) {
                self.push_diag(
                    "CG",
                    error::recoverable(
                        error::code::LAYER_KIND,
                        format!("`{}` 已是图像层,不能当图层组使用", parsed.path.display()),
                    ),
                );
                return;
            }
            if existing.is_none() {
                self.create_group(&parsed.path);
            }
            if file.is_some() {
                self.push_diag(
                    "CG",
                    error::unimplemented(
                        error::code::LAYER_KIND,
                        "FILE 只对图像层有效;图层组忽略 FILE",
                    ),
                );
            }
            let diags = {
                let node = self
                    .nodes
                    .get_mut(&parsed.path)
                    .expect("group just ensured");
                apply_layer_params(Arc::make_mut(&mut node.layer), &params, true, None)
            };
            for d in diags {
                self.push_diag("CG", d);
            }
            self.record_mask_op(&parsed.path, &params);
            return;
        }

        if existing == Some(true) {
            self.push_diag(
                "CG",
                error::recoverable(
                    error::code::LAYER_KIND,
                    format!("`{}` 已是图层组,不能当图像层使用", parsed.path.display()),
                ),
            );
            return;
        }

        // 官方 `CG[FILE]` 在命令处理体内同步装载纹理;gfx 不做 I/O,这里在
        // **确认该层会采用 FILE 之后**登记,由引擎在本 tick 末尾预热。
        // 图层组/类型冲突分支已在上面返回,不会预热未使用的资产。
        if let Some(TextureRef::Asset(key)) = &file {
            // `preloaded` 只做"本 tick 已登记"去重;先 `contains` 再插,
            // 否则每次 `CG[FILE]` 重复声明都要 clone 一次 key。
            if !key.is_empty() && !self.preloaded.contains(key) {
                self.preloaded.insert(key.clone());
                self.preload_pending.insert(key.clone());
            }
        }

        if existing.is_none() {
            // REA(CG 处理体 `0x42a63d..0x42bbef`):层表 lookup 失败时
            // `ebp=0`;无 FILE/RID 走到 `0x42bbef test ebp,ebp; je → -1`,
            // **不建节点**。只有 `FILE`(含 `""` → 1×1 黑图)或 `RID`
            // 资源取图才建层。旧实现无条件 get-or-create 会留下官方没有的
            // 鬼层(DIV-GFX-016)。
            let has_rid = params.iter().any(|(name, _, _)| &**name == "RID");
            if file.is_none() {
                if has_rid {
                    self.push_diag(
                        "CG",
                        error::unimplemented(
                            error::code::IMAGE_RID_UNSUPPORTED,
                            "CG 仅有 RID 且层不存在:资源图取图 provider 未实现,\
                             官方会经资源树建层;本内核不建鬼层",
                        ),
                    );
                    return;
                }
                // 无 FILE/RID 但带 **A(alpha)** 是“新建透明缓冲并设属性”,
                // 不是存在性探测:2xx 转场脚本用 `CG[ID=SRCCG A=0]` 建转场
                // 缓冲;不建层会让后续 `CGACT[SWAP]` 找不到源/目标。
                //
                // **不能扩大到全部状态参数**:0.495 ERIS 首屏有 483 条
                // `CG[ID E=0 X Y MODE=0]` 的禁用按钮探测,官方对缺层一律
                // 返回 -1、不建节点(REA `0x42a63d..0x42bbef`;golden 199 层
                // 按此钉)。它们都没有 A;只有 A 才触发建层。
                let has_alpha = params.iter().any(|(name, _, _)| &**name == "A");
                if !has_alpha {
                    // 脚本把 `CG[ID=…]` 当存在性探测逐帧轮询;官方静默
                    // 返回 -1。按层只留一条 Verbose,避免把正常轮询变成
                    // WARN 洪峰(`<game-b>` 开场单帧 2 万次)。
                    // 先查再插:旧写法每次轮询都 clone 一份 path(单帧 2 万次)。
                    if !self.missing_cg_reported.contains(&parsed.path) {
                        self.missing_cg_reported.insert(parsed.path.clone());
                        self.push_diag(
                            "CG",
                            error::verbose(
                                error::code::LAYER_MISSING,
                                "CG 无 FILE/RID 且目标层不存在:官方返回 -1,不建节点",
                            ),
                        );
                    }
                    return;
                }
                self.create_image(&parsed.path, TextureRef::SolidBlack1x1, None);
            } else {
                let texture = file.clone().expect("file checked above");
                self.create_image(&parsed.path, texture, None);
            }
        } else if let Some(texture) = file {
            // **立绘差分切换的路径**:`CG[FILE=…]` 对已存在的层换图。
            // 手册:FILE 替换只换图,不重置 A/位置等属性;尺寸由官方装载
            // 分支重写(空串 1×1;资产按新图头),这里同步。
            let replacement_size = match &texture {
                _ if empty_file => Some(SizeU32 {
                    width: 1,
                    height: 1,
                }),
                TextureRef::Asset(key) => self.asset_sizes.get(key).copied(),
                _ => None,
            };
            let resets_size = empty_file || matches!(&texture, TextureRef::Asset(_));
            let probe = self.config.cg_timing;
            let t0 = std::time::Instant::now();
            if let Some(node) = self.nodes.get_mut(&parsed.path) {
                let layer = Arc::make_mut(&mut node.layer);
                layer.texture = texture;
                // 换图 = 新表面:此前的 COPY 矩形随旧表面作废。空串/目录形
                // 失败面按官方写 1×1,资产按新图尺寸(未知则留给
                // `asset_sizes` 回退),两条都由 `resets_size` 覆盖。
                layer.display_rect = None;
                if resets_size {
                    layer.kind = LayerKind::Image {
                        size: replacement_size,
                    };
                }
                // 目录形 `FILE` 换图同样是"没有图片像素":画布必须透明
                // (DIV-GFX-084);其余情况沿用官方"换图清 fill"语义。
                layer.fill = dir_shaped_file.then_some([0, 0, 0, 0]);
                // 新纹理没有旧快照/图像加工的状态;属性随后重算。
                layer.reset_status();
            }
            let t_swap = t0.elapsed();
            // s24 pc1179–1182（帧 2190/2625）:重置暂存层不撤销已经写到
            // 其它表面的 MERGE。旧快照上的加工前缀仍由跨层消费者持有；
            // 先清理图像依赖，再回收已没有读者的复制生产者(EVID-T-15)。
            let released = self.prune_rebound_image_ops(&parsed.path, true);
            let t_img = t0.elapsed();
            self.prune_copy_log(|c| c.dest == parsed.path || released.contains(&c.id));
            let t_prune = t0.elapsed();
            self.baked_images.borrow_mut().remove(&parsed.path);
            // 换图 = 新表面:抠格候选(若有)随旧像素作废,后续 MERGE2
            // 不得再按旧单元降级(v555 行首 `CG[FILE=""]` 重置暂存层)。
            self.glyph_chains.remove(&parsed.path);
            // 换图 = 新表面:该层的“最近加工”特征随旧像素作废,否则
            // 上一生命周期的 MEIDO tint 会被当成当前字形链的证据。
            self.layer_tail.remove(&parsed.path);
            // 新纹理 = 干净像素面:之前 `CGACT[TEXT]` 的绘制项随之作废。
            self.clear_layer_texts(&parsed.path);
            if probe {
                // `yu-gfx` 没有 `log` 依赖,诊断一律走 `push_diag` 由宿主导出。
                self.push_diag(
                    "CG",
                    error::verbose(
                        error::code::PERF,
                        format!(
                            "[cgdiff] id={} swap={}us prune={}us image={}us total={}us copy_log={} image_log={} nodes={}",
                            parsed.path.display(),
                            t_swap.as_micros(),
                            (t_prune - t_img).as_micros(),
                            (t_img - t_swap).as_micros(),
                            t0.elapsed().as_micros(),
                            self.copy_log.len(),
                            self.image_log.len(),
                            self.nodes.len()
                        ),
                    ),
                );
            }
        }

        // 单轴 `SX/SY` 的缺省轴要取 COPY 区域矩形(官方读 `+0x78/+0x7c`
        // 的当前值),不能取 COPY 前遗留的 `Image.size`。`Some(None)` 保留
        // “有矩形但当前不可解析”的权威性,避免回落到旧尺寸。
        let copy_rect = self.nodes.get(&parsed.path).and_then(|n| {
            n.layer
                .display_rect
                .map(|id| self.snapshot_display_size(id))
        });
        let diags = {
            let node = self
                .nodes
                .get_mut(&parsed.path)
                .expect("layer just ensured");
            apply_layer_params(Arc::make_mut(&mut node.layer), &params, false, copy_rect)
        };
        for d in diags {
            self.push_diag("CG", d);
        }
        // 目录形 `FILE` 退化的空白画布必须**透明**(DIV-GFX-084):它是
        // `CGACT[TEXT]` 的写字面,不是黑幕。用 `fill = [0,0,0,0]` 与
        // `CG[FILE=""]` 的不透明黑区分开 —— 后者的用途是黑幕/遮挡板,
        // 靠 `A` 淡入淡出,不能透明(实测改成透明会让读档黑幕提前消失、
        // 淡出缺失)。放在参数应用之后,避免被 `RECTPAINT3` 之前的默认值
        // 覆盖;脚本若随后显式 `RECTPAINT*`,仍以后者为准。
        if dir_shaped_file {
            if let Some(node) = self.nodes.get_mut(&parsed.path) {
                let layer = Arc::make_mut(&mut node.layer);
                if layer.fill.is_none() {
                    layer.fill = Some([0, 0, 0, 0]);
                }
            }
        }
        self.record_mask_op(&parsed.path, &params);
        // `.psb` 识别必须在本命令返回前完成(同一 tick 的 CGINFO[TEX])。
        self.note_emote_layer(&parsed.path);
        // 取证:`YU_CG_FILE_TRACE=1` 时记录 CG 后该层的可见状态(位置/
        // alpha/Z/尺寸),用于缩略图层“装了图但不显示”的定位。
        if cg_file_trace() {
            if let Some(node) = self.nodes.get(&parsed.path) {
                let l = &node.layer;
                let size = l.image_size();
                self.push_diag(
                    "CG",
                    error::verbose(
                        error::code::PERF,
                        format!(
                            "[cg-state] `{}` a={} vis={} z={} pos=({},{}) size={:?}",
                            parsed.path.display(),
                            l.alpha,
                            l.visible,
                            l.z,
                            l.transform.x,
                            l.transform.y,
                            size
                        ),
                    ),
                );
            }
        }
    }

    /// `CG[MID]` 的官方语义(REA `0x42a801..0x42a8a4`):
    /// 解析 mask 层 → 宽高必须相等 → 逐像素 `target[+0x90].a = mask[+0x90].r`
    /// → 置 target `+0x86=1`。这里记录成 `mask_alpha` 合成 op,由后端在
    /// 命令序位置执行;重复 MID 命令按 `(action,target)` 折叠为最后一条。
    fn record_mask_op(
        &mut self,
        target: &LayerId,
        params: &[(std::rc::Rc<str>, EngineValue, bool)],
    ) {
        let Some(mask_raw) = find_str(params, "MID") else {
            return;
        };
        if mask_raw.is_empty() {
            return;
        }
        let mask_path = path::normalize(&mask_raw, None, false).path;
        let Some(target_node) = self.nodes.get(target) else {
            return;
        };
        let target_is_group = target_node.layer.is_group();
        let target_size = target_node.layer.image_size();
        let target_alpha = target_node.layer.alpha;
        if target_is_group {
            self.push_diag(
                "CG",
                error::recoverable(
                    error::code::MASK_UNSUPPORTED,
                    "组图层 MID:组合成表面的 alpha 写入路径未实现;基图继续绘制",
                ),
            );
            return;
        }
        let mask_texture = self
            .nodes
            .get(&mask_path)
            .map(|n| n.layer.texture.clone())
            .filter(|t| {
                matches!(
                    t,
                    TextureRef::Asset(_)
                        | TextureRef::Snapshot(_)
                        | TextureRef::SolidBlack1x1
                        | TextureRef::Movie { .. }
                )
            });
        let status = match (mask_texture.clone(), target_size) {
            (Some(_), _) => {
                let mask_size = self
                    .nodes
                    .get(&mask_path)
                    .and_then(|n| n.layer.image_size());
                match (target_size, mask_size) {
                    (Some(t), Some(m)) if t != m => {
                        OpStatus::Unimplemented("gfx.mask.size.mismatch")
                    }
                    _ => OpStatus::Executable,
                }
            }
            (None, _) => OpStatus::Unimplemented("gfx.mask.source.unsupported"),
        };
        let seq = self.next_texture_seq();
        let source_alpha = self
            .nodes
            .get(&mask_path)
            .map(|n| n.layer.alpha)
            .unwrap_or(256); // 缺省
        let target_base = self.image_target_base(&target);
        // 官方 `0x42a801..0x42a8a4` 读的是遮罩层**表面**(`[mask+0x90]`):
        // 遮罩层上已画的 `CGACT[TEXT]` 同属该表面,与普通加工同口径冻结。
        let snapshot_texts = self.source_text_snapshot(&mask_path);
        self.push_image_log(ImageOp {
            seq,
            source: mask_path.clone(),
            source2: None,
            source3: None,
            source_texture: mask_texture,
            target_base,
            target: Some(target.clone()),
            texts: if mask_path == *target {
                Vec::new()
            } else {
                snapshot_texts.0
            },
            texts_signature: if mask_path == *target { 0 } else { snapshot_texts.1 },
            action: ImageAction::Other("mask_alpha"),
            set: None,
            set2: None,
            set_str: None,
            sx: None,
            sy: None,
            x: None,
            y: None,
            x2: None,
            y2: None,
            region_from_fixed: false,
            alpha_aware: false,
            source_alpha,
            target_alpha,
            resize_base: None,
            status,
        });
        if status == OpStatus::Executable {
            if let Some(node) = self.nodes.get_mut(target) {
                // 官方 `0x42a8a4`: `mov byte[层+0x86],1`。
                Arc::make_mut(&mut node.layer).alpha_aware = true;
            }
        } else if let OpStatus::Unimplemented(reason) = status {
            self.push_diag(
                "CG",
                error::recoverable(
                    error::code::MASK_UNSUPPORTED,
                    format!("MID 未合成({reason});基图继续绘制"),
                ),
            );
        }
    }

    fn apply_cgend(&mut self, args: &[ArgValue]) {
        // #7:直接消费事件参数(名字查启动期表),不再经 `resolved_owned`
        // 克隆每个值(字符串 = 整段堆复制)。ID 借用事件字节,归一化时才分配。
        let mut id: Option<&[u8]> = None;
        let mut idno: Option<i64> = None;
        for a in args {
            let Some(name) = self.cgend_names.get(usize::from(a.slot)).cloned().flatten() else {
                self.arg_slot_missing("CGEND", a.slot);
                continue;
            };
            match &*name {
                "ID" => match &a.value {
                    Value::Str(b) => id = Some(b.as_slice()),
                    _ => self.arg_type("CGEND", "ID", "字符串", &a.value),
                },
                "IDNO" => match int_arg(&a.value) {
                    Some(n) => idno = Some(n),
                    None => self.arg_type("CGEND", "IDNO", "整数", &a.value),
                },
                _ => {}
            }
        }
        let Some(id) = id else {
            self.push_diag(
                "CGEND",
                error::recoverable(error::code::ARG_MISSING, "CGEND 缺 ID"),
            );
            return;
        };
        let parsed = path::normalize(&id, idno, id.ends_with(b"/"));
        if path::is_root(&parsed.path) {
            self.push_diag(
                "CGEND",
                error::recoverable(error::code::LAYER_INVALID_ID, "不能删除根 `:/`"),
            );
            return;
        }
        if !self.nodes.contains_key(&parsed.path) {
            // 幂等删除:后置条件「该层不存在」已成立,与成功等价。
            // 脚本侧是无条件清理(`es.SP.DEL2.SET` 对每个精灵槽都发 CGEND),
            // 按 Recoverable 报会在演出期刷出上千条无意义 WARN;真正的故障
            // 由后续对该层的 CGACT/CGINFO 暴露。
            self.push_diag(
                "CGEND",
                error::verbose(
                    error::code::LAYER_ALREADY_ABSENT,
                    format!(
                        "删除本就不存在的图层 `{}`(幂等空操作)",
                        parsed.path.display()
                    ),
                ),
            );
            return;
        }
        let removed = self.remove_subtree(&parsed.path);
        self.drop_ops_for(&removed);
        // 文本层被删除 ⇒ 已提交字形/ `CGACT[TEXT]` 绘制项一并清(层表面消失)。
        // 只有确实删到了文本层才扫这两张表:`text_draws` 在演出期可达
        // 数百项,而绝大多数 `CGEND` 删的是精灵/按钮层,一个都命中不了。
        // 判据用「刚才是否真的从这两张表里找到过键」,与 `retain` 等价。
        if self.text_draws.keys().any(|id| removed.contains(id)) {
            self.text_draws.retain(|id, _| !removed.contains(id));
            self.bump_text_draws();
        }
        if self
            .text_surface
            .layer
            .as_ref()
            .is_some_and(|layer| removed.contains(layer))
        {
            // 修订号必须继续单调,否则层重建后布局投影缓存会命中旧层同号项。
            let rev = self.text_surface.rev.wrapping_add(1);
            self.text_surface = TextSurface {
                rev,
                ..TextSurface::default()
            };
            self.text_pending = None;
        }
        if parsed.path == Self::w0() && !self.nodes.contains_key(&Self::w0()) {
            // W0 是相对路径的默认基目录;删掉后立刻重建,保证后续相对 ID 可用。
            self.ensure_w0();
        }
    }

    // ------------------------------------------------------------ CGACT

    fn apply_cgact(&mut self, args: &[ArgValue]) {
        // #7:与 `CGEND` 同型:名字查启动期表,值只借用,不再 `resolved_owned`
        // 的逐值克隆。`ID/ID2/ID3/ID4` 直接借用事件字节。
        let mut ids: [Option<&[u8]>; 4] = [None, None, None, None];
        let mut idnos: [Option<i64>; 4] = [None, None, None, None];
        let mut params: smallvec::SmallVec<[(std::rc::Rc<str>, EngineValue, bool); 8]> =
            smallvec::SmallVec::new();
        for a in args {
            let Some(name) = self.cgact_names.get(usize::from(a.slot)).cloned().flatten() else {
                self.arg_slot_missing("CGACT", a.slot);
                continue;
            };
            let idx = match &*name {
                "ID" => Some(0),
                "ID2" => Some(1),
                "ID3" => Some(2),
                "ID4" => Some(3),
                _ => None,
            };
            if let Some(i) = idx {
                match &a.value {
                    Value::Str(b) => ids[i] = Some(b.as_slice()),
                    _ => self.arg_type("CGACT", &name, "字符串", &a.value),
                }
                continue;
            }
            let idx = match &*name {
                "IDNO" => Some(0),
                "IDNO2" => Some(1),
                "IDNO3" => Some(2),
                "IDNO4" => Some(3),
                _ => None,
            };
            if let Some(i) = idx {
                match int_arg(&a.value) {
                    Some(n) => idnos[i] = Some(n),
                    None => self.arg_type("CGACT", &name, "整数", &a.value),
                }
                continue;
            }
            params.push((name, EngineValue::from_value(&a.value), a.offset));
        }

        let paths: Vec<Option<LayerId>> = (0..4)
            .map(|i| ids[i].map(|b| path::normalize(b, idnos[i], b.ends_with(b"/")).path))
            .collect();
        let Some(source) = paths[0].clone() else {
            self.push_diag(
                "CGACT",
                error::recoverable(error::code::ARG_MISSING, "CGACT 缺 ID"),
            );
            return;
        };
        let dest = paths[1].clone().unwrap_or_else(|| source.clone());
        // `ID/ID2/ID3/ID4` 在引擎里是**四个并列的图层引用**:命令处理器对
        // 每个存在的 ID 做「拷 ID 到缓冲 + 若有同名 `IDNO` 则 `__itoa`
        // 追加十进制」(`0x42c4ed`/`0x42c622`/`0x42c6df`/`0x42c798`),
        // 结果分别落在 4 个缓冲里,由具体动作按需取用。`IDNO/IDNO2/IDNO3/
        // IDNO4` 是各自的十进制后缀(`0x42c520`/`0x42c661`/`0x42c71e`/
        // `0x42c7d7`)。
        //
        // 语料里 `ID3` 只出现在 `CGACT[TRANSITION=1 … ID3=$LB3]`
        // (`es_Sprite.yst:7978`,已由 `cgact_transition` 实现),`ID4` 与
        // `Z2` 零次调用。`Z2` 更是**从不被读取**:全量扫描
        // `0x42c000..0x431700` 的 `[0x684160+声明下标]` 读取点,缺下标 8
        // (`Z2=8`)⇒ 引擎只当合法参数接受、无副作用。
        let is_transition = flag(&params, "TRANSITION") || flag(&params, "TRANSITION2");
        if !is_transition && (paths[2].is_some() || paths[3].is_some()) {
            // 引擎把 ID/ID2/ID3/ID4 四个引用都解析进缓冲(`0x42c4ed..`),
            // 但只有 TRANSITION/TRANSITION2 消费 ID3/ID4;其它动作**不读取**
            // (Z2 下标 8 同样无读取点)⇒ 合法无副作用参数。按官方对齐为
            // verbose 留痕,不把层/命令标未实现(DIV-GFX-031)。
            self.push_diag(
                "CGACT",
                error::verbose(
                    error::code::PARAM_NONVISUAL,
                    "ID3/ID4 仅被 TRANSITION/TRANSITION2 消费;该动作之外官方也不读取",
                ),
            );
        }
        let action_count = count_image_actions(&params);
        if action_count > 1 {
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::IMAGEOP_UNSUPPORTED,
                    format!("CGACT 同时给出 {action_count} 个图像动作;只记录第一个"),
                ),
            );
        }

        let set = find_value(&params, "SET");
        let set2 = find_value(&params, "SET2");
        let set_str = find_str(&params, "SETSTR");
        let bno = find_int(&params, "BNO");
        // `CGACT[BNO]` 与 `FONT[BNO]` 同一个选择器(REA:CGACT 处理体在
        // 参数 62 出现时 `PUSH [slot*8+0x683740]; CALL FUN_004039d0`,随后
        // 才处理参数 63 `TEXT`)。所以要在任何绘制动作之前切槽。
        if let Some(n) = bno {
            self.select_style_slot(n);
        }
        // 区域坐标按**像素取整**读:`es.CGACT_SIZE` 的源区域是缩放后的实际
        // 范围,实测 `CGACT[… SIZE=1 X=0 Y=0 X2=1100 Y2=824.5 …]` —— 带
        // 小数。旧实现用 `find_int`(`as_int` 要求 `fract()==0`)会让
        // `Y2=824.5` 静默消失 ⇒ 区域只剩 3 个字段 ⇒
        // `gfx.imageop.region.partial` ⇒ 整条 SIZE 被跳过,sprite 不上屏。
        // 区域是像素边界 ⇒ 四舍五入成整数,与 `SX/SY` 同口径。
        //
        // **×100 定点回退**:`es_Sprite.yst` 的 `es.CGACT_SIZE` 在中画质
        // 分支(`quo!=0`)发的是
        // `CGACT[… SIZE2=1 FX=@X1*100+@FLX FY=… FX2=… FY2=… FSX=@SIZE_X*100 FSY=…]`
        // —— 没有任何 `X/SX` 整数键。`@FLX` 的注释原文是「表示位置
        // @LEFT_X,@LEFT_Y の小数点値を掃い、それを CGACT[SIZE2=1 ～] に
        // 伝える」,即把小数折回百分位;`FX/FY/FX2/FY2/FSX/FSY` 因此是
        // `X/Y/X2/Y2/SX/SY` 的百分位定点形式(引擎绘制侧按 ÷100.0 读
        // `+0x1b0..`,见 docs/render-parity.md §7)。
        // 手册 `cg/cgact.html` 只列整数键(无 FX/FSX 页)⇒ `fixed(no-manual)`,
        // 证据锚点:语料 `es_Sprite.yst:8538 es.CGACT_SIZE` + §7 反汇编。
        // 不实现这条回退的后果:整条 SIZE2 判「尺寸缺失」⇒ 图层被标记
        // 不可执行 ⇒ 立绘/CG 永久不上屏。
        // `FX/FY/FX2/FY2` = 同一座标的百分位定点形式,**保留浮点**:
        // `FX=@X1*100+@FLX` ⇒ `FX/100` 就是亚像素位置。旧实现在这里
        // `round() as i64`,把小数部分整条丢掉 ⇒ 慢速移动(每帧 <1px)
        // 被量化成阶梯抖动,越慢越明显。
        let fixed_px = |name: &str| find_f64(&params, name).map(|v| v / 100.0);
        // 只要区域来自定点键(`FX/FY/FX2/FY2`),就是「相对屏幕位置的偏移」,
        // 需要在输出时加上目标层最终位置(见 `ImageOp::region_from_fixed`)。
        let uses_fixed_region = ["FX", "FY", "FX2", "FY2"]
            .iter()
            .any(|n| find_f64(&params, n).is_some());
        let px = |name_int: &str, name_fixed: &str| -> Option<f64> {
            find_f64(&params, name_int).or_else(|| fixed_px(name_fixed))
        };
        // 0.290 的 CGACT 参数表在 `X/Y/X2/Y2` 之外新增了
        // `LEFT/RIGHT/TOP/BOTTOM`;真实脚本只用后者做 `RESIZE` 的四边
        // 扩缩量(0.290 s93 pc1619..`CGACT[RESIZE=1 BOTTOM=n LEFT=n]`)。
        // 语义按 RESIZE 已知公式 `newW = srcW + 左 + 右`,
        // `newH = srcH + 上 + 下` 映射到同名边;X/Y/X2/Y2 仍优先。
        // 别名只在 RESIZE 上生效:其它动作的同名键没有取证,不能猜。
        let edge_px = |name: &str| -> Option<f64> {
            if first_image_action(&params).is_some_and(|(_, action)| action.is_resize()) {
                find_f64(&params, name)
            } else {
                None
            }
        };
        let x = px("X", "FX").or_else(|| edge_px("LEFT"));
        let y = px("Y", "FY").or_else(|| edge_px("TOP"));
        let x2 = px("X2", "FX2").or_else(|| edge_px("RIGHT"));
        let y2 = px("Y2", "FY2").or_else(|| edge_px("BOTTOM"));
        // SIZE/SIZE2 的目标尺寸(手册 cg/cgact.html 例 3/4)。
        //
        // **必须按浮点读**:`es_Sprite.yst` 的 `es.CGACT_SIZE` 传进来的
        // `SX/SY` 是缩放后的实际尺寸,常带小数(实测
        // `CGACT[ID=SPLBUF401 ID2=SPL401 SIZE=1 SX=1101 SY=825.5]`)。
        // 旧实现用 `find_int`(`as_int` 要求 `fract()==0`)⇒ 825.5 被判
        // 「尺寸缺失」⇒ `gfx.imageop.size.missing` ⇒ sprite 层永远拿不到
        // 画面,整个 sprite 系统不上屏。整数由 `as_f64` 一并覆盖。
        // `FSX/FSY` 是同一尺寸的百分位定点形式(见上)。
        let sx = find_f64(&params, "SX").or_else(|| find_f64(&params, "FSX").map(|v| v / 100.0));
        let sy = find_f64(&params, "SY").or_else(|| find_f64(&params, "FSY").map(|v| v / 100.0));

        let copy_action = ["COPY", "COPY2", "TEXCOPY", "TEXSSCOPY"]
            .iter()
            .any(|n| flag(&params, n));
        let swap_action = flag(&params, "SWAP") || flag(&params, "SWAP2");
        if (copy_action || swap_action) && action_count > 0 {
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::IMAGEOP_UNSUPPORTED,
                    "COPY/SWAP 与图像动作并存:引擎执行顺序未取证",
                ),
            );
        }

        for (name, kind) in [
            ("COPY", CopyKind::Copy),
            ("COPY2", CopyKind::Copy2),
            ("TEXCOPY", CopyKind::TexCopy),
            ("TEXSSCOPY", CopyKind::TexSsCopy),
        ] {
            if flag(&params, name) {
                self.cgact_copy(kind, &source, &dest, x, y, x2, y2);
                return;
            }
        }
        // `CGACT[TRANSITION=1 SET=f ID=$LB1 ID2=$LB2 ID3=$LB3]`:两源按 `SET`
        // (0..256 混合系数)插值写成**第三层**。语料唯一用法
        // `es_Sprite.yst:7978`(立绘/背景动画的逐帧重采样输入)。
        // 与 SWAP/COPY 的「ID2=目标」不同,这里 ID2 是第二输入、ID3 是目标。
        if flag(&params, "TRANSITION") {
            let blend = set.as_ref().and_then(EngineValue::as_int).unwrap_or(0);
            self.cgact_transition(
                &source,
                paths[1].clone(),
                paths[2].clone(),
                None,
                blend,
                None,
                x,
                y,
                false,
            );
            return;
        }
        // `CGACT[TRANSITION2=1 SET=f SET2=g ID=ID ID2=ID2 ID3=mask ID4=dst]`:
        // `0x43bca0` 的三源逐像素遮罩过渡。`es_Sprite.yst` 的动画分支:
        // `SET`=进度(0..255,与 `TRANSITION` 同一变量),`SET2`=遮罩对比,
        // `ID3`=遮罩图,`ID4`=输出。几何与 `TRANSITION` 同一落点/裁剪
        // (`FUN_0043b518`),见 `DIV-GFX-061` 补记。
        if flag(&params, "TRANSITION2") {
            let blend = set.as_ref().and_then(EngineValue::as_int).unwrap_or(0);
            let blend2 = set2.as_ref().and_then(EngineValue::as_int).unwrap_or(0);
            self.cgact_transition(
                &source,
                paths[1].clone(),
                paths[3].clone(),
                paths[2].clone(),
                blend,
                Some(blend2),
                x,
                y,
                true,
            );
            return;
        }
        // REA(CGACT 处理体 `0x42e661`/`0x42e670`):
        // - slot 66 `SWAP`  → `0x42f2ac` → `call 0x42f57d` 时 `ecx=1`;
        // - slot 67 `SWAP2` → `0x42f1e3` → `ecx=2`。
        // `FUN_0042f57d` 模式 1 只换纹理与 `+0x68/+0x70`(X/Y),模式 2 还换
        // `+0x89(E)/+0x80(A)/+0x82(T)/+0x84(TA)/+0x87(MODE)`。
        // 手册把 SWAP 写成“图像+属性”、SWAP2 写成“仅图像”,与引擎**相反**;
        // 按真值层级取引擎行为(DIV-GFX-032)。
        if flag(&params, "SWAP") {
            self.cgact_swap(&source, &dest, true);
            return;
        }
        if flag(&params, "SWAP2") {
            self.cgact_swap(&source, &dest, false);
            return;
        }

        // `CGACT[TEXT=1]`:手册 cg/cgact.html 例 25/26 在图层上绘制字符串。
        // 这是 ERIS 对话文本的真实路径(`es_Font.yst` 每字符一次)。
        if flag(&params, "TEXT") {
            self.cgact_text(&source, set, set_str.map(|b| b.to_vec()), x, y, bno);
            return;
        }

        if let Some((name, action)) = first_image_action(&params) {
            self.cgact_image(
                name,
                action,
                &source,
                paths[1].clone(),
                set,
                set2,
                set_str.map(|b| b.to_vec()),
                sx,
                sy,
                x,
                y,
                x2,
                y2,
                uses_fixed_region,
            );
            return;
        }

        // 没有任何动作参数:CGACT 的属性修改(例如只给 SET)语义未取证。
        if !params.is_empty() {
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::IMAGEOP_UNSUPPORTED,
                    "CGACT 无动作参数(仅属性/坐标)语义未取证",
                ),
            );
        }
    }

    /// `frame()` 视角:该复制项在命令时刻要读的纹理是否已不可物化。
    ///
    /// 与后端 `resolve_source` 同口径:活层纹理与 `source_texture` 不一致
    /// 时以命令时刻纹理为准,否则读活层当前纹理。
    fn copy_source_unresolvable(&self, c: &CopyOp) -> bool {
        if c.has_frozen_empty_source() {
            return false;
        }
        let Some(layer) = (match &c.source {
            CopySource::Layer(id) => self.nodes.get(id),
            _ => None,
        }) else {
            return false;
        };
        if layer.layer.is_group() {
            return false;
        }
        let texture = match &c.source_texture {
            Some(t) if layer.layer.texture != *t => t,
            _ => &layer.layer.texture,
        };
        match texture {
            TextureRef::Snapshot(id) => !self.snapshot_materializable(*id, 8),
            TextureRef::None => true,
            _ => false,
        }
    }

    /// 命令时刻快照 `id` 在当前状态下是否还能被后端物化。
    ///
    /// 语义 = 官方:COPY 在命令体内已经写定像素(EVID-T-15),快照是**不可变
    /// 像素版本**,与目标层现在指向谁无关。可物化的条件只有两条:
    /// - 已烘焙/屏幕快照(像素已冻结),或
    /// - 生产者复制项仍在日志里、可执行,且它自己命令时刻的源链可物化。
    ///
    /// 旧口径额外要求「目标层当前仍持有该快照」,等于把后续对源层的改指
    /// 当成撤销已写像素:链上任何一环被 `INFO.INIT` 重填就整条判死,
    /// 过渡源报 `snapshot_missing`(<game-c> 帧 3182–3197)。
    fn snapshot_materializable(&self, id: CopyId, depth: u8) -> bool {
        if self.baked_copies.borrow().contains(&id) {
            return true;
        }
        if self.screen_snapshots.contains_key(&id) {
            return true;
        }
        let Some(copy) = self.copy_log.iter().rev().find(|c| c.id == id) else {
            return false;
        };
        if copy.status != OpStatus::Executable || depth == 0 {
            return false;
        }
        match &copy.source_texture {
            Some(TextureRef::Snapshot(pid)) => self.snapshot_materializable(*pid, depth - 1),
            Some(TextureRef::None) => copy.has_frozen_empty_source(),
            Some(_) => true,
            None => match &copy.source {
                CopySource::Layer(l) | CopySource::Group(l) => self.nodes.contains_key(l),
                CopySource::Screen(_) => true,
            },
        }
    }

    /// 最近一次全透明写入之后，没有 COPY 或延迟文本再次写目标。
    /// 用于 s26 pc657/663 → pc658/664 的缺源全复制等价处理；不是一般
    /// “缺源就清空”规则，不能仅凭历史日志里出现过 RECTPAINT3 判定。
    fn copy_target_is_clear(&self, dest: &LayerId) -> bool {
        let Some(node) = self.nodes.get(dest) else {
            return false;
        };
        if self.text_draws.get(dest).is_some_and(|texts| !texts.draws.is_empty())
            || (self.text_surface.layer.as_ref() == Some(dest)
                && !self.text_surface.glyphs.is_empty())
        {
            return false;
        }
        let Some(clear) = self.image_log.iter().rev().find(|op| {
            op.target.as_ref().unwrap_or(&op.source) == dest
        }) else {
            return false;
        };
        clear.status == OpStatus::Executable
            && clear.action == ImageAction::RectPaint3
            && clear.target_base.as_ref().is_some_and(|base| base.texture == node.layer.texture)
            && !clear.region_from_fixed
            && clear.x.is_none() && clear.y.is_none() && clear.x2.is_none() && clear.y2.is_none()
            && clear.set.as_ref().and_then(EngineValue::as_int) == Some(0)
            && !self.copy_log.iter().rev().take_while(|copy| copy.seq > clear.seq)
                .any(|copy| &copy.dest == dest && copy.status == OpStatus::Executable)
    }

    /// 本帧仍会执行的命令对快照的读取(每个快照最后一次读取的 `seq`)。
    ///
    /// 图像命令与复制命令**同等对待**:`COPY/COPY2` 是唯一读者时,旧快照上
    /// 的着色前缀同样必须保留到那次复制之后。活层当前纹理与本帧屏幕快照
    /// 记 `u64::MAX`(整个帧内都算读,不因稍后的重置而丢失)。
    fn snapshot_readers(&self) -> rustc_hash::FxHashMap<CopyId, u64> {
        let mut reads = rustc_hash::FxHashMap::<CopyId, u64>::default();
        // 索引:每个快照的最新读者(多重集末项)。与旧全扫描逐项等价,
        // `debug` 构建下用全扫描做反证(oracle),发布构建只走索引。
        for (id, seqs) in &self.snapshot_reads {
            if let Some(&(seq, _)) = seqs.last() {
                reads.insert(*id, seq);
            }
        }
        #[cfg(debug_assertions)]
        {
            let oracle = self.scan_snapshot_readers();
            debug_assert_eq!(
                reads, oracle,
                "snapshot_reads 索引与全扫描不一致(索引维护漏了某条日志路径)"
            );
        }
        for node in self.nodes.values() {
            if let TextureRef::Snapshot(id) = node.layer.texture {
                reads.insert(id, u64::MAX);
            }
        }
        if !self.screen_snapshots.is_empty() {
            for (id, snapshot) in &self.screen_snapshots {
                if snapshot.frame == self.frame {
                    reads.insert(*id, u64::MAX);
                }
            }
        }
        reads
    }

    /// `snapshot_readers` 的**旧全扫描实现**(测试/调试构建的 oracle)。
    ///
    /// 只统计日志里的读者;活层与当帧屏幕快照由调用方补 `u64::MAX`。
    #[cfg(debug_assertions)]
    fn scan_snapshot_readers(&self) -> rustc_hash::FxHashMap<CopyId, u64> {
        let mut reads = rustc_hash::FxHashMap::<CopyId, u64>::default();
        {
            let mut note = |id: CopyId, seq: u64| {
                let slot = reads.entry(id).or_default();
                *slot = (*slot).max(seq);
            };
            for op in &self.image_log {
                if op.status != OpStatus::Executable {
                    continue;
                }
                if let Some(TextureRef::Snapshot(id)) = op.source_texture {
                    note(id, op.seq);
                }
            }
            for copy in &self.copy_log {
                if copy.status != OpStatus::Executable {
                    continue;
                }
                if let Some(TextureRef::Snapshot(id)) = copy.source_texture {
                    note(id, copy.seq);
                }
            }
        }
        reads
    }

    /// 重绑当前表面不会撤销已经写到其它层的快照合成。
    /// 只保留有读者的旧快照加工前缀，不把它当作新表面的像素。
    fn prune_rebound_image_ops(
        &mut self,
        dest: &LayerId,
        file_reset: bool,
    ) -> rustc_hash::FxHashSet<CopyId> {
        let mut released = rustc_hash::FxHashSet::default();
        // O(1) 早退:该目标层根本没有任何图像加工项时,下面的读者表与两次
        // retain 都不可能命中(读者表只保护带快照基面的项,而项必有一个
        // 目标层)。`CGEND`/精灵 COPY2 每帧上千次走这里,绝大多数目标层
        // 没有加工项 —— 旧实现每次都全扫一遍图像日志。
        if !file_reset && !self.image_target_counts.contains_key(dest) {
            return released;
        }
        if file_reset {
            let mut dropped: Vec<ImageOp> = Vec::new();
            self.image_log.retain(|op| {
                let target = op.target.as_ref().unwrap_or(&op.source);
                let snapshot = match op.source_texture {
                    Some(TextureRef::Snapshot(id)) => Some(id),
                    _ => None,
                };
                if &op.source != target && target == dest {
                    released.extend(snapshot);
                    dropped.push(op.clone());
                    return false;
                }
                // 只放宽有独立版本身份的跨层读，未冻结的基面仍沿用换图清理。
                &op.source != dest || target == dest || snapshot.is_some()
            });
            for op in &dropped {
                self.index_forget_image(op);
            }
        }
        // 读者表在删掉「写入目标层」的跨层合成之后再算：被删的读不再
        // 保护前缀，否则会留下没有生产者的悬空快照。
        let reads = self.snapshot_readers();
        let mut dropped: Vec<ImageOp> = Vec::new();
        self.image_log.retain(|op| {
            let target = op.target.as_ref().unwrap_or(&op.source);
            let base = op.target_base.as_ref().map(|base| &base.texture);
            if target != dest {
                let Some(TextureRef::Snapshot(id)) = base else {
                    return true;
                };
                if target != &op.source || reads.contains_key(id) {
                    return true;
                }
                let keep = self.nodes.get(target).is_some_and(|node| node.layer.texture == TextureRef::Snapshot(*id));
                if !keep {
                    dropped.push(op.clone());
                }
                return keep;
            }
            let keep = matches!(base, Some(TextureRef::Snapshot(id))
                if reads.get(id).is_some_and(|&read| op.seq < read));
            if !keep {
                dropped.push(op.clone());
            }
            keep
        });
        for op in &dropped {
            self.index_forget_image(op);
        }
        // 只回收「已没有任何读者」的快照生产者；仍被图像/复制命令或活层
        // 引用的快照交给 `prune_copy_log` 的不动点保护。
        released.retain(|id| !reads.contains_key(id));
        released
    }

    #[allow(clippy::too_many_arguments)]
    fn cgact_copy(
        &mut self,
        kind: CopyKind,
        source: &LayerId,
        dest: &LayerId,
        x: Option<f64>,
        y: Option<f64>,
        x2: Option<f64>,
        y2: Option<f64>,
    ) {
        let source_missing = !self.nodes.contains_key(source);
        let source_is_group = self.nodes.get(source).is_some_and(|n| n.layer.is_group());
        let blank_if_source_missing = kind == CopyKind::Copy2
            && !source_is_group
            && source != dest
            && x.is_none() && y.is_none() && x2.is_none() && y2.is_none()
            && self.copy_target_is_clear(dest);
        if source_missing {
            if !blank_if_source_missing {
                self.push_diag(
                    "CGACT",
                    error::recoverable(error::code::LAYER_MISSING,
                        format!("复制源 `{}` 不存在", source.display())),
                );
                return;
            }
            // s26 pc657/663 已显式清空目标，缺源全 COPY2 的可见结果仍空。
            // 仅冻结这次复制的空来源，不向层表注册源 ID 或虚构父组。
            self.push_diag(
                "CGACT",
                error::verbose(error::code::LAYER_MISSING,
                    format!("复制源 `{}` 不存在:保留已清空目标的透明结果", source.display())),
            );
        }
        // 主窗口 `:/W0/` = 屏幕表面，不是离屏组：类型在这里定型，后端不再
        // 按窗口表推断（`CopySource::Screen`）。
        let source_is_screen = source_is_group && self.is_main_group(source);
        if !self.nodes.contains_key(dest) {
            // 手册 cg/cgact.html 例 30:目标层可作为复制结果出现。
            self.create_image(dest, TextureRef::None, None);
        }
        if self.nodes.get(dest).is_some_and(|n| n.layer.is_group()) {
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::COPY_UNSUPPORTED,
                    "复制目标为图层组:复制到组合成纹理的语义未取证",
                ),
            );
            return;
        }
        // Live E-mote layer (`kind==2`): the player owns the surface and
        // redraws it every frame with its per-frame pose/FMD state. Official
        // `CGACT[COPY/COPY2]` writes the surface pixels but keeps the layer
        // kind (`+0xa4==2`) and player binding; e.g. `es.SP.INFO.CHANGE`
        // copies the transition buffer into `$LIDBUF` after every sprite
        // switch. Replacing its texture with a static Snapshot would demote
        // the active E-mote buffer: `CGINFO[TEX]` stops returning 2, the
        // script stops sending FMD/FEX/FEY/FSD, and the host stops rendering
        // it (`emote_external_maps` only registers live Asset layers).
        if matches!(kind, CopyKind::Copy | CopyKind::Copy2)
            && source != dest
            && self.nodes.get(dest).is_some_and(|node| {
                node.layer.emote && matches!(node.layer.texture, TextureRef::Asset(_))
            })
        {
            return;
        }
        // 像素复制覆写目标表面:目标不再由 E-mote 玩家实时提供。源层是
        // E-mote 缓冲时,它的外部画面仍由源层自己注册;只清目标标记。
        if matches!(kind, CopyKind::Copy | CopyKind::Copy2) && source != dest {
            if let Some(node) = self.nodes.get_mut(dest) {
                Arc::make_mut(&mut node.layer).emote = false;
            }
        }
        // v555 多语言字形链(<v555-4> 正文取证,2026-11-22):`CG[FILE=fnt_s20_nN]`
        // 预制字形页(单资产层)→ `COPY2` 按源区抠 30×30 单元进小号空暂存层
        // (`CG[FILE=""] SX/SY≤256`,实测 80×80、`E=0` 不可见)。这里登记
        // 外字链候选;后续同暂存层的 `MEIDO`(记 tint)与 `MERGE2 到文本层`
        // (降级成 [`TextDraw::image`])由 [`Self::lower_glyph_chain`] 接手。
        //
        // 不消费这条 COPY2:暂存层像素照旧记录(层不可见,无视觉差),与
        // `SIZE2` 路径「仍记录这条缩放」同口径。门禁只看数据流(见
        // [`Self::glyph_cell_candidate`]),不看层名/资产路径 —— 0.495 的
        // 精灵/按钮 COPY2 目标是屏幕尺寸缓冲,单元与目标尺寸都不命中。
        //
        // 重绑暂存层之前,先把上一条**已降级**链在日志里的生产者收掉:
        // 像素已由 `TextDraw::image` 承载,旧 `COPY/COPY2`+`MEIDO` 没有读者
        // 时不必再进后端。
        if matches!(kind, CopyKind::Copy | CopyKind::Copy2) {
            self.reclaim_glyph_chain(dest);
            // 链在**复制时刻**建立(区域形态看单元,整图形态看资产尺寸);
            // `MEIDO` 只更新 tint,`MERGE` 只查表 —— 不在每个字上倒扫日志。
            match self.glyph_cell_candidate(source, dest, x, y, x2, y2) {
                Some(chain) => {
                    self.glyph_chains.insert(dest.clone(), chain);
                }
                None if self.glyph_chains.contains_key(dest) => {
                    // 暂存层落入非"单资产小格"复制 ⇒ 内容不再是纯资产单元,
                    // 候选作废,后续 MERGE2 交回普通图像加工(不猜像素)。
                    self.glyph_chains.remove(dest);
                }
                None => {}
            }
        }
        let copy_id = CopyId(self.next_copy());
        if matches!(kind, CopyKind::Copy | CopyKind::Copy2) {
            // 本链的生产者:下一次重绑时 `reclaim_glyph_chain` 用它精确定位。
            if let Some(chain) = self.glyph_chains.get_mut(dest) {
                chain.copy_id = Some(copy_id);
            }
        }
        // `TEXCOPY`/`TEXSSCOPY` 走官方 PASTESPRITE/GETSS,不是纹理 blit;
        // 它们不产生 `Snapshot`,也不得改写目标层纹理(见下方 REA 注释)。
        let texture_copy = matches!(kind, CopyKind::TexCopy | CopyKind::TexSsCopy);
        // 主窗口截屏:记录命令时刻的屏幕契约(见 frame.rs）。
        // 必须在改写目标层纹理之前采集 —— `CG[ID=CGS…]` 此时还是空白层;
        // 也要早于 `prune_copy_log`(它按 dest 清理旧复制项)。
        let screen_snapshot = if !texture_copy && source_is_group && self.is_main_group(source) {
            self.capture_screen_snapshot()
        } else {
            None
        };
        let seq = self.next_texture_seq();
        // COPY 是像素切片(整数矩形),在这里显式取整;图像加工的 `SIZE`
        // 保持浮点(亚像素采样),两者不共用量化点。
        let (ci_x, ci_y, ci_x2, ci_y2) = (
            x.map(|v| v.round() as i64),
            y.map(|v| v.round() as i64),
            x2.map(|v| v.round() as i64),
            y2.map(|v| v.round() as i64),
        );
        let region = if ci_x.is_some() || ci_y.is_some() || ci_x2.is_some() || ci_y2.is_some() {
            CopyRegion::Partial {
                x: ci_x,
                y: ci_y,
                x2: ci_x2,
                y2: ci_y2,
            }
        } else {
            CopyRegion::Full
        };
        // 命令时刻的源基础纹理(`DIV-GFX-053`)。
        //
        // 官方 COPY 在命令处理器里**立即**执行(EVID-T-15);源层可能在同帧
        // 稍后被 `CGEND` 删除(ERIS 按钮快照:建 `BT.OFF.TMP` → 逐按钮
        // `COPY2` 切片 → 全部按钮建完后 `CGEND[BT.OFF.TMP]`)。本内核的纹理
        // pass 在帧末回放,那时源节点已不存在;记录当时的 `TextureRef` 才能
        // 按官方语义重放。组源不需要(它按组 id 自合成)。
        // `Layer` 才有命令时刻基础纹理；`Group`/`Screen` 由后端按各自
        // 契约取像素（组=成员现绘，屏幕=上次呈现帧/命令时刻快照）。
        let source_texture = if source_is_group {
            None
        } else if source_missing {
            // Some(None) = 命令时刻不存在的空来源；不能在回放时读取同名
            // 层后来创建出来的 fill/像素。仅 blank_if_source_missing 允许。
            Some(TextureRef::None)
        } else {
            self.nodes
                .get(source)
                .map(|n| n.layer.texture.clone())
                .filter(|t| !matches!(t, TextureRef::None))
        };
        // 命令时刻的源层已画文本(DIV-GFX-058:官方写表面,COPY 天然携带;
        // 命令之后再画的文本不进快照)。组源为空(组内层文本由后端按组当前
        // 状态合成)。
        let texts = if source_is_group {
            Vec::new()
        } else {
            self.text_draws
                .get(source)
                .map(|t| t.draws.iter().cloned().collect())
                .unwrap_or_default()
        };
        if !texture_copy {
            // s26 pc658/678/680 同样以新 COPY2 覆写暂存层，但不撤销旧的跨层合成。
            self.prune_rebound_image_ops(dest, false);
        }
        // EVID-T-11/T-12:COPY/COPY2 在命令执行时取源层当前状态;区域是源
        // 纹理坐标(含端点),裁剪块写到目标 (0,0),无区域 = 整图复制。
        //
        // `TEXCOPY`/`TEXSSCOPY` **不是**纹理 blit(2026-11-05 REA):
        // - `TEXCOPY`(CGACT 处理体 `0x42e67f`)= 官方 PASTESPRITE:
        //   `FUN_0043ccd8` 把源/目标层指针与目标 `+0x78/+0x7c`、`FCX/FCY`
        //   写进全局,再调 `FUN_0040af1c`(5490 B,按 `+0xa6/+0xa7` 网格
        //   与 `+0xb0/+0x130` tile 表把源 sprite 贴到目标表面);
        // - `TEXSSCOPY`(同处理体 `0x42e68a`)= 官方 GETSS:
        //   `FUN_0043cd6c` 以当前表面/后缓冲为源,分配目标表面并回写
        //   `[目标+0x90]`(错误串 `GETSS SetRenderTarget Error`)。
        //
        // 两者的像素语义都依赖本内核尚未落地的多部件/表面 provider。
        // 旧实现仍把目标纹理换成空快照并标 `Unimplemented` ⇒ 目标层永久
        // 不画。这里改为:**保留目标层原纹理与可执行状态**,只记录复制审计
        // 项并出 recoverable 诊断,等 REA/ provider 到位再补像素。
        let status = match kind {
            CopyKind::Copy | CopyKind::Copy2 => OpStatus::Executable,
            CopyKind::TexCopy => OpStatus::Unimplemented("gfx.copy.texcopy.unsupported"),
            CopyKind::TexSsCopy => OpStatus::Unimplemented("gfx.copy.texsscopy.unsupported"),
        };
        // 覆写前目标层纹理:源快照在帧末不可物化时回退(见 CopyOp 字段注释)。
        let dest_texture_before = self.nodes.get(dest).map(|n| n.layer.texture.clone());
        // 缺源空替代沿用目标原有尺寸:官方 `FUN_0042f809` 会按源表面重写目标
        // 矩形,但源不存在,不能凭空造一个 1×1 表面把目标尺寸改小。
        let blank_size = if source_missing && blank_if_source_missing {
            self.nodes.get(dest).and_then(|node| {
                let width = u32::try_from(self.query_layer_size(&node.layer, true).ok()?).ok()?;
                let height = u32::try_from(self.query_layer_size(&node.layer, false).ok()?).ok()?;
                (width > 0 && height > 0).then_some(SizeU32 { width, height })
            })
        } else {
            None
        };
        self.push_copy_log(CopyOp {
            seq,
            id: copy_id,
            kind,
            source: if source_is_screen {
                CopySource::Screen(source.clone())
            } else if source_is_group {
                CopySource::Group(source.clone())
            } else {
                CopySource::Layer(source.clone())
            },
            source_texture,
            dest_texture_before,
            blank_if_source_missing,
            texts,
            dest: dest.clone(),
            region,
            timing: CopyTiming::CommandCurrent,
            status,
        });
        if texture_copy {
            // 目标层保持原纹理/状态:官方会写表面,内核未实现时至少不丢层。
            // 不保留 `CopyOp` 为可执行(frame() 不会发射),避免空快照覆盖。
            self.push_diag(
                "CGACT",
                error::recoverable(
                    error::code::COPY_UNSUPPORTED,
                    match kind {
                        CopyKind::TexCopy => {
                            "TEXCOPY = 官方 PASTESPRITE(FUN_0043ccd8→FUN_0040af1c,\
                             多部件/tile 粘贴);像素未取证 ⇒ 保留目标层原纹理继续绘制"
                        }
                        _ => {
                            "TEXSSCOPY = 官方 GETSS(FUN_0043cd6c,截取当前表面);\
                             像素未取证 ⇒ 保留目标层原纹理继续绘制"
                        }
                    },
                ),
            );
            return;
        }
        if let Some(snapshot) = screen_snapshot {
            self.last_screen_capture =
                Some((snapshot.contract_key, std::sync::Arc::clone(&snapshot)));
            self.screen_snapshots.insert(copy_id, snapshot);
            self.snapshot_layers_rev = self.snapshot_layers_rev.wrapping_add(1);
        }
        if kind == CopyKind::Copy {
            let attrs = Arc::clone(&self.nodes[source].layer);
            if let Some(node) = self.nodes.get_mut(dest) {
                copy_attributes(&attrs, Arc::make_mut(&mut node.layer));
            }
        }
        // DIV-GFX-058:可执行 COPY 整面覆写目标层像素 ⇒ 目标层已画文本随之
        // 作废(引擎烘焙语义)。源 = 目标的自复制不覆写,保持原文本。
        if status == OpStatus::Executable && dest != source {
            self.clear_layer_texts(dest);
        }
        // 快照继承源层的尺寸/资产键(COPY2 后脚本会查询目标层的 SX/SY;
        // 源层尺寸来自 VM 注入的资产元数据,见 `asset_sizes`)。
        let mut snap_size = None;
        let mut snap_file = None;
        let mut snap_source = None;
        if source_is_group {
            // 组源尺寸 = 组声明尺寸;未声明时**后端按视口尺寸**组合
            // (`group_surface_size` 在 soft/wgpu 同式,主组与子组一致)。
            // 旧实现只给主窗口组回退视口,子组快照因此没有尺寸:
            // `CGINFO[SX/SY]` 报「快照纹理尺寸未记录」,脚本按 0/旧值布局
            // (本次 <0.474 样本> 实跑 `es_sprite.yst@6519/6520` 6 条实测;
            // 2026-11-03 真机 `快照纹理 345` 同族)。
            snap_size = self
                .nodes
                .get(source)
                .and_then(|n| n.layer.group_size())
                .or_else(|| Some(viewport_to_size(self.config.viewport)));
        } else if let Some(src_node) = self.nodes.get(source) {
            // 源层**当前显示矩形**优先(官方 `FUN_0042f809` 的 COPY 把目标
            // `+0x78/+0x7c` 写成源矩形,`CGINFO[SX/SY]` 同序读取):
            // - `display_rect`:最近一次 COPY 留下的矩形(区域尺寸);
            // - `Image.size`:`RESIZE`/`SIZE`/`CG[SX/SY]` 改写后的层矩形
            //   (它们同时清 `display_rect`,见 `DIV-GFX-077` §2.4);
            // - 都没有才按纹理来源(资产元数据/旧快照/影片/1×1)推。
            //
            // 5xx 立绘淡入(0.554 `es_Sprite`/`es.CGACT_SIZE`):`SPLBUFa601`
            // `RESIZE` 加边到 1086×1897 后 `COPY2 → SPLBUF601`;若仍按源纹理
            // 的旧快照尺寸 750×1747 记目标矩形,`CGINFO[SX](SPLBUF601)=750`
            // ⇒ 脚本把可见宽算成 669(少 336px),立绘归位帧被竖切半截。
            snap_size = if let Some(id) = src_node.layer.display_rect {
                snap_source = Some(id);
                self.snapshot_display_size(id)
            } else if let Some(size) = src_node.layer.image_size() {
                // 显式矩形(含 `RESIZE` 改写后的 `Image.size`)定尺寸,
                // 但仍保留来源元数据(`MFILE`/派生链查询用)。
                match &src_node.layer.texture {
                    TextureRef::Asset(key) => snap_file = Some(key.clone()),
                    TextureRef::Snapshot(id) => snap_source = Some(*id),
                    _ => {}
                }
                Some(size)
            } else {
                match &src_node.layer.texture {
                    TextureRef::Asset(key) => {
                        snap_file = Some(key.clone());
                        self.asset_sizes.get(key).copied()
                    }
                    TextureRef::Snapshot(id) => {
                        snap_source = Some(*id);
                        self.snapshot_display_size(*id)
                    }
                    TextureRef::Offscreen(id) => {
                        self.nodes.get(id).and_then(|n| n.layer.group_size())
                    }
                    TextureRef::Movie { asset, .. } => {
                        self.movie_metas.get(asset).map(|m| SizeU32 {
                            width: m.width,
                            height: m.height,
                        })
                    }
                    TextureRef::None | TextureRef::SolidBlack1x1 => {
                        // 官方 `CG[FILE=""]` 的层构造默认矩形就是 1×1
                        // (`FUN_0040c5f4` 写 `+0x78/+0x7c=1`)。`COPY2` 的
                        // 快照显示尺寸因此是 1×1，不是“无尺寸”。
                        matches!(src_node.layer.texture, TextureRef::SolidBlack1x1).then_some(
                            SizeU32 {
                                width: 1,
                                height: 1,
                            },
                        )
                    }
                }
            };
        }
        // 缺源空替代:源层不存在,拿不到源表面尺寸。保留目标原有矩形与
        // 身份(透明像素不变),不让 1×1 的像素面把 `CGINFO[SX/SY]` 与后续
        // `MERGE` 范围一起改小。见 DIV-GFX-098 的缺源复制条目。
        if source_missing && blank_if_source_missing {
            snap_size = blank_size;
        }
        // `COPY/COPY2` 局部区域:官方 `FUN_0042f809` 在动作执行后**无条件**
        // 把目标 `+0x78/+0x7c` 写成 `X2-X+1 / Y2-Y+1`(区域尺寸),COPY 的
        // 属性块并不覆盖尺寸字段(EVID-J-10 的尺寸项即这条无条件写);
        // 表面本身按 DIV-GFX-077 保持源尺寸,`SIZE` 语义不受影响。
        //
        // 注意:**不改 `LayerKind::Image.size`** —— 后端把“层矩形”当作
        // 整张表面缩放到该尺寸;若把矩形设成 66,会把 264 宽的源合图压扁
        // 进 66px。显示矩形只用于 `CGINFO`/`ONMOUSE`(与官方“矩形是表面
        // 的显示区域”一致),绘制仍按源尺寸快照(区域在 `(0,0)`,其余透明)。
        //
        // 旧实现把源表面尺寸当作快照尺寸 ⇒ `CGINFO[SX]` 返回整张状态合图
        // (按钮宽 × 4),`es.BT.MOUSECHECK` 的命中矩形覆盖四个按钮:
        // 置灰按钮被跳过时相邻按钮的矩形接住 hover,显示成“不能点的按钮
        // 却高亮了旁边的按钮”(2026-11-11 <game-b> 实测)。
        //
        // 区域原点对 `COPY` 同样有效(局部复制都写到目标 `(0,0)`)。
        let mut snap_origin = None;
        if let Some(size) = snap_size {
            match snapshot_region_display(size, region) {
                Some((display, origin)) => {
                    snap_size = Some(display);
                    snap_origin = origin;
                }
                // 0×0 源(资产装载失败时 VM 回填 0×0)没有可解析的区域:
                // 官方层矩形保持 0;不能 clamp 到 `max=-1`(min>max 会 panic)。
                None => snap_size = None,
            }
        }
        if let Some(size) = snap_size {
            self.snapshot_sizes.insert(copy_id, size);
        }
        if let Some(origin) = snap_origin {
            self.snapshot_origins.insert(copy_id, origin);
        }
        // 区域即使源尺寸未知也要留下:资产头晚到时按它换算显示矩形。
        self.snapshot_regions.insert(copy_id, region);
        if let Some(source) = snap_source {
            self.snapshot_sources.insert(copy_id, source);
        }
        if let Some(file) = snap_file {
            self.snapshot_files.insert(copy_id, file);
        }
        if let Some(node) = self.nodes.get_mut(dest) {
            let layer = Arc::make_mut(&mut node.layer);
            layer.texture = TextureRef::Snapshot(copy_id);
            // 官方 `FUN_0042f809` 在 COPY/COPY2 动作后**无条件**替换目标
            // 表面并改写矩形:旧 `+0x90` 表面释放,挂上按区域尺寸新分配的
            // 表面,再写 `+0x78/+0x7c = 区域尺寸`(单层 0x42f9ef..0x42fa14,
            // 双层 0x4305f4/0x4305fe:`MOV [EAX+0x78],ESI` / `MOV [EAX+0x7c],EDI`)。
            // 因此 COPY 前遗留的矩形(典型是 `CG[FILE=""]` 写下的 1×1,
            // `FUN_0040c5f4`)不再代表目标层。
            //
            // 内核快照表面保持**源表面尺寸**(DIV-GFX-077 的既有残留:区域
            // 块写在 (0,0),其余透明),与官方“区域尺寸表面”逐像素等价;
            // 对应的绘制尺寸就是表面自然尺寸,所以这里必须清掉 COPY 前的
            // `LayerKind::Image.size`。否则跨界面复用的 CGS 幕布层(菜单
            // 打开时建过,读档时再次 `CG CGS<n> FILE="" A=0` 被重置成
            // 1×1)会把整幅冻结屏幕缩成 1 个像素:读档淡出直接黑屏
            // (2026-11-19 回归,引入自 `dc545ae` 的 FILE="" 矩形回写)。
            //
            // 显示/命中矩形仍由 `display_rect` 表达(`CGINFO`/`ONMOUSE*`
            // 查询期按 `snapshot_display_size` 解析,资产晚到可回填);
            // COPY 之后脚本写 `SIZE/RESIZE/SX/SY` 会重新写 `Image.size`
            // 并清掉 `display_rect`(官方同一 `+0x78/+0x7c`)。
            layer.kind = LayerKind::Image { size: None };
            layer.display_rect = Some(copy_id);
            layer.fill = None;
            layer.set_texture_status(match status {
                OpStatus::Executable => LayerStatus::Executable,
                OpStatus::Unimplemented(why) => LayerStatus::Unimplemented(why),
            });
        }
        if !texture_copy {
            // 目标已改指向新快照;旧快照在这里才作废(上面 `prune_copy_log`
            // 会保留“目标仍持有”的活表面,所以必须在重指之后裁)。
            self.prune_copy_log(|c| c.dest == *dest && c.id != copy_id);
        }
        if status != OpStatus::Executable {
            let why = match status {
                OpStatus::Unimplemented(why) => why,
                OpStatus::Executable => unreachable!(),
            };
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::COPY_UNSUPPORTED,
                    format!("{} 不执行: {why}", kind.name()),
                ),
            );
        }
    }

    /// `CGACT[TRANSITION=1 SET=f ID=from ID2=to ID3=dst]`:两源按 `SET`
    /// (0..256)线性插值写入第三层。
    ///
    /// 证据:
    /// - 手册 `cg/cgact.html` 只写「画像Ａから画像Ｂへの遷移途中画像を生成する」,
    ///   `SET` 是在场参数但未说量纲 ⇒ 手册页不完整;
    /// - 语料唯一用法 `es_Sprite.yst:7978`:
    ///   `CGACT[TRANSITION=1 SET=@L.F2(@LNO) ID=$LB1 ID2=$LB2 ID3=$LB3]`,
    ///   其中 `@L.F2` 逐帧由动画引擎递减/递增(见 `es.EF.CC.COM.F2`),
    ///   `$LB1` = 上一帧的采样结果、`$LB2` = 目标图、`$LB3` = 本帧采样源。
    ///   产物随后被 `es.CGACT_SIZE` 缩放到可见层 ⇒ 语义就是**帧间插值**;
    /// - `SET` 取值域与 `A` 同量纲(0..256):脚本 `_range(@A,0,256)` 同族。
    ///
    /// 因此按 `out = from*(256-f)/256 + to*f/256` 逐通道插值。这条一旦缺失,
    /// 立绘/背景的**动画**分支拿到的就是全透明缓冲(静态图不走这里),正是
    /// 「有动画就不显示、静止 CG 正常」的直接原因。
    #[allow(clippy::too_many_arguments)]
    fn cgact_transition(
        &mut self,
        from: &LayerId,
        to: Option<LayerId>,
        dst: Option<LayerId>,
        // `TRANSITION2` 的 `ID3`(逐像素遮罩);`TRANSITION` 为 `None`。
        mask: Option<LayerId>,
        blend: i64,
        // `TRANSITION2` 的 `SET2`;`TRANSITION` 为 `None`。
        blend2: Option<i64>,
        x: Option<f64>,
        y: Option<f64>,
        // `true` = `TRANSITION2`(三源 + 遮罩);`false` = `TRANSITION`。
        // 不能再用 `mask.is_some()` 推断:缺 `ID3` 的 T2 会被静默降级成 T1。
        is_t2: bool,
    ) {
        let action = if is_t2 {
            ImageAction::Other("transition2")
        } else {
            ImageAction::Other("transition")
        };
        let label = if is_t2 { "TRANSITION2" } else { "TRANSITION" };
        let dst_slot = if is_t2 { "ID4" } else { "ID3" };
        let Some(to) = to else {
            self.push_diag(
                "CGACT",
                error::recoverable(error::code::ARG_MISSING, format!("{label} 缺 ID2(第二源)")),
            );
            return;
        };
        let Some(dst) = dst else {
            self.push_diag(
                "CGACT",
                error::recoverable(
                    error::code::ARG_MISSING,
                    format!("{label} 缺 {dst_slot}(输出层)"),
                ),
            );
            return;
        };
        if is_t2 && mask.is_none() {
            self.push_diag(
                "CGACT",
                error::recoverable(
                    error::code::ARG_MISSING,
                    "TRANSITION2 缺 ID3(遮罩);不会降级成 TRANSITION",
                ),
            );
            return;
        }
        // 命令时刻的两源都必须是真实表面。快照按“不可变像素版本”口径
        // 判可物化(见 `snapshot_materializable`),不因目标层后来改指而失效;
        // 源确实没有像素时按官方命令序号挂号,不做“换另一侧顶上”的猜测
        // —— 那会伪造出官方此刻不存在的画面。
        let sources = {
            let mut sources = vec![from, &to];
            if let Some(mask) = &mask {
                sources.push(mask);
            }
            sources
        };
        for id in &sources {
            if !self.nodes.contains_key(*id) {
                self.push_diag(
                    "CGACT",
                    error::recoverable(
                        error::code::LAYER_MISSING,
                        format!("{label} 源 `{}` 不存在", id.display()),
                    ),
                );
                return;
            }
        }
        if !self.nodes.contains_key(&dst) {
            self.create_image(&dst, TextureRef::None, None);
        }
        if self.nodes.get(&dst).is_some_and(|n| n.layer.is_group()) {
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::IMAGEOP_UNSUPPORTED,
                    format!("{label} 输出为图层组:写入组合成纹理的语义未取证"),
                ),
            );
            return;
        }
        // 所有源都必须可解析成像素(资产/快照/1×1 黑);否则显式跳过,
        // 不把输出层标成可执行(否则后续 SIZE 会拿全透明图当有效结果)。
        for id in &sources {
            let ok = self.nodes.get(*id).is_some_and(|n| {
                !n.layer.is_group()
                    && matches!(
                        n.layer.texture,
                        TextureRef::Asset(_)
                            | TextureRef::Snapshot(_)
                            | TextureRef::SolidBlack1x1
                            | TextureRef::Movie { .. }
                    )
                    && n.layer.texture_status == LayerStatus::Executable
                    && match &n.layer.texture {
                        TextureRef::Snapshot(sid) => self.snapshot_materializable(*sid, 8),
                        _ => true,
                    }
            });
            if !ok {
                let why = "gfx.imageop.copy_source.unsupported";
                if let Some(node) = self.nodes.get_mut(*id) {
                    Arc::make_mut(&mut node.layer)
                        .set_texture_status(LayerStatus::Unimplemented(why));
                }
                self.push_diag(
                    "CGACT",
                    error::unimplemented(
                        error::code::IMAGEOP_UNSUPPORTED,
                        format!("{label} 源 `{}` 无法解析像素: {why}", id.display()),
                    ),
                );
                return;
            }
        }
        let seq = self.next_texture_seq();
        let target_base = self.image_target_base(&dst);
        // `ID`(旧图)是跨层读取的像素源:与普通加工同一口径冻结已画文本。
        let (texts, texts_signature) = if from != &dst {
            self.source_text_snapshot(from)
        } else {
            (Vec::new(), 0)
        };
        self.push_image_log(ImageOp {
            seq,
            source: from.clone(),
            source2: Some(to.clone()),
            source3: mask.clone(),
            source_texture: None,
            target_base,
            target: Some(dst.clone()),
            texts,
            texts_signature,
            action,
            set: Some(EngineValue::Int(blend.clamp(0, 256))),
            set2: blend2.map(|v| EngineValue::Int(v.clamp(0, 256))),
            set_str: None,
            sx: None,
            sy: None,
            x,
            y,
            x2: None,
            y2: None,
            region_from_fixed: false,
            alpha_aware: false,
            // 过渡族不是合并族,层 alpha 不参与它的 lerp
            // (`SET` 就是混合比例);显式写 256 表示恒等,避免下游误用。
            source_alpha: 256,
            target_alpha: 256,
            resize_base: None,
            status: OpStatus::Executable,
        });
    }

    fn cgact_swap(&mut self, source: &LayerId, dest: &LayerId, image_only: bool) {
        if !self.nodes.contains_key(source) || !self.nodes.contains_key(dest) {
            self.push_diag(
                "CGACT",
                error::recoverable(
                    error::code::LAYER_MISSING,
                    format!(
                        "SWAP 源/目标不存在: `{}` / `{}`",
                        source.display(),
                        dest.display()
                    ),
                ),
            );
            return;
        }
        if self.nodes[source].layer.is_group() || self.nodes[dest].layer.is_group() {
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::COPY_UNSUPPORTED,
                    "图层组 SWAP 语义未取证(仅图像层)",
                ),
            );
            return;
        }
        // 引擎 FUN_0042f57d 的两个调用点已定位(CGACT 处理体 `0x42e661`/
        // `0x42e670`):SWAP(slot 66)→ 模式 1 = 纹理 + X/Y;SWAP2(slot 67)
        // → 模式 2 = 再加 `+0x89(E)/+0x80(A)/+0x82(T)/+0x84(TA)/+0x87(MODE)`。
        // 手册文字与引擎相反,以引擎为准(DIV-GFX-032 fixed)。调用方传入
        // `image_only=true` 表示 SWAP 的模式 1(不换属性)。
        let src = Arc::clone(&self.nodes[source].layer);
        let dst = Arc::clone(&self.nodes[dest].layer);
        {
            let Some(s) = self.nodes.get_mut(source) else {
                self.push_diag(
                    "CGACT",
                    error::recoverable(
                        error::code::LAYER_MISSING,
                        format!("SWAP 源在交换中消失: `{}`", source.display()),
                    ),
                );
                return;
            };
            let layer = Arc::make_mut(&mut s.layer);
            layer.texture = dst.texture.clone();
            layer.emote = dst.emote;
            layer.fill = dst.fill;
            layer.texture_status = dst.texture_status;
            layer.alpha_aware = dst.alpha_aware;
            layer.transform.x = dst.transform.x;
            layer.transform.y = dst.transform.y;
            layer.refresh_status();
        }
        {
            let Some(d) = self.nodes.get_mut(dest) else {
                self.push_diag(
                    "CGACT",
                    error::recoverable(
                        error::code::LAYER_MISSING,
                        format!("SWAP 目标在交换中消失: `{}`", dest.display()),
                    ),
                );
                return;
            };
            let layer = Arc::make_mut(&mut d.layer);
            layer.texture = src.texture.clone();
            layer.emote = src.emote;
            layer.fill = src.fill;
            layer.texture_status = src.texture_status;
            layer.alpha_aware = src.alpha_aware;
            layer.transform.x = src.transform.x;
            layer.transform.y = src.transform.y;
            layer.refresh_status();
        }
        if !image_only {
            let swap_attrs = |a: &mut Layer, b: &Layer| {
                a.visible = b.visible;
                a.alpha = b.alpha;
                a.blend = b.blend;
                a.transition = b.transition.clone();
            };
            let Some(s) = self.nodes.get_mut(source) else {
                self.push_diag(
                    "CGACT",
                    error::recoverable(
                        error::code::LAYER_MISSING,
                        format!("SWAP 源在属性交换中消失: `{}`", source.display()),
                    ),
                );
                return;
            };
            swap_attrs(Arc::make_mut(&mut s.layer), &dst);
            let Some(d) = self.nodes.get_mut(dest) else {
                self.push_diag(
                    "CGACT",
                    error::recoverable(
                        error::code::LAYER_MISSING,
                        format!("SWAP 目标在属性交换中消失: `{}`", dest.display()),
                    ),
                );
                return;
            };
            swap_attrs(Arc::make_mut(&mut d.layer), &src);
        }
        // DIV-GFX-058:SWAP/SWAP2 都交换纹理 ⇒ 烘焙文本随表面走。
        // (TODO DIV-GFX-032 的模式 1/2 归属为 Likely,但“面互换”两种模式
        // 一致,这里不做模式区分。)
        let src_texts = self.text_draws.remove(source);
        let dst_texts = self.text_draws.remove(dest);
        let texts_changed = src_texts.is_some() || dst_texts.is_some();
        if let Some(mut t) = src_texts {
            for d in &mut t.draws {
                d.target = dest.clone();
            }
            self.text_revision_seq = self.text_revision_seq.wrapping_add(1);
            t.revision = self.text_revision_seq;
            self.text_draws.insert(dest.clone(), t);
        }
        if let Some(mut t) = dst_texts {
            for d in &mut t.draws {
                d.target = source.clone();
            }
            self.text_revision_seq = self.text_revision_seq.wrapping_add(1);
            t.revision = self.text_revision_seq;
            self.text_draws.insert(source.clone(), t);
        }
        if texts_changed {
            self.bump_text_draws();
        }
    }

    /// `CGACT[TEXT=1]`:把一段字符串登记为图层的**持久**绘制项。
    ///
    /// 引擎在命令处理器里把字画进图层像素(手册「操作を行うと元のイメージ
    /// には戻せません」;REA `0x404398 → 0x4046fc → 0x404914 → 0x4056b8`
    /// 按 SET 1/9/3 次合成进表面字节),画一次即常驻。ERIS 的对话逐字路径
    /// (`es_Text.yst:1031`)每帧重发同一集合,同层同参的重复命令按
    /// [`TextDraw::dedup_key`] 精确去重(可见结果不变,且规避
    /// `FONT[DRAWMODE=1]` 的重复合成加深);按钮标签等一次性绘制则跨帧保留
    /// (DIV-GFX-058)。
    fn cgact_text(
        &mut self,
        target: &LayerId,
        set: Option<EngineValue>,
        set_str: Option<Vec<u8>>,
        x: Option<f64>,
        y: Option<f64>,
        bno: Option<i64>,
    ) {
        if !self.nodes.contains_key(target) {
            self.push_diag(
                "CGACT",
                error::recoverable(
                    error::code::LAYER_MISSING,
                    format!("CGACT[TEXT] 目标层 `{}` 不存在", target.display()),
                ),
            );
            return;
        }
        if self.nodes.get(target).is_some_and(|n| n.layer.is_group()) {
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::IMAGEOP_UNSUPPORTED,
                    "CGACT[TEXT] 目标为图层组:写入组合成纹理的语义未取证",
                ),
            );
            return;
        }
        // 官方 `CGACT` 对 `SETSTR` 取参数表缺省值 = 空字符串,文本合成遇空串
        // 直接返回(**不绘制、不清面、不报错**)。ERIS `es_Text` 的逐字推进
        // 在空字/无名字(`TIP.NAMEW.TX`)时就是这条路径;0.486/0.494 商业包
        // 一次演出可出现数次。旧实现把「缺参」与「空串」合并报
        // `gfx.arg.missing`(Recoverable),演出期刷屏且语义错误 —— 只有
        // 「参数窗口缺失」才值得诊断,空串是正常数据。
        let bytes = match set_str {
            Some(b) if !b.is_empty() => b,
            other => {
                let detail = if other.is_some() {
                    "CGACT[TEXT] SETSTR 为空字符串:官方不绘制(es_Text 逐字推进到空字/无名字时的正常路径)"
                } else {
                    "CGACT[TEXT] 未给 SETSTR:官方按参数表缺省空串处理(不绘制)"
                };
                self.push_diag("CGACT", error::verbose(error::code::TEXT_EMPTY, detail));
                return;
            }
        };
        // SET 缺省 0(单次合成);引擎默认值。
        let set = set.as_ref().and_then(EngineValue::as_int).unwrap_or(0); // 缺省
        // `SETSTR` 常常由系统脚本 `es_Text` 转发 `$_TEXT` 的字节;来源
        // codec 已由 `VmEvent::Text` 登记,不能按绘制脚本猜。
        let codec = self.payload_codec(&bytes);
        let draw = TextDraw {
            target: target.clone(),
            bytes,
            codec,
            // 字符绘制按整数像素落位(与 `CGACT[TEXT]` 的整数语义一致)。
            x: x.map(|v| v.round() as i64).unwrap_or(0),
            y: y.map(|v| v.round() as i64).unwrap_or(0),
            // 引擎按命令到达时的 FONT 状态绘制(REA 0x404a1b 读 +0x28/+0x33/+0x34)。
            style: self.style.clone(),
            set,
            bno,
            image: None,
        };
        self.push_text_draw(target, draw);
    }

    /// 把一条绘制项(字或图像字形)登记到目标层,维护去重/修订号/上限诊断。
    fn push_text_draw(&mut self, target: &LayerId, draw: TextDraw) {
        let (dropped, changed) = {
            let texts = self.text_draws.entry(target.clone()).or_default();
            let before = texts.dropped;
            let changed = texts.push(draw);
            (texts.dropped - before, changed)
        };
        if changed {
            self.text_revision_seq = self.text_revision_seq.wrapping_add(1);
            let seq = self.text_revision_seq;
            if let Some(texts) = self.text_draws.get_mut(target) {
                texts.revision = seq;
            }
            self.bump_text_draws();
        }
        if dropped > 0 {
            self.push_diag(
                "CGACT",
                error::recoverable(
                    error::code::TEXT_UNSUPPORTED,
                    format!(
                        "单层文本绘制项达到上限 {MAX_TEXT_DRAWS_PER_LAYER},丢弃最旧 {dropped} 项",
                    ),
                ),
            );
        }
    }

    /// 回收一条**已降级、且被下一次抠格重绑取代**的字形链。
    ///
    /// `MERGE` 已把链降级成 `TextDraw::image`(资产 + 单元 + tint),暂存层的
    /// 像素不再参与任何可见结果。重绑只替换 `dest` 自己的纹理,因此旧
    /// `COPY2` 的快照只要没有**其它**读者,就可以连同它的 `MEIDO` 一起从
    /// 日志删除。不回收时每条链都会在 `copy_log` 里留一条永久死项:日志
    /// 随字数增长,`snapshot_readers`/`prune_copy_log`/`frame()` 的 O(日志)
    /// 扫描跟着线性变贵(英文逐字推进在弱机上的主因)。
    ///
    /// 判定与 `prune_copy_log` 的不动点同口径,只是范围收窄到本链:
    /// - 其它可执行复制/图像项在命令时刻读过这个快照;
    /// - 除 `dest` 外的活层持有它(重绑只换 `dest`);
    /// - 屏幕快照把它算进纹理依赖。
    ///
    /// 任一成立就保持现状 —— 宁可多留,不能少留。
    fn reclaim_glyph_chain(&mut self, dest: &LayerId) {
        let Some(chain) = self.glyph_chains.get(dest) else {
            return;
        };
        if !chain.merged {
            return;
        }
        let Some(copy_id) = chain.copy_id else {
            return;
        };
        let meido_seq = chain.meido_seq;
        let snap = TextureRef::Snapshot(copy_id);
        // 读者判定走索引(O(1)):除本链自己的 `MEIDO` 外还有任何可执行读者,
        // 就不能回收。索引只登记 `Executable` 项,与原全扫描同口径。
        if let Some(seqs) = self.snapshot_reads.get(&copy_id) {
            if seqs.iter().any(|(seq, _)| Some(*seq) != meido_seq) {
                return;
            }
        }
        for (id, node) in &self.nodes {
            if id != dest && node.layer.texture == snap {
                return;
            }
        }
        for snapshot in self.screen_snapshots.values() {
            if snapshot.snapshot_textures.contains(&copy_id) {
                return;
            }
        }
        // 两份日志都按序号严格递增(追加式 + 保序删除),位置用二分而非
        // 线性扫描:这条回收每个字形一次,线性查找在整屏重建时是 O(字数×日志)。
        if let Ok(pos) = self.copy_log.binary_search_by_key(&copy_id, |c| c.id) {
            let removed = self.copy_log.remove(pos);
            self.index_forget_copy(&removed);
        }
        if let Some(seq) = meido_seq {
            if let Ok(pos) = self.image_log.binary_search_by_key(&seq, |op| op.seq) {
                let removed = self.image_log.remove(pos);
                self.index_forget_image(&removed);
            }
        }
        // 与 `prune_copy_log` 同一生命周期规则:快照元数据随生产者回收。
        self.baked_copies.borrow_mut().remove(&copy_id);
        self.snapshot_sizes.remove(&copy_id);
        self.snapshot_origins.remove(&copy_id);
        self.snapshot_regions.remove(&copy_id);
        self.snapshot_files.remove(&copy_id);
        self.snapshot_sources.remove(&copy_id);
    }

    /// `COPY2` 抠格形态的外字链候选(v555 多语言字形页;取证见
    /// [`GlyphChain`] 注释)。不满足数据流条件返回 `None`:
    /// - 源 = 单资产层(整页字形图),区域四坐标齐全且为正;
    /// - 单元 = 区域含端点宽度/高度(`EVID-T-11/T-12`),各 1..=512px
    ///   (实测 `fnt_s20` 单元 30×30;上限只防异常值,按屏幕量级留余量);
    /// - 目标 = 显式尺寸 ≤4096 的暂存层,纹理为空(`FILE=""`/未物化)
    ///   或本就是抠格快照(同暂存层重复抠格)。
    fn glyph_cell_candidate(
        &self,
        source: &LayerId,
        dest: &LayerId,
        x: Option<f64>,
        y: Option<f64>,
        x2: Option<f64>,
        y2: Option<f64>,
    ) -> Option<GlyphChain> {
        if source == dest {
            return None;
        }
        // 源必须是单资产层,且命令时刻没有已画文本(COPY 冻结的文本无法由
        // `TextDraw::image` 承载)。
        if self
            .text_draws
            .get(source)
            .is_some_and(|texts| !texts.draws.is_empty())
        {
            return None;
        }
        let region = match (x, y, x2, y2) {
            (None, None, None, None) => None,
            (Some(x), Some(y), Some(x2), Some(y2)) => {
                let (cx, cy) = (x.round() as i64, y.round() as i64);
                let (cw, ch) = (x2.round() as i64 - cx + 1, y2.round() as i64 - cy + 1);
                if cx < 0 || cy < 0 || !(1..=512).contains(&cw) || !(1..=512).contains(&ch) {
                    return None;
                }
                Some((cx as u32, cy as u32, cw as u32, ch as u32))
            }
            _ => return None,
        };
        // 源可以是资产,也可以是**上一跳复制冻结的快照**(`_fnttmp*` 真机
        // 形态:字形页先被复制到缓冲)。快照沿 `snapshot_files` 取回原始
        // 资产键,用 `snapshot_origins`/显示尺寸还原采样单元;只支持整图复制
        // (区域叠加需要复合坐标,交回 MERGE 处的推导/普通加工)。
        let (asset, snapshot_cell, snapshot_size) = match self.nodes.get(source).map(|n| &n.layer.texture) {
            Some(TextureRef::Asset(key)) => (key.clone(), None, None),
            Some(TextureRef::Snapshot(parent)) if region.is_none() => {
                let key = self.snapshot_files.get(parent)?.clone();
                let size = self.snapshot_display_size(*parent)?;
                let (ox, oy) = self
                    .snapshot_origins
                    .get(parent)
                    .copied()
                    .unwrap_or((0, 0));
                if ox < 0 || oy < 0 || size.width == 0 || size.height == 0 {
                    return None;
                }
                (
                    key,
                    Some((ox as u32, oy as u32, size.width, size.height)),
                    Some(size),
                )
            }
            _ => return None,
        };
        let dest_node = self.nodes.get(dest)?;
        if dest_node.layer.is_group() {
            return None;
        }
        // 首次识别要求暂存层是真空层(`CG[FILE=""]`/未物化)。之后的重复
        // 抠格不再看纹理:上一轮 `COPY2` 已把暂存层纹理改成继承自字形页的
        // `Asset(键)`/`Snapshot`(<v555-4> 实测;`cgact_copy` 的快照继承逻辑),
        // 若继续要求"空纹理",候选会停在第一格(屏幕上整行变成第一个字,
        // 实测「山山山」)。候选表本身即"该层是抠格暂存"的身份。
        let known = self.glyph_chains.contains_key(dest);
        let empty = known
            || matches!(
                dest_node.layer.texture,
                TextureRef::SolidBlack1x1 | TextureRef::None
            );
        if !empty {
            return None;
        }
        // 区域形态:单元尺寸自带边界,不要求目标声明过 `SX/SY`
        // (0.481 `_fnttmp*` 实测没有声明尺寸)。
        if let Some(cell) = region {
            return Some(GlyphChain {
                asset,
                cell: Some(cell),
                width: cell.2,
                height: cell.3,
                tint: None,
                copy_id: None,
                meido_seq: None,
                merged: false,
            });
        }
        // 整图形态:没有区域可当边界,只接受**不可见**、字形尺度
        // (≤512²,排除全屏精灵缓冲)的暂存层(可见层的像素会直接上屏,
        // 降级会改变它的表面)。
        if dest_node.layer.visible {
            return None;
        }
        if let (Some(cell), Some(size)) = (snapshot_cell, snapshot_size) {
            return Some(GlyphChain {
                asset,
                cell: Some(cell),
                width: size.width,
                height: size.height,
                tint: None,
                copy_id: None,
                meido_seq: None,
                merged: false,
            });
        }
        let size = self.asset_sizes.get(&asset).copied()?;
        if size.width == 0 || size.height == 0 || size.width > 512 || size.height > 512 {
            return None;
        }
        Some(GlyphChain {
            asset,
            cell: None,
            width: size.width,
            height: size.height,
            tint: None,
            copy_id: None,
            meido_seq: None,
            merged: false,
        })
    }

    /// `MERGE` 时刻的**单资产直贴**形态:源层纹理就是资产本身(每字
    /// `CG[FILE=字形图] → MEIDO → MERGE`,0.555 `FONTCG.L2.*` 实测),
    /// 没有中间复制。判据只看该层最近加工:换图后没有任何其它图像加工
    /// (`last_non_meido_seq == 0`,换图时由 `CG[FILE]` 清零),tint 取
    /// 最近一次原地 MEIDO。像素 = 资产 + 通道增益,`TextDraw::image` 等价。
    ///
    /// **必须同时满足「不可见」和「有原地 MEIDO」**:普通图层合成
    /// (`MERGE/MERGE2`,源可见、无着色)是真实画面的一部分,不能当字形
    /// 降级 —— 它们走各自的后端混色公式,与文本合成器的 src-over 不同。
    fn derive_chain_from_layer_asset(&self, source: &LayerId) -> Option<GlyphChain> {
        let node = self.nodes.get(source)?;
        if node.layer.is_group() || node.layer.visible {
            return None;
        }
        let TextureRef::Asset(key) = &node.layer.texture else {
            return None;
        };
        let tail = self.layer_tail.get(source);
        if tail.is_some_and(|tail| tail.last_non_meido_seq > 0) {
            return None;
        }
        let (meido_seq, tint) = match tail.and_then(|tail| tail.last_meido) {
            Some((seq, tint)) => (Some(seq), tint),
            // 没有原地着色时与普通 MERGE 无法区分:像素测试证明无 tint 的
            // 直贴合成经文本合成器会改变颜色(`merge_patch_*` 全表不一致),
            // 保持后端 MERGE 路径。
            None => return None,
        };
        Some(GlyphChain {
            asset: key.clone(),
            cell: None,
            // 0×0 = 资产自然尺寸(合成器按解码后的尺寸绘制)。
            width: 0,
            height: 0,
            tint,
            copy_id: None,
            meido_seq,
            merged: false,
        })
    }

    /// 按 `CopyId` 二分查找复制项(日志按 id 严格递增,裁剪保序)。
    fn lookup_copy(&self, id: CopyId) -> Option<&CopyOp> {
        let index = self.copy_log.binary_search_by_key(&id, |c| c.id).ok()?;
        self.copy_log.get(index)
    }

    /// `MERGE` 时刻按「源层当前快照 = 单资产复制(+ 可选原地 MEIDO)」反推
    /// 字形链。全部是 O(1)/O(log n) 查表,**不扫日志**:
    /// - 快照 id → `copy_log` 二分;
    /// - 复制之后是否有其它写入 → `layer_tail.last_non_meido_seq`;
    /// - tint/meido 序号 → `layer_tail.last_meido`(必须晚于复制)。
    ///
    /// 与抠格候选互补:候选要求目标"空/尺寸已知",这里以 MERGE 本身为证据
    /// —— `MERGE` 读的就是复制刚写进去的快照,只要之后没有别的加工,降级成
    /// `TextDraw::image` 与 `COPY+MEIDO+MERGE` 逐像素等价。
    ///
    /// 失败返回原因(供一次性诊断;不猜像素)。
    fn derive_chain_from_copy(&self, dest: &LayerId) -> Result<GlyphChain, &'static str> {
        let node = self.nodes.get(dest).ok_or("dest missing")?;
        if node.layer.is_group() {
            return Err("dest is group");
        }
        if node.layer.visible {
            return Err("dest visible");
        }
        let TextureRef::Snapshot(copy_id) = node.layer.texture else {
            return Err("dest texture not snapshot");
        };
        let copy = self.lookup_copy(copy_id).ok_or("producer missing")?;
        if copy.status != OpStatus::Executable {
            return Err("copy not executable");
        }
        if &copy.dest != dest {
            return Err("copy dest mismatch");
        }
        if !matches!(copy.kind, CopyKind::Copy | CopyKind::Copy2) {
            return Err("copy kind");
        }
        if !copy.texts.is_empty() {
            return Err("copy froze texts");
        }
        if !matches!(copy.source, CopySource::Layer(_)) {
            return Err("copy source not layer");
        }
        if self
            .layer_tail
            .get(dest)
            .is_some_and(|tail| tail.last_non_meido_seq > copy.seq)
        {
            return Err("later non-meido write");
        }
        // 源可以是资产,也可以是「上一跳复制冻结的快照」:后者沿
        // `snapshot_files` 取回原始资产键,用 `snapshot_origins`/显示尺寸
        // 还原采样单元(区块被写到快照表面 `(0,0)`,与 MERGE 的落点一致)。
        // 只支持整图复制;区域叠加需要复合坐标,交回普通加工。
        let (asset, cell, width, height) = match (copy.source_texture.as_ref(), &copy.region) {
            (Some(TextureRef::Asset(key)), CopyRegion::Full) => {
                // 尺寸未知时用 `0×0` 交给文本合成器按**资产自然尺寸**绘制
                // (`paint_draw_refs_assets`:width==0 ⇒ 取 cell 尺寸)。
                let size = self
                    .snapshot_sizes
                    .get(&copy_id)
                    .copied()
                    .or_else(|| self.asset_sizes.get(key).copied());
                match size {
                    Some(size) => (key.clone(), None, size.width, size.height),
                    None => (key.clone(), None, 0, 0),
                }
            }
            (Some(TextureRef::Asset(key)), CopyRegion::Partial { x, y, x2, y2 }) => {
                let (cx, cy) = (x.unwrap_or(0), y.unwrap_or(0));
                let (cx2, cy2) = (x2.unwrap_or(cx), y2.unwrap_or(cy));
                if cx < 0 || cy < 0 || cx2 < cx || cy2 < cy {
                    return Err("region invalid");
                }
                let (cw, ch) = ((cx2 - cx + 1) as u32, (cy2 - cy + 1) as u32);
                if cw == 0 || ch == 0 || cw > 4096 || ch > 4096 {
                    return Err("region out of range");
                }
                (
                    key.clone(),
                    Some((cx as u32, cy as u32, cw, ch)),
                    cw,
                    ch,
                )
            }
            (Some(TextureRef::Snapshot(parent)), CopyRegion::Full) => {
                let key = self
                    .snapshot_files
                    .get(parent)
                    .ok_or("snapshot source not a single asset")?
                    .clone();
                let size = self
                    .snapshot_display_size(*parent)
                    .ok_or("snapshot size unknown")?;
                let (ox, oy) = self
                    .snapshot_origins
                    .get(parent)
                    .copied()
                    .unwrap_or((0, 0));
                if ox < 0 || oy < 0 || size.width == 0 || size.height == 0 {
                    return Err("snapshot region invalid");
                }
                (
                    key,
                    Some((ox as u32, oy as u32, size.width, size.height)),
                    size.width,
                    size.height,
                )
            }
            (Some(TextureRef::Snapshot(_)), _) => return Err("snapshot source with region"),
            _ => return Err("source texture not asset"),
        };
        // `0×0` 只允许出现在整图+资产形态(自然尺寸)。
        if cell.is_some() && (width == 0 || height == 0) {
            return Err("zero size");
        }
        let (meido_seq, tint) = match self.layer_tail.get(dest).and_then(|tail| tail.last_meido) {
            Some((seq, tint)) if seq > copy.seq => (Some(seq), tint),
            _ => (None, None),
        };
        Ok(GlyphChain {
            asset,
            cell,
            width,
            height,
            tint,
            copy_id: Some(copy_id),
            meido_seq,
            merged: false,
        })
    }

    /// 外字链降级:返回 `true` 表示该 `CGACT` 已被消费为文本图像字形,
    /// 调用方不得再记录成图像加工。
    ///
    /// 数据流规则(不看层名):
    /// 1. `SIZE2/SIZE*` 的源是单个资产、目标是空层(`FILE=""` 的 1×1 黑
    ///    或未物化)、目标尺寸 ≤256 → 记为字形候选(0.495 单字小图形态);
    ///    `COPY2` 从单资产层抠小单元进小空暂存层 → 同样记为候选
    ///    (v555 预制字形页形态,见 [`Self::glyph_cell_candidate`]);
    /// 2. 候选层上的 `MEIDO` → 记 `tint`;
    /// 3. `MERGE`/`MERGE2` 的源是候选层、目标存在 → 向目标文本列表追加
    ///    [`TextDraw::image`];候选层自身状态不改(可见性由脚本 `E` 决定)。
    ///
    ///    `MERGE` 与 `MERGE2` 都走这条降级:0.500 商业族的 TTF/全角逐字
    ///    路径(`es.SJISCODE.DRAW.ONE` / `es.ZENKAKU.DRAW.ONE`)最终用
    ///    **`MERGE`**(不是 `MERGE2`)把字形层盖到正文层;只认 `MERGE2`
    ///    会让每个字退回帧内图像加工,跨帧只剩最后一字。
    #[allow(clippy::too_many_arguments)]
    fn lower_glyph_chain(
        &mut self,
        action: &ImageAction,
        source: &LayerId,
        target: Option<&LayerId>,
        explicit_target: bool,
        set: Option<&EngineValue>,
        sx: Option<f64>,
        sy: Option<f64>,
        x: Option<f64>,
        y: Option<f64>,
    ) -> bool {
        if action.is_scale() {
            // 原地缩放(`ID` 无 `ID2`,v555 字形链 `CGACT[ID=TX.TMP SIZE5=1
            // SX/SY]`):像素仍只是这格字形,只是画到目标层的尺寸变了。
            // 记成普通图像加工会给该层留一次 non-meido 写入,紧接着的
            // `MERGE` 就判「复制之后还有别的写入」而拒绝降级 —— 整屏字形
            // 一个都不画(2026-11-29 <v555-patches> 实测
            // `:/W0/TX.TMP later non-meido write`)。这里把缩放并进候选的
            // 绘制尺寸并消费该动作。
            if let (false, Some((w, h))) = (explicit_target, sx.zip(sy)) {
                if let Some(chain) = self.glyph_chains.get_mut(source) {
                    if w > 0.0 && h > 0.0 && w <= 4096.0 && h <= 4096.0 {
                        chain.width = w.round() as u32;
                        chain.height = h.round() as u32;
                        return true;
                    }
                }
            }
            let Some(t) = target else { return false };
            // 重新缩放 = 新数据流:旧候选一律作废(避免保留过期资产)。
            let Some((w, h)) = sx.zip(sy) else {
                return false;
            };
            // 暂存层/字形页尺寸上限,只防异常值(实测暂存 80×80)。
            if !(w > 0.0 && h > 0.0 && w <= 4096.0 && h <= 4096.0) {
                return false;
            }
            let Some(src) = self.nodes.get(source) else {
                return false;
            };
            let TextureRef::Asset(asset) = &src.layer.texture else {
                return false;
            };
            let empty = self.nodes.get(t).is_some_and(|n| {
                matches!(
                    n.layer.texture,
                    TextureRef::SolidBlack1x1 | TextureRef::None
                )
            });
            if !empty {
                return false;
            }
            self.glyph_chains.insert(
                t.clone(),
                GlyphChain {
                    asset: asset.clone(),
                    cell: None,
                    width: w.round() as u32,
                    height: h.round() as u32,
                    tint: None,
                    copy_id: None,
                    meido_seq: None,
                    merged: false,
                },
            );
            // 仍记录这条缩放:目标层像素按官方语义参与后续层绘制。
            return false;
        }
        if action.is_meido() {
            // 缺省: 未指定 target 时作用源(源=目标)。
            let t = target.unwrap_or(source);
            if let Some(chain) = self.glyph_chains.get_mut(t) {
                chain.tint = set
                    .and_then(EngineValue::as_int)
                    .map(|v| (v as u32) & 0x00FF_FFFF);
            }
            return false;
        }
        if matches!(action, ImageAction::Merge | ImageAction::Merge2) {
            let Some(t) = target else { return false };
            // 目标层不存在时 MERGE2 本身无可见结果:不消费这条链,交回
            // 普通图像加工路径去报 `gfx.layer.missing`。
            if t == source || !self.nodes.contains_key(t) {
                return false;
            }
            // 候选表没有这条链时,按当前数据流反推(O(1)/O(log n) 查表):
            // 1. 源层就是资产(每字 `CG[FILE] → MEIDO → MERGE`);
            // 2. 源层是某条复制的快照(整图/区域,含快照源)。
            // 只有快照形态失败才打印原因(资产形态失败是普通的非字形 MERGE)。
            if !self.glyph_chains.contains_key(source) {
                if let Some(chain) = self.derive_chain_from_layer_asset(source) {
                    self.glyph_chains.insert(source.clone(), chain);
                } else if matches!(
                    self.nodes.get(source).map(|n| &n.layer.texture),
                    Some(TextureRef::Snapshot(_))
                ) {
                    match self.derive_chain_from_copy(source) {
                        Ok(chain) => {
                            self.glyph_chains.insert(source.clone(), chain);
                        }
                        Err(reason) => {
                            if self.chain_diag_budget > 0 {
                                self.chain_diag_budget -= 1;
                                self.push_diag(
                                    "CGACT",
                                    error::recoverable(
                                        error::code::PERF,
                                        format!(
                                            "字形链推导未命中 `{}`: {reason}",
                                            source.display()
                                        ),
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            let Some(chain) = self.glyph_chains.get(source).cloned() else {
                return false;
            };
            // 半透明盖章的混色公式与 `MERGE` 不同(文本合成器按 src-over),
            // 只接受不透明度 256;带 alpha 的交回普通图像加工。
            let src_alpha = self.nodes.get(source).map(|n| n.layer.alpha).unwrap_or(256);
            let dst_alpha = self.nodes.get(t).map(|n| n.layer.alpha).unwrap_or(256);
            if src_alpha < 256 || dst_alpha < 256 {
                return false;
            }
            let draw = TextDraw {
                target: t.clone(),
                bytes: Vec::new(),
                codec: self.current_text_codec(),
                x: x.map(|v| v.round() as i64).unwrap_or(0),
                y: y.map(|v| v.round() as i64).unwrap_or(0),
                style: self.style.clone(),
                set: 0,
                bno: None,
                image: Some(crate::text::TextImage {
                    asset: chain.asset,
                    cell: chain.cell,
                    width: chain.width,
                    height: chain.height,
                    tint: chain.tint,
                }),
            };
            if glyph_trace() {
                if let Some(image) = &draw.image {
                    // 临时取证(v555 字形山排查):`YU_GLYPH_TRACE=1` 逐次打印
                    // 降级绘制项(资产/单元/落点/页尺寸)。
                    self.push_diag(
                        "CGACT",
                        error::verbose(
                            error::code::TEXT_IMAGE_GLYPH,
                            format!(
                                "外字链降级: {} -> {} asset={} cell={:?} {}x{} tint={:?} at ({},{})",
                                source.display(),
                                t.display(),
                                String::from_utf8_lossy(&image.asset),
                                image.cell,
                                image.width,
                                image.height,
                                image.tint,
                                draw.x,
                                draw.y
                            ),
                        ),
                    );
                }
            }
            self.push_text_draw(t, draw);
            // 像素已由绘制项承载:下一次抠格重绑暂存层时,本链的 COPY2/MEIDO
            // 可以从日志里精确回收(`reclaim_glyph_chain`)。不回收时日志会
            // 随字数线性增长(英文逐字推进最明显),所有 O(日志) 扫描跟着变贵。
            if let Some(chain) = self.glyph_chains.get_mut(source) {
                chain.merged = true;
            }
            return true;
        }
        // 候选层被其它图像加工改写后,不能再按“纯资产字形”降级:去掉
        // 候选,后续 MERGE2 照常记录为图像加工,不猜被改写后的像素。
        if let Some(t) = target {
            self.glyph_chains.remove(t);
        } else {
            self.glyph_chains.remove(source);
        }
        false
    }

    /// 冻结目标层命令时刻的基面(纹理/实色填充/显式尺寸)。
    ///
    /// 官方 `CGACT` 在命令处理体内立即读写层表面;目标层随后被 `CGEND`
    /// 删除或换图不会撤销已写入的像素。延迟回放需要这份命令时刻快照,
    /// 否则 `CG[FILE=""] SX/SY → RECTPAINT3 → MERGE → COPY2 → CGEND`
    /// 会把白底退化成 1×1,最终整屏白色(`es_cgmode.yst` CG 鉴赏)。
    fn image_target_base(&self, target: &LayerId) -> Option<ImageTargetBase> {
        self.nodes.get(target).map(|n| ImageTargetBase {
            texture: n.layer.texture.clone(),
            fill: n.layer.fill,
            size: n.layer.image_size(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    /// 跨层加工在**命令时刻**的源层文字快照([`ImageOp::texts`] /
    /// [`ImageOp::texts_signature`],DIV-GFX-076 §8)。
    ///
    /// 官方 `CGACT[TEXT]` 即时把字写进层像素表面(`FUN_0042f809` /
    /// `FUN_004056b8`),所以随后把该层当像素源读的加工读到的是含字表面。
    /// 只冻结命令时刻已登记的绘制项:命令之后再画的文字不属于这次读取
    /// (与 [`CopyOp::texts`] / [`ImageOp::source_texture`] 同一语义)。
    fn source_text_snapshot(&self, source: &LayerId) -> (Vec<TextDraw>, u64) {
        let Some(texts) = self.text_draws.get(source) else {
            return (Vec::new(), 0);
        };
        if texts.draws.is_empty() {
            return (Vec::new(), 0);
        }
        let mut signature = 0xcbf2_9ce4_8422_2325_u64;
        for draw in &texts.draws {
            signature ^= draw.fingerprint();
            signature = signature.wrapping_mul(0x100_0000_01b3);
        }
        (texts.draws.iter().cloned().collect(), signature)
    }

    fn cgact_image(
        &mut self,
        name: &str,
        action: ImageAction,
        source: &LayerId,
        target: Option<LayerId>,
        set: Option<EngineValue>,
        set2: Option<EngineValue>,
        set_str: Option<Vec<u8>>,
        sx: Option<f64>,
        sy: Option<f64>,
        x: Option<f64>,
        y: Option<f64>,
        x2: Option<f64>,
        y2: Option<f64>,
        region_from_fixed: bool,
    ) {
        // 源层缺失时的两种"规格化"动作:
        //
        // 1. `SIZE` 族是**规格化写入**——脚本先 `CGINFO[SX/SY]` 读源层尺寸,
        //    读回 0 说明这一层还没建,于是发 `CGACT[SIZE]` 想把它定成目标
        //    尺寸(`es_sprite.yst` s36 pc6097..6101:`CGINFO ID=$TR` →
        //    `CGACT ID=TRBUF ID2=TR SIZE=1 SX/SY`)。官方在这里把源层建出来;
        //    若直接跳过,尺寸永远读回 0,下一帧又发同一条 ⇒ **转场缓冲层
        //    永远建不出来**,依赖它的 `CG[TID=$TR]` 与后续 CGACT 全部落空,
        //    表现为转场/读档黑幕后闪一下。
        // 2. 自翻转族(`REVERSE/HORIZONTAL/VERTICAL`)只改本层像素,对空层
        //    是无害恒等;同一条链里常紧跟在 `SIZE` 之后(`pc4263/4264`)。
        //    同样建层,保住后续 `CGINFO[EXIST]` 的可见性。
        //
        // 其余动作(两图层合成/滤镜)仍按缺源跳过——它们需要真实像素来源。
        if !self.nodes.contains_key(source) {
            let explicit_size = match (sx, sy) {
                (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(SizeU32 {
                    width: w.round().max(1.0) as u32,
                    height: h.round().max(1.0) as u32,
                }),
                _ => None,
            };
            let self_only = matches!(
                action,
                ImageAction::Reverse | ImageAction::Horizontal | ImageAction::Vertical
            );
            let size_from_params = action.is_scale() && explicit_size.is_some();
            if size_from_params || self_only {
                // **必须是 `SolidBlack1x1` 而非 `None`**:`CGACT` 的可执行
                // 判定白名单只收 `Asset/Snapshot/SolidBlack1x1/Movie`
                // (`state.rs` 的 `is_scale` 分支),`None` 会让该层后续所有
                // 加工 op 被判 `gfx.imageop.copy_source.unsupported` ——
                // 实测一帧 751 个 op 里 740 个被跳过,画面上只剩 11 个 op,
                // 表现为转场期间突兀的一帧黑屏。
                // 建出来的是"有 FILE、无图片"的空表面,与 `CG[FILE=""]`
                // 同族,但不带 `fill`。像素运算(`SIZE/COPY/MERGE` 的源)
                // 按官方空串分支的四字节全 0 读成**透明**;只有**直接绘制**
                // 这张空白面时才按手册呈黑(见 `resolve_ref` 的 `blank`)。
                self.create_image(source, TextureRef::SolidBlack1x1, explicit_size);
            }
            if !self.nodes.contains_key(source) {
                self.push_diag(
                    "CGACT",
                    error::recoverable(
                        error::code::LAYER_MISSING,
                        format!("图像加工源 `{}` 不存在", source.display()),
                    ),
                );
                return;
            }
        }
        // 显式 `ID2` 与「缺省 = 原地加工」必须区分:原地缩放要并进字形候选
        // 的绘制尺寸,而 `ID2` 缩放是另一条数据流(2026-11-29)。
        let explicit_target = target.is_some();
        let target = target.or_else(|| Some(source.clone()));
        if let Some(t) = &target {
            if !self.nodes.contains_key(t) {
                // 同上:`TextureRef::None` 不在任何加工动作的可执行白名单里,
                // 补建目标层若用 `None`,后续所有写它的 op 会连带失效。
                // 用 `SolidBlack1x1`(「有源、无图片」的空表面)保持可加工。
                self.create_image(t, TextureRef::SolidBlack1x1, None);
            }
            if self.nodes.get(t).is_some_and(|n| n.layer.is_group()) {
                self.push_diag(
                    "CGACT",
                    error::unimplemented(
                        error::code::IMAGEOP_UNSUPPORTED,
                        "图像加工目标为图层组:写入组合成纹理的语义未取证",
                    ),
                );
                return;
            }
        }
        // E-mote layers are realtime external surfaces: per-frame FMD drives
        // the player colour via `SetColor` (`FUN_00413dc8`), while load-time
        // `CGACT[MEIDO/SAIDO/...]` targets the surface the player redraws
        // every frame. Executing it as a generic in-place image op would
        // double-apply colour over the host frame and let persistent wgpu
        // surfaces cache a stale copy of the external texture. Keep the
        // layer live and let FMD own the tint.
        if action.is_in_place_filter() {
            let t = target.as_ref().unwrap_or(source);
            if self.nodes.get(t).is_some_and(|node| {
                node.layer.emote && matches!(node.layer.texture, TextureRef::Asset(_))
            }) {
                return;
            }
        }
        // 外字链降级(DIV-GFX-076 方案 E):`CG[图]→SIZE2→MEIDO→MERGE2`
        // 的最终合并变成文本层的图像字形绘制项,不进入层表面命令序。
        // 识别看数据流,不看层名;命中即返回,不记录该图像加工。
        if self.lower_glyph_chain(
            &action,
            source,
            target.as_ref(),
            explicit_target,
            set.as_ref(),
            sx,
            sy,
            x,
            y,
        ) {
            return;
        }
        // 图像加工的可执行性门禁(像素算法本身在 soft/wgpu 两个后端里;
        // 全部 17 个执行体已逐个取证,见 `DIV-GFX-063`)。
        //
        // RECTPAINT/2/3 的像素语义已在 EVID-J-02..05 取证:
        // `FUN_0042f809`(0x42f809) 行 334-342 把动作 0x18/0x19/0x1a
        // 分派到 `FUN_0043185c`(0x43185c),后者按模式 1/2/3 填充
        // RGB / alpha / ARGB。这里只放行**原地、无 ID2、整层或完整矩形、
        // 基图为 Asset/SolidBlack1x1** 的情形;其余保持 Unimplemented。
        let explicit_target = target.is_some();
        let target = target.or_else(|| Some(source.clone()));
        let target_base = target
            .as_ref()
            .and_then(|target| self.image_target_base(target));
        let status = if matches!(
            action,
            ImageAction::RectPaint | ImageAction::RectPaint2 | ImageAction::RectPaint3
        ) {
            if explicit_target && target.as_ref() != Some(source) {
                OpStatus::Unimplemented("gfx.imageop.id2.unsupported")
            } else {
                match rect_paint_precheck(
                    self.nodes.get(source),
                    &set,
                    &set2,
                    &set_str,
                    sx,
                    sy,
                    x,
                    y,
                    x2,
                    y2,
                ) {
                    Ok(()) => OpStatus::Executable,
                    Err(reason) => OpStatus::Unimplemented(reason),
                }
            }
        } else if matches!(
            action,
            ImageAction::Reverse | ImageAction::Horizontal | ImageAction::Vertical
        ) {
            // EVID-T-13:REVERSE = RGB 取反,HORIZONTAL = 水平镜像;两者都
            // 只对可解析的基图(资产/1×1 黑)放行。ID2 与区域变体未测,
            // 保持显式跳过。
            if explicit_target && target.as_ref() != Some(source) {
                OpStatus::Unimplemented("gfx.imageop.id2.unsupported")
            } else if x.is_some() || y.is_some() || x2.is_some() || y2.is_some() {
                OpStatus::Unimplemented("gfx.imageop.region.unsupported")
            } else {
                match self.nodes.get(source) {
                    Some(n)
                        if matches!(
                            n.layer.texture,
                            TextureRef::Asset(_)
                                | TextureRef::SolidBlack1x1
                                | TextureRef::Movie { .. }
                        ) && n.layer.texture_status == LayerStatus::Executable =>
                    {
                        OpStatus::Executable
                    }
                    _ => OpStatus::Unimplemented("gfx.imageop.copy_source.unsupported"),
                }
            }
        } else if action.is_scale() {
            // `CGACT[SIZE/SIZE2/SIZE3/SIZE4/SIZE5]`:源区域缩放后写入目标层
            // (ID2 或原地)。源可以是资产/快照/1×1 黑;区域可选(缺省整图)。
            match (sx, sy) {
                (Some(w), Some(h)) if w > 0.0 && h > 0.0 => match self.nodes.get(source) {
                    Some(n)
                        if matches!(
                            n.layer.texture,
                            TextureRef::Asset(_)
                                | TextureRef::Snapshot(_)
                                | TextureRef::SolidBlack1x1
                                | TextureRef::Movie { .. }
                        ) && n.layer.texture_status == LayerStatus::Executable =>
                    {
                        OpStatus::Executable
                    }
                    _ => OpStatus::Unimplemented("gfx.imageop.copy_source.unsupported"),
                },
                _ => OpStatus::Unimplemented("gfx.imageop.size.missing"),
            }
        } else if action.is_layer_composite() {
            // `MERGE/MERGE2/XOR/AND`:`ID` 上层合成到 `ID2` 下层,结果留 `ID2`。
            // 手册例 23:`BG` 上、`BG2` 下,结果写 `BG2`(原文明示「順番に注意」)。
            // 两个源都必须能解析出像素。
            let upper = self.nodes.get(source);
            match (upper, target.as_ref().and_then(|t| self.nodes.get(t))) {
                (Some(upper), Some(lower))
                    if lower.layer.texture_status == LayerStatus::Executable
                        && upper.layer.texture_status == LayerStatus::Executable
                        && matches!(
                            lower.layer.texture,
                            TextureRef::Asset(_)
                                | TextureRef::Snapshot(_)
                                | TextureRef::SolidBlack1x1
                                | TextureRef::Movie { .. }
                        )
                        && matches!(
                            upper.layer.texture,
                            TextureRef::Asset(_)
                                | TextureRef::Snapshot(_)
                                | TextureRef::SolidBlack1x1
                                | TextureRef::Movie { .. }
                        ) =>
                {
                    OpStatus::Executable
                }
                _ => OpStatus::Unimplemented("gfx.imageop.copy_source.unsupported"),
            }
        } else if action.is_in_place_filter() {
            // `RESIZE` / `TRIM` / `MEIDO`:都是**单层原地**动作(手册例 7/21/22
            // 均无 ID2)。像素语义有手册页;几何由官方执行体给出:
            // - `RESIZE`:官方 `FUN_0043c971`(`0x43c971`,CGACT RESIZE 执行器,
            //   调用点 `0x42e713`)——
            //   `0x43c9b7 LEA EDX,[EDX+ESI-1]` / `0x43c9ce SUB EDX,EDI`(EDI=-X)
            //   / `0x43c9d0 LEA EDI,[EDX+1]` ⇒ **newW = srcW + X + X2**,
            //   **newH = srcH + Y + Y2**(仓内旧文档写的 `w+X+X2-1` 是中间量,
            //   -1 与 +1 相消,已勘误)。尺寸变了置脏位 `[dst+0x86]=1`。
            // - `TRIM`:手册例 22 给位掩码 8=上/4=下/2=左/1=右。
            // - `MEIDO`:手册例 7 给 `SET=0xffff00` = 「赤200% 緑200% 青0%」
            //   ⇒ 每通道 ×(该字节/128)(0x80=100%,0xFF≈200%)。
            // 0.495 `FUN_0043c539` 调用点 0x42e500..0x42e52e:
            // - `SET` 缺失时值槽初始化为 0(0x42c998..0x42c9b6),即掩码 0,
            //   **不是错误/未实现**;TRIM=1 单独出现时四边都不裁(原地 no-op)。
            // - `SET` 为整数且 `cmp eax,0xf; ja` ⇒ 只允许 0..=15,越界走
            //   错误上报(0x42f12d)并返回 -1。
            let trim_mask = if action.is_trim() {
                set.as_ref().and_then(EngineValue::as_int)
            } else {
                None
            };
            if explicit_target
                && target.as_ref() != Some(source)
                && !action.is_in_place_filter()
            {
                // 原地滤镜的统一语义是「读源层像素 → 写目标层」;`ID2`
                // 只是把目标从源层换成另一层,后端单层滤镜路径已按此
                // 实现(读 source、写 target override)。手册示例只列
                // `target == source` 的写法,商业脚本用 `ID2` 写另一层
                // (0.263 `CGACT[ROTATION=1 ID="LOGO.BUF" ID2="LOGO.1"]`
                // 等)。非原地动作(合成/缩放等)的 `ID2` 语义仍显式未实现。
                OpStatus::Unimplemented("gfx.imageop.id2.unsupported")
            } else if action.is_trim() && set.is_some() && trim_mask.is_none() {
                // `SET` 在 ysc 里是整数槽;给了非整数无法按官方 dword 掩码解释。
                OpStatus::Unimplemented("gfx.imageop.set.type")
            } else if action.is_trim() && trim_mask.is_some_and(|v| !(0..=15).contains(&v)) {
                OpStatus::Unimplemented("gfx.imageop.set.range")
            } else if (x.is_some() || y.is_some() || x2.is_some() || y2.is_some())
                && !action.is_resize()
            {
                // `TRIM`/`MEIDO` 不接受区域(手册例 7/22 的用法都没有 X/X2)。
                OpStatus::Unimplemented("gfx.imageop.region.unsupported")
            } else {
                match self.nodes.get(source) {
                    Some(n)
                        if matches!(
                            n.layer.texture,
                            TextureRef::Asset(_)
                                | TextureRef::Snapshot(_)
                                | TextureRef::SolidBlack1x1
                                | TextureRef::Movie { .. }
                        ) && n.layer.texture_status == LayerStatus::Executable =>
                    {
                        OpStatus::Executable
                    }
                    _ => OpStatus::Unimplemented("gfx.imageop.copy_source.unsupported"),
                }
            }
        } else {
            OpStatus::Unimplemented("gfx.imageop.unsupported")
        };
        let executable = status == OpStatus::Executable;
        // 纯颜色滤镜只改 RGB 增益,不改变像素存在性 ⇒ 不清目标层文字
        // (见下方 `is_color_filter` 分支的完整取证)。
        let color_only = action.is_color_filter();
        // 局部叠加族只贴落点矩形,落点外是下层原像素 ⇒ 已画文字必须留。
        let keeps_text_on_composite = matches!(
            &action,
            ImageAction::Merge
                | ImageAction::Merge2
                | ImageAction::Other("xor")
                | ImageAction::Other("and")
                | ImageAction::Other("mask_alpha")
        );
        let seq = self.next_texture_seq();
        let image_action = action.clone();
        // 命令时刻的源基图(见 `ImageOp::source_texture`):源层可能在同帧
        // 稍后被 `CGEND` 删除,帧末回放需要这份快照身份。
        // 命令时刻源层的基图(`DIV-GFX-053` 的 image 版)。
        let source_texture = self
            .nodes
            .get(&source)
            .map(|n| n.layer.texture.clone())
            .filter(|t| !matches!(t, TextureRef::None));
        // 官方模糊族把源层 `[+0x86]` 当第 9 个参数(`0x430191`),命令到达时
        // 取值 ⇒ 在记录时就固定下来(回放期层状态可能已变)。
        let alpha_aware = self.nodes.get(&source).is_some_and(|n| n.layer.alpha_aware);
        // 合并族的层不透明度(`[层+0x80]`):命令到达时快照。
        // `MERGE` `FUN_0043b33c` 只用上层的;`MERGE2` `FUN_0043b8ec` 两层都用。
        // 层不存在时取 256(官方 `[层+0x80]` 的「不透明」缺省):合并族在
        // 层被 `CGEND` 删掉后仍会拿到未实现状态,缺省值只影响那条已废弃的
        // 记录,不改变任何可见像素。// 缺省
        let source_layer_alpha = self
            .nodes
            .get(&source)
            .map(|n| n.layer.alpha)
            .unwrap_or(256); // 缺省
        let target_layer_alpha = target
            .as_ref()
            .or(Some(&source))
            .and_then(|id| self.nodes.get(id))
            .map(|n| n.layer.alpha)
            .unwrap_or(256); // 缺省
                             // 官方 `RECTPAINT/2/3` 处理块在参数值 `>= 2` 时置 `[层+0x86]=1`
                             // (`0x42df4b` 的 64 位比较 + `0x42df5b` 的 `c6 80 86..01`),
                             // `RESIZE` 执行体改尺寸后也置 1 —— 两者都让该层像素从此带有效 alpha。
        let marks_alpha = (matches!(
            image_action,
            ImageAction::RectPaint | ImageAction::RectPaint2 | ImageAction::RectPaint3
        ) && set
            .as_ref()
            .and_then(EngineValue::as_int)
            .is_some_and(|v| v >= 2))
            || image_action.is_resize();
        // 整层 RECTPAINT* 把 1×1 符号表面变成**实色表面**(EVID-J-02..04)。
        // 记录成 `Layer.fill`,后续绘制/文本基面不再依赖“这张图加工结果
        // 是否被烘焙在某个后端表面里”;也避免每帧重放清屏造成快照闪烁。
        if executable
            && target.as_ref() == Some(source)
            && x.is_none()
            && y.is_none()
            && x2.is_none()
            && y2.is_none()
            && !region_from_fixed
        {
            if let Some(node) = self.nodes.get_mut(&source) {
                if matches!(node.layer.texture, TextureRef::SolidBlack1x1) {
                    if let Some(px) = rect_paint_fill(
                        &image_action,
                        set.as_ref().and_then(EngineValue::as_int),
                        node.layer.fill,
                    ) {
                        Arc::make_mut(&mut node.layer).fill = Some(px);
                    }
                }
            }
        }
        // `RESIZE` 同时改写图层矩形(官方 `FUN_0043c971`):`+0x78/+0x7c`
        // 变成 `srcW+X+X2 / srcH+Y+Y2`。脚本紧接着用 `CGINFO[SX/SY]`
        // 读取新尺寸(`es.SP.RESIZE` 逐边扩缩 `CG[FILE=""]` 的 1×1 空
        // 目标,0.486 `es_Sprite.yst`),所以尺寸必须在命令时刻落到层上。
        //
        // 基数取**执行前**的尺寸并随 `ImageOp` 冻结:后端回放时若按已
        // 更新的矩形重建 1×1 符号表面,会把增量再加一遍。
        let resize_base = if executable && image_action.is_resize() {
            let id = target.as_ref().unwrap_or(&source);
            self.nodes.get(id).and_then(|n| {
                let w = self.query_layer_size(&n.layer, true).ok()?;
                let h = self.query_layer_size(&n.layer, false).ok()?;
                (w > 0 && h > 0).then_some((w as u32, h as u32))
            })
        } else {
            None
        };
        if executable && image_action.is_resize() {
            if let Some((base_w, base_h)) = resize_base {
                let new_w = i64::from(base_w)
                    + x.unwrap_or(0.0).round() as i64
                    + x2.unwrap_or(0.0).round() as i64;
                let new_h = i64::from(base_h)
                    + y.unwrap_or(0.0).round() as i64
                    + y2.unwrap_or(0.0).round() as i64;
                // 官方 `0x43c9da..0x43c9f1`:newW/newH <= 0 报错,
                // 宽度 > 0x2000 报错。执行失败的 RESIZE 不改矩形。
                if new_w >= 1 && new_h >= 1 && new_w <= 0x2000 {
                    if let Some(node) = self.nodes.get_mut(target.as_ref().unwrap_or(&source)) {
                        let layer = Arc::make_mut(&mut node.layer);
                        layer.kind = LayerKind::Image {
                            size: Some(SizeU32 {
                                width: new_w as u32,
                                height: new_h as u32,
                            }),
                        };
                        // RESIZE 写 `+0x78/+0x7c`(官方 `FUN_0043c971`);
                        // COPY 矩形随之失效,查询改读新显式尺寸。
                        layer.display_rect = None;
                    }
                }
            }
        }
        // 命令时刻的源层已画文本(DIV-GFX-076 §8,跨层读取):官方 `CGACT[TEXT]`
        // 即时写层表面,随后读该层像素的加工读到的是**含字表面**。ERIS 文字
        // 精灵(`es.SP.LOADCGT` → `es.CGACT_SIZE`)把字画进隐藏缓冲层
        // `SPLBUF<n>`(`E=0`),再 `SIZE` 到显示层;缓冲层不可见,后端不会在
        // 「层绘制」时为它合成文字,必须在命令时刻随 op 冻结(与 `CopyOp.texts`
        // 同一语义)。原地加工不冻结:目标层文字照旧走下面的保守清空
        // (命令序重放未落地,DIV-GFX-076 §4)。
        let (texts, texts_signature) = if executable
            && explicit_target
            && target.as_ref() != Some(source)
            && image_action.reads_source_pixels()
        {
            self.source_text_snapshot(source)
        } else {
            (Vec::new(), 0)
        };
        self.push_image_log(ImageOp {
            seq,
            source: source.clone(),
            source2: None,
            source3: None,
            source_texture,
            target_base,
            target: target.clone(),
            texts,
            texts_signature,
            action,
            set,
            set2,
            set_str,
            sx,
            sy,
            x,
            y,
            x2,
            y2,
            region_from_fixed,
            alpha_aware,
            source_alpha: source_layer_alpha,
            target_alpha: target_layer_alpha,
            resize_base,
            status,
        });
        // 字形链的 `MEIDO`:记下序号,下一次抠格重绑时随 COPY2 一起回收。
        // 只认候选层上的原地形态(链表本身即"这是抠格暂存层"的身份)。
        if image_action.is_meido() {
            let t = target.as_ref().unwrap_or(&source);
            if let Some(chain) = self.glyph_chains.get_mut(t) {
                chain.meido_seq = Some(seq);
            }
        }
        if marks_alpha {
            if let Some(node) = self.nodes.get_mut(&source) {
                Arc::make_mut(&mut node.layer).alpha_aware = true;
            }
        }
        // `CGACT[SIZE/SIZE2/SIZE3/SIZE4/SIZE5]` 把源区域缩放到目标层 ⇒ 目标层
        // 的绘制尺寸随之变为 `SX×SY`(手册 `cg/cgact.html` 例 3/4;
        // `es.CGACT_SIZE` 之后脚本会用 `CGINFO[SX/SY]` 读这个新尺寸)。尺寸记录
        // 在层上,`CGINFO` 因此是通用查询,不需要任何命名约定。
        if executable && image_action.is_scale() {
            if let (Some(w), Some(h)) = (sx, sy) {
                if w > 0.0 && h > 0.0 {
                    if let Some(t) = target.as_ref() {
                        if let Some(node) = self.nodes.get_mut(t) {
                            // 缩放尺寸带小数(实测 `SY=825.5`):纹理实际像素
                            // 只能是整数,`CGINFO[SX/SY]` 读回的也应是这个
                            // 取整后的层尺寸。四舍五入与 `as u32`(截断)在
                            // `.5` 上差 1 像素,选四舍五入以保持面积最接近。
                            let layer = Arc::make_mut(&mut node.layer);
                            layer.kind = LayerKind::Image {
                                size: Some(SizeU32 {
                                    width: w.round() as u32,
                                    height: h.round() as u32,
                                }),
                            };
                            // SIZE 写目标矩形后,COPY 矩形不再代表当前层。
                            layer.display_rect = None;
                        }
                    }
                }
            }
        }
        if !executable {
            let reason = match status {
                OpStatus::Unimplemented(reason) => reason,
                OpStatus::Executable => unreachable!(),
            };
            // **不**把源/目标层标 `texture_status = Unimplemented`:
            // 未取证的图像加工只跳过该 op,层仍按已有基图/先前加工结果绘制。
            // 旧实现会让任何一次未取证动作把整层永久隐藏(违反“未取证字段
            // 不得丢整层”);若该层本就没有基图,`emit_image_subtree` 的
            // `has_surface` 会自然不画它,无需毒化。
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::IMAGEOP_UNSUPPORTED,
                    format!(
                        "图像加工 `{name}` 未执行: {reason};只记录原始参数,\
                         保留层现有基图/加工结果继续绘制"
                    ),
                ),
            );
        } else {
            // DIV-GFX-058:已执行的图像加工重写目标层像素(引擎命令处理器
            // 立即执行)⇒ 目标层已画文本作废(`BT.CGCLEAR` 的
            // `RECTPAINT3 SET=0` 清标签面正是这条路径,es_Button.yst:4547)。
            //
            // 已知语义缺口(不是补丁能解决的):官方 `CGACT[TEXT]` 在命令
            // 时刻把字形写进层表面,后续 `MERGE2`/`SIZE2`/`MEIDO` 作用于
            // **含文字的表面**;内核把文字延迟到层末合成,只能用“图像加工
            // 即清文字”的保守近似。ERIS 外字链
            // `es_font.yst`(s11)先 `CGACT[TEXT]` 画前缀/后缀、中间
            // `CGACT[MERGE2]` 叠外字图;保守近似会清掉前缀(实机行首
            // `」` 之前缺失)。正确修复需要按 `seq` 重放文本/图像命令序
            // (DIV-GFX-072 §9 / DIV-GFX-076),不能按动作类型例外。
            //
            // **例外:纯颜色滤镜不清文字**(`MEIDO`/`SAIDO`/`AKARUSA`/
            // `MONO`/`SEPIA`)。它们只做逐通道线性变换,官方作用在含文字的
            // 表面上时文字**只是被改色、不会消失**;内核无法事后改色(文字
            // 延迟合成),但删掉文字比"颜色没跟上"错得更远 —— 会把逐字
            // 绘制路径变成"每画一个字清掉前一个",屏幕上只剩最后一个字符。
            //
            // 真实脚本(支持语言切换的字符集构建,`es_font.yst` 正文逐字链):
            // 每个字符是 `TEXT 到正文层` 与 `MEIDO 到正文层` 交替。
            // 中文走 `COPY2→MEIDO→TEXT→MERGE` 降级(着色发生在**暂存层**,
            // 不经这里)所以正常;英文/半角直接 `TEXT+MEIDO` 打正文层,
            // 于是每字都被清成只剩最后一个。判定用动作语义(数据),
            // 不看层名/作品/版本。
            if color_only {
                return;
            }
            // **局部叠加族也不清文字**(`MERGE`/`MERGE2`/`XOR`/`AND`/
            // `MASK_ALPHA`):官方只把上层贴进落点矩形,矩形外是下层的原像素
            // —— 已画的字必须留。矩形内官方确实会覆盖下层像素,但网格字形页
            // 逐字链里落点内要画的**就是那个字本身**,保留已画文字只会在
            // "同位置重复叠加"时偏亮,远小于"每画一个字清掉整行"的错误。
            //
            // 真实脚本(支持语言切换的字符集构建,`es_font.yst`/`es_fontcg.yst`
            // 逐字链):每个字符 `COPY2 抠格 → MEIDO → TEXT×N → MERGE 到正文层`。
            // 空格走 `.sp` 页(不发行)⇒ 抠格源为空、候选识别不了 ⇒ `MERGE`
            // 落回真实图像加工;若这里清文字,正文层就只剩最后写的那一个字符
            // (用户实测:"一个字一个字出现时上一个会消失")。
            if keeps_text_on_composite {
                return;
            }
            if let Some(t) = target {
                self.clear_layer_texts(&t);
            }
        }
    }

    // ------------------------------------------------------------ FONT / TEXT

    fn apply_font(&mut self, args: &[ArgValue]) {
        let resolved = self.resolved_owned("FONT", args);
        for r in resolved {
            let Some(name) = r.name.as_deref() else {
                self.arg_slot_missing("FONT", r.slot);
                continue;
            };
            match name {
                "NAME" => match &r.value {
                    Value::Str(b) if b.is_empty() => {
                        // 空 `FONT[NAME=""]`:官方 FONT 处理器对 NAME 做名字查找
                        // ,查不到(pin 空串必然查不到)落到**槽默认 family**
                        // (REA FONT 表:NAME 默认值 = 槽默认 family;回退表
                        // `0x403b8e..0x403bdc`,docs/font-provenance.md §6)。
                        // 名字槽一旦出现就覆盖全局字体索引 ⇒ 同时清 NO
                        // (DIV-GFX-059)。`BNO` 不是字体身份(是样式槽号
                        // 选择器),不受影响。
                        self.style.name = None;
                        self.style.font_no = None;
                    }
                    Value::Str(b) => self.style.name = Some(b.clone()),
                    _ => self.arg_type("FONT", name, "字符串", &r.value),
                },
                "COLOR" => match int_arg(&r.value) {
                    // 引擎 clamp(REA FONT 处理体 `0x444620..0x44464a`:
                    // 负值 → 0,超过 0xFFFFFF → 0xFFFFFF;**不是位掩码**)。
                    Some(n) => self.style.color = clamp_color(n),
                    None => self.arg_type("FONT", name, "整数", &r.value),
                },
                "COLOR2" => match int_arg(&r.value) {
                    // `es._txcolor` 的宏默认第二参数是 **-1**
                    // (`macro.yst`: `TXCOLOR ... def2="-1"`),脚本只传一个
                    // 颜色时(`\_txcolor(@FONT.OUTLINE)` / `_txcolor(@FONT.SHADE.COLOR)`)
                    // 会照发 `FONT[COLOR2=-1]`。**-1 = “未给 COLOR2”的哨兵**:
                    // 表示该 pass 用**纯色**(COLOR),不做渐变。
                    //
                    // P8 曾按 clamp(REA `0x444620..0x44464a`)把 -1 落成纯黑,
                    // 结果描边/影子被画成 `蓝→黑` 渐变(官方截图里描边是纯紫蓝、
                    // 没有黑色)。哨兵判定必须在 clamp 之前 —— 与 `_txcolor`
                    // 的 `IF[@_PINT(2)>=-1 …]` 放行 -1 的写法一致。
                    Some(n) if n < 0 => self.style.color2 = None,
                    Some(n) => self.style.color2 = Some(clamp_color(n)),
                    None => self.arg_type("FONT", name, "整数", &r.value),
                },
                "SX" => match int_arg(&r.value) {
                    Some(n) => self.style.size_x = n,
                    None => self.arg_type("FONT", name, "整数", &r.value),
                },
                "SY" => match int_arg(&r.value) {
                    Some(n) => self.style.size_y = n,
                    None => self.arg_type("FONT", name, "整数", &r.value),
                },
                // 0.2xx 的 `FONT[SIZE=n]` = 0.4xx+ 的 `SX`/`SY`(官方 0.292
                // ysc 表只有 `SIZE`;0.495 拆成两维)。单值语义是方形字号,
                // 两维同写;`FONTINFO[SIZE]` 读回 `size_y`(高度是文字排版的
                // 主尺寸)。证据:0.292 样本 `\FONT.SIZE(n)` 的存取对
                // (`FONTINFO[SIZE=1 LET=@s]` / `FONT[SIZE=@_PINT(1)]`)。
                "SIZE" => match int_arg(&r.value) {
                    Some(n) => {
                        self.style.size_x = n;
                        self.style.size_y = n;
                    }
                    None => self.arg_type("FONT", name, "整数", &r.value),
                },
                "BOLD" => self.style.bold = flag_value(&r.value),
                "ANTIALIASING" => self.style.antialias = flag_value(&r.value),
                "DRAWMODE" => match int_arg(&r.value) {
                    Some(n) => self.style.draw_mode = n,
                    None => self.arg_type("FONT", name, "整数", &r.value),
                },
                // GRADATION/ROTATION:取值 + clamp(REA 0x444713/0x4447db);
                // 渲染效果未取证(方向/旋转读取点未观察到),只保存原值,
                // 由后端以 `Unverified` 处理(DIV-GFX-035 / DIV-FONT-003/004)。
                "GRADATION" => match int_arg(&r.value) {
                    Some(n) => self.style.gradation = n,
                    None => self.arg_type("FONT", name, "整数", &r.value),
                },
                "ROTATION" => match int_arg(&r.value) {
                    Some(n) => self.style.rotation = n,
                    None => self.arg_type("FONT", name, "整数", &r.value),
                },
                // NO:字体列表序号,值保留;真实字体由后端 `yu-font` 发现链
                // (`face_by_no`)解析(本 crate 无字体 I/O)。
                "NO" => match int_arg(&r.value) {
                    Some(n) => {
                        self.style.font_no = Some(n);
                        // NO 越界是引擎 clamp 到 `< 字体总数`;列表归字体层,
                        // 这里不判断。
                    }
                    None => self.arg_type("FONT", name, "整数", &r.value),
                },
                // `BNO` = **文字样式槽号选择器**,不是字体序号(手册
                // `font/font.html` 无页,REA 定案):
                // - setter `FUN_004039d0` = `MOV [0x5d1684],arg; RET`;
                // - FONT 处理体(`0x444428` 起)在 BNO 出现时
                //   `PUSH [slot*8+0x683740]; CALL FUN_004039d0`,然后才处理
                //   `NO`/`NAME`/`SX`…;
                // - 其余参数写 `[EDX*4 + 数组]`,`EDX = [0x5d1684]`
                //   (槽 0 额外镜像到全局样式结构);
                // - 8 槽由 `FUN_00464fac` 初始化(`CMP ECX,8`);编译器
                //   checker=3 把脚本值域限在 0/1。
                "BNO" => {
                    if let Some(n) = int_arg(&r.value) {
                        self.select_style_slot(n);
                    }
                }
                _ => self.push_diag(
                    "FONT",
                    error::unimplemented(
                        error::code::PARAM_NONVISUAL,
                        format!("FONT 参数 `{name}` 未分类"),
                    ),
                ),
            }
        }
        // 引擎 clamp(REA 0x444428..0x444b1c);负值/越界不报错。
        // 颜色已在解析时按带符号 clamp 处理(COLOR/COLOR2);这里的其余
        // 字段 clamp 与官方一致(见 [`TextStyle::clamp`])。
        self.style.clamp();
        // 行级样式(name/NO/SX/SY/颜色…)参与自动文本布局投影;字体切换
        // 后必须重投影,否则布局缓存会用旧 face 画整页。
        self.text_layout_cache.borrow_mut().take();
    }

    // ------------------------------------------------------------ 内部

    /// 切换当前文字样式槽(`FONT[BNO]` / `CGACT[BNO]`;REA `FUN_004039d0`)。
    ///
    /// 槽号越界时 clamp 到 `0..=7`(引擎数组是 8 槽、自己不校验;编译器
    /// checker=3 把脚本值域限在 0/1,所以越界只可能来自手工改过的 ysc)。
    fn select_style_slot(&mut self, slot: i64) {
        let n = slot.clamp(0, (self.style_slots.len() - 1) as i64) as usize;
        if n == self.style_slot {
            return;
        }
        // 当前槽是活副本:先存回旧槽,再取出新槽。
        self.style_slots[self.style_slot] = self.style.clone();
        self.style = self.style_slots[n].clone();
        self.style_slot = n;
        self.text_layout_cache.borrow_mut().take();
    }

    /// 层像素被重写:清空该层文本内容并发全局新修订号(后端缓存随之失效)。
    /// 不删条目 —— 删除后重建会让修订号从头开始,和旧缓存撞键。
    fn clear_layer_texts(&mut self, id: &LayerId) {
        // 自动文本的已提交字形也是层表面像素:层被重写时必须一起清。
        if self.text_surface.layer.as_ref() == Some(id) {
            self.text_surface.glyphs.clear();
            self.text_surface.rev = self.text_surface.rev.wrapping_add(1);
        }
        let Some((draws, images)) = self.text_draws.get(id).map(|texts| {
            (
                texts.draws.len(),
                texts
                    .draws
                    .iter()
                    .filter(|draw| draw.image.is_some())
                    .count(),
            )
        }) else {
            return;
        };
        if draws == 0 {
            return;
        }
        if images > 0 {
            self.push_diag(
                "CGACT",
                error::verbose(
                    error::code::TEXT_IMAGE_GLYPH,
                    format!(
                        "清文本层 {}: 丢弃 {} 条图像字形(共 {} 条)",
                        id.display(),
                        images,
                        draws
                    ),
                ),
            );
        }
        self.text_revision_seq = self.text_revision_seq.wrapping_add(1);
        let seq = self.text_revision_seq;
        if let Some(texts) = self.text_draws.get_mut(id) {
            texts.draws.clear();
            texts.seen.clear();
            texts.dropped = 0;
            texts.revision = seq;
        }
        self.bump_text_draws();
    }

    fn w0() -> LayerId {
        LayerId::new(b":/W0".to_vec())
    }

    /// 主窗口图层组(`WINDOW[NO=0] CGID`,缺省 `:/W0`)。
    fn is_main_group(&self, id: &LayerId) -> bool {
        self.windows
            .get(&0)
            .and_then(|w| w.layer_set.as_ref())
            .unwrap_or(&self.config.main_layer_set)
            == id
    }

    /// 把事件参数解析成 owned 参数表(域状态机消费)。
    ///
    /// 只有**一次** `Vec` 分配:参数名来自启动期预生成的 `Rc<str>` 表
    /// (见 [`ParamTable::names_for`]),不再逐参数 `String` 分配。
    fn resolved_owned(&self, command: &str, args: &[ArgValue]) -> Vec<OwnedArg> {
        // 良性:命令不在表内 ⇒ 空名表(所有参数落到 `arg_slot_missing`,
        // 与旧 `resolved_owned` 的 `name: None` 同口径)。
        let names = self.params.names_for(command).unwrap_or(&[]); // 良性:命令不在表内 ⇒ 空名表
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            out.push(OwnedArg {
                name: names.get(usize::from(a.slot)).cloned().flatten(),
                slot: a.slot,
                value: a.value.clone(),
            });
        }
        out
    }

    /// 取走本 tick 新登记的 `CG[FILE]` 资产 key(引擎在 tick 末尾预热)。
    pub fn take_preloads(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.preload_pending)
            .into_iter()
            .collect()
    }

    fn next_seq(&mut self) -> u64 {
        let s = self.seq;
        self.seq += 1;
        s
    }

    fn next_copy(&mut self) -> u64 {
        let c = self.copy_seq;
        self.copy_seq += 1;
        c
    }

    fn next_texture_seq(&mut self) -> u64 {
        let s = self.texture_seq;
        self.texture_seq += 1;
        s
    }

    fn ensure_w0(&mut self) {
        let w0 = Self::w0();
        if self.nodes.contains_key(&w0) {
            return;
        }
        let layer = Layer {
            id: w0.clone(),
            seq: self.next_seq(),
            z: 0,
            alpha: 256,
            blend: BlendMode::Normal,
            visible: true,
            emote: false,
            kind: LayerKind::Group {
                size: Some(viewport_to_size(self.config.viewport)),
            },
            texture: TextureRef::None,
            display_rect: None,
            fill: None,
            parts: Vec::new(),
            transform: Default::default(),
            mask: None,
            transition: None,
            clip: None,
            tex: 0,
            alpha_aware: false,
            movie: None,
            status: LayerStatus::Executable,
            texture_status: LayerStatus::Executable,
            param_status: LayerStatus::Executable,
            extra: BTreeMap::new(),
        };
        self.nodes.insert(
            w0,
            Node {
                layer: Arc::new(layer),
                parent: None,
                children: rustc_hash::FxHashSet::default(),
            },
        );
    }

    fn create_group(&mut self, path: &LayerId) {
        if self.nodes.contains_key(path) {
            return;
        }
        self.missing_cg_reported.remove(path);
        self.baked_images.borrow_mut().remove(path);
        self.ensure_parents(path);
        let layer = Layer {
            id: path.clone(),
            seq: self.next_seq(),
            z: 0,
            alpha: 256,
            blend: BlendMode::Normal,
            visible: true,
            emote: false,
            kind: LayerKind::Group { size: None },
            texture: TextureRef::None,
            display_rect: None,
            fill: None,
            parts: Vec::new(),
            transform: Default::default(),
            mask: None,
            transition: None,
            clip: None,
            tex: 0,
            alpha_aware: false,
            movie: None,
            status: LayerStatus::Executable,
            texture_status: LayerStatus::Executable,
            param_status: LayerStatus::Executable,
            extra: BTreeMap::new(),
        };
        self.insert_node(path, layer);
    }

    fn create_image(&mut self, path: &LayerId, texture: TextureRef, size: Option<SizeU32>) {
        if self.nodes.contains_key(path) {
            return;
        }
        self.missing_cg_reported.remove(path);
        // 同名层重建:旧实例的外字链候选与“最近加工”特征作废。
        self.glyph_chains.remove(path);
        self.layer_tail.remove(path);
        // `CG` 重建同名层 = 官方新建一个层实例,旧实例的像素与加工链全部
        // 作废。除了清烘焙记录,还要把引用该层名的历史加工项从日志里丢掉:
        // 存档界面每次打开都用 `CG[ID="_TMP_OF" FILE=""]` + `CGEND` 重建
        // 同一个名字。旧项若留在日志里,屏幕快照成员集合会把
        // 它们永久保留并每帧重放 ⇒ 反复开关存档时 render 单调上升
        // (2026-11-03 真机 optrace:`_TMP_OF` 每次 +10 条 AKARUSA)。
        self.baked_images.borrow_mut().remove(path);
        // 只丢**上一帧及更早**的旧实例项:同一帧内 `_TMP_OF` 会被多个
        // 存档槽复用,前一槽的 AKARUSA 链仍是后一槽 MERGE2 的源,必须保留
        // (`thumbnail_merge_chain_survives_cg_end_and_reused_tmp_layers`)。
        let frame_start = self.frame_start_seq;
        let mut dropped: Vec<ImageOp> = Vec::new();
        self.image_log.retain(|i| {
            let touches = i.target.as_ref().is_none_or(|t| t != path) && i.source != *path;
            let keep = touches || i.seq >= frame_start;
            if !keep {
                dropped.push(i.clone());
            }
            keep
        });
        // 日志删项必须同步索引:否则 `snapshot_reads` 仍记着旧实例的快照
        // 读者,`snapshot_readers()` 的 debug 全扫描 oracle 会抓到
        // "索引有、日志无"(2026-12-12 v476 三部在存档界面 `_TMP_OF`
        // 重建后冻结)。单条删除走 `index_forget_image`,不做全量
        // `rebuild_log_indices`(CG 重建是菜单热路径)。
        for op in &dropped {
            self.index_forget_image(op);
        }
        self.ensure_parents(path);
        let layer = Layer {
            id: path.clone(),
            seq: self.next_seq(),
            z: 0,
            alpha: 256,
            blend: BlendMode::Normal,
            visible: true,
            emote: false,
            kind: LayerKind::Image { size },
            texture,
            display_rect: None,
            fill: None,
            parts: Vec::new(),
            transform: Default::default(),
            mask: None,
            transition: None,
            clip: None,
            tex: 0,
            alpha_aware: false,
            movie: None,
            status: LayerStatus::Executable,
            texture_status: LayerStatus::Executable,
            param_status: LayerStatus::Executable,
            extra: BTreeMap::new(),
        };
        self.insert_node(path, layer);
    }

    /// 补齐父路径。迭代向上收集缺失祖先后从上往下建,避免深路径递归爆栈。
    fn ensure_parents(&mut self, path: &LayerId) {
        let mut missing = Vec::new();
        let mut cur = path::parent(path);
        while let Some(p) = cur {
            if path::is_root(&p) || self.nodes.contains_key(&p) {
                break;
            }
            missing.push(p.clone());
            cur = path::parent(&p);
        }
        for p in missing.into_iter().rev() {
            self.create_group(&p);
        }
    }

    fn insert_node(&mut self, path: &LayerId, layer: Layer) {
        let parent = path::parent(path).filter(|p| !path::is_root(p));
        self.nodes.insert(
            path.clone(),
            Node {
                layer: Arc::new(layer),
                parent: parent.clone(),
                children: rustc_hash::FxHashSet::default(),
            },
        );
        if let Some(parent) = parent {
            if let Some(p) = self.nodes.get_mut(&parent) {
                p.children.insert(path.clone());
            }
        }
    }

    fn remove_subtree(&mut self, path: &LayerId) -> BTreeSet<LayerId> {
        let mut removed = BTreeSet::new();
        let mut stack = vec![path.clone()];
        while let Some(p) = stack.pop() {
            if let Some(node) = self.nodes.remove(&p) {
                removed.insert(p.clone());
                // 不在这里丢弃 baked 前缀:外字临时层被 `CGEND` 后,
                // 历史 `SIZE2/MEIDO/MERGE2` 仍会作为最终 MERGE2 的源被
                // 引用;重新建同名层时 `create_image` 会清空。
                stack.extend(node.children);
            }
        }
        if let Some(parent) = path::parent(path).filter(|p| !path::is_root(p)) {
            if let Some(p) = self.nodes.get_mut(&parent) {
                p.children.remove(path);
            }
        }
        self.glyph_chains.retain(|id, _| !removed.contains(id));
        // 被删图层的“最近加工”特征一并回收:否则按行/字创建唯一临时层的
        // 脚本会让这张表随会话线性增长(CPU 账本,不随 `CGEND` 收缩)。
        self.layer_tail.retain(|id, _| !removed.contains(id));
        removed
    }

    fn drop_ops_for(&mut self, removed: &BTreeSet<LayerId>) {
        // 快照是独立纹理:源图层被删后,已完成的复制仍需留给后端物化。
        // 目标层被删时不能无条件丢掉复制项 —— 后续 copy 可能以它的快照
        // 为 `source_texture`(sprite 的 `sp.tmpA` 中转层),依赖闭包见
        // `prune_copy_log`。目的地计数为 0 时 O(1) 早退(绝大多数 CGEND)。
        if removed
            .iter()
            .any(|id| self.copy_dest_counts.contains_key(id))
        {
            self.prune_copy_log(|c| removed.contains(&c.dest));
        }
        if removed.is_empty() {
            return;
        }
        // 图像加工:官方在命令到达时就把结果写进层表面,目标层随后被
        // `CGEND` 删除**不会撤销**已产生的像素。因此只要还有后续项把它
        // 当源读取(COPY 或 MERGE/MERGE2),这条加工链就要保留到帧末重放;
        // 否则 CG 缩略图的 AKARUSA 明暗差会丢(hover 只剩底板,2026-11-01)。
        // 只做成员判定(不依赖顺序):`CGEND` 单帧上千次,哈希集比
        // `BTreeSet` 少掉每个节点的堆分配与 O(log n) 比较。
        let no_image_ops = !removed
            .iter()
            .any(|id| self.image_target_counts.contains_key(id));
        let mut needed: rustc_hash::FxHashSet<LayerId> = rustc_hash::FxHashSet::default();
        // 命令时刻屏幕快照里出现过的层:其加工链决定快照像素,删除不撤销。
        // 这里按「被删目标」逐个查快照成员,不能把整份快照图层表克隆进
        // `needed`:菜单解构有 2000+ 次 `CGEND`,每次都克隆 1400+ 个
        // `LayerId` 会让关闭 tick 从 ~180ms 涨到 1.5s(2026-11-02 实测)。
        // 复制在命令时刻已取像素:源层若是被删层,它的加工前缀同样需要。
        // 目标层没有任何加工项时连这份扫描也省掉(与 `no_image_ops` 同判据)。
        if !no_image_ops {
            for copy in &self.copy_log {
                if let CopySource::Layer(id) = &copy.source {
                    if removed.contains(id) {
                        needed.insert(id.clone());
                    }
                }
            }
        }
        let mut keep = vec![true; self.image_log.len()];
        if !no_image_ops {
            // 快照成员集合按**代次**缓存:集合内容只在 `screen_snapshots` 变更
            // 时变化,而菜单解构帧有 1400+ 次 `CGEND`;旧实现每次 `drop_ops_for`
            // 都把「全部快照 × layer_ids」重新 collect 一遍。
            let snapshot_layers: Option<std::rc::Rc<std::collections::HashSet<LayerId>>> =
                if self.screen_snapshots.is_empty() {
                    None
                } else {
                    let rev = self.snapshot_layers_rev;
                    let mut cache = self.snapshot_layers_cache.borrow_mut();
                    if cache
                        .as_ref()
                        .is_none_or(|(cached_rev, _)| *cached_rev != rev)
                    {
                        let set: std::collections::HashSet<LayerId> = self
                            .screen_snapshots
                            .values()
                            .flat_map(|snap| snap.layer_ids.iter().cloned())
                            .collect();
                        *cache = Some((rev, std::rc::Rc::new(set)));
                    }
                    cache.as_ref().map(|(_, set)| std::rc::Rc::clone(set))
                };
            for i in (0..self.image_log.len()).rev() {
                let op = &self.image_log[i];
                // 借用而不是 clone:下面是热循环,`LayerId` 是 `Vec<u8>`,
                // 每项一次克隆在 1184 次 `CGEND` × 上千项的日志上是纯浪费。
                // `removed` 只含被删子树的少数层,绝大多数项在这里就被跳过。
                // 缺省: 未指定 target 时目标就是源。
                let target = op.target.as_ref().unwrap_or(&op.source);
                if removed.contains(target) && !needed.contains(target) {
                    let in_snapshot = snapshot_layers
                        .as_ref()
                        .is_some_and(|set| set.contains(target));
                    if in_snapshot {
                        needed.insert(target.clone());
                    } else {
                        keep[i] = false;
                        continue;
                    }
                }
                if removed.contains(&op.source) {
                    needed.insert(op.source.clone());
                }
            }
        }
        if keep.iter().any(|keep| !*keep) {
            let mut dropped: Vec<ImageOp> = Vec::new();
            let mut index = 0usize;
            self.image_log.retain(|op| {
                let result = keep.get(index).copied().unwrap_or(true);
                index += 1;
                if !result {
                    dropped.push(op.clone());
                }
                result
            });
            for op in &dropped {
                self.index_forget_image(op);
            }
        }
        // 第二遍:此时 `image_log` 只剩真正会被重放的项,快照依赖闭包收紧
        // 一步 —— 第一遍可能为「随后被丢弃的加工项」保留了生产者。两遍都是
        // 保守的(只多留、不漏留),日志上限 `MAX_OP_LOG` 兜底。
        if removed
            .iter()
            .any(|id| self.copy_dest_counts.contains_key(id))
        {
            self.prune_copy_log(|c| removed.contains(&c.dest));
        }
    }

    /// 删除满足 `remove` 的复制项,但保留仍被后续复制/图像加工
    /// `source_texture` 引用的快照生产者;屏幕快照的纹理依赖只对**仍存活**
    /// 的复制项生效(不能让已删除复制项的快照把自己/D 依存链永久钉住)。
    fn prune_copy_log(&mut self, remove: impl Fn(&CopyOp) -> bool) {
        let count = self.copy_log.len();
        // 快速返回:没有任何复制项命中 `remove` 时,后面整段(keep 向量 +
        // 不动点循环 + 每轮两次集合重建)都是纯开销。
        //
        // `CGEND` 解构场景每帧上千次走这里,而 `removed` 通常只含刚删的
        // 一层 —— 绝大多数调用一个都命中不了。旧实现无条件跑完整闭包。
        //
        // 语义等价:`keep` 初值 = `!remove(copy) || 当帧快照`;若 `remove`
        // 全假则 `keep` 全真,不动点循环首轮就 `changed=false` 退出,
        // `retain` 保留全部 —— 与直接返回逐项相同。
        if !self.copy_log.iter().any(&remove) {
            return;
        }
        // 采集当帧的屏幕快照必须活到 `frame()` 发射合成 copy:目标层可能
        // 在同一个 tick 稍后被 `CGEND`(CGS 栈先把 id 存进脚本变量),
        // 此时不能把生产者复制项/契约删掉,否则后端永远拿不到冻结像素,
        // 栈恢复时只能用当前场景重算旧 id(闪出当前不存在的立绘)。
        let mut keep: Vec<bool> = (0..count)
            .map(|i| {
                let copy = &self.copy_log[i];
                // 目标层当前纹理正引用这条快照 ⇒ 它是**活表面**,不是历史。
                // 官方层表面在 COPY 后持续存在;删掉生产者会让下一帧的
                // TRANSITION/消费方拿不到像素(残留 `snapshot_missing`)。
                let dest_holds = self
                    .nodes
                    .get(&copy.dest)
                    .is_some_and(|n| matches!(n.layer.texture, TextureRef::Snapshot(id) if id == copy.id));
                !remove(copy)
                    || dest_holds
                    || self
                        .screen_snapshots
                        .get(&copy.id)
                        .is_some_and(|snapshot| snapshot.frame == self.frame)
            })
            .collect();
        // 不动点:keep → 存活快照 → 纹理依赖 → 生产者 keep。轮数很少
        // (每条依赖边只可能把项从 false 翻到 true),日志上限也有界。
        loop {
            // `live`/`needed` 只做成员判定(不依赖顺序),用哈希集:每轮
            // `insert` 摊还 O(1),而 `BTreeSet` 每个节点一次堆分配。
            // `CGEND` 解构场景 813 次/帧 × 两遍 prune,分配数是它单次
            // 10µs 的主成分。
            let live: rustc_hash::FxHashSet<CopyId> = self
                .copy_log
                .iter()
                .zip(&keep)
                .filter(|(_, keep)| **keep)
                .map(|(copy, _)| copy.id)
                .collect();
            let mut needed: rustc_hash::FxHashSet<CopyId> = rustc_hash::FxHashSet::default();
            // 图像加工的源快照也是消费者(`_TMP_OV` → MERGE2)。
            for image in &self.image_log {
                if let Some(TextureRef::Snapshot(id)) = &image.source_texture {
                    needed.insert(*id);
                }
            }
            for (copy, keep) in self.copy_log.iter().zip(&keep) {
                if !*keep {
                    continue;
                }
                if let Some(TextureRef::Snapshot(id)) = &copy.source_texture {
                    needed.insert(*id);
                }
            }
            // 命令时刻屏幕快照引用的快照纹理:只保留其复制项**仍存活**的
            // 快照(复制项被删后后端不再读这份快照)。
            if !self.screen_snapshots.is_empty() {
                for (id, snapshot) in &self.screen_snapshots {
                    if live.contains(id) {
                        needed.extend(snapshot.snapshot_textures.iter().copied());
                    }
                }
            }
            let mut changed = false;
            for (copy, keep) in self.copy_log.iter().zip(&mut keep) {
                if !*keep && needed.contains(&copy.id) {
                    *keep = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut index = 0usize;
        self.copy_log.retain(|_| {
            // 良性:keep 与 copy_log 等长。
            let result = match keep.get(index) {
                Some(keep_it) => *keep_it,
                None => true,
            };
            index += 1;
            result
        });
        // 复制项与快照同一生命周期:批量 retain 后重建日志索引。
        self.rebuild_log_indices();
        // 快照随复制项消亡(复制冻结后不再重放,快照数据不再被后端读取)。
        let live: rustc_hash::FxHashSet<CopyId> = self.copy_log.iter().map(|c| c.id).collect();
        self.baked_copies
            .borrow_mut()
            .retain(|id| live.contains(id));
        self.screen_snapshots
            .retain(|id, snapshot| live.contains(id) || snapshot.frame == self.frame);
        self.snapshot_layers_rev = self.snapshot_layers_rev.wrapping_add(1);
        // **快照元数据必须同一生命周期**。
        //
        // `snapshot_sizes`/`snapshot_files` 原来只插入、从不删除:
        // `CopyId` 单调递增且**永不复用**,于是每轮 `COPY2`/`CGS` 都留下
        // 一条永不释放的陈旧条目 —— 反复开关菜单/存档/读档时随轮次线性
        // 增长(实测一轮 2218 次复制)。它们按 id 精确查(`SX`/`SY`/`MFILE`),
        // 陈旧条目不会被误查,只会纯粹占内存,因此按「copy_log 是否仍持有
        // 该 id」裁剪是安全且语义等价的。
        //
        // 与 `screen_snapshots` 的差异:那者保留**当帧**快照(后端本帧仍要
        // 合成),而这两张表只被命令处理体按 `TextureRef::Snapshot(id)` 查,
        // 该引用本身只在复制项存活期间存在 ⇒ 不需要当帧豁免。
        self.snapshot_sizes.retain(|id, _| live.contains(id));
        self.snapshot_origins.retain(|id, _| live.contains(id));
        self.snapshot_files.retain(|id, _| live.contains(id));
        self.snapshot_sources.retain(|id, _| live.contains(id));
        self.snapshot_regions.retain(|id, _| live.contains(id));
    }

    fn sorted_children(
        &self,
        parent: Option<&LayerId>,
        cache: &mut ProbeCache,
    ) -> std::rc::Rc<[LayerId]> {
        let key = parent.cloned();
        if let Some(hit) = cache.sorted.get(&key) {
            return std::rc::Rc::clone(hit);
        }
        let ids: Vec<LayerId> = if let Some(parent) = parent {
            self.nodes
                .get(parent)
                .map(|n| n.children.iter().cloned().collect())
                .unwrap_or_default()
        } else {
            self.nodes
                .values()
                .filter(|n| n.parent.is_none())
                .map(|n| n.layer.id.clone())
                .collect()
        };
        // 预先取 (z,seq,id) 键,排序比较期不再查 BTreeMap / 分配。
        let mut keyed: Vec<(i64, u64, LayerId)> = ids
            .into_iter()
            .map(|id| {
                let layer = &self.nodes[&id].layer;
                (layer.z, layer.seq, id)
            })
            .collect();
        // `seq` 全局唯一 ⇒ 键全序,不稳定排序结果相同(发射顺序不变)。
        keyed.sort_unstable();
        let sorted: std::rc::Rc<[LayerId]> =
            keyed.into_iter().map(|(_, _, id)| id).collect::<Vec<_>>().into();
        cache.sorted.insert(key, std::rc::Rc::clone(&sorted));
        sorted
    }

    /// 组是否有可见内容(显式栈;深树不递归)。帧投影内按组缓存结果。
    fn group_has_visible_content(&self, id: &LayerId, cache: &mut ProbeCache) -> bool {
        if let Some(hit) = cache.visible.get(id) {
            return *hit;
        }
        let result = self.group_has_visible_content_uncached(id);
        cache.visible.insert(id.clone(), result);
        result
    }

    fn group_has_visible_content_uncached(&self, id: &LayerId) -> bool {
        let Some(node) = self.nodes.get(id) else {
            return false;
        };
        let mut stack: Vec<LayerId> = node.children.iter().cloned().collect();
        let mut seen = BTreeSet::new();
        while let Some(c) = stack.pop() {
            if !seen.insert(c.clone()) {
                continue;
            }
            let Some(n) = self.nodes.get(&c) else {
                continue;
            };
            if n.layer.is_group() {
                // 组内容不直接进父目标;E=0 的组不合成,跳过其子树。
                if n.layer.visible {
                    stack.extend(n.children.iter().cloned());
                }
            } else {
                if n.layer.visible && !matches!(n.layer.texture, TextureRef::None) {
                    return true;
                }
                // 引擎先递归子层再判本层 E:隐藏图像层的子层仍可能可见。
                stack.extend(n.children.iter().cloned());
            }
        }
        false
    }

    /// 所有组离屏 pass,后序(子组先于父组)。显式栈遍历全树,包括
    /// 挂在图像层下面的组。
    ///
    /// `produced` 由调用方算一次传进来:[`Self::surface_producers`] 要全量扫
    /// `image_log`(上限 16384)与 `copy_log`,而组可以有数百个 —— 逐组重算
    /// 会退化成本帧 `组数 × 日志长度`(ERIS 菜单 282 组 ≈ 每帧数百万次迭代,
    /// 实测 render 尖峰 8–14ms)。`frame()` 期间日志不变,提到循环外语义等价。
    fn build_group_passes(
        &self,
        out: &mut Vec<Pass>,
        emitted: &mut rustc_hash::FxHashSet<LayerId>,
        produced: &rustc_hash::FxHashSet<LayerId>,
        cache: &mut ProbeCache,
    ) {
        // 后序:进入节点时先压“展开”标记,再压子节点;展开时记录组。
        let mut order: Vec<LayerId> = Vec::new();
        let mut stack: Vec<(LayerId, bool)> = self
            .sorted_children(None, cache)
            .iter()
            .rev()
            .map(|id| (id.clone(), false))
            .collect();
        while let Some((id, expanded)) = stack.pop() {
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            if expanded {
                if node.layer.is_group() {
                    order.push(id);
                }
                continue;
            }
            if node.layer.is_group() {
                stack.push((id.clone(), true));
            }
            // 叶子层没有子表:跳过 `sorted_children`(每次一次小分配 +
            // 排序 + 缓存插入)。常驻 UI 树里绝大多数是叶子,这一条能把
            // 全树遍历的固定成本降回接近可见层规模。
            if node.children.is_empty() {
                continue;
            }
            for child in self.sorted_children(Some(&id), cache).iter().rev() {
                stack.push((child.clone(), false));
            }
        }

        // 主窗口组**直绘**到后缓冲(DIV-GFX-008/041),不再产出离屏 pass:
        // 否则子层会被画两遍(先组 RT、再屏幕),报告计数与像素都不对。
        let main = self
            .windows
            .get(&0)
            .and_then(|w| w.layer_set.clone())
            .unwrap_or_else(|| self.config.main_layer_set.clone());
        for id in order {
            if id == main {
                continue;
            }
            let mut ops = Vec::new();
            self.emit_children_ops(&id, &mut ops, emitted, produced, cache);
            if ops.is_empty() {
                continue;
            }
            out.push(Pass {
                target: PassTarget::Offscreen(id.clone()),
                ops,
                // TODO(DIV-GFX-008):引擎非调试路径的组 RT 清屏/尺寸未取证;
                // 当前按透明黑 + 视口由后端收紧。
                clear: Some(Clear::explicit([0, 0, 0, 0])),
            });
            emitted.insert(id);
        }
    }

    /// 把一个子节点写进当前目标:组 → 已生成的离屏纹理;
    /// 图像 → 自身子树(引擎先递归子层,再画本层)。
    fn emit_node_ops(
        &self,
        id: &LayerId,
        out: &mut Vec<Op>,
        emitted: &rustc_hash::FxHashSet<LayerId>,
        produced: &rustc_hash::FxHashSet<LayerId>,
        cache: &mut ProbeCache,
    ) {
        let Some(node) = self.nodes.get(id) else {
            return;
        };
        if node.layer.is_group() {
            if node.layer.visible
                && emitted.contains(id)
                && self.group_has_visible_content(id, cache)
            {
                if let Some(op) = self.group_transition_op(id, &node.layer, cache) {
                    out.push(op);
                } else {
                    out.push(Op::Group(crate::group::GroupDraw {
                        layer: Arc::clone(&node.layer),
                        offscreen: id.clone(),
                    }));
                }
            }
            return;
        }
        self.emit_image_subtree(id, out, emitted, produced, cache);
    }

    /// 组(layer set)上的 `T/TA/TID`:引擎按层表统一解析配对(组也是层),
    /// 把组离屏纹理当作 `YS_Texture1`;配对可以是图像层或组。
    /// 未取证到独立微场景前标 `Likely`,但不再静默当普通组画掉。
    fn group_transition_op(
        &self,
        id: &LayerId,
        layer: &Arc<Layer>,
        cache: &mut ProbeCache,
    ) -> Option<Op> {
        let t = layer.transition.as_ref()?;
        let fade = t.fade_value()?;
        let tid = t.tid.as_ref()?;
        let to = self.transition_pair(tid, cache)?;
        let mut l = Arc::clone(layer);
        Arc::make_mut(&mut l).set_texture_status(LayerStatus::Executable);
        Some(Op::Transition(TransitionDraw {
            from: TextureRef::Offscreen(id.clone()),
            to: Some(to),
            to_base: None,
            fade,
            t: t.t,
            ta: t.ta,
            tid: t.tid.clone(),
            from_layer: Some(id.clone()),
            // 组过渡的 `from` 是组离屏纹理,配对层即 TID 本身。
            to_layer: Some(tid.clone()),
            // `to_base=None`:后端读配对层当前表面,变换已算在表面里。
            mask_transform: MaskTransform::default(),
            layer: l,
        }))
    }

    fn emit_children_ops(
        &self,
        parent: &LayerId,
        out: &mut Vec<Op>,
        emitted: &rustc_hash::FxHashSet<LayerId>,
        produced: &rustc_hash::FxHashSet<LayerId>,
        cache: &mut ProbeCache,
    ) {
        for child in self.sorted_children(Some(parent), cache).iter() {
            self.emit_node_ops(child, out, emitted, produced, cache);
        }
    }

    /// 按绘制语义收集会被合成的层/组:
    /// - 组隐藏 ⇒ 整棵子树不参与合成(`emit_node_ops` 直接 return);
    /// - 图像层隐藏只影响自身,子层仍按各自 E 位绘制;
    /// - 根(窗口图层集/被读组)自身 E 位不限制入口,与屏幕/离屏 pass 一致。
    fn collect_composited(&self, roots: &[LayerId]) -> rustc_hash::FxHashSet<LayerId> {
        let mut out = rustc_hash::FxHashSet::default();
        let mut stack: Vec<(LayerId, bool)> =
            roots.iter().cloned().map(|id| (id, true)).collect();
        while let Some((id, is_root)) = stack.pop() {
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            if node.layer.is_group() {
                if !is_root && !node.layer.visible {
                    continue;
                }
                out.insert(id);
                for child in &node.children {
                    stack.push((child.clone(), false));
                }
            } else {
                if node.layer.visible {
                    out.insert(id.clone());
                }
                for child in &node.children {
                    stack.push((child.clone(), false));
                }
            }
        }
        out
    }

    /// 收集一个 op 引用到的全部图层 id(含掩码/过渡配对/复制源/图像源)。
    ///
    /// 帧投影的 `active_layers` 与屏幕快照的 `layer_ids` 共用这一份口径:
    /// 任何被 op 引用的层都必须进入后端层索引,否则规划期查找会退化成
    /// “层不存在”。两处手写 match 容易漂移,集中在这里。
    fn for_each_op_layer(op: &Op, mut f: impl FnMut(LayerId)) {
        match op {
            Op::Layer(layer) => {
                f(layer.id.clone());
                if let Some(mask) = &layer.mask {
                    f(mask.clone());
                }
            }
            Op::Group(group) => {
                f(group.layer.id.clone());
                f(group.offscreen.clone());
                if let Some(mask) = &group.layer.mask {
                    f(mask.clone());
                }
            }
            Op::Transition(t) => {
                f(t.layer.id.clone());
                if let Some(id) = &t.from_layer {
                    f(id.clone());
                }
                if let Some(id) = t.tid.as_ref() {
                    f(id.clone());
                }
                if let Some(id) = &t.to_layer {
                    f(id.clone());
                }
                if let Some(mask) = &t.layer.mask {
                    f(mask.clone());
                }
            }
            Op::Mask(m) => {
                f(m.layer.id.clone());
                f(m.mask.clone());
            }
            Op::Copy(c) => {
                f(c.dest.clone());
                match &c.source {
                    CopySource::Layer(id)
                    | CopySource::Group(id)
                    | CopySource::Screen(id) => f(id.clone()),
                }
            }
            Op::Image(i) => {
                f(i.source.clone());
                if let Some(id) = &i.source2 {
                    f(id.clone());
                }
                if let Some(id) = &i.source3 {
                    f(id.clone());
                }
                if let Some(target) = &i.target {
                    f(target.clone());
                }
            }
        }
    }

    /// 本帧有可执行加工/复制把像素写进表面的层(官方 `层+0x90`)。
    fn surface_producers(&self) -> rustc_hash::FxHashSet<LayerId> {
        let mut produced = rustc_hash::FxHashSet::default();
        for image in &self.image_log {
            if image.status == OpStatus::Executable {
                produced.insert(image.target.clone().unwrap_or_else(|| image.source.clone()));
            }
        }
        for copy in &self.copy_log {
            if copy.status == OpStatus::Executable {
                produced.insert(copy.dest.clone());
            }
        }
        produced
    }

    /// 图像节点及其非组后代的绘制顺序 = 引擎后序:子层全部先于本层。
    /// 组子节点只输出 `Op::Group`(其内部在本组的 Offscreen pass)。
    fn emit_image_subtree(
        &self,
        id: &LayerId,
        out: &mut Vec<Op>,
        emitted: &rustc_hash::FxHashSet<LayerId>,
        produced: &rustc_hash::FxHashSet<LayerId>,
        cache: &mut ProbeCache,
    ) {
        enum Frame {
            Enter(LayerId),
            Group(LayerId),
            Emit(LayerId),
        }
        let mut stack = vec![Frame::Enter(id.clone())];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(id) => {
                    let Some(node) = self.nodes.get(&id) else {
                        continue;
                    };
                    stack.push(Frame::Emit(id.clone()));
                    for child in self.sorted_children(Some(&id), cache).iter().rev() {
                        if self.nodes.get(child).is_some_and(|n| n.layer.is_group()) {
                            stack.push(Frame::Group(child.clone()));
                        } else {
                            stack.push(Frame::Enter(child.clone()));
                        }
                    }
                    let _ = node;
                }
                Frame::Group(id) => {
                    let Some(node) = self.nodes.get(&id) else {
                        continue;
                    };
                    if node.layer.visible
                        && emitted.contains(&id)
                        && self.group_has_visible_content(&id, cache)
                    {
                        if let Some(op) = self.group_transition_op(&id, &node.layer, cache) {
                            out.push(op);
                        } else {
                            out.push(Op::Group(crate::group::GroupDraw {
                                layer: Arc::clone(&node.layer),
                                offscreen: id,
                            }));
                        }
                    }
                }
                Frame::Emit(id) => {
                    let Some(node) = self.nodes.get(&id) else {
                        continue;
                    };
                    // 层的**表面**可以没有基图:官方 `CGACT` 在命令时刻
                    // malloc 一块表面写进 `*(层+0x90)`(REA `0x42f809`
                    // 尾部 `*(iVar4 + 0x90) = local_68`),之后绘制读的就是
                    // 它,与 `+0x78`(源图指针)无关。所以「无基图」不等于
                    // 「画不出像素」—— 只要本帧有可执行的图像加工/复制把像素
                    // 产出到该层,它就是可绘制的。
                    //
                    // 旧实现按 `texture != None` 过滤,会让
                    // `es_SPExec.yst` 的动画帧层(基图 None、像素来自
                    // `SIZE2` 加工)整层不上屏 ⇒ 立绘眨眼/换表情闪空白。
                    let has_surface =
                        !matches!(node.layer.texture, TextureRef::None) || produced.contains(&id);
                    if node.layer.visible && has_surface {
                        out.push(self.op_for_layer(&node.layer, cache));
                    }
                }
            }
        }
    }

    fn op_for_layer(&self, layer: &Arc<Layer>, cache: &mut ProbeCache) -> Op {
        if !layer.parts.is_empty() {
            let mut l = Arc::clone(layer);
            Arc::make_mut(&mut l)
                .set_texture_status(LayerStatus::Unimplemented("gfx.parts.unsupported"));
            return Op::Layer(l);
        }
        // 空 TID = 引擎不查配对(`0x413e7b` 空串直接跳过);
        // 脚本把它当“结束过渡/初始化”,因此这里按普通层输出。
        //
        // EVID-T-03:配对层存在且纹理可绘制 + TA>=1 才走双纹理;
        // 任一不满足都回退单纹理普通层(asm 0x415558-0x415577 → 0x416f8d)。
        if let Some(t) = &layer.transition {
            if let (Some(fade), Some(tid)) = (t.fade_value(), t.tid.as_ref()) {
                // 引擎语义(asm `0x415558-0x415577` → 双纹理 pass):
                // `YS_Texture1` = **本层当前纹理**,`YS_Texture2` = `TID` 解析出的
                // 配对层纹理。脚本先把真实像素做进本层、把 mask 做进配对层
                // (boot logo 用 `CGACT[SIZE]`/`CGACT[REVERSE]`),因此这里只按
                // 层状态取纹理,不含任何图层命名约定(EVID-T-10)。
                let from = layer.texture.clone();
                let to = self.transition_pair(tid, cache);
                if let Some(to) = to {
                    let mut l = Arc::clone(layer);
                    Arc::make_mut(&mut l).set_texture_status(LayerStatus::Executable);
                    // 官方 `YS_Texture2` 取配对层**基图**(`+0x21c`),
                    // 不是 CGACT 加工表面(`+0x90`)。配对层是空壳、
                    // 图案由 SIZE 从另一层做进表面时,基图 = 图案资产。
                    let to_base = self.transition_mask_base(tid, cache);
                    // 只有走基图时才需要补 mask 的显示变换;若后端回退到
                    // 加工表面(`to_layer`),那步 REVERSE 已经算在表面里,
                    // 再应用一次会把 mask 反回去(tests/transition_alpha
                    // 的 RECTPAINT+REVERSE 空壳层就是这条路径)。
                    let mask_transform = if to_base.is_some() {
                        self.transition_mask_transform(tid, cache)
                    } else {
                        MaskTransform::default()
                    };
                    return Op::Transition(TransitionDraw {
                        from,
                        to: Some(to),
                        to_base,
                        fade,
                        t: t.t,
                        ta: t.ta,
                        tid: t.tid.clone(),
                        from_layer: Some(layer.id.clone()),
                        to_layer: Some(tid.clone()),
                        mask_transform,
                        layer: l,
                    });
                }
            }
        }
        // `MID` 外部掩码:官方解析出配对层后由绘制体合成(`FUN_00413dc8`
        // 111-119),但取值通道/尺寸/采样未取证。内核按普通层绘制基图,
        // `Layer.mask` 保留在帧 JSON 中;不再产出后端必然跳过的 `Op::Mask`
        // (旧行为会让整层消失,违反“未取证字段不得丢整层”)。
        Op::Layer(Arc::clone(layer))
    }

    /// `TID` 配对层 → 可取样纹理(引擎 `YS_Texture2`)。
    ///
    /// 组 → 离屏纹理;图像层 → 该层当前纹理。空纹理(= 层不存在内容)或
    /// 无可见内容的组视为“配对不可用”,由调用方回退单纹理普通层
    /// (asm `0x415558-0x415577` 同族判定)。
    fn transition_pair(&self, tid: &LayerId, cache: &mut ProbeCache) -> Option<TextureRef> {
        self.nodes.get(tid).and_then(|n| {
            if n.layer.is_group() {
                if self.group_has_visible_content(tid, cache) {
                    Some(TextureRef::Offscreen(tid.clone()))
                } else {
                    None
                }
            } else {
                // **配对层存在就成立**,哪怕它没有基图。
                //
                // `es_Sprite.yst:4608` 用 `CG[ID=$TR1 … FILE=""]` 建过渡 mask 层,
                // 之后 `CGACT[ID=$TRBUF1 ID2=$TR1 SIZE=1 …]` 把图案做进它的
                // **表面**。旧实现把 `TextureRef::None` 判成"无配对",整条过渡
                // op 退化成普通层绘制 —— 立绘 `SP.TR(11)` 淡出于是完全没发生
                // (2026-10-27 实机:立绘直接消失)。
                // 像素由后端的 `to_base`(基图)/`to_layer`(加工表面)解析。
                Some(n.layer.texture.clone())
            }
        })
    }

    /// 配对层的**基图**(引擎 `YS_Texture2 = 层+0x21c`)。
    ///
    /// 官方转场取样的是基图,不是 `CGACT` 加工表面(`+0x90`)。配对层自己是
    /// `FILE=""` 空壳、图案由 `CGACT[ID=$TRBUF ID2=$TR1 SIZE=1]` 做进表面时,
    /// 基图取自该 SIZE 命令的 `source_texture`(图案资产本体);配对层自身与
    /// 源层的 `REVERSE`/镜像算子都参与采样(engine frame 762)。没有基图时
    /// 返回 `None`,由后端回退加工表面。
    fn transition_mask_base(&self, tid: &LayerId, cache: &mut ProbeCache) -> Option<TextureRef> {
        if let Some(hit) = cache.mask_base.get(tid) {
            return hit.clone();
        }
        let result = self.transition_mask_base_uncached(tid);
        cache.mask_base.insert(tid.clone(), result.clone());
        result
    }

    fn transition_mask_base_uncached(&self, tid: &LayerId) -> Option<TextureRef> {
        let node = self.nodes.get(tid)?;
        if !matches!(
            node.layer.texture,
            TextureRef::None | TextureRef::SolidBlack1x1
        ) {
            return Some(node.layer.texture.clone());
        }
        self.image_log.iter().rev().find_map(|op| {
            if op.target.as_ref() != Some(tid) || op.status != OpStatus::Executable {
                return None;
            }
            if !matches!(
                op.action,
                ImageAction::SizeNearest | ImageAction::SizeBilinear
            ) {
                return None;
            }
            match &op.source_texture {
                Some(texture)
                    if !matches!(texture, TextureRef::None | TextureRef::SolidBlack1x1) =>
                {
                    Some(texture.clone())
                }
                _ => None,
            }
        })
    }

    /// 配对 mask 在采样前要补的显示变换(`REVERSE`/镜像)奇偶。
    ///
    /// 只归约**配对层自身**(`TID` 指向的层)上的算子:psC 采样该层基图时
    /// 随它的显示状态翻转(engine frame 762,`cg/tr/ysr031`)。`SIZE` 源层
    /// (`SPLTRBUF<n>`)上的 `REVERSE` **不参与**——它只改源表面/显示,官方
    /// 转场读基图时看不到。
    ///
    /// 2026-11-24 逐帧运行取证(两作实机):
    /// - `<v555-pieces>`:`SPLTR101` 正向 `pair Reverse=1 + src Reverse=2`,
    ///   反向 `pair=0 + src=1`;方向差异由 `LOADTR.REV`
    ///   (`es_sprite_cgload.yst` pc184/185)反**配对层自身**表达。
    /// - `<v481-x>`:`SPLTR*` 恒 `pair=0 + src=1`,配对层从不反色 → 不翻。
    ///
    /// 早期实现把源层奇偶也并进来,`<v481-x>` 被多翻一次(眨眼反向);
    /// 只算源层又会让 pieces 正向漏翻。与两端实机同时吻合的判据只有配对层。
    ///
    /// 其它改像素的 `CGACT`(MEIDO/模糊等)不在此列,不猜。
    ///
    /// TODO(主人 2026-11-24): 主人计划重构。正确解是把图层显示状态与像素
    /// 加工分开建模、转场按官方取样点直接取表面,届时 `MaskTransform` 整段
    /// 删除,不靠采样侧补偿。
    fn transition_mask_transform(
        &self,
        tid: &LayerId,
        cache: &mut ProbeCache,
    ) -> MaskTransform {
        if let Some(hit) = cache.mask_transform.get(tid) {
            return *hit;
        }
        let mut transform = MaskTransform::default();
        for op in &self.image_log {
            if op.target.as_ref() != Some(tid) || op.status != OpStatus::Executable {
                continue;
            }
            match op.action {
                ImageAction::Reverse => transform.reverse = !transform.reverse,
                ImageAction::Horizontal => transform.flip_h = !transform.flip_h,
                ImageAction::Vertical => transform.flip_v = !transform.flip_v,
                _ => {}
            }
        }
        cache.mask_transform.insert(tid.clone(), transform);
        transform
    }

    /// 当前域命令定位(仅诊断路径调用;构造 `DiagAt` 要两次分配)。
    fn diag_at(&self) -> Option<error::DiagAt> {
        let (script, pc) = self.cur_call?;
        Some(error::DiagAt {
            script: format!("s{script}"),
            pc,
            cmd: Some(self.cur_call_cmd.clone()),
        })
    }

    fn push_diag(&mut self, command: &str, d: Diag) {
        // 投影缓存按代次失效:count/at 也是输出的一部分,每次追加都递增。
        self.diags_rev = self.diags_rev.wrapping_add(1);
        // 快路径(#8):与上一次诊断同键时零分配。演出期重复诊断(缺层
        // CGEND/轮询/幂等空操作)占绝大多数;旧实现每次都要
        // `format!("s{script}")` + 键三元组分配 + `FrameDiag::new` 克隆。
        let same_as_last = self
            .last_diag_key
            .as_ref()
            .is_some_and(|k| k.0 == d.code.as_ref() && k.1 == command && k.2 == d.detail);
        if same_as_last {
            // 位置标签只按脚本号缓存,已登记位置不构造 `DiagAt`。
            let cur = self.cur_call;
            let label = cur.map(|(script, _)| self.script_label(script));
            if let Some(key) = self.last_diag_key.as_ref() {
                if let Some(existing) = self.diags.get_mut(&**key) {
                    existing.count = existing.count.saturating_add(1);
                    // S1:聚合丢计数可以,丢位置不行。
                    if let (Some(label), Some((_, pc))) = (label, cur) {
                        note_at(existing, &label, pc, &self.cur_call_cmd);
                    }
                    return;
                }
            }
        }
        let at = self.diag_at();
        let key: std::rc::Rc<(String, String, String)> =
            std::rc::Rc::new((d.code.to_string(), command.to_string(), d.detail.clone()));
        match self.diags.get_mut(&*key) {
            Some(existing) => {
                existing.count = existing.count.saturating_add(1);
                if let Some(at) = at {
                    existing.push_at(&at);
                }
            }
            None => {
                let mut frame_diag = error::FrameDiag::new(
                    d.code.to_string(),
                    d.severity,
                    command,
                    d.detail.clone(),
                );
                if let Some(at) = at {
                    frame_diag.push_at(&at);
                }
                self.diags.insert(std::rc::Rc::clone(&key), frame_diag);
            }
        }
        self.last_diag_key = Some(key);
    }

    /// `"s{script}"` 标签(按脚本号缓存;格式与旧 `diag_at` 逐字一致)。
    fn script_label(&mut self, script: u32) -> std::rc::Rc<str> {
        if let Some(hit) = self.script_labels.get(&script) {
            return std::rc::Rc::clone(hit);
        }
        let label: std::rc::Rc<str> = std::rc::Rc::from(format!("s{script}").as_str());
        self.script_labels
            .insert(script, std::rc::Rc::clone(&label));
        label
    }

    fn push_copy_log(&mut self, op: CopyOp) {
        if self.copy_log.len() >= MAX_OP_LOG {
            let drop = self.copy_log.len() / 2;
            self.copy_log.drain(..drop);
            self.copy_log_dropped += drop as u64;
            self.rebuild_log_indices();
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::LOG_TRUNCATED,
                    format!("复制日志达到上限 {MAX_OP_LOG},最旧项被丢弃"),
                ),
            );
        }
        self.index_note_copy(&op);
        self.copy_log.push(op);
    }

    fn push_image_log(&mut self, op: ImageOp) {
        self.supersede_image_op(&op);
        self.supersede_full_paint(&op);
        if self.image_log.len() >= MAX_OP_LOG {
            let drop = self.image_log.len() / 2;
            self.image_log.drain(..drop);
            self.baked_images.borrow_mut().clear();
            self.image_log_dropped += drop as u64;
            self.rebuild_log_indices();
            self.push_diag(
                "CGACT",
                error::unimplemented(
                    error::code::LOG_TRUNCATED,
                    format!("图像日志达到上限 {MAX_OP_LOG},最旧项被丢弃"),
                ),
            );
        }
        self.index_note_image(&op);
        self.image_log.push(op);
    }

    /// 索引:登记一条日志项(读者多重集 + 目标层计数)。
    ///
    /// 与 `push_copy_log`/`push_image_log` 同一入口;`OpStatus::Executable`
    /// 才计入读者(与 `snapshot_readers` 原口径一致),目标计数则统计全部
    /// 项(只用于“该层有没有加工项”的 O(1) 判定)。
    fn index_note_copy(&mut self, op: &CopyOp) {
        if op.status == OpStatus::Executable {
            self.note_snapshot_read(op.source_texture.as_ref(), op.seq);
        }
        *self.copy_dest_counts.entry(op.dest.clone()).or_insert(0) += 1;
    }

    fn index_note_image(&mut self, op: &ImageOp) {
        if op.status == OpStatus::Executable {
            self.note_snapshot_read(op.source_texture.as_ref(), op.seq);
        }
        let target = op.target.as_ref().unwrap_or(&op.source);
        *self
            .image_target_counts
            .entry(target.clone())
            .or_insert(0) += 1;
        let tail = self.layer_tail.entry(target.clone()).or_default();
        if op.status != OpStatus::Executable || !op.action.is_meido() || target != &op.source {
            tail.last_non_meido_seq = op.seq;
        } else {
            tail.last_meido = Some((
                op.seq,
                op.set
                    .as_ref()
                    .and_then(EngineValue::as_int)
                    .map(|v| (v as u32) & 0x00FF_FFFF),
            ));
        }
    }

    fn index_forget_copy(&mut self, op: &CopyOp) {
        if op.status == OpStatus::Executable {
            self.forget_snapshot_read(op.source_texture.as_ref(), op.seq);
        }
        decrement_layer_count(&mut self.copy_dest_counts, &op.dest);
    }

    fn index_forget_image(&mut self, op: &ImageOp) {
        if op.status == OpStatus::Executable {
            self.forget_snapshot_read(op.source_texture.as_ref(), op.seq);
        }
        let target = op.target.as_ref().unwrap_or(&op.source);
        decrement_layer_count(&mut self.image_target_counts, target);
        // 被删的 MEIDO 不能再当推导证据:把它降级成“非 MEIDO 写入”,
        // 让复制之后的链一律交给普通图像加工(宁可多算,不能少着色)。
        if let Some(tail) = self.layer_tail.get_mut(target) {
            if tail.last_meido.is_some_and(|(seq, _)| seq == op.seq) {
                tail.last_meido = None;
                tail.last_non_meido_seq = tail.last_non_meido_seq.max(op.seq);
            } else if op.action.is_meido() && target == &op.source {
                tail.last_non_meido_seq = tail.last_non_meido_seq.max(op.seq);
            }
        }
    }

    fn note_snapshot_read(&mut self, source_texture: Option<&TextureRef>, seq: u64) {
        let Some(TextureRef::Snapshot(id)) = source_texture else {
            return;
        };
        let seqs = self.snapshot_reads.entry(*id).or_default();
        // 序号全程单调(复制/加工共用一个计数器),绝大多数是尾部追加。
        match seqs.last_mut() {
            Some((last, count)) if *last == seq => *count += 1,
            Some((last, _)) if *last < seq => seqs.push((seq, 1)),
            Some(_) => {
                let index = seqs.partition_point(|(value, _)| *value < seq);
                match seqs.get_mut(index) {
                    Some((value, count)) if *value == seq => *count += 1,
                    _ => seqs.insert(index, (seq, 1)),
                }
            }
            None => seqs.push((seq, 1)),
        }
    }

    fn forget_snapshot_read(&mut self, source_texture: Option<&TextureRef>, seq: u64) {
        let Some(TextureRef::Snapshot(id)) = source_texture else {
            return;
        };
        let Some(seqs) = self.snapshot_reads.get_mut(id) else {
            return;
        };
        let index = seqs.partition_point(|(value, _)| *value < seq);
        let Some((value, count)) = seqs.get_mut(index) else {
            return;
        };
        if *value != seq {
            return;
        }
        *count -= 1;
        if *count == 0 {
            seqs.remove(index);
        }
        if seqs.is_empty() {
            self.snapshot_reads.remove(id);
        }
    }

    /// 批量删除(retain/drain/整表回收)后重建索引。
    ///
    /// 这些路径本来就要 O(日志) 扫描,重建不改变量级;单条删除走
    /// `index_forget_*`,不触发全量重建。
    fn rebuild_log_indices(&mut self) {
        // 先把两份日志移出 `self`,避免「迭代日志 + 写索引」的借用冲突。
        let image_log = std::mem::take(&mut self.image_log);
        let copy_log = std::mem::take(&mut self.copy_log);
        self.snapshot_reads.clear();
        self.image_target_counts.clear();
        self.copy_dest_counts.clear();
        self.layer_tail.clear();
        for op in &image_log {
            if op.status == OpStatus::Executable {
                self.note_snapshot_read(op.source_texture.as_ref(), op.seq);
            }
            let target = op.target.as_ref().unwrap_or(&op.source);
            *self
                .image_target_counts
                .entry(target.clone())
                .or_insert(0) += 1;
            let tail = self.layer_tail.entry(target.clone()).or_default();
            if op.status != OpStatus::Executable || !op.action.is_meido() || target != &op.source {
                tail.last_non_meido_seq = op.seq;
            } else {
                tail.last_meido = Some((
                    op.seq,
                    op.set
                        .as_ref()
                        .and_then(EngineValue::as_int)
                        .map(|v| (v as u32) & 0x00FF_FFFF),
                ));
            }
        }
        for op in &copy_log {
            if op.status == OpStatus::Executable {
                self.note_snapshot_read(op.source_texture.as_ref(), op.seq);
            }
            *self.copy_dest_counts.entry(op.dest.clone()).or_insert(0) += 1;
        }
        self.image_log = image_log;
        self.copy_log = copy_log;
    }

    /// 图层当前基面的像素尺寸(与后端 `base_texture`/`layer_surface` 同口径)。
    ///
    /// 只用于判断过渡写矩形是否覆盖整面;无法确定时返回 `None`(不折叠)。
    fn layer_surface_size(&self, id: &LayerId) -> Option<SizeU32> {
        let layer = &self.nodes.get(id)?.layer;
        match &layer.texture {
            TextureRef::Asset(key) => self.asset_sizes.get(key).copied(),
            TextureRef::Snapshot(copy_id) => self.snapshot_display_size(*copy_id),
            TextureRef::Movie { asset, .. } => self.movie_metas.get(asset).map(|meta| SizeU32 {
                width: meta.width,
                height: meta.height,
            }),
            TextureRef::Offscreen(group) => self
                .nodes
                .get(group)
                .and_then(|node| node.layer.group_size())
                .or_else(|| Some(viewport_to_size(self.config.viewport))),
            TextureRef::SolidBlack1x1 => layer.image_size().or(Some(SizeU32 {
                width: 1,
                height: 1,
            })),
            TextureRef::None => None,
        }
    }

    /// 过渡是否**整面覆盖**目标、且目标不参与三源读取。
    ///
    /// 满足时旧目标像素不会再被任何像素读到,可像缩放族一样折叠;带落点但
    /// 只写求交矩形的过渡仍保留(矩形外读目标旧像素)。
    fn transition_covers_target(&self, op: &ImageOp) -> bool {
        let is_t2 = op.action == ImageAction::Other("transition2");
        let anchored_t1 = op.action == ImageAction::Other("transition")
            && (op.x.is_some() || op.y.is_some());
        if !is_t2 && !anchored_t1 {
            return false;
        }
        let target = op.target.as_ref().unwrap_or(&op.source);
        if target == &op.source
            || op.source2.as_ref() == Some(target)
            || op.source3.as_ref() == Some(target)
        {
            return false;
        }
        let Some(target_size) = self.layer_surface_size(target) else {
            return false;
        };
        if target_size.width == 0 || target_size.height == 0 {
            return false;
        }
        // `SIZE` 会改变后端的内容逻辑尺寸(源/目标表面被重采样),`image_log`
        // 里的资产/快照尺寸不再等于实际参与过渡的表面;此时保守不折叠。
        for old in &self.image_log {
            if old.action.is_scale() {
                let old_target = old.target.as_ref().unwrap_or(&old.source);
                if old_target == target || old_target == &op.source {
                    return false;
                }
            }
        }
        let Some(from_size) = self.layer_surface_size(&op.source) else {
            return false;
        };
        if from_size.width == 0 || from_size.height == 0 {
            return false;
        }
        let dx = op.x.map_or(0, |v| v.round() as i64);
        let dy = op.y.map_or(0, |v| v.round() as i64);
        let x_start = dx.max(0);
        let y_start = dy.max(0);
        let x_end = dx.saturating_add(i64::from(from_size.width));
        let y_end = dy.saturating_add(i64::from(from_size.height));
        x_start == 0
            && y_start == 0
            && x_end >= i64::from(target_size.width)
            && y_end >= i64::from(target_size.height)
    }

    /// 丢弃被新 `SIZE/SIZE2` 完全覆盖的旧缩放项(同源同目标)。
    ///
    /// 引擎的 `CGACT` 图像加工是**破坏性立即执行**(REA `0x42f809`:分配新缓冲 →
    /// 从层当前纹理读 → 写回层),缩放动画因此每帧真的重算一次。本内核不能在
    /// 命令时刻做像素工作(纹理在后端),只能把加工项逐帧重放;若不折叠,
    /// 立绘缩放/移动每帧追加一条 `SIZE` ⇒ `image_log` 线性增长 ⇒ `frame()`
    /// 为每条产出一个 pass ⇒ 渲染耗时随游玩时长线性上升(实测 passes
    /// 103→139、skip 累计到 336 的 resize 尖峰就是这条)。
    ///
    /// 只折叠 `SIZE/SIZE2`,因为后端对它们**只读源层**:
    /// `apply_image_op` 无区域时直接复用源纹理,有区域时 `scale_region` 从源
    /// 区域重建一整张目标纹理 —— 两种路径都不读目标旧像素。反过来
    /// `RECTPAINT`(RGB 填充保留目标 alpha)、`REVERSE/HORIZONTAL`(变换目标
    /// 自身)都以目标旧像素为输入,折叠会改变结果,故一律不折叠。
    ///
    /// 追加条件:`(源, 目标)` 相同、源 ≠ 目标(原地缩放会叠加)、且旧项之后
    /// 没有任何项把该目标当源读过(有 ⇒ 中间像素仍被引用)。
    fn supersede_image_op(&mut self, op: &ImageOp) {
        // 「纯写」动作:结果只由源(以及 `SET` 等参数)决定,不读目标旧像素。
        //
        // - 缩放族 `SIZE..SIZE5`、`HORIZONTAL/VERTICAL`(纯采样修饰);
        // - `TRANSITION`:两源按 `SET` 插值写 ID3(`es_Sprite.yst:7978`
        //   立绘换表情/眨眼每帧一条),同样不读 ID3 旧像素。
        //
        // 后两种此前没有折叠 ⇒ 转场/表情每帧追加一条 ⇒ `frame()` 每帧多出
        // 一个 pass,`render` 随游玩时长线性上涨(实测 680 层时
        // passes 128→139、render 30.8→40.8ms/帧,2026-10-26)。
        // 带落点 `X/Y` 的 `TRANSITION` 只覆盖目标层的求交矩形、矩形外读目标
        // 旧像素(REA `FUN_0043b518`),不是纯写;但求交矩形**覆盖整面**时
        // 旧像素不再被读到,等价于纯写。`TRANSITION2` 同理:遮罩/两源都
        // 不读目标时才可折叠。
        let anchored_transition = op.action == ImageAction::Other("transition")
            && (op.x.is_some() || op.y.is_some());
        let full_cover = self.transition_covers_target(op);
        let pure_write = op.action.is_scale()
            || matches!(
                op.action,
                ImageAction::Horizontal
                    | ImageAction::Vertical
                    | ImageAction::Other("mask_alpha")
            )
            || (op.action == ImageAction::Other("transition") && (!anchored_transition || full_cover))
            || (op.action == ImageAction::Other("transition2") && full_cover);
        if !pure_write {
            return;
        }
        // 缺省: 未指定 target 时目标就是源。
        let target = op.target.as_ref().unwrap_or(&op.source);
        // 缩放族源=目标时是原地重采样(会叠加),不能折叠。
        //
        // `TRANSITION` 例外:官方 `FUN_00442c60` 的混合是「读两源 → 写目标」,
        // **不读目标旧像素**,原地过渡(语料 `SPLBUFb601` 的
        // `TRANSITION=1 … ID=SPLBUF601 ID2=SPLBUFa601 ID3=SPLBUFb601`,
        // `SET` 逐帧 0→131 递增)每帧一条,折叠后只保留最后一条,像素与
        // 逐帧重算完全相同。旧实现被这条规则挡掉 ⇒ 立绘渐变期
        // passes 每帧 +1、render 3.7→63ms 一路爬升(2026-10-26 实测)。
        let is_transition_family = matches!(
            op.action,
            ImageAction::Other("transition" | "transition2")
        );
        if target == &op.source && !is_transition_family {
            return;
        }
        // 折叠键:**缩放族只按 `(动作族, 目标)`**,不比 `source`;过渡族按
        // `(动作, 源, 目标)`。
        //
        // 依据是官方语义:`CGACT` 把结果**覆盖写进目标层表面**
        // (`FUN_0042f809` 尾部 `*(iVar4+0x90) = local_68`),同一目标在一帧里
        // 被写多次时只有最后一次留下,与源是谁无关。
        //
        // 语料实测:`es_Sprite.yst` 立绘淡入结束时,同一帧里脚本先发
        // `SIZE2`(源 = 过渡临时层 `SPLBUFb601`)、再发 `SIZE2`(源 = 数据层
        // `SPLBUF601`)。两条都留着时,先前那条把 `SPL601` 的绘制修饰绑到
        // 已删除的 `SPLBUFb601` 上 ⇒ 屏幕 pass 报 `gfx.copy.source.gone`
        // ⇒ 整层消失一帧(归位闪,`H-SPRITE-PARITY` §5)。
        //
        // 过渡族仍比 `source`:同帧连发的数十条 `TRANSITION` 源相同、
        // `SET` 0→131 递增,只保留最后一条即等价(不进键的 `source2`/`SET`
        // 见下)。
        let is_scale = op.action.is_scale();
        let Some(pos) = self.image_log.iter().rposition(|old| {
            old.action == op.action
                && old.target.as_ref().unwrap_or(&old.source) == target
                && (is_scale || old.source == op.source)
        }) else {
            return;
        };
        let later_seq = self.image_log[pos].seq;
        // 「旧结果是否仍被读」:纯写动作不读目标旧像素,所以只有**后续
        // 其它项把该目标当源**时才算被读。这里必须排除「自身读自身」——
        // 原地 `TRANSITION`(`ID3` = 目标 = 它自己那一层)的
        // `source` 恰好等于 `target`,若不排除就永远判成「被读了」,
        // 折叠全部失效(实测立绘淡入期 passes 每帧 +1、render 至 105ms)。
        let read_later = self.image_log.iter().skip(pos + 1).any(|later| {
            let reads_target = &later.source == target
                || later.source2.as_ref() == Some(target)
                || later.source3.as_ref() == Some(target);
            if !reads_target {
                return false;
            }
            // 原地过渡(源=目标)自己读自己不算阻断。
            if is_transition_family && later.target.as_ref() == Some(target) {
                return false;
            }
            // 折叠项是过渡时,**同帧紧接着的缩放族**是它的消费者
            // (`es_Sprite.yst:7978` 的 `TRANSITION` 之后立刻
            // `GOSUB es.CGACT_SIZE`),读的正是最新结果,不构成
            // 「中间像素被引用」。旧实现把它当阻断 ⇒ 立绘淡入期
            // 单帧堆 29 条过渡 pass、render 涨到 105ms。
            if is_transition_family && later.action.is_scale() {
                return false;
            }
            true
        }) || self.copy_log.iter().any(|copy| {
            copy.seq > later_seq && matches!(&copy.source, CopySource::Layer(id) if id == target)
        });
        if read_later {
            return;
        }
        let removed = self.image_log.remove(pos);
        self.index_forget_image(&removed);
        self.baked_images.borrow_mut().remove(target);
    }

    /// 折叠被**整面填充**覆盖的旧图像项。
    ///
    /// `CGACT[RECTPAINT/2/3]` 不带区域 = 用纯色改写整个目标表面。`es_Button`
    /// 的文本框清理每帧/每条消息重发一次,旧实现全部保留 ⇒ `image_log`
    /// 持续增长 ⇒ `frame()` 每项产出一个 pass,渲染耗时随游玩时长线性上升
    /// (2026-10-26 β4 演出实测:passes 107→155、render 4.9→14.0ms/帧,
    /// 图层数与可见数都不变)。
    ///
    /// 安全性:整面填充把目标每个像素都覆盖掉,之前的写入不再影响最终像素;
    /// 但若中间有项把目标当**源**读过,那些中间像素仍被引用,只能删除读取
    /// 之后的项。区域填充(`X/Y/X2/Y2` 有值)不折叠。
    fn supersede_full_paint(&mut self, op: &ImageOp) {
        if !matches!(
            op.action,
            ImageAction::RectPaint | ImageAction::RectPaint2 | ImageAction::RectPaint3
        ) {
            return;
        }
        if op.x.is_some() || op.y.is_some() || op.x2.is_some() || op.y2.is_some() {
            return;
        }
        // 良性:未给 target 时加工原地进行(source 即目标)。
        let target = op.target.as_ref().unwrap_or(&op.source);
        // 只有 `RECTPAINT3`(ARGB 全量)才覆盖目标全部旧像素,可以安全删除
        // 更早的写项。`RECTPAINT` 只写 RGB、`RECTPAINT2` 只写 alpha(存档
        // 缩略图用它把 alpha 置 255、保留画面 RGB),旧项的另一个通道仍然
        // 参与最终像素,不能折叠。
        //
        // β4 演出1 的消息层每帧重发 `RECTPAINT3 SET=0`,旧实现保留 275 条
        // 历史 `MERGE2` ⇒ 每帧整链重烘(2026-11-02 真机 optrace)。
        // 只保留「在本次填充之前被后续项当源读过」的中间项。
        let repeated_full_paint = matches!(op.action, ImageAction::RectPaint3)
            && self.image_log.iter().any(|old| {
                old.action == op.action
                    && old.source == op.source
                    && old.target == op.target
                    && old.set == op.set
                    && old.set2 == op.set2
                    && old.set_str == op.set_str
                    && old.sx == op.sx
                    && old.sy == op.sy
            });
        if repeated_full_paint {
            let paint_seq = op.seq;
            let mut read_seqs: Vec<u64> = self
                .image_log
                .iter()
                .filter(|old| &old.source == target)
                .map(|old| old.seq)
                .chain(
                    self.copy_log
                        .iter()
                        .filter(
                            |copy| matches!(&copy.source, CopySource::Layer(id) if id == target),
                        )
                        .map(|copy| copy.seq),
                )
                .collect();
            read_seqs.sort_unstable();
            let mut dropped = 0usize;
            self.image_log.retain(|old| {
                // 缺省: 未指定 target 时目标就是源。
                let old_target = old.target.as_ref().unwrap_or(&old.source);
                if old_target != target || old.seq >= paint_seq {
                    return true;
                }
                // `(old.seq, paint_seq)` 内还有读取者 ⇒ 中间像素仍被引用。
                let after = read_seqs.partition_point(|seq| *seq <= old.seq);
                if read_seqs.get(after).is_some_and(|seq| *seq < paint_seq) {
                    true
                } else {
                    dropped += 1;
                    false
                }
            });
            if dropped > 0 {
                self.image_log_dropped += dropped as u64;
                self.rebuild_log_indices();
            }
        }
        let same = |old: &ImageOp| {
            old.action == op.action
                && old.source == op.source
                && old.target == op.target
                && old.set == op.set
                && old.set2 == op.set2
                && old.set_str == op.set_str
                && old.sx == op.sx
                && old.sy == op.sy
        };
        // 目标被当作源读取的最后位置:读取之后才产生的填充不可能影响它。
        let last_read = self
            .image_log
            .iter()
            .filter(|old| &old.source == target)
            .map(|old| old.seq)
            .chain(
                self.copy_log
                    .iter()
                    .filter(|copy| matches!(&copy.source, CopySource::Layer(id) if id == target))
                    .map(|copy| copy.seq),
            )
            .max();
        let before = self.image_log.len();
        match last_read {
            // 只保留“最后一次读取之前的最新一次同参填充”;读取看到的状态
            // 不变,更早的重复填充对该读取没有贡献。
            Some(cutoff) => {
                let keep = self
                    .image_log
                    .iter()
                    .filter(|old| same(old) && old.seq <= cutoff)
                    .map(|old| old.seq)
                    .max();
                let keep_seq = keep;
                self.image_log.retain(|old| {
                    if !same(old) {
                        return true;
                    }
                    match keep_seq {
                        Some(seq) => old.seq == seq,
                        None => false,
                    }
                });
            }
            None => self.image_log.retain(|old| !same(old)),
        }
        if self.image_log.len() != before {
            self.rebuild_log_indices();
        }
        self.baked_images.borrow_mut().remove(target);
    }

    fn arg_slot_missing(&mut self, command: &str, slot: u8) {
        self.push_diag(
            command,
            error::unimplemented(
                error::code::ARG_MISSING,
                format!("槽 {slot} 不在 `{command}` 的 ysc 参数表内"),
            ),
        );
    }

    fn arg_type(&mut self, command: &str, name: &str, expected: &str, value: &Value) {
        self.push_diag(
            command,
            error::recoverable(
                error::code::ARG_TYPE,
                format!("参数 `{name}` 期望 {expected},实际 {}", value.type_name()),
            ),
        );
    }
}

// ---------------------------------------------------------------- 参数应用

fn viewport_to_size(v: Viewport) -> SizeU32 {
    SizeU32 {
        width: v.width,
        height: v.height,
    }
}

/// 引擎颜色 clamp:带符号,负值 → 0,超过 0xFFFFFF → 0xFFFFFF
/// (REA FONT 处理体 `0x444620..0x44464a` 的 `SBB/JL/XOR` 与
/// `MOV EAX,0xFFFFFF` 分支;`FONT[COLOR2=-1]` 因此落到纯黑)。
fn clamp_color(n: i64) -> u32 {
    n.clamp(0, 0x00FF_FFFF) as u32
}

fn int_arg(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        Value::Float(f) if f.fract() == 0.0 && f.is_finite() => Some(*f as i64),
        _ => None,
    }
}

/// 位置登记(免构造 `DiagAt`:已登记的 `(script, pc, cmd)` 零分配 no-op)。
fn note_at(existing: &mut error::FrameDiag, script: &str, pc: u32, cmd: &str) {
    if existing
        .at
        .iter()
        .any(|a| a.pc == pc && a.script == script && a.cmd.as_deref() == Some(cmd))
    {
        return;
    }
    existing.push_at(&error::DiagAt {
        script: script.to_string(),
        pc,
        cmd: Some(cmd.to_string()),
    });
}

/// 官方 `CGINFO` 处理体 `0x43d758..0x43dddf` 的字段检查顺序。
///
/// 每个字段是 `movzx ecx, byte [0x684160+idx]; test; je next`,第一个
/// 置位的字段跳到公共 `0x43dde6` 写 LET 后返回 ⇒ **槽号小的先回答**,
/// 但**不是**按声明序(例如 `T/TA` 在 `X/Y` 之前)。`MFILE` 未在该链
/// 出现,放在末尾仅保留既有单字段查询能力。
const CGINFO_FLAG_ORDER: &[&str] = &[
    "EXIST", "E", "A", "T", "TID", "TA", "X", "Y", "Z", "MODE", "SX", "SY", "FX", "FY", "FBX",
    "FBY", "FEX", "FEY", "FEZ", "TEX", "ONMOUSE", "ONMOUSE2", "ONMOUSE3", "COLOR", "TRIM", "LINT",
    "LINT2", "MFILE",
];

/// INFO 查询必须只置位一个字段;多字段写回顺序未取证。
fn single_flag<'a>(
    flags: &BTreeMap<&'a str, i64>,
    command: &str,
) -> Result<Option<(&'a str, i64)>, Diag> {
    if flags.len() > 1 {
        return Err(error::unimplemented(
            error::code::INFO_MULTI,
            format!(
                "{command} 同时置位 {} 个查询字段;多字段 LET 写回顺序未取证",
                flags.len()
            ),
        ));
    }
    Ok(flags.iter().next().map(|(k, v)| (*k, *v)))
}

fn arg_type_diag(command: &str, name: &str, expected: &str) -> Diag {
    error::recoverable(
        error::code::ARG_TYPE,
        format!("{command}[{name}] 期望 {expected}"),
    )
}

fn flag_value(v: &Value) -> bool {
    match v {
        Value::Int(i) => *i != 0,
        Value::Float(f) => *f != 0.0,
        Value::Str(b) => !b.is_empty(),
    }
}

fn find_value(params: &[(std::rc::Rc<str>, EngineValue, bool)], name: &str) -> Option<EngineValue> {
    params
        .iter()
        .find(|(n, _, _)| &**n == name)
        .map(|(_, v, _)| v.clone())
}

fn find_int(params: &[(std::rc::Rc<str>, EngineValue, bool)], name: &str) -> Option<i64> {
    find_value(params, name).and_then(|v| v.as_int())
}

/// 取浮点参数(整数原值也接受)。
///
/// `CGACT[SIZE/SIZE2]` 的 `SX/SY` 是缩放后的尺寸,实测带小数
/// (`SY=825.5`);`find_int` 的 `fract()==0` 守卫会把它们判成「未给」。
fn find_f64(params: &[(std::rc::Rc<str>, EngineValue, bool)], name: &str) -> Option<f64> {
    find_value(params, name).and_then(|v| v.as_f64())
}

/// `YMV` 帧号钳位(官方 `0x45934c`:`<0 → 0`、`>= 帧数 → 帧数-1`)。
///
/// 帧数为 0 理论上不会出现(容器校验拒绝 0 帧),这里按 0 兜底。
fn clamp_frame(frame: i64, frames: u32) -> u32 {
    if frames == 0 {
        return 0;
    }
    let max = i64::from(frames - 1);
    frame.clamp(0, max) as u32
}

/// 资产 key 的稳定显示形式(可打印 ASCII 原样,其余 `\xNN`)。
fn display_key(key: &[u8]) -> String {
    LayerId::new(key.to_vec()).display()
}

/// 取**像素坐标**参数:接受整数与浮点(浮点四舍五入成整数像素)。
///
/// 与 [`find_int`] 的区别:后者要求 `fract()==0`,会把
/// `CGACT[… Y2=824.5]` 这类真实参数判成「未给」,进而让区域只剩 3 个字段
/// 并触发 `gfx.imageop.region.partial`(sprite 整条 SIZE 被跳过)。

/// 取字符串参数的**借用**(热路径不 clone)。
///
/// 旧签名返回 `Vec<u8>`(`as_bytes().to_vec()`),`CG` 每条命令都要为
/// `FILE`/`MID` 各复制一次;调用方都是即时读取,借用足够。
fn find_str<'a>(
    params: &'a [(std::rc::Rc<str>, EngineValue, bool)],
    name: &str,
) -> Option<&'a [u8]> {
    params
        .iter()
        .find(|(n, _, _)| &**n == name)
        .and_then(|(_, v, _)| match v {
            EngineValue::Str(b) => Some(b.as_slice()),
            _ => None,
        })
}

fn flag(params: &[(std::rc::Rc<str>, EngineValue, bool)], name: &str) -> bool {
    find_value(params, name).is_some_and(|v| match v {
        EngineValue::Int(i) => i != 0,
        EngineValue::Float(f) => f != 0.0,
        EngineValue::Str(b) => !b.is_empty(),
    })
}

fn take_file(
    params: &[(std::rc::Rc<str>, EngineValue, bool)],
    diags: &mut Vec<Diag>,
) -> Option<TextureRef> {
    for (name, value, _offset) in params {
        if &**name != "FILE" {
            continue;
        }
        return match value {
            EngineValue::Str(b) if b.is_empty() => Some(TextureRef::SolidBlack1x1),
            EngineValue::Str(b) => Some(TextureRef::Asset(b.clone())),
            _ => {
                diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `FILE` 期望字符串",
                ));
                None
            }
        };
    }
    None
}

fn mark_param_unimplemented(layer: &mut Layer, reason: &'static str) {
    if matches!(layer.param_status, LayerStatus::Executable) {
        layer.param_status = LayerStatus::Unimplemented(reason);
        layer.refresh_status();
    }
}

fn copy_attributes(src: &Layer, dst: &mut Layer) {
    dst.alpha = src.alpha;
    dst.blend = src.blend;
    dst.visible = src.visible;
    dst.z = src.z;
    // 官方 `CGACT` 的 COPY 分支把 `[+0x86]` 从源层复制给目标层
    // (分派 `0x42f809` 的 0x08 块)。
    dst.alpha_aware = src.alpha_aware;
    dst.transform = src.transform.clone();
    dst.parts = src.parts.clone();
    dst.mask = src.mask.clone();
    dst.transition = src.transition.clone();
    dst.clip = src.clip;
    dst.extra = src.extra.clone();
    dst.texture_status = src.texture_status;
    dst.param_status = src.param_status;
    dst.refresh_status();
}

/// 快照显示矩形 = `COPY/COPY2` 区域(含端点)的尺寸与原点。
///
/// - `Full` → 源整幅,原点 `None`;
/// - `Partial` → `resolve` 后夹到源表面内,原点 = `(x0,y0)`;0×0 源保持
///   0×0(官方层矩形不报错),只有无法换算时才返回 `None`。
///
/// `COPY` 命令时刻源资产头可能尚未注入(见 [`GfxState::set_asset_size`]):
/// 此时只保存区域,等资产尺寸晚到后用本函数回填。
fn snapshot_region_display(
    size: SizeU32,
    region: CopyRegion,
) -> Option<(SizeU32, Option<(i64, i64)>)> {
    if matches!(region, CopyRegion::Full) {
        return Some((size, None));
    }
    if size.width == 0 || size.height == 0 {
        // 0×0 源(资产装载失败时 VM 回填):官方层矩形保持 0,不是“无尺寸”。
        return Some((
            SizeU32 {
                width: 0,
                height: 0,
            },
            None,
        ));
    }
    let max_x = i64::from(size.width - 1);
    let max_y = i64::from(size.height - 1);
    let (x0, y0, x1, y1) = region.resolve(size.width, size.height);
    let x0 = x0.clamp(0, max_x);
    let y0 = y0.clamp(0, max_y);
    let x1 = x1.clamp(x0, max_x);
    let y1 = y1.clamp(y0, max_y);
    let width = u32::try_from(x1 - x0 + 1).ok()?;
    let height = u32::try_from(y1 - y0 + 1).ok()?;
    (width > 0 && height > 0).then_some((SizeU32 { width, height }, Some((x0, y0))))
}

/// 整层 `RECTPAINT`/`2`/`3` 之后的均匀表面颜色(RGBA)。
///
/// EVID-J-02..04:`RECTPAINT` 写 RGB 并强制 alpha=255;`RECTPAINT2` 只写
/// alpha;`RECTPAINT3` 写整个 `0xAARRGGBB`。`current` 是原表面色,供
/// `RECTPAINT2` 保留 RGB。
fn rect_paint_fill(
    action: &ImageAction,
    set: Option<i64>,
    current: Option<[u8; 4]>,
) -> Option<[u8; 4]> {
    let set = set? as u32;
    Some(match action {
        ImageAction::RectPaint => [
            ((set >> 16) & 0xFF) as u8,
            ((set >> 8) & 0xFF) as u8,
            (set & 0xFF) as u8,
            255,
        ],
        ImageAction::RectPaint2 => {
            let rgb = current.unwrap_or([0, 0, 0, 255]);
            [rgb[0], rgb[1], rgb[2], (set & 0xFF) as u8]
        }
        ImageAction::RectPaint3 => [
            ((set >> 16) & 0xFF) as u8,
            ((set >> 8) & 0xFF) as u8,
            (set & 0xFF) as u8,
            ((set >> 24) & 0xFF) as u8,
        ],
        _ => return None,
    })
}

/// RECTPAINT/2/3 的可执行前置条件(EVID-J-02..05 / EVID-T-11)。
///
/// 只放行已取证的组合:原地加工、SET 为整数、无 SET2/SETSTR/SX/SY、
/// 区域要么全省略(整张纹理)要么四个坐标齐全、基图为 Asset / 1×1 黑图 /
/// 可执行 COPY 产生的快照(后端的快照表面)。ID2、部分区域、组目标等
/// 没有像素级证据的组合返回具体 reason,保持挂账。
#[allow(clippy::too_many_arguments)]
fn rect_paint_precheck(
    node: Option<&Node>,
    set: &Option<EngineValue>,
    set2: &Option<EngineValue>,
    set_str: &Option<Vec<u8>>,
    sx: Option<f64>,
    sy: Option<f64>,
    x: Option<f64>,
    y: Option<f64>,
    x2: Option<f64>,
    y2: Option<f64>,
) -> Result<(), &'static str> {
    if set.as_ref().and_then(EngineValue::as_int).is_none() {
        return Err("gfx.imageop.set.missing");
    }
    if set2.is_some() {
        return Err("gfx.imageop.set2.unsupported");
    }
    if set_str.is_some() {
        return Err("gfx.imageop.setstr.unsupported");
    }
    if sx.is_some() || sy.is_some() {
        return Err("gfx.imageop.sx.unsupported");
    }
    let region_fields = [x.is_some(), y.is_some(), x2.is_some(), y2.is_some()]
        .into_iter()
        .filter(|present| *present)
        .count();
    if region_fields != 0 && region_fields != 4 {
        return Err("gfx.imageop.region.partial");
    }
    if let (Some(x), Some(y), Some(x2), Some(y2)) = (x, y, x2, y2) {
        if x2 < x || y2 < y {
            return Err("gfx.imageop.region.invalid");
        }
    }
    let node = node.ok_or("gfx.imageop.target.unsupported")?;
    match &node.layer.texture {
        // 影片帧与资源图同型:后端按 `(资产, 帧)` 物化后作为可加工基面。
        TextureRef::Asset(_)
        | TextureRef::SolidBlack1x1
        | TextureRef::Snapshot(_)
        | TextureRef::Movie { .. } => {}
        TextureRef::Offscreen(_) => return Err("gfx.imageop.target.group"),
        TextureRef::None => return Err("gfx.imageop.texture.none"),
    }
    // 先前的未实现加工/复制已经让基图不可信;不在其上叠加填充。
    if node.layer.texture_status != LayerStatus::Executable {
        return Err("gfx.imageop.target.unsupported");
    }
    Ok(())
}

/// 真实 ysc 表(0.495 ERIS)的全部图像动作参数。
///
/// 表内容 = `ysc.ybn` 里 `CGACT` 的参数声明(`RASTER/RASTER2/RASTER3`,
/// **没有 `RASTER1`**)。引擎按**声明下标**取参数(`[0x684160+下标]`),
/// 所以不存在的名字在官方引擎里也取不到值 —— 旧表里的 `RASTER1` 是
/// 凭手册臆测加的,已删(DIV-GFX-039)。
static IMAGE_ACTIONS: &[(&str, ImageAction)] = &[
    ("RECTPAINT", ImageAction::RectPaint),
    ("RECTPAINT2", ImageAction::RectPaint2),
    ("RECTPAINT3", ImageAction::RectPaint3),
    ("TEXT", ImageAction::Text),
    ("SIZE", ImageAction::SizeNearest),
    ("SIZE2", ImageAction::SizeBilinear),
    ("SIZE3", ImageAction::Other("size3")),
    ("SIZE4", ImageAction::Other("size4")),
    ("SIZE5", ImageAction::Other("size5")),
    ("ROTATION", ImageAction::Rotation),
    ("ROTATION2", ImageAction::Other("rotation2")),
    ("RESIZE", ImageAction::Resize),
    ("TRIM", ImageAction::Trim),
    ("MERGE", ImageAction::Merge),
    ("MERGE2", ImageAction::Merge2),
    ("TRANSITION", ImageAction::Other("transition")),
    ("TRANSITION2", ImageAction::Other("transition2")),
    ("XOR", ImageAction::Other("xor")),
    ("AND", ImageAction::Other("and")),
    ("SAIDO", ImageAction::Other("saido")),
    ("MEIDO", ImageAction::Other("meido")),
    ("SEPIA", ImageAction::Other("sepia")),
    ("AKARUSA", ImageAction::Other("akarusa")),
    ("MONO", ImageAction::Other("mono")),
    ("VERTICAL", ImageAction::Vertical),
    ("HORIZONTAL", ImageAction::Horizontal),
    ("MOSAIC", ImageAction::Other("mosaic")),
    ("BLUR", ImageAction::Other("blur")),
    ("BLUR2", ImageAction::Other("blur2")),
    ("BLUR3", ImageAction::Other("blur3")),
    ("BLUR4", ImageAction::Other("blur4")),
    ("BLUR5", ImageAction::Other("blur5")),
    ("BLUR6", ImageAction::Other("blur6")),
    ("DIFFUSION", ImageAction::Other("diffusion")),
    ("REVERSE", ImageAction::Reverse),
    ("WHIRLPOOL", ImageAction::Other("whirlpool")),
    ("RASTER", ImageAction::Other("raster")),
    ("RASTER2", ImageAction::Other("raster2")),
    ("RASTER3", ImageAction::Other("raster3")),
];

fn value_truthy(v: &EngineValue) -> bool {
    match v {
        EngineValue::Int(i) => *i != 0,
        EngineValue::Float(f) => *f != 0.0,
        EngineValue::Str(b) => !b.is_empty(),
    }
}

/// 一次扫描得到“被置位的参数名”,避免每个动作重复全表查找。
fn active_params(params: &[(std::rc::Rc<str>, EngineValue, bool)]) -> BTreeSet<&str> {
    params
        .iter()
        .filter(|(_, v, _)| value_truthy(v))
        .map(|(n, _, _)| &**n)
        .collect()
}

fn count_image_actions(params: &[(std::rc::Rc<str>, EngineValue, bool)]) -> usize {
    let active = active_params(params);
    IMAGE_ACTIONS
        .iter()
        .filter(|(candidate, _)| active.contains(candidate))
        .count()
}

fn first_image_action(
    params: &[(std::rc::Rc<str>, EngineValue, bool)],
) -> Option<(&'static str, ImageAction)> {
    let active = active_params(params);
    // 参数顺序即编译器窗口顺序;取第一个出现的动作。
    for (name, _, _) in params {
        if !active.contains(&**name) {
            continue;
        }
        for (candidate, action) in IMAGE_ACTIONS {
            if name.as_ref() == *candidate {
                return Some((candidate, action.clone()));
            }
        }
    }
    None
}

/// 仿射/滤镜参数名 → 引擎字段(见 [`crate::layer::Affine`] 的绑定表)。
///
/// 返回 `None` 表示该名字没有对应字段 —— 调用方据此报诊断,而不是
/// 悄悄写进别的槽位(加参数时忘改分支会立刻暴露)。
fn affine_slot<'a>(a: &'a mut crate::layer::Affine, name: &str) -> Option<&'a mut f64> {
    Some(match name {
        "FBX" => &mut a.bx,
        "FBY" => &mut a.by,
        "FCX" => &mut a.cx,
        "FCY" => &mut a.cy,
        "FEX" => &mut a.ex,
        "FEY" => &mut a.ey,
        "FEZ" => &mut a.ez,
        "FRX" => &mut a.rx,
        "FRY" => &mut a.ry,
        "FRZ" => &mut a.rz,
        _ => return None,
    })
}

// ------------------------------------------------------------------ 屏幕契约哈希
//
// 主窗口截图(`COPY2 ID=:/W0/`)的命令时刻画面是否等于上一呈现帧,由这份
// 指纹判定。只哈希后端实际消费的字段(绘制/复制/文本);`Layer::extra`
// 等非视觉留档不参与,避免无意义失效。

fn hash_texture(h: &mut impl Hasher, texture: &TextureRef) {
    match texture {
        TextureRef::Asset(key) => {
            0u8.hash(h);
            key.hash(h);
        }
        TextureRef::SolidBlack1x1 => 1u8.hash(h),
        TextureRef::Offscreen(id) => {
            2u8.hash(h);
            id.hash(h);
        }
        TextureRef::Snapshot(id) => {
            3u8.hash(h);
            id.hash(h);
        }
        // 影片帧:资产 + 帧号都参与(换帧即换画面,必须让屏幕契约失效)。
        TextureRef::Movie { asset, frame } => {
            5u8.hash(h);
            asset.hash(h);
            frame.hash(h);
        }
        TextureRef::None => 4u8.hash(h),
    }
}

fn hash_size(h: &mut impl Hasher, size: Option<SizeU32>) {
    match size {
        Some(size) => {
            1u8.hash(h);
            size.width.hash(h);
            size.height.hash(h);
        }
        None => 0u8.hash(h),
    }
}

fn hash_layer_status(h: &mut impl Hasher, status: LayerStatus) {
    match status {
        LayerStatus::Executable => 0u8.hash(h),
        LayerStatus::Unimplemented(reason) => {
            1u8.hash(h);
            reason.hash(h);
        }
    }
}

fn hash_op_status(h: &mut impl Hasher, status: OpStatus) {
    match status {
        OpStatus::Executable => 0u8.hash(h),
        OpStatus::Unimplemented(reason) => {
            1u8.hash(h);
            reason.hash(h);
        }
    }
}

fn hash_engine_value(h: &mut impl Hasher, value: &EngineValue) {
    match value {
        EngineValue::Int(v) => {
            0u8.hash(h);
            v.hash(h);
        }
        EngineValue::Float(v) => {
            1u8.hash(h);
            v.to_bits().hash(h);
        }
        EngineValue::Str(bytes) => {
            2u8.hash(h);
            bytes.hash(h);
        }
    }
}

fn hash_rect(h: &mut impl Hasher, rect: Option<crate::layer::RectI>) {
    match rect {
        Some(rect) => {
            1u8.hash(h);
            rect.x.hash(h);
            rect.y.hash(h);
            rect.width.hash(h);
            rect.height.hash(h);
        }
        None => 0u8.hash(h),
    }
}

fn hash_layer(h: &mut impl Hasher, layer: &Layer) {
    layer.id.hash(h);
    layer.seq.hash(h);
    layer.z.hash(h);
    layer.alpha.hash(h);
    layer.blend.hash(h);
    layer.visible.hash(h);
    match &layer.kind {
        LayerKind::Image { size } => {
            0u8.hash(h);
            hash_size(h, *size);
        }
        LayerKind::Group { size } => {
            1u8.hash(h);
            hash_size(h, *size);
        }
    }
    hash_texture(h, &layer.texture);
    match layer.fill {
        Some(px) => {
            1u8.hash(h);
            px.hash(h);
        }
        None => 0u8.hash(h),
    }
    layer.parts.len().hash(h);
    for part in &layer.parts {
        hash_texture(h, &part.texture);
        part.raw.hash(h);
    }
    layer.transform.x.to_bits().hash(h);
    layer.transform.y.to_bits().hash(h);
    let affine = &layer.transform.affine;
    affine.bx.to_bits().hash(h);
    affine.by.to_bits().hash(h);
    affine.cx.to_bits().hash(h);
    affine.cy.to_bits().hash(h);
    affine.rx.to_bits().hash(h);
    affine.ry.to_bits().hash(h);
    affine.rz.to_bits().hash(h);
    affine.ex.to_bits().hash(h);
    affine.ey.to_bits().hash(h);
    affine.ez.to_bits().hash(h);
    affine.sd.hash(h);
    affine.md.hash(h);
    affine.qu.hash(h);
    affine.flags.hash(h);
    match &layer.mask {
        Some(id) => {
            1u8.hash(h);
            id.hash(h);
        }
        None => 0u8.hash(h),
    }
    match &layer.transition {
        Some(transition) => {
            1u8.hash(h);
            transition.t.hash(h);
            transition.ta.hash(h);
            transition.tid.hash(h);
            transition.tid_raw.hash(h);
        }
        None => 0u8.hash(h),
    }
    hash_rect(h, layer.clip);
    layer.tex.hash(h);
    layer.alpha_aware.hash(h);
    hash_layer_status(h, layer.status);
}

fn hash_text_draw(h: &mut impl Hasher, draw: &crate::text::TextDraw) {
    draw.target.hash(h);
    draw.bytes.hash(h);
    draw.x.hash(h);
    draw.y.hash(h);
    draw.style.hash(h);
    draw.set.hash(h);
    draw.bno.hash(h);
    draw.image.hash(h);
}

fn hash_text_layout(h: &mut impl Hasher, layout: &crate::text::TextLayoutFrame) {
    layout.target.hash(h);
    layout.origin.hash(h);
    layout.style.hash(h);
    layout.glyphs.len().hash(h);
    for glyph in &layout.glyphs {
        glyph.bytes.hash(h);
        glyph.codec.hash(h);
        glyph.full.hash(h);
        glyph.x.hash(h);
        glyph.y.hash(h);
        glyph.width.hash(h);
        glyph.height.hash(h);
        glyph.style.hash(h);
        glyph.draw_mode.hash(h);
        glyph.bno.hash(h);
    }
    layout.line_height.hash(h);
    layout.chars.hash(h);
}

/// VM 已提交字形 → gfx 字形。
fn text_glyph_from_draw(draw: &yu_rt::text::TextGlyphDraw) -> TextGlyph {
    let mut bytes = smallvec::SmallVec::new();
    bytes.extend_from_slice(&draw.bytes);
    TextGlyph {
        bytes,
        codec: draw.codec,
        full: draw.full,
        x: draw.x,
        y: draw.y,
        width: draw.width,
        height: draw.height,
        style: TextGlyphStyle {
            fg: draw.style.fg,
            bg: draw.style.bg,
            antialias: draw.style.antialias,
            gradation: draw.style.gradation,
            bold: draw.style.bold,
        },
        draw_mode: draw.draw_mode,
        bno: draw.bno,
    }
}

fn hash_op(h: &mut impl Hasher, op: &Op) {
    match op {
        Op::Layer(layer) => {
            0u8.hash(h);
            hash_layer(h, layer);
        }
        Op::Group(group) => {
            1u8.hash(h);
            hash_layer(h, &group.layer);
            group.offscreen.hash(h);
        }
        Op::Transition(transition) => {
            2u8.hash(h);
            hash_layer(h, &transition.layer);
            hash_texture(h, &transition.from);
            match &transition.to {
                Some(texture) => {
                    1u8.hash(h);
                    hash_texture(h, texture);
                }
                None => 0u8.hash(h),
            }
            transition.fade.to_bits().hash(h);
            transition.t.hash(h);
            transition.ta.hash(h);
            transition.tid.hash(h);
            transition.from_layer.hash(h);
            transition.to_layer.hash(h);
        }
        Op::Mask(mask) => {
            3u8.hash(h);
            hash_layer(h, &mask.layer);
            mask.mask.hash(h);
        }
        Op::Copy(copy) => {
            4u8.hash(h);
            hash_copy_op(h, copy);
        }
        Op::Image(image) => {
            5u8.hash(h);
            hash_image_op(h, image);
        }
    }
}

fn hash_copy_op(h: &mut impl Hasher, copy: &CopyOp) {
    copy.seq.hash(h);
    copy.id.hash(h);
    copy.kind.name().hash(h);
    copy.blank_if_source_missing.hash(h);
    match &copy.source {
        CopySource::Layer(id) => {
            0u8.hash(h);
            id.hash(h);
        }
        CopySource::Group(id) => {
            1u8.hash(h);
            id.hash(h);
        }
        CopySource::Screen(id) => {
            2u8.hash(h);
            id.hash(h);
        }
    }
    match &copy.source_texture {
        Some(texture) => {
            1u8.hash(h);
            hash_texture(h, texture);
        }
        None => 0u8.hash(h),
    }
    copy.texts.len().hash(h);
    for draw in &copy.texts {
        hash_text_draw(h, draw);
    }
    copy.dest.hash(h);
    match copy.region {
        CopyRegion::Full => 0u8.hash(h),
        CopyRegion::Partial { x, y, x2, y2 } => {
            1u8.hash(h);
            x.hash(h);
            y.hash(h);
            x2.hash(h);
            y2.hash(h);
        }
    }
    hash_op_status(h, copy.status);
}

fn hash_image_op(h: &mut impl Hasher, image: &ImageOp) {
    image.seq.hash(h);
    image.source.hash(h);
    image.source2.hash(h);
    image.target.hash(h);
    match &image.source_texture {
        Some(texture) => {
            1u8.hash(h);
            hash_texture(h, texture);
        }
        None => 0u8.hash(h),
    }
    image.action.name().hash(h);
    match &image.set {
        Some(value) => {
            1u8.hash(h);
            hash_engine_value(h, value);
        }
        None => 0u8.hash(h),
    }
    match &image.set2 {
        Some(value) => {
            1u8.hash(h);
            hash_engine_value(h, value);
        }
        None => 0u8.hash(h),
    }
    image.set_str.hash(h);
    image.sx.map(f64::to_bits).hash(h);
    image.sy.map(f64::to_bits).hash(h);
    image.x.map(f64::to_bits).hash(h);
    image.y.map(f64::to_bits).hash(h);
    image.x2.map(f64::to_bits).hash(h);
    image.y2.map(f64::to_bits).hash(h);
    image.region_from_fixed.hash(h);
    image.alpha_aware.hash(h);
    image.source_alpha.hash(h);
    image.target_alpha.hash(h);
    hash_op_status(h, image.status);
}

fn hash_pass(h: &mut impl Hasher, pass: &Pass) {
    match &pass.target {
        PassTarget::Screen => 0u8.hash(h),
        PassTarget::Offscreen(id) => {
            1u8.hash(h);
            id.hash(h);
        }
        PassTarget::Texture(id) => {
            2u8.hash(h);
            id.hash(h);
        }
    }
    match &pass.clear {
        Some(clear) => {
            1u8.hash(h);
            clear.rgba.hash(h);
        }
        None => 0u8.hash(h),
    }
    pass.ops.len().hash(h);
    for op in &pass.ops {
        hash_op(h, op);
    }
}

/// 应用 `CG` 属性参数。返回诊断(不直接写 self,避免借用冲突)。
///
/// `copy_rect` 是 COPY/COPY2 目标矩形的权威当前值:
/// - `Some(Some(size))` = 区域矩形已知(单轴 `SX/SY` 的缺省轴取它);
/// - `Some(None)` = 该层有 COPY 矩形但当前解析不出(源 0×0/资产未注入),
///   缺省轴不得回落到 COPY 前的旧 `Image.size`;
/// - `None` = 没有 COPY 矩形,按 `Image.size`/构造默认。
fn apply_layer_params(
    layer: &mut Layer,
    params: &[(std::rc::Rc<str>, EngineValue, bool)],
    is_group: bool,
    copy_rect: Option<Option<SizeU32>>,
) -> Vec<Diag> {
    let mut diags = Vec::new();
    // 每次属性更新都从“本组参数”重新判定;纹理级状态保留(CGACT 之后仍有效)。
    layer.param_status = LayerStatus::Executable;
    let mut sx: Option<i64> = None;
    let mut sy: Option<i64> = None;
    // 本命令是否给出仿射/滤镜参数(诊断只在参数出现时发,避免无参更新刷屏)。
    let mut affine_touched = false;
    // 主窗口/滤镜字段只在「首次由默认变非默认」时留诊断,避免每帧
    // `CG[FRZ=…]` 刷屏。
    let effect_fields_before = layer.transform.affine.has_unimplemented_effect_fields();
    for (name, value, offset) in params {
        // `offset` = 「相对当前值」而不是赋值。窗口高字节的官方编码
        // (0.495 编译产物实测):`0` = 赋值、`1` = `+=`、`2` = `-=`;
        // `-=` 在 VM 里已把值取负(`compose_window_arg`),所以消费侧
        // 一律按 `当前值 + v` 处理 —— 与引擎算子表 `0x42bd3c` 的
        // `op1 = old+new` / `op2 = old−new` 同式。
        //
        // 按赋值处理会出错:`es_Sprite.yst:8173` 每帧先由 `es.CGACT_SIZE`
        // 写入绝对位置 `CG[ID=$dst X=@LEFT_X]`,随后用
        // `CG[ID=$L1 X+=(@es.GSX/2)-(@WSX/2)]` 补偿旋转画布,赋值语义会
        // 把位置清成补偿值本身;`es_SaveLoad.yst:623` 的 `A-=8` 若当加法
        // 会把 256 一路加到 512(2026-10-27 实测:读档幕布淡不掉)。
        match &**name {
            "FILE" | "ID" | "IDNO" => {}
            "E" => match value.as_int() {
                Some(n) => layer.visible = n != 0,
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `E` 期望整数",
                )),
            },
            "A" => match value.as_int() {
                Some(n) => {
                    let next = if *offset {
                        i64::from(layer.alpha).saturating_add(n)
                    } else {
                        n
                    };
                    match i16::try_from(next) {
                        Ok(v) => layer.alpha = v,
                        Err(_) => diags.push(error::recoverable(
                            error::code::ARG_TYPE,
                            format!("参数 `A={next}` 超出 s16 存储范围"),
                        )),
                    }
                }
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `A` 期望整数",
                )),
            },
            // `X/Y` 读**浮点**(`as_f64`),`Z`/`SX`/`SY` 取整(`as_px`)。
            //
            // 引擎证据(0.495 `FUN_0042f809` 的 X/Y 读取块,`0x42b064` /
            // `0x42b09d` 起):参数一律 `MOV reg, dword ptr [idx*8+0x683740]`
            // 取低 32 位,并用 `OR reg,[idx*8+0x683744]` 合并高位做零判定
            // —— 消费点是 64 位整数语义,不看类型标记。但语料确实把浮点喂给
            // `CG[X]`(`es_Sprite.yst:8574 FLT[@LEFT_X]` → `:8703
            // CG[ID=$dst X=@LEFT_X Y=@LEFT_Y]`),而官方渲染位置正确 ⇒ 规约
            // 发生在求值阶段而非消费点(具体指令未定位,`DIV-GFX-064` 在册)。
            //
            // 内核的取舍:VM 保留 f64 精度,一路送到后端 `float` 顶点
            // (与官方 D3D9 顶点阶段一致)。实测 `MATH3D` 输出
            // `X=260.71190987262014 → 261.79777521694757`,每帧 1.08px;
            // 若在读取边界取整,0.3px/帧 的慢速位移会变成「一帧不动、下一帧
            // 跳 1px」的阶梯(2026-10-26 实机确认)。
            // `Z` 是排序键、`SX/SY` 是纹理尺寸,均为整数像素,故仍取整。
            "X" => match value.as_f64() {
                // `offset` = 相对当前值(`+=`/`-=`,见循环头注释)。
                Some(v) => layer.transform.x = if *offset { layer.transform.x + v } else { v },
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `X` 期望数值",
                )),
            },
            "Y" => match value.as_f64() {
                Some(v) => layer.transform.y = if *offset { layer.transform.y + v } else { v },
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `Y` 期望数值",
                )),
            },
            "Z" => match value.as_px() {
                Some(n) => {
                    layer.z = if *offset { layer.z + n } else { n };
                }
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `Z` 期望数值",
                )),
            },
            "SX" => sx = value.as_px(),
            "SY" => sy = value.as_px(),
            // `TEX`:表面类型码。`CG` 写入、`CGINFO[TEX]` 读回。脚本
            // `es_Sprite.yst:4091/4144/5280/...` 用 `TEX=@_DXMODE` 写入,
            // `:3455/4156/5849/7771` 用 `IF[@texchk==2]`(分支注释
            // 「E-moteレイヤなら」)判定 E-mote ⇒ **2 = E-mote**。
            // 它不是「未分类非视觉参数」:有明确的写入→读回语义。
            "TEX" => match value.as_int() {
                Some(n) => {
                    // 官方 `CG[TEX=1]` 是“空层转图像层”的动作(`0x42baa5`),
                    // 其它值无副作用;`CGINFO[TEX]` 读的是 `+0xa4` 层种类,
                    // 不是这里的写入值。保留原值仅供审计/JSON。
                    layer.extra
                        .insert(std::rc::Rc::from("TEX"), EngineValue::Int(n));
                    layer.tex = n;
                }
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `TEX` 期望整数",
                )),
            },
            "MODE" => match value.as_int() {
                Some(n) => match BlendMode::from_code(n) {
                    Some(m) => {
                        layer.blend = m;
                        match m.confidence() {
                            BlendConfidence::Confirmed | BlendConfidence::Likely => {}
                            // 官方无实现(手册名仅文档)⇒ 内核按通常路径绘制,
                            // 层仍可执行;不是"待取证",所以不挂诊断。
                            BlendConfidence::Unsupported => {}
                            BlendConfidence::Unverified => {
                                mark_param_unimplemented(layer, "gfx.blend.unverified");
                                diags.push(error::unimplemented(
                                    error::code::BLEND_UNVERIFIED,
                                    format!("MODE={n}({}) 固定管线状态已取证,语义未对拍", m.name()),
                                ));
                            }
                            BlendConfidence::Unimplemented => {
                                mark_param_unimplemented(layer, "gfx.blend.unsupported");
                                diags.push(error::unimplemented(
                                    error::code::BLEND_UNSUPPORTED,
                                    format!("MODE={n}({}) 着色器路径未取证", m.name()),
                                ));
                            }
                        }
                    }
                    None => {
                        layer.extra
                            .insert(std::rc::Rc::from("MODE"), EngineValue::Int(n));
                        mark_param_unimplemented(layer, "gfx.blend.unsupported");
                        diags.push(error::unimplemented(
                            error::code::BLEND_UNSUPPORTED,
                            format!("MODE={n} 超出手册 0..18"),
                        ));
                    }
                },
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `MODE` 期望整数",
                )),
            },
            "T" | "TA" => {
                let Some(n) = value.as_int() else {
                    diags.push(error::recoverable(
                        error::code::ARG_TYPE,
                        format!("参数 `{name}` 期望整数"),
                    ));
                    continue;
                };
                let Ok(v) = i16::try_from(n) else {
                    diags.push(error::recoverable(
                        error::code::ARG_TYPE,
                        format!("参数 `{name}={n}` 超出 s16 存储范围"),
                    ));
                    continue;
                };
                let t = layer.transition.get_or_insert_with(Transition::default);
                if &**name == "T" {
                    t.t = v;
                } else {
                    t.ta = v;
                }
            }
            // `TIDNO`:REA CG 处理体 `0x42a8e3..0x42a936` 把 TID 拷入缓冲后,
            // 追加常量 `0x808354`(`"."`)再 `__ultoa` 基数 10 ⇒ 查表键 =
            // `TID + "." + N`。与 `IDNO` 同型(DIV-GFX-030 fixed)。
            "TIDNO" => match value.as_int() {
                Some(n) => {
                    let t = layer.transition.get_or_insert_with(Transition::default);
                    t.tid_no = Some(n);
                }
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `TIDNO` 期望整数",
                )),
            },
            "TID" => match value.as_bytes() {
                // 引擎 `FUN_00413dc8` 0x413e7b:空串直接跳过配对查询。
                // 脚本 `TID=""` 的意图是“结束过渡/初始化”(es_Button.yst:4526)。
                Some([]) => {
                    let t = layer.transition.get_or_insert_with(Transition::default);
                    t.tid = None;
                    t.tid_raw = Some(Vec::new());
                    t.tid_no = None;
                }
                Some(b) => {
                    let t = layer.transition.get_or_insert_with(Transition::default);
                    t.tid_raw = Some(b.to_vec());
                }
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `TID` 期望字符串",
                )),
            },
            "MID" => match value.as_bytes() {
                // 与 TID 同法:空串 = 不设置外部掩码(+0x210 空串跳过)。
                Some([]) => layer.mask = None,
                Some(b) => {
                    // 官方在层遍历 `FUN_00413dc8` 111-119 解析 `+0x210` 并查层表;
                    // 真正的 mask 合成由 `record_mask_op` 按 REA `0x42a88c`
                    // 记录为 `mask_alpha` 合成 op(命令序执行)。
                    layer.mask = Some(path::normalize(b, None, false).path);
                }
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `MID` 期望字符串",
                )),
            },
            // `RID`:资源图 ID —— 与 `FILE` 并列的另一条取图路径。引擎在
            // 取图块 `0x42bb94..0x42bbd7`:存在时 `0x4141e4` 归一化 →
            // `0x414559` 资源树查找 → `0x4656c8` 用资源对象建层;`FILE` 与
            // `RID` 都缺才报 `0x18b6e`(`0x42bb29..0x42bb43`)。本内核没有
            // 资源(PSB/E-mote)provider ⇒ 显式挂号,不当作「非视觉参数」。
            "RID" => {
                layer.extra.insert(std::rc::Rc::clone(name), value.clone());
                mark_param_unimplemented(layer, "gfx.image.rid.unsupported");
                diags.push(error::unimplemented(
                    error::code::IMAGE_RID_UNSUPPORTED,
                    "`RID` 资源图取图路径未实现(缺资源 provider)",
                ));
            }
            // `LINT` / `LINT2` / `REMALLOC`:合法的**非视觉**参数。
            //
            // - `LINT`/`LINT2`:引擎存成 i64 图层字段 `+0x58`/`+0x60`
            //   (`0x42b71f`/`0x42b760`),脚本注释是「レイヤにボタン番号格納」
            //   —— 把**按钮号**写进图层,供引擎点击命中时回读
            //   (`es_Button.yst:2422 CG[ID=$off LINT=@mLC]`、`:3131/3290`
            //   同型;`:2860` 用 `LINT=0` 注销)。消费方是引擎的点击分派;
            //   本内核没有「图层→按钮号」命中链,脚本可见行为由按钮层几何 +
            //   `ONMOUSE` 查询承担 ⇒ 原样留档。
            // - `REMALLOC`:引擎写字节字段 `+0x99`(`0x42b6a4`),消费方未定位;
            //   `es_Sprite.yst:8652` 的注释是「//メモリ再確保しない」。
            "LINT" | "LINT2" | "REMALLOC" => {
                layer.extra.insert(std::rc::Rc::clone(name), value.clone());
            }
            // `TSX`/`TSY`/`MFILE`/`CASH`:引擎 CG 处理体(入口 `0x42a514`,
            // `mov eax,1; call 0x429fd1`)**从不读取**这四个槽位 —— 全量扫描
            // `0x42a514..0x42bcb0` 的 `[0x684160+声明下标]`(含
            // `mov reg,0x6841xx` 的间接形态),缺下标 9/10/36/42
            // (`TSX=9 TSY=10 MFILE=36 CASH=42`,下标即 yscm 声明序)。
            // 引擎只把它们当合法参数接受 ⇒ 本内核同样接受并留档,不报「未分类」。
            "TSX" | "TSY" | "MFILE" | "CASH" => {
                layer.extra.insert(std::rc::Rc::clone(name), value.clone());
            }
            // `DXDRAW`:引擎读它(`0x42b6b7`),但**只看一个全局开关**:
            // `DAT_008012e4` 非零时对本层调 `0x42c400` + `0x409cd8`(强制
            // 重绘)并置脏位,否则完全跳过。不是图层属性、不改几何/像素,
            // 本内核没有对应设备路径 ⇒ 留档。
            "DXDRAW" => {
                layer.extra.insert(std::rc::Rc::clone(name), value.clone());
            }
            // `MIPMAP`:引擎把值减 1 后留用(`0x42b064`),但引擎**从不生成
            // mip 链**(`FUN_00460924` 固定 `MIP=POINT`,render-parity §6)
            // ⇒ 对像素无影响。
            // `DXBUF`:写的是**全局**开关 `DAT_00801508`(`0x42b0b2/0x42b0c0`),
            // 不是图层字段;本内核没有对应设备路径。
            // 两者都只留档。
            "MIPMAP" | "DXBUF" => {
                layer.extra.insert(std::rc::Rc::clone(name), value.clone());
            }
            // ---- 仿射/滤镜族(引擎 `+0x1b0..+0x214`)----
            //
            // `FX`/`FY` 与 `X`/`Y` 是**同一物理量的两种单位**:引擎
            // `CG[X=n]` 写 `+0x68=n`、`+0x1b0=n*100`;`CG[FX=n]` 写
            // `+0x1b0=n`、`+0x68=n/100`(`0x42aa8b..0x42aa9c` /
            // `0x42ab4b..0x42ab52`)。内核的 `transform.x/y` 是像素口径
            // (`+0x68`),所以这里除 100。
            "FX" => match value.as_f64() {
                Some(v) => {
                    affine_touched = true;
                    let v = v / 100.0;
                    layer.transform.x = if *offset { layer.transform.x + v } else { v }
                }
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `FX` 期望数值",
                )),
            },
            "FY" => match value.as_f64() {
                Some(v) => {
                    affine_touched = true;
                    let v = v / 100.0;
                    layer.transform.y = if *offset { layer.transform.y + v } else { v }
                }
                None => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    "参数 `FY` 期望数值",
                )),
            },
            // 其余仿射/滤镜字段按引擎原值保存(百分位/角度×100/位掩码),
            // 绘制侧统一 `/100.0`(`FUN_00414ba4` 行 117-125)。
            "FBX" | "FBY" | "FCX" | "FCY" | "FEX" | "FEY" | "FEZ" | "FRX" | "FRY" | "FRZ" => {
                let Some(v) = value.as_f64() else {
                    diags.push(error::recoverable(
                        error::code::ARG_TYPE,
                        format!("参数 `{name}` 期望数值"),
                    ));
                    continue;
                };
                let Some(slot) = affine_slot(&mut layer.transform.affine, name) else {
                    diags.push(error::recoverable(
                        error::code::PARAM_NONVISUAL,
                        format!("参数 `{name}` 没有对应的仿射字段"),
                    ));
                    continue;
                };
                affine_touched = true;
                *slot = if *offset { *slot + v } else { v };
            }
            "FSD" | "FMD" | "FQU" | "F" => {
                let Some(n) = value.as_int() else {
                    diags.push(error::recoverable(
                        error::code::ARG_TYPE,
                        format!("参数 `{name}` 期望整数"),
                    ));
                    continue;
                };
                // 引擎字段宽度:`FSD/FMD` = i32(`0x42a798`/`0x42b583`),
                // `FQU` = i8(`0x42b5ac` 按 `movsx` 读回),`F` = i16
                // (`0x42b63a` 按 `movsx word` 读回)。超宽按引擎截断。
                affine_touched = true;
                let a = &mut layer.transform.affine;
                match &**name {
                    "FSD" => {
                        let v = n as i32;
                        a.sd = if *offset { a.sd.wrapping_add(v) } else { v };
                    }
                    "FMD" => {
                        let v = n as i32;
                        a.md = if *offset { a.md.wrapping_add(v) } else { v };
                    }
                    // `FQU` 引擎**不走算子**(直接赋值,`0x42b592..0x42b5ac`)。
                    "FQU" => a.qu = n as i8,
                    _ => {
                        let v = n as i16;
                        a.flags = if *offset { a.flags.wrapping_add(v) } else { v };
                    }
                }
            }
            // `FID`:滤镜图像 ID(字符串),引擎写进图层 `+0x210` 缓冲区
            // (`0x42b5c6..0x42b5d8`,与 `MID` 共用同一块缓冲)。本内核的
            // `MID` 外部掩码链路本身未取证(DIV-GFX-005),这里同样只留档。
            "FID" => {
                layer.extra.insert(std::rc::Rc::clone(name), value.clone());
            }
            other => {
                layer.extra.insert(std::rc::Rc::from(other), value.clone());
                diags.push(error::unimplemented(
                    error::code::PARAM_NONVISUAL,
                    format!("参数 `{other}` 已原样保留,视觉语义未分类"),
                ));
            }
        }
    }

    // `TID`/`TIDNO` 可能在同一命令里以任意窗口顺序到达;按官方语义在
    // 参数处理完后统一重建查表键:`TID + "." + N`(空 TID = 无配对)。
    if let Some(t) = &mut layer.transition {
        if let Some(raw) = &t.tid_raw {
            t.tid = if raw.is_empty() {
                None
            } else {
                Some(path::normalize(raw, t.tid_no, false).path)
            };
        }
    }

    // 持久字段重算:本命令没重复给 FX/MID/MODE 时,旧值仍可能让本层不可执行。
    // (诊断只在参数出现时发,避免每帧重复计数。)
    if layer.extra.contains_key("MODE") {
        mark_param_unimplemented(layer, "gfx.blend.unsupported");
    } else {
        match layer.blend.confidence() {
            BlendConfidence::Unverified => mark_param_unimplemented(layer, "gfx.blend.unverified"),
            BlendConfidence::Unimplemented => {
                mark_param_unimplemented(layer, "gfx.blend.unsupported")
            }
            _ => {}
        }
    }
    // 普通图层几何已实现:`x0=X-0.5`、`y0=Y-0.5`,
    // `w=(FBX/10000)*tileW`、`h=(FBY/10000)*tileH`(REA 0x414ba4/0x40af1c)。
    // `FRX/FRY` 全二进制无绘制读取,`FCX/FCY` 平移相消 ⇒ 不再整层丢弃。
    // 仅当层带主窗口/滤镜字段(rz/ex/ey/sd/md/flags)时留一条**可恢复**
    // 诊断;后端仍按已实现几何绘制。
    if affine_touched
        && !effect_fields_before
        && layer.transform.affine.has_unimplemented_effect_fields()
    {
        diags.push(error::recoverable(
            error::code::AFFINE_EFFECT_UNVERIFIED,
            "仿射几何已实现;该层带主窗口/滤镜字段(rz/ex/ey/sd/md/F),普通绘制按 no-op",
        ));
    }
    if layer.mask.is_some() {
        // 掩码合成本身未取证,但**不**把整层标不可执行(见 MID 分支);
        // 保留 `Layer.mask` 供 CONTRACT 审计与后续 provider 接入。
    }

    if is_group {
        let current = layer.group_size();
        let sx = sx.or(current.map(|s| i64::from(s.width)));
        let sy = sy.or(current.map(|s| i64::from(s.height)));
        if let (Some(sx), Some(sy)) = (sx, sy) {
            match (u32::try_from(sx), u32::try_from(sy)) {
                (Ok(w), Ok(h)) => {
                    layer.kind = LayerKind::Group {
                        size: Some(SizeU32 {
                            width: w,
                            height: h,
                        }),
                    };
                }
                _ => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    format!("图层组 SX={sx} SY={sy} 超出 u32 范围"),
                )),
            }
        }
    } else {
        if let Some(v) = sx {
            layer.extra
                .insert(std::rc::Rc::from("SX"), EngineValue::Int(v));
        }
        if let Some(v) = sy {
            layer.extra
                .insert(std::rc::Rc::from("SY"), EngineValue::Int(v));
        }
        // 引擎层矩形 `+0x78/+0x7c` 是**绘制目标尺寸**,绘制体按矩形缩放纹理
        // (`FUN_00408724` 用矩形;纹理过滤沿 D3D 阶段)。两后端已按
        // `LayerKind::Image.size` 缩放 Asset/Snapshot/Movie。旧实现在这里对
        // “非黑图 + 显式尺寸”标 `gfx.image.size.unsupported`,会让
        // `CGACT[SIZE]` 之后的任何 `CG[ID=…]` 属性更新把整层毒化(DIV-GFX-022)。
        // 现按官方矩形语义直接保存:缺省轴取当前层矩形(COPY 目标取区域
        // 矩形,其余取 `Image.size`);两轴都没有时才用引擎构造默认 1
        // (`FUN_00465730`),并留 recoverable 诊断。
        //
        // **没有 `SX/SY` 的纯属性 `CG` 不得改矩形**:`current` 只在显式
        // 尺寸写入时参与缺省轴计算。否则 `CG[ID=$off E=0 X=… MODE=…]`
        // 这类按钮状态层的属性更新会把 COPY 区域尺寸写进
        // `LayerKind::Image.size`,把源尺寸快照压扁(DIV-GFX-077 的
        // 回归;<game-b> 底部按钮实测)。
        let current = if sx.is_some() || sy.is_some() {
            copy_rect.unwrap_or_else(|| layer.image_size())
        } else {
            None
        };
        let w = sx.or_else(|| current.map(|s| i64::from(s.width)));
        let h = sy.or_else(|| current.map(|s| i64::from(s.height)));
        match (w, h) {
            (Some(w), Some(h)) => match (u32::try_from(w), u32::try_from(h)) {
                (Ok(w), Ok(h)) => {
                    layer.kind = LayerKind::Image {
                        size: Some(SizeU32 {
                            width: w,
                            height: h,
                        }),
                    };
                    // 显式尺寸覆盖 COPY 矩形(官方 `CG[SX/SY]` 直接写
                    // `+0x78/+0x7c`,下一次 INFO 读新值)。
                    layer.display_rect = None;
                }
                _ => diags.push(error::recoverable(
                    error::code::ARG_TYPE,
                    format!("图像层 SX={w} SY={h} 超出 u32 范围"),
                )),
            },
            (Some(w), None) | (None, Some(w)) => {
                // 引擎只写给定轴,另一轴保持构造默认 1。语料没有单边用法;
                // 不把整层判不可执行,只留诊断。
                let other = 1i64;
                let (w, h) = if h.is_none() { (w, other) } else { (other, w) };
                match (u32::try_from(w), u32::try_from(h)) {
                    (Ok(w), Ok(h)) => {
                        layer.kind = LayerKind::Image {
                            size: Some(SizeU32 {
                                width: w,
                                height: h,
                            }),
                        };
                        // 单轴显式尺寸同样是矩形写入,覆盖 COPY 矩形。
                        layer.display_rect = None;
                        diags.push(error::recoverable(
                            error::code::IMAGE_SIZE_UNSUPPORTED,
                            "图像层只给 SX/SY 之一:缺省轴按引擎层构造默认 1",
                        ));
                    }
                    _ => diags.push(error::recoverable(
                        error::code::ARG_TYPE,
                        format!("图像层 SX={w} SY={h} 超出 u32 范围"),
                    )),
                }
            }
            (None, None) => {}
        }
    }
    layer.refresh_status();
    diags
}

/// `TEXT[ID]` 的脚本 ID → gfx 图层路径。
///
/// 官方 `TEXT` 处理体先把 ID 过 `FUN_004141e4`(路径规范化:相对 ID 落在
/// 默认根组 `W0` 下,`:/` 绝对路径保持,`/` 分隔层级),再交
/// `FUN_00414559` 按字节哈希 + 逐字节比较查层表。gfx 的 `CG` 已用同一套
/// `path::normalize` 建层,故文本层也必须规范化后才能命中。
///
/// 空 ID(脚本没给 `TEXT[ID]` 或显式空串)保留空键:内核旧行为是屏幕
/// 坐标叠加;官方此时 `[state+0x00]` 不改变/解析不到层,是否绘制属
/// `docs/tasks/task-text-auto-pipeline.md` C6 的后续收口。
fn text_layer_path(raw: &[u8]) -> LayerId {
    if raw.is_empty() {
        return LayerId::new(Vec::new());
    }
    crate::path::normalize(raw, None, raw.ends_with(b"/")).path
}
