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
    CopyKind, CopyRegion, ImageAction,
    Op, OpStatus,
};
use crate::pass::{Pass, PassTarget};
use crate::path;
use crate::table::ParamTable;
use crate::text::{
    TextDraw, TextFlagsSource, TextGlyph, TextGlyphStyle, TextLayoutFrame, TextRun, TextStyle,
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

/// `YU_CG_FILE_TRACE` 取证开关(进程内只读一次)。
///
/// 逐条 `CG[FILE]` 查询环境变量在 v555 按钮/UI 脚本里是每帧上百次的
/// `GetEnvironmentVariableW`;默认关闭时只应是一次 `OnceLock` 读取。
fn cg_file_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YU_CG_FILE_TRACE").is_some())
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
    log::warn!("{line}");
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
/// 单个 `COPY/COPY2` 快照的 gfx 侧元数据(像素仍在 `SurfaceStore`)。
#[derive(Clone, Debug, Default)]
struct SnapshotMeta {
    /// 快照显示矩形尺寸(局部区域 = 复制块,整幅 = 源尺寸)。
    size: Option<SizeU32>,
    /// 复制区域在源纹理上的原点 `(x0, y0)`。
    origin: Option<(i64, i64)>,
    /// 快照对应的源资产键(`CGINFO[MFILE]` 透传)。
    file: Option<Vec<u8>>,
    /// 快照若复制自另一个快照,记录源快照 id(尺寸晚到时按链换算)。
    source: Option<CopyId>,
    /// 快照的复制区域(区域尺寸 = 显示矩形;缺省 = 整幅)。
    region: Option<CopyRegion>,
}

impl SnapshotMeta {
    fn region(&self) -> CopyRegion {
        self.region.unwrap_or(CopyRegion::Full)
    }
}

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
    /// 目标层最近一次可执行写入是否为「整层清为全透明」
    /// (`CGACT[COPY2]` 缺源空替代用)。
    cleared_layers: rustc_hash::FxHashSet<LayerId>,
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
    /// `CG[LINT=...]` 快路径缓存的名字(与 `cg_names` 同源)。
    cg_lint_name: Option<std::rc::Rc<str>>,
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
    /// 整帧投影缓存:无任何图形状态写入时复用上次 `CompositorFrame`
    /// (只更新帧号),避免每帧全量遍历/排序 500–1000 层。
    /// 任何状态写入经 `invalidate_frame` 清空,保证层 `Arc` 恢复唯一。
    frame_cache: std::cell::RefCell<Option<CompositorFrame>>,
    /// 每个父节点的子层排序缓存(按子集 `(id,z,seq)` 签名校验,签名不变
    /// 直接复用;避免每帧为 500+ 子层重新排序/分配)。
    sorted_cache: std::cell::RefCell<
        rustc_hash::FxHashMap<Option<LayerId>, (u64, std::rc::Rc<[LayerId]>)>,
    >,
    /// `COPY/COPY2` 快照元数据(单一表,按 `CopyId` 索引)。
    ///
    /// 旧实现把同一快照的尺寸/原点/源资产/派生源链/复制区域拆成五张
    /// `BTreeMap<CopyId, _>`,每次创建设置五次、清理五次、查询要跨表拼装。
    /// 合并为一条 [`SnapshotMeta`] 后生命周期与查询都只走一次索引。
    ///
    /// **显示矩形不是源表面尺寸**:`COPY/COPY2` 的局部区域把复制块写到目标
    /// `(0,0)`,目标显示矩形 = 区域尺寸(官方 `FUN_0042f809` 动作后写
    /// `+0x78/+0x7c`;ERIS 按钮切片靠 `CGINFO[ID=$off SX]` 取回按钮宽,
    /// 见 `es_Button.yst:2657`);表面本身仍保持源尺寸(DIV-GFX-077 的
    /// `SIZE` 语义)。本表只供 `CGINFO[SX/SY]`/`ONMOUSE*` 使用,绘制仍按
    /// 源尺寸快照。
    snapshot_meta: BTreeMap<CopyId, SnapshotMeta>,
    /// 当前光标逻辑坐标(`CGINFO[ONMOUSE*]` 的缺省查询点;VM 每帧推入)。
    pointer: (i64, i64),
    /// 共享 CPU 表面存储(GfxState 与 SurfaceSession/呈现共用同一份像素)。
    surface_store: std::rc::Rc<std::cell::RefCell<crate::surface_store::SurfaceStore>>,
    /// 生产路径的表面会话(资产/文字/根组物化);命令时刻直接调用其能力。
    surface_session:
        Option<std::rc::Rc<std::cell::RefCell<crate::surface_session::SurfaceSession>>>,
    surface_perf: bool,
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
    /// 已探测为非 E-mote 的图层缓存 `(layer -> (seq, asset))`:
    /// 普通 PNG 图层的每次 `CG` 更新都重复走 `psb_probe` 会白付
    /// `EmoteHost::probe_layer` 的 LayerId 分配 + 两次 BTreeMap 查找;
    /// 图层 seq/资产未变时直接跳过(语义仍是探针返回 None)。
    emote_miss: FxHashMap<LayerId, (u64, Vec<u8>)>,
    /// 过渡配对层最近一次可执行 `SIZE/SIZE2` 的源层基图(旧 v1
    /// `transition_mask_base` 等价):`SPLTRBUF -> SPLTR` 的 `SIZE` 写入
    /// 配对层后,转场采样回到源层基图,不携带源层表面的 REVERSE。
    transition_mask_base: FxHashMap<LayerId, TextureRef>,
    /// 配对 mask 自身 `REVERSE/HORIZONTAL/VERTICAL` 的奇偶归约(旧 v1
    /// `transition_mask_transform` 等价)。
    transition_mask_transform: FxHashMap<LayerId, MaskTransform>,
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
    /// 组可见性(显式栈 DFS 结果)。
    visible: rustc_hash::FxHashMap<LayerId, bool>,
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
    /// 图层当前表面尺寸(命令时刻 `+0x90`);未注入返回 `None`。
    fn layer_size(&mut self, id: &LayerId) -> Option<SizeU32> {
        let _ = id;
        None
    }
    /// 按图层 ID 采样命令时刻表面像素。
    fn sample_layer(&mut self, id: &LayerId, x: i64, y: i64) -> Option<[u8; 4]> {
        let _ = (id, x, y);
        None
    }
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
        let cg_lint_name = cg_names
            .iter()
            .flatten()
            .find(|name| name.as_ref() == "LINT")
            .cloned();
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
            frame: 0,
            style: TextStyle::default(),
            style_slots: std::array::from_fn(|_| TextStyle::default()),
            style_slot: 0,
            text_pending: None,
            current_text: LayerId::new(Vec::new()),
            text_surface: TextSurface::default(),
            text_layout_cache: std::cell::RefCell::new(None),
            cleared_layers: rustc_hash::FxHashSet::default(),
            diags: BTreeMap::new(),
            last_diag_key: None,
            script_labels: rustc_hash::FxHashMap::default(),
            cur_call: None,
            cur_call_cmd: String::new(),
            cg_names,
            cg_lint_name,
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
            windows_rev: 0,
            window_caption_update: None,
            windows_cache: std::cell::RefCell::new(None),
            diags_rev: 0,
            diags_cache: std::cell::RefCell::new(None),
            frame_cache: std::cell::RefCell::new(None),
            sorted_cache: std::cell::RefCell::new(rustc_hash::FxHashMap::default()),
            snapshot_meta: BTreeMap::new(),
            preload_pending: BTreeSet::new(),
            preloaded: BTreeSet::new(),
            missing_cg_reported: BTreeSet::new(),
            psb_probe: None,
            emote_assets: BTreeSet::new(),
            emote_miss: FxHashMap::default(),
            transition_mask_base: FxHashMap::default(),
            transition_mask_transform: FxHashMap::default(),
            external_rev: 0,
            pointer: (0, 0),
            surface_store: std::rc::Rc::new(std::cell::RefCell::new(
                crate::surface_store::SurfaceStore::new(),
            )),
            surface_session: None,
            surface_perf: false,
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
        // 先收集再改表:借用 `snapshot_meta` 的同时要写回同一张表。
        let pending: Vec<(CopyId, CopyRegion)> = self
            .snapshot_meta
            .iter()
            .filter(|(_, meta)| meta.file.as_deref() == Some(key) && meta.size.is_none())
            .map(|(id, meta)| (*id, meta.region()))
            .collect();
        for (id, region) in pending {
            if let Some((display, origin)) = snapshot_region_display(size, region) {
                if let Some(meta) = self.snapshot_meta.get_mut(&id) {
                    meta.size = Some(display);
                    if let Some(origin) = origin {
                        meta.origin = Some(origin);
                    }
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
        // 没有 PSB 探针(纯 PNG/YCG 游戏)时先返回:旧实现先查层、克隆
        // 资产 key(堆分配)并算尺寸,再发现 probe 为 None。CG 每帧上万次,
        // 这是纯浪费。
        if self.psb_probe.is_none() {
            return;
        }
        let (seq, asset, size) = {
            let Some(node) = self.nodes.get(id) else {
                return;
            };
            let TextureRef::Asset(key) = &node.layer.texture else {
                return;
            };
            if self
                .emote_miss
                .get(id)
                .is_some_and(|(s, a)| *s == node.layer.seq && a.as_slice() == key.as_slice())
            {
                return;
            }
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
            self.emote_miss.insert(id.clone(), (seq, asset));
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
            let meta = self.snapshot_meta.get(&current)?;
            let mut base = None;
            if let Some(size) = meta.size {
                base = Some(size);
            } else if let Some(file) = &meta.file {
                if let Some(size) = self.asset_sizes.get(file) {
                    base = snapshot_region_display(*size, meta.region())
                        .map(|(display, _)| display);
                }
            }
            if let Some(mut size) = base {
                for region in regions.iter().rev() {
                    size = snapshot_region_display(size, *region)?.0;
                }
                return Some(size);
            }
            let source = meta.source?;
            regions.push(meta.region());
            current = source;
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
        // 切换影片 overlay 状态;快照与层表面由命令时刻版本维护。
        let _ = self.movie_overlay.is_some() && overlay.is_none();
        self.movie_overlay = overlay;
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
        let asset_key = key.clone();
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
        self.surface_load(
            id,
            crate::surface::SurfaceSource::Base(crate::surface::SurfaceBase::Asset {
                key: asset_key,
                format: ImageFormat::Png,
            }),
            Some(size),
            None,
        );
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

    /// 共享 CPU 表面存储句柄(GfxState/SurfaceSession/呈现共用同一份像素)。
    pub fn surface_store_handle(
        &self,
    ) -> std::rc::Rc<std::cell::RefCell<crate::surface_store::SurfaceStore>> {
        std::rc::Rc::clone(&self.surface_store)
    }

    /// 安装具体表面会话(生产路径):命令时刻直接执行 store 方法并由会话提供
    /// 资产解码/文字/根组物化能力。
    pub fn set_surface_session(
        &mut self,
        session: std::rc::Rc<std::cell::RefCell<crate::surface_session::SurfaceSession>>,
    ) {
        self.surface_perf = session.borrow().perf_enabled();
        self.surface_session = Some(session);
    }

    /// 当前表面会话句柄(测试/诊断读取)。
    pub fn surface_session(
        &self,
    ) -> Option<std::rc::Rc<std::cell::RefCell<crate::surface_session::SurfaceSession>>> {
        self.surface_session.clone()
    }

    fn surface_pending_layer(&self, layer: &LayerId) -> bool {
        self.surface_session
            .as_ref()
            .is_some_and(|session| session.borrow().pending_touches(layer))
    }

    fn surface_pending_root(&self) -> bool {
        self.surface_session
            .as_ref()
            .is_some_and(|session| session.borrow().has_pending())
    }

    fn surface_pending_source(&self, source: &crate::surface::SurfaceSource) -> bool {
        use crate::surface::{SurfaceBase, SurfaceSource};
        match source {
            SurfaceSource::Root | SurfaceSource::Base(SurfaceBase::Screen) => {
                self.surface_pending_root()
            }
            SurfaceSource::Layer(layer)
            | SurfaceSource::Group(layer)
            | SurfaceSource::Screen(layer) => self.surface_pending_layer(layer),
            SurfaceSource::Base(_) | SurfaceSource::Snapshot(_) => false,
        }
    }

    fn surface_materialize_if(&mut self, needed: bool) {
        if !needed {
            return;
        }
        if let Some(session) = &self.surface_session {
            session.borrow_mut().materialize_pending();
        }
    }

    fn surface_resolve_asset(&mut self, key: &[u8]) {
        if let Some(session) = &self.surface_session {
            let _ = session.borrow_mut().ensure_asset_shared(key);
        }
    }

    fn surface_resolve_source_asset(&mut self, source: &crate::surface::SurfaceSource) {
        use crate::surface::{SurfaceBase, SurfaceSource};
        if let SurfaceSource::Base(SurfaceBase::Asset { key, .. }) = source {
            self.surface_resolve_asset(key);
        }
    }

    fn surface_resolve_base(&mut self, base: &mut crate::surface::SurfaceBase) -> Result<(), Diag> {
        use crate::surface::SurfaceBase;
        match base {
            SurfaceBase::Asset { key, .. } => {
                self.surface_resolve_asset(key);
                Ok(())
            }
            SurfaceBase::Movie { asset, frame } => {
                let Some(session) = &self.surface_session else {
                    return Ok(());
                };
                session.borrow_mut().resolve_movie_shared(asset, *frame)?;
                let movie_key = crate::surface::movie_surface_key(asset);
                // `resolve_movie_shared` 已在共享 store 留弱引用;这里只把
                // base 归一到该资产 key(像素唯一真源 = `TextureStore`)。
                *base = SurfaceBase::Asset {
                    key: movie_key,
                    format: ImageFormat::Png,
                };
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn surface_resolve_source(
        &mut self,
        source: &mut crate::surface::SurfaceSource,
    ) -> Result<(), Diag> {
        use crate::surface::SurfaceSource;
        match source {
            SurfaceSource::Base(base) => self.surface_resolve_base(base),
            _ => Ok(()),
        }
    }

    fn surface_finish(
        &mut self,
        kind: usize,
        started: Option<std::time::Instant>,
        result: Result<crate::surface::SurfaceAck, Diag>,
    ) {
        let us = started
            .map(|started| u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        self.surface_store.borrow_mut().record_apply(kind, us);
        if let Err(diag) = result {
            self.push_diag("surface", diag);
        }
    }

    fn surface_create(
        &mut self,
        layer: &LayerId,
        mut base: crate::surface::SurfaceBase,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
    ) {
        use crate::surface::{kind, SurfaceBase};
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed = self.surface_pending_layer(layer)
            || (matches!(base, SurfaceBase::Screen) && self.surface_pending_root());
        self.surface_materialize_if(needed);
        let result = (|| -> Result<crate::surface::SurfaceAck, Diag> {
            self.surface_resolve_base(&mut base)?;
            self.surface_store
                .borrow_mut()
                .create(layer, &base, size, fill, self.frame)
        })();
        self.surface_finish(kind::CREATE, started, result);
    }

    fn surface_reset_base(
        &mut self,
        layer: &LayerId,
        mut base: crate::surface::SurfaceBase,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
    ) {
        use crate::surface::{kind, SurfaceBase};
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed = self.surface_pending_layer(layer)
            || (matches!(base, SurfaceBase::Screen) && self.surface_pending_root());
        self.surface_materialize_if(needed);
        let result = (|| -> Result<crate::surface::SurfaceAck, Diag> {
            self.surface_resolve_base(&mut base)?;
            self.surface_store
                .borrow_mut()
                .reset_base(layer, &base, size, fill, self.frame)
        })();
        self.surface_finish(kind::RESET_BASE, started, result);
    }

    fn surface_load(
        &mut self,
        layer: &LayerId,
        mut source: crate::surface::SurfaceSource,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
    ) {
        use crate::surface::kind;
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed =
            self.surface_pending_layer(layer) || self.surface_pending_source(&source);
        self.surface_materialize_if(needed);
        let result = (|| -> Result<crate::surface::SurfaceAck, Diag> {
            self.surface_resolve_source(&mut source)?;
            self.surface_store
                .borrow_mut()
                .load(layer, &source, size, fill, self.frame)
        })();
        self.surface_finish(kind::LOAD, started, result);
    }

    fn surface_clear(&mut self, layer: &LayerId) {
        use crate::surface::kind;
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed = self.surface_pending_layer(layer);
        self.surface_materialize_if(needed);
        let result = self.surface_store.borrow_mut().clear(layer, self.frame);
        self.surface_finish(kind::CLEAR, started, result);
    }

    fn surface_destroy(&mut self, layer: &LayerId) {
        use crate::surface::kind;
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed = self.surface_pending_layer(layer);
        self.surface_materialize_if(needed);
        let ack = self.surface_store.borrow_mut().destroy(layer, self.frame);
        self.surface_finish(kind::DESTROY, started, Ok(ack));
    }

    fn surface_copy(
        &mut self,
        id: u64,
        dest: &LayerId,
        source: crate::surface::SurfaceSource,
        region: CopyRegion,
        kind: CopyKind,
    ) {
        use crate::surface::kind as surf_kind;
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed =
            self.surface_pending_layer(dest) || self.surface_pending_source(&source);
        self.surface_materialize_if(needed);
        self.surface_resolve_source_asset(&source);
        // `COPY/COPY2` 严格读 `SurfaceStore` 里源表面当前内容(根 `:/W0/` 即
        // `+0x90`);官方没有「COPY 时按当前层状态重建屏幕」。需要当前屏幕的
        // 脚本以 `CGACT[ID=":/W0/"]` 调用,该命令在动作前已按官方
        // `0x42c400→0x408b1d(ID,1)` 重算了组/根表面(见 `apply_cgact`)。
        let result = self
            .surface_store
            .borrow_mut()
            .copy(id, dest, &source, region, kind, self.frame);
        self.surface_finish(surf_kind::COPY, started, result);
    }

    #[allow(clippy::too_many_arguments)]
    fn surface_image(
        &mut self,
        target: &LayerId,
        source: crate::surface::SurfaceSource,
        source2: Option<crate::surface::SurfaceSource>,
        source3: Option<crate::surface::SurfaceSource>,
        action: &str,
        params: crate::surface::ImageParams,
    ) {
        use crate::surface::kind;
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed = self.surface_pending_layer(target)
            || self.surface_pending_source(&source)
            || source2
                .as_ref()
                .is_some_and(|source| self.surface_pending_source(source))
            || source3
                .as_ref()
                .is_some_and(|source| self.surface_pending_source(source));
        self.surface_materialize_if(needed);
        let result = (|| -> Result<crate::surface::SurfaceAck, Diag> {
            self.surface_resolve_source_asset(&source);
            if let Some(source) = &source2 {
                self.surface_resolve_source_asset(source);
            }
            if let Some(source) = &source3 {
                self.surface_resolve_source_asset(source);
            }
            self.surface_store.borrow_mut().image(
                self.frame,
                target,
                &source,
                source2.as_ref(),
                source3.as_ref(),
                action,
                &params,
            )
        })();
        // TRIM 等改变表面宽高的动作同步回层矩形(+0x78/+0x7c)。
        if result.is_ok() && params.executable && action.eq_ignore_ascii_case("trim") {
            let size = self
                .surface_store
                .borrow()
                .pixels_by_id(target)
                .map(|(_, _, meta)| SizeU32 {
                    width: meta.width,
                    height: meta.height,
                });
            if let Some(size) = size {
                if let Some(node) = self.nodes.get_mut(target) {
                    if !node.layer.is_group() {
                        let layer = Arc::make_mut(&mut node.layer);
                        layer.kind = LayerKind::Image {
                            size: Some(size),
                        };
                        layer.display_rect = None;
                        self.invalidate_frame();
                    }
                }
            }
        }
        self.surface_finish(kind::IMAGE, started, result);
    }

    fn surface_text(&mut self, target: &LayerId, draw: &TextDraw) {
        use crate::surface::kind;
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed = self.surface_pending_layer(target);
        self.surface_materialize_if(needed);
        let result = match &self.surface_session {
            Some(session) => session.borrow_mut().paint_text(target, self.frame, draw),
            None => Ok(self
                .surface_store
                .borrow_mut()
                .text_fallback(target, self.frame)),
        };
        self.surface_finish(kind::TEXT, started, result);
    }

    fn surface_text_glyph_rotation(&mut self, target: &LayerId, glyph: &TextGlyph, rotation: i64) {
        use crate::surface::kind;
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed = self.surface_pending_layer(target);
        self.surface_materialize_if(needed);
        let result = match &self.surface_session {
            Some(session) => session
                .borrow_mut()
                .paint_text_glyph_rotation(target, self.frame, glyph, rotation),
            None => Ok(self
                .surface_store
                .borrow_mut()
                .text_fallback(target, self.frame)),
        };
        self.surface_finish(kind::TEXT_GLYPH, started, result);
    }

    fn surface_swap(&mut self, a: &LayerId, b: &LayerId, mode: i64) {
        use crate::surface::kind;
        let started = self.surface_perf.then(std::time::Instant::now);
        let needed = self.surface_pending_layer(a) || self.surface_pending_layer(b);
        self.surface_materialize_if(needed);
        let ack = self
            .surface_store
            .borrow_mut()
            .swap(a, b, self.frame, mode);
        self.surface_finish(kind::SWAP, started, Ok(ack));
    }

    /// 当前逻辑帧号(`frame()` 投影的 `CompositorFrame::frame`)。
    pub fn frame_number(&self) -> u64 {
        self.frame
    }

    /// 只含全局呈现参数的空白帧壳(`viewport`/`clear`/`dx_mode`/`filter`/
    /// `image_probe_order`/`color_space`)。
    ///
    /// 与 [`Self::frame`] 不同:不构建 passes,也不触发任何状态更新。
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
    /// 这两张表必须随层/快照生命周期收缩;只增不减时,反复开关菜单/存档
    /// 会让内存随轮次线性增长。
    #[must_use]
    pub fn snapshot_meta_len(&self) -> (usize, usize) {
        let sizes = self
            .snapshot_meta
            .values()
            .filter(|meta| meta.size.is_some())
            .count();
        let files = self
            .snapshot_meta
            .values()
            .filter(|meta| meta.file.is_some())
            .count();
        (sizes, files)
    }

    /// 回收不再被任何活层/快照派生链引用的快照元数据。
    ///
    /// 像素已由 `SurfaceStore` 版本持有,但 gfx 侧的显示尺寸/来源表
    /// 仍用于 `CGINFO` 与 `ONMOUSE`;层删除或目标重绑后若 inexhaustible
    /// 增长会随菜单/存档轮次泄漏(回归 test parity_fixes snapshot_meta_len)。
    /// 当前仍被活层引用(含快照来源派生链)的快照 ID 集合。
    ///
    /// 表面存储与 wgpu 目标缓存都以同一集合回收不再可达的像素版本。
    #[must_use]
    pub fn live_snapshot_ids(&self) -> BTreeSet<CopyId> {
        let mut live: BTreeSet<CopyId> = BTreeSet::new();
        for node in self.nodes.values() {
            if let TextureRef::Snapshot(id) = &node.layer.texture {
                live.insert(*id);
            }
            if let Some(id) = node.layer.display_rect {
                live.insert(id);
            }
        }
        loop {
            let before = live.len();
            let derived: Vec<CopyId> = self
                .snapshot_meta
                .iter()
                .filter_map(|(from, meta)| meta.source.map(|src| (*from, src)))
                .filter(|(from, src)| live.contains(from) && !live.contains(src))
                .map(|(_, src)| src)
                .collect();
            live.extend(derived);
            if live.len() == before {
                break;
            }
        }
        live
    }

    fn prune_snapshot_meta(&mut self) {
        if self.snapshot_meta.is_empty() {
            return;
        }
        let mut live: rustc_hash::FxHashSet<CopyId> = rustc_hash::FxHashSet::default();
        live.reserve(self.snapshot_meta.len().saturating_mul(2));
        for node in self.nodes.values() {
            if let TextureRef::Snapshot(id) = &node.layer.texture {
                live.insert(*id);
            }
            if let Some(id) = node.layer.display_rect {
                live.insert(id);
            }
        }
        loop {
            let before = live.len();
            for (from, meta) in &self.snapshot_meta {
                if live.contains(from) {
                    if let Some(src) = meta.source {
                        if !live.contains(&src) {
                            live.insert(src);
                        }
                    }
                }
            }
            if live.len() == before {
                break;
            }
        }
        self.snapshot_meta.retain(|id, _| live.contains(id));
    }

    /// `SETSTR` 载荷的显示 codec:当前显示 codec(与官方 CHS 同构)。
    fn payload_codec(&self, _bytes: &[u8]) -> Codec {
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
        let id = text_layer_path(&frame.layer_id);
        let changed = self.text_surface.layer.as_ref() != Some(&id)
            || self.text_surface.page_seq != frame.page_clear_seq;
        let current_text_changed = self.current_text != id;
        // 待显示缓冲只做诊断镜像(自动模式下 VM 每 tick 提供当前行);
        // 内容没变(长 WAIT 的同一行)时不重复克隆。
        let pending_changed = self.text_pending.as_ref().is_none_or(|p| {
            p.bytes != frame.bytes
                || p.flags.as_deref() != Some(frame.flags.as_slice())
                || p.style != self.style
        });
        // 增量帧在长 WAIT 期间是空的:`first_step` 已应用完、层/页与
        // 待显示镜像都没变时不碰投影缓存,否则 `GfxState::frame` 的帧缓存
        // 每 tick 都会失效(整棵层树重建 + 全量排序)。
        if changed || current_text_changed || pending_changed || !frame.steps.is_empty() {
            self.invalidate_frame();
        }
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
        if current_text_changed {
            self.current_text = id.clone();
        }
        if pending_changed {
            self.text_pending = Some(TextPending {
                bytes: frame.bytes.clone(),
                flags: Some(frame.flags.clone()),
                style: self.style.clone(),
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
                    let glyph = text_glyph_from_draw(g);
                    self.text_surface.glyphs.push(glyph.clone());
                    if self.text_surface.layer.as_ref() == Some(&id) {
                        let rotation = self.style.rotation;
                        self.surface_text_glyph_rotation(&id, &glyph, rotation);
                    }
                }
                yu_rt::text::TextStep::PageClear => {
                    // 官方 `FUN_00404914` case 'P' 是 zero_fill 整个层表面:
                    // 同一层上的 `CGACT[TEXT]` 像素也必须一起清(基图的
                    // 零填充归 DIV-GFX-076 的表面模型,见台账残余)。
                    self.text_surface.glyphs.clear();
                    let layer = self.text_surface.layer.clone();
                    if let Some(layer) = layer {
                        self.clear_auto_text_glyphs(&layer);
                        self.surface_clear(&layer);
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
        if self.text_pending.take().is_some() {
            self.invalidate_frame();
        }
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

    /// 状态写入钩子。
    ///
    /// 任何状态写入(事件或宿主 setter)都会调用;使整帧投影缓存失效并
    /// 释放缓存持有的 `Arc<Layer>`,让下一轮命令可原地改写层对象。
    fn invalidate_frame(&self) {
        self.frame_cache.borrow_mut().take();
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
        match ev {
            VmEvent::FrameStart { frame } => {
                self.frame = *frame;
                // 自动文本的“已提交字形”跨帧持久(官方层表面语义):
                // `TEXT[CLEAR]` 只清 VM 待显示缓冲,`'P'` 换页才清表面;
                // 目标层被 CGEND/图像加工重写时清该层(DIV-GFX-075)。
                // DIV-GFX-058:`CGACT[TEXT]` 绘制项同样跨帧持久(官方写层
                // 表面,画一次即常驻);`FrameStart` 不再清空。
                // 诊断是“本帧”诊断:每帧清空,防止跨帧无界增长。
                if !self.diags.is_empty() || self.last_diag_key.is_some() {
                    self.invalidate_frame();
                }
                self.diags.clear();
                self.last_diag_key = None;
                self.diags_rev = self.diags_rev.wrapping_add(1);
            }
            VmEvent::FrameEnd { frame } => {
                self.frame = *frame;
            }
            VmEvent::Text { frame, id, bytes } => {
                self.invalidate_frame();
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
                self.invalidate_frame();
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
        // 无图形状态写入时复用上次整帧投影(只刷新帧号);缓存命中
        // 仍克隆 `Arc` 列表/pass op,但跳过全量树遍历、排序与构建。
        if let Some(cached) = self.frame_cache.borrow().as_ref() {
            let mut f = cached.clone();
            f.frame = self.frame;
            return f;
        }
        let mut f = CompositorFrame::new(self.frame, self.config.viewport);
        f.dx_mode = self.config.dx_mode;
        f.clear = self.config.clear;
        f.filter = self.config.filter;
        f.image_probe_order
            .clone_from(&self.config.image_probe_order);
        f.color_space = ColorSpace::GammaEncodedSrgb8;

        let mut passes = Vec::new();
        let mut emitted_groups = rustc_hash::FxHashSet::default();
        let mut probe = ProbeCache::default();
        // 1. 组离屏 pass(后序;子组先于父组)。
        self.build_group_passes(&mut passes, &mut emitted_groups, &mut probe);
        // 2. 屏幕 pass(最后):主组直绘(DIV-GFX-008/041)。
        let mut screen_ops = Vec::new();
        if self.windows.get(&0).is_none_or(|w| w.visible) {
            let main = self
                .windows
                .get(&0)
                .and_then(|w| w.layer_set.clone())
                .unwrap_or_else(|| self.config.main_layer_set.clone());
            if self.nodes.get(&main).is_some_and(|n| n.layer.is_group()) {
                self.emit_children_ops(&main, &mut screen_ops, &emitted_groups, &mut probe);
            } else {
                self.emit_node_ops(&main, &mut screen_ops, &emitted_groups, &mut probe);
            }
        }
        passes.push(Pass {
            target: PassTarget::Screen,
            ops: screen_ops,
            clear: Some(self.config.clear),
        });
        f.passes = passes;

        // 3. 纯呈现投影:层元数据 + 文本诊断镜像(像素已在命令时刻写入
        //    层表面;frame() 只构建可见层/组/过渡呈现,不写任何状态)。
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
            .map(|n| Arc::clone(&n.layer))
            .collect::<Vec<_>>();
        f.layers
            .sort_unstable_by(|a, b| (a.z, a.seq, &a.id).cmp(&(b.z, b.seq, &b.id)));
        f.active_layers = Some(f.layers.clone());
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
        f.text_layout = self.text_layout_now();
        {
            let mut cache = self.diags_cache.borrow_mut();
            if cache.as_ref().is_none_or(|(rev, _)| *rev != self.diags_rev) {
                let view: Vec<error::FrameDiag> = self.diags.values().cloned().collect();
                *cache = Some((self.diags_rev, view));
            }
            f.diagnostics
                .clone_from(&cache.as_ref().expect("诊断投影缓存已在上方按代次填充").1);
        }
        f.diagnostics.sort_by(|a, b| {
            (&a.code, &a.command, &a.detail).cmp(&(&b.code, &b.command, &b.detail))
        });
        *self.frame_cache.borrow_mut() = Some(f.clone());
        f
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
            target: layer.clone(),
            style: self.style.clone(),
            glyphs: self.text_surface.glyphs.clone(),
            line_height: self.style.line_height(),
            chars: self.text_surface.glyphs.len(),
            flags_source: TextFlagsSource::TextFlag,
        };
        *self.text_layout_cache.borrow_mut() = Some((rev, frame.clone()));
        Some(frame)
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
                TextureRef::Snapshot(id) => self
                    .snapshot_meta
                    .get(id)
                    .and_then(|meta| meta.file.clone())
                    .unwrap_or_default(), // silent-ok: 快照无源文件名(不是资产载入),官方零初始化回空串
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
        // 命令时刻层表面(`+0x90`):优先按图层表面采样/定尺寸。
        let surface_size = sampler.layer_size(&layer.id);
        let snapshot_file = snapshot
            .and_then(|id| self.snapshot_meta.get(&id))
            .and_then(|meta| meta.file.as_ref());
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
                    if self
                        .snapshot_meta
                        .get(&id)
                        .is_some_and(|meta| meta.file.is_some())
                    {
                        if surface_size.is_some() {
                            surface_size
                        } else {
                            return Err(error::unimplemented(
                                error::code::INFO_ASSET_SIZE,
                                "CGINFO[ONMOUSE*/COLOR] COPY 目标快照的源资产尺寸未注入",
                            ));
                        }
                    } else {
                        None
                    }
                }
            }
        } else {
            layer
                .image_size()
                .or_else(|| snapshot.and_then(|id| self.snapshot_meta.get(&id)).and_then(|m| m.size))
                .or(surface_size)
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
        let surface_px = surface_size.and_then(|size| {
            if size.width == 0 || size.height == 0 {
                return None;
            }
            let tx = lx * i64::from(size.width) / i64::from(display.width);
            let ty = ly * i64::from(size.height) / i64::from(display.height);
            sampler.sample_layer(&layer.id, tx, ty)
        });
        let px = if let Some(px) = surface_px {
            px
        } else {
            let (tx, ty) = match (snapshot, asset_snapshot) {
                (Some(id), true) => {
                    // 采样源资产:快照表面 = 源表面,复制块在 `(0,0)`;
                    // 资产坐标 = 区域原点 + 层内坐标(层矩形缩放时按比例)。
                    let (region, origin) = self
                        .snapshot_meta
                        .get(&id)
                        .map(|meta| (meta.size.unwrap_or(display), meta.origin.unwrap_or((0, 0))))
                        .unwrap_or((display, (0, 0)));
                    let (ox, oy) = origin;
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
            match sampler.sample(&texture, tx, ty) {
                Some(px) => px,
                None => return Ok(Value::Int(-1)),
            }
        };
        // 官方 `CGINFO[ONMOUSE*]`(0.495 `0x43de01`/`0x43dec8`/`0x43df7f`)直接
        // 取被查询层当前 CPU 表面 `+0x90` 的原始像素:
        // - 不判断 `E`/visible(E=0 的 mask 层照样采样自身表面);
        // - 不采样下层/不做屏幕合成穿透;
        // - 没有"不透明纯黑用 alpha 代替"的回退。
        // 例如 koto 的 `btn_plate_back_mask.png`/`btn_plate_mask.png` 是
        // alpha=255 的黑白 mask:黑像素(RGB=0)= 未命中,亮像素 = 命中。
        let rgb = i64::from(px[0]) | (i64::from(px[1]) << 8) | (i64::from(px[2]) << 16);
        let result = match flag {
            "ONMOUSE2" => i64::from(px[3]),
            "ONMOUSE3" => i64::from((rgb as i32) | (i64::from(px[3]) as i32) << 24),
            // `rgb` 是 24 位无符号;引擎的 32 位结果对 ONMOUSE 不会溢出符号位。
            _ => rgb,
        };
        Ok(Value::Int(result))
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
                    if let Some(file) = self.snapshot_meta.get(&id).and_then(|m| m.file.as_ref()) {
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
        self.clear_auto_text_glyphs(path);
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
                asset: asset.clone(),
                frame: frame_idx,
            };
            layer.fill = None;
            // 影片帧整体重写层表面 ⇒ 旧 COPY 矩形不再描述该层。
            layer.display_rect = None;
            layer.alpha_aware = info.has_alpha;
            layer.reset_status();
            self.reset_movie_surface(&path);
            // 官方 `0x4593f4` 把整帧解码进目标层 `+0x90`;命令时刻路径
            // 用 SurfaceBase::Movie 触发表面会话解码并替换该层表面。
            self.surface_reset_base(
                &path,
                crate::surface::SurfaceBase::Movie { asset, frame: frame_idx },
                None,
                None,
            );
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
        layer.texture = TextureRef::Movie {
            asset: asset.clone(),
            frame: idx,
        };
        layer.fill = None;
        layer.display_rect = None;
        layer.alpha_aware = has_alpha;
        self.reset_movie_surface(&path);
        self.surface_reset_base(
            &path,
            crate::surface::SurfaceBase::Movie { asset, frame: idx },
            None,
            None,
        );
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
        self.surface_destroy(&path);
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

    /// `CG` 域命令入口(命令时刻表面更新,不再遍历旧复制/图像日志)。
    fn apply_cg(&mut self, args: &[ArgValue]) {
        self.apply_cg_inner(args);
    }

    /// `CG[ID,LINT]` 常见更新形态的宿主快路径(Plan IR 特化 `CG` 调用)。
    ///
    /// 与通用路径逐项同语义:先执行 `on_domain` 的帧/定位上下文设置,再走
    /// `try_apply_cg_lint_parts`;任何不满足(组层/转场层/层不存在/trace
    /// 开启)都返回 `false`,由 VM 回退通用 `apply_domain` 路径处理。
    pub fn apply_cg_lint_fast_int(
        &mut self,
        id: &[u8],
        lint: i64,
        frame: u64,
        script: Option<u32>,
        pc: Option<u32>,
    ) -> bool {
        if gfx_cmd_trace() {
            return false;
        }
        let Some(lint_name) = self.cg_lint_name.clone() else {
            return false;
        };
        self.invalidate_frame();
        self.frame = frame;
        self.cur_call = script.zip(pc);
        self.cur_call_cmd.clear();
        self.cur_call_cmd.push_str("CG");
        let applied =
            self.try_apply_cg_lint_parts(id, EngineValue::Int(lint), lint_name);
        self.cur_call = None;
        applied
    }

    /// `CG[ID=..., LINT=<整数>]` 更新已存在图像层的热路径。
    ///
    /// 只跳过通用参数解析/SmallVec/`apply_layer_params` 扫描;语义与通用路径
    /// 相同(状态重置、LINT 留档、emote 探测)。任一条件不满足返回 `false`,
    /// 调用方走完整通用路径且此函数未写状态。
    fn try_apply_cg_lint_fast(&mut self, args: &[ArgValue]) -> bool {
        if args.len() != 2 {
            return false;
        }
        let mut id: Option<&[u8]> = None;
        let mut lint: Option<EngineValue> = None;
        let mut lint_name: Option<std::rc::Rc<str>> = None;
        for a in args {
            let Some(name) = self
                .cg_names
                .get(usize::from(a.slot))
                .and_then(|x| x.as_deref())
            else {
                return false;
            };
            match name {
                "ID" => match &a.value {
                    Value::Str(b) => {
                        if b.ends_with(b"/") {
                            return false;
                        }
                        id = Some(b.as_slice());
                    }
                    _ => return false,
                },
                "LINT" => {
                    let v = EngineValue::from_value(&a.value);
                    if v.as_int().is_none() {
                        return false;
                    }
                    lint = Some(v);
                    lint_name = self.cg_names.get(usize::from(a.slot)).cloned().flatten();
                }
                _ => return false,
            }
        }
        let (Some(id), Some(lint), Some(lint_name)) = (id, lint, lint_name) else {
            return false;
        };
        self.try_apply_cg_lint_parts(id, lint, lint_name)
    }

    fn try_apply_cg_lint_parts(
        &mut self,
        id: &[u8],
        lint: EngineValue,
        lint_name: std::rc::Rc<str>,
    ) -> bool {
        if id.ends_with(b"/") {
            return false;
        }
        let parsed = path::normalize(id, None, false);
        let Some(node) = self.nodes.get_mut(&parsed.path) else {
            return false;
        };
        if node.layer.is_group()
            || node
                .layer
                .transition
                .as_ref()
                .is_some_and(|t| t.tid_raw.is_some())
        {
            return false;
        }
        let layer = Arc::make_mut(&mut node.layer);
        layer.param_status = LayerStatus::Executable;
        if layer.extra.get(&*lint_name) != Some(&lint) {
            layer.extra.insert(lint_name, lint);
        }
        if layer.extra.contains_key("MODE") {
            mark_param_unimplemented(layer, "gfx.blend.unsupported");
        } else {
            match layer.blend.confidence() {
                BlendConfidence::Unverified => {
                    mark_param_unimplemented(layer, "gfx.blend.unverified")
                }
                BlendConfidence::Unimplemented => {
                    mark_param_unimplemented(layer, "gfx.blend.unsupported")
                }
                _ => {}
            }
        }
        let need_emote = matches!(layer.texture, TextureRef::Asset(_));
        layer.refresh_status();
        if need_emote {
            self.note_emote_layer(&parsed.path);
        }
        true
    }

    fn apply_cg_inner(&mut self, args: &[ArgValue]) {
        if self.try_apply_cg_lint_fast(args) {
            return;
        }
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
        // `FILE` 在解析期直接取走:旧路径先 `EngineValue::from_value` clone
        // 一次、`take_file` 再 clone 成 `TextureRef::Asset`,每个 `CG[FILE]`
        // 两次堆分配;这里只 clone 一次,且保持首 FILE 语义与诊断顺序
        // (类型错误仍延迟到 `file_diags` 统一入账)。
        let mut file: Option<TextureRef> = None;
        let mut file_seen = false;
        let mut file_diags: Vec<Diag> = Vec::new();
        let mut has_mid = false;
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
                "FILE" => {
                    if !file_seen {
                        file_seen = true;
                        file = match &a.value {
                            Value::Str(b) if b.is_empty() => Some(TextureRef::SolidBlack1x1),
                            Value::Str(b) => Some(TextureRef::Asset(b.clone())),
                            _ => {
                                file_diags.push(error::recoverable(
                                    error::code::ARG_TYPE,
                                    "参数 `FILE` 期望字符串",
                                ));
                                None
                            }
                        };
                    }
                }
                _ => {
                    if &*name == "MID" {
                        has_mid = true;
                    }
                    params.push((name, EngineValue::from_value(&a.value), a.offset));
                }
            }
        }
        let Some(id) = id else {
            self.push_diag(
                "CG",
                error::recoverable(error::code::ARG_MISSING, "CG 缺 ID(无法定位图层)"),
            );
            return;
        };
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
        let had_file = file.is_some();
        let trailing = id.ends_with(b"/");
        let parsed = path::normalize(&id, idno, trailing);
        let is_dir = parsed.is_dir;
        for d in file_diags {
            self.push_diag("CG", d);
        }

        let existing_node = self.nodes.get(&parsed.path);
        let existing = existing_node.map(|n| n.layer.is_group());
        let existing_rect = existing_node.and_then(|n| n.layer.display_rect);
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
            if has_mid {
                self.record_mask_op(&parsed.path, &params);
            }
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
                self.create_image_with_blank(&parsed.path, texture, None, dir_shaped_file);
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
            let blank_fill = if dir_shaped_file {
                [0, 0, 0, 0]
            } else {
                crate::surface::TRANSPARENT_GRAY_RGBA
            };
            let surface_base = match &texture {
                TextureRef::Asset(k) => crate::surface::SurfaceBase::Asset {
                    key: k.clone(),
                    format: ImageFormat::Png,
                },
                _ if empty_file => crate::surface::SurfaceBase::Solid {
                    fill: Some(blank_fill),
                    size: Some(SizeU32 { width: 1, height: 1 }),
                },
                TextureRef::SolidBlack1x1 => crate::surface::SurfaceBase::Solid {
                    fill: Some(blank_fill),
                    size: replacement_size,
                },
                _ => crate::surface::SurfaceBase::Empty,
            };
            self.surface_reset_base(&parsed.path, surface_base, replacement_size, None);
            self.transition_mask_base.remove(&parsed.path);
            self.transition_mask_transform.remove(&parsed.path);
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
            // 新纹理 = 干净像素面:之前 `CGACT[TEXT]` 的绘制项随之作废。
            self.clear_auto_text_glyphs(&parsed.path);
        }

        // 单轴 `SX/SY` 的缺省轴要取 COPY 区域矩形(官方读 `+0x78/+0x7c`
        // 的当前值),不能取 COPY 前遗留的 `Image.size`。`Some(None)` 保留
        // “有矩形但当前不可解析”的权威性,避免回落到旧尺寸。
        let copy_rect = if had_file {
            None
        } else {
            existing_rect.map(|id| self.snapshot_display_size(id))
        };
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
        // `FILE=""`/无图像层:`CG SX/SY` 把层矩形写成显示尺寸(官方参数
        // 写在装载分支之后),透明/实色符号表面随之铺到该尺寸。旧模型在
        // 绘制期按 `layer.image_size()` 铺开;命令时刻表面必须同步尺寸。
        let solid_reset = if existing.is_none() || had_file {
            self.nodes.get(&parsed.path).and_then(|node| {
                if matches!(
                    node.layer.texture,
                    TextureRef::SolidBlack1x1 | TextureRef::None
                ) {
                    node.layer.image_size().and_then(|size| {
                        (size.width > 1 || size.height > 1)
                            .then_some((size, node.layer.fill))
                    })
                } else {
                    None
                }
            })
        } else {
            None
        };
        if let Some((size, layer_fill)) = solid_reset {
            let fill = if dir_shaped_file {
                [0, 0, 0, 0]
            } else {
                crate::surface::TRANSPARENT_GRAY_RGBA
            };
            self.surface_reset_base(
                &parsed.path,
                crate::surface::SurfaceBase::Solid {
                    fill: Some(fill),
                    size: Some(size),
                },
                Some(size),
                layer_fill,
            );
        }
        if has_mid {
            self.record_mask_op(&parsed.path, &params);
        }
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
        let has_mask_texture = self.nodes.get(&mask_path).is_some_and(|n| {
            matches!(
                n.layer.texture,
                TextureRef::Asset(_)
                    | TextureRef::Snapshot(_)
                    | TextureRef::SolidBlack1x1
                    | TextureRef::Movie { .. }
            )
        });
        let status = match (has_mask_texture, target_size) {
            (true, _) => {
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
            (false, _) => OpStatus::Unimplemented("gfx.mask.source.unsupported"),
        };
        let source_alpha = self
            .nodes
            .get(&mask_path)
            .map(|n| n.layer.alpha)
            .unwrap_or(256); // 缺省
        self.emit_image_surface(
            target,
            &mask_path,
            None,
            None,
            "mask_alpha",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            source_alpha,
            target_alpha,
            status,
        );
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
        for id in &removed {
            self.surface_destroy(id);
        }
        // 文本层被删除 ⇒ 已提交字形一并清(层表面消失)。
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

    /// CGACT 组/根 `ID` 的命令内重算(官方 `0x42c400→0x408b1d(group,1)`)。
    ///
    /// 只对 `ID` 解析为已有组/根时执行;普通图像层、缺层、无会话时不触发,
    /// 也不改更新阶段 deferred pending 的「上一更新阶段结果」语义。
    fn compose_cgact_group_if_needed(&mut self, source: &LayerId, source_is_dir: bool) {
        if !source_is_dir {
            return;
        }
        let Some(session) = self.surface_session.clone() else {
            return;
        };
        if !self
            .nodes
            .get(source)
            .is_some_and(|node| node.layer.is_group())
        {
            return;
        }
        let frame = self.frame();
        // 本次投影携带当前层状态;重算完立刻释放帧缓存,后续动作改写目标层
        // 及帧末投影必须重新构建。
        self.invalidate_frame();
        let result = session.borrow_mut().compose_group_current(&frame, source);
        if let Err(diag) = result {
            self.push_diag("surface", diag);
        }
    }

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

        let paths: [Option<LayerId>; 4] = [0usize, 1, 2, 3].map(|i| {
            ids[i].map(|b| path::normalize(b, idnos[i], b.ends_with(b"/")).path)
        });
        let Some(source) = paths[0].clone() else {
            self.push_diag(
                "CGACT",
                error::recoverable(error::code::ARG_MISSING, "CGACT 缺 ID"),
            );
            return;
        };
        let dest = paths[1].clone().unwrap_or_else(|| source.clone());
        // 官方 CGACT 参数解析后、动作分派前(`0.495 0x42c5cf..0x42c61d`,
        // `0.479 0x4289be..0x428a0c`):`ID`(槽 0)以 `/` 结尾解析为组/根时,
        // 先把该组整面标脏、应用 pending E/A(`0x42c400`/`0x4285ec`),
        // 再立即 `0x408b1d(group,1)`(经 `0x42c3ed`/`0x433ac1`)重算组表面。
        // 因此 `CGACT[COPY2=1 ID=":/W0/" ID2=...]` 在动作执行瞬间读到的
        // W0 `+0x90` 已包含同 tick 之前的 `CG[E=0]`/`CG[A]` 等修改;普通层 ID
        // 不触发(官方返回 0 跳过此块),其他命令也不做命令时刻屏幕合成。
        let source_is_dir = ids[0].is_some_and(|b| b.ends_with(b"/"));
        self.compose_cgact_group_if_needed(&source, source_is_dir);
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
        // 需要在输出时加上目标层最终位置(见 直接表面命令 图像参数)。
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

    /// 命令时刻快照 `id` 是否可物化。
    ///
    /// COPY 在命令体内已写定像素(EVID-T-15),快照是独立不可变版本;当前
    /// 表面存储路径始终可物化,无需按目标层当前指向重新推导。
    fn snapshot_materializable(&self, _id: CopyId, _depth: u8) -> bool {
        true
    }

    /// 目标层最近一次可执行写入是否为整层透明清面且随后无覆盖写入
    /// (用于缺源全复制的等价处理;不是一般“缺源就清空”规则)。
    fn copy_target_is_clear(&self, dest: &LayerId) -> bool {
        if !self.nodes.contains_key(dest) {
            return false;
        }
        if self.text_surface.layer.as_ref() == Some(dest)
            && !self.text_surface.glyphs.is_empty()
        {
            return false;
        }
        self.cleared_layers.contains(dest)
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
        // 按窗口表推断为屏幕源。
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
        let copy_id = CopyId(self.next_copy());
        // `TEXCOPY`/`TEXSSCOPY` 走官方 PASTESPRITE/GETSS,不是纹理 blit;
        // 它们不产生 `Snapshot`,也不得改写目标层纹理(见下方 REA 注释)。
        let texture_copy = matches!(kind, CopyKind::TexCopy | CopyKind::TexSsCopy);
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
        if status == OpStatus::Executable {
            let surface_source = if source_is_screen {
                crate::surface::SurfaceSource::Root
            } else if source_is_group {
                crate::surface::SurfaceSource::Group(source.clone())
            } else {
                crate::surface::SurfaceSource::Layer(source.clone())
            };
            self.surface_copy(copy_id.0, dest, surface_source, region, kind);
        }
        if texture_copy {
            // 目标层保持原纹理/状态:官方会写表面,内核未实现时至少不丢层。
            // 不把未取证 Copy 记为可执行(frame() 不会发射),避免空快照覆盖。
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
        if kind == CopyKind::Copy {
            let attrs = Arc::clone(&self.nodes[source].layer);
            if let Some(node) = self.nodes.get_mut(dest) {
                copy_attributes(&attrs, Arc::make_mut(&mut node.layer));
            }
        }
        // 可执行 COPY 整面覆写目标层像素;同步清理该层旧文本投影记录
        // (命令时刻表面像素由 COPY 命令写入)。源 = 目标的自复制不覆写。
        if status == OpStatus::Executable && dest != source {
            self.clear_auto_text_glyphs(dest);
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
        {
            let meta = self.snapshot_meta.entry(copy_id).or_default();
            if let Some(size) = snap_size {
                meta.size = Some(size);
            }
            if let Some(origin) = snap_origin {
                meta.origin = Some(origin);
            }
            // 区域即使源尺寸未知也要留下:资产头晚到时按它换算显示矩形。
            meta.region = Some(region);
            if let Some(source) = snap_source {
                meta.source = Some(source);
            }
            if let Some(file) = snap_file {
                meta.file = Some(file);
            }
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
            self.prune_snapshot_meta();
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
        let blend_value = EngineValue::Int(blend.clamp(0, 256));
        let blend2_value = blend2.map(|v| EngineValue::Int(v.clamp(0, 256)));
        self.emit_image_surface(
            &dst,
            from,
            Some(&to),
            mask.as_ref(),
            action.name(),
            Some(&blend_value),
            blend2_value.as_ref(),
            None,
            None,
            x,
            y,
            None,
            None,
            false,
            false,
            // 过渡族不是合并族,层 alpha 不参与它的 lerp
            // (`SET` 就是混合比例);显式写 256 表示恒等,避免下游误用。
            256,
            256,
            OpStatus::Executable,
        );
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
        // SWAP/SWAP2 交换层身份/表面;文本投影随后续层交换。
        let mode = if image_only { 1 } else { 2 };
        self.surface_swap(source, dest, mode);
    }

    /// `CGACT[TEXT=1]`:把一段字符串登记为图层的**持久**绘制项。
    ///
    /// 引擎在命令处理器里把字画进图层像素(手册「操作を行うと元のイメージ
    /// には戻せません」;REA `0x404398 → 0x4046fc → 0x404914 → 0x4056b8`
    /// 按 SET 1/9/3 次合成进表面字节),画一次即常驻。重复命令非幂等
    /// (`DRAWMODE=1` 会加深),因此逐条登记、不做同参去重(DIV-GFX-058)。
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
        };
        self.push_text_draw(target, draw);
    }

    /// 把一条文本绘制项在命令时刻直接写入目标层表面。
    fn push_text_draw(&mut self, target: &LayerId, draw: TextDraw) {
        self.cleared_layers.remove(target);
        self.surface_text(target, &draw);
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
        // `SIZE*` 的目标尺寸官方上限 0x2000；超限在修改源/目标层前拒绝
        // （官方返回 -1 并保留旧表面/旧矩形）。
        let validated_scale: Option<SizeU32> = if action.is_scale() {
            match (sx, sy) {
                (Some(w), Some(h)) if w > 0.0 && h > 0.0 => {
                    let (rw, rh) = (w.round(), h.round());
                    if !rw.is_finite() || !rh.is_finite() {
                        None
                    } else if rw > crate::texture::MAX_SURFACE_DIM as f64
                        || rh > crate::texture::MAX_SURFACE_DIM as f64
                    {
                        self.push_diag(
                            "CGACT",
                            error::recoverable(
                                error::code::SURFACE_TOO_LARGE,
                                format!(
                                    "SIZE 目标尺寸 {rw}x{rh} 超过官方上限 {}",
                                    crate::texture::MAX_SURFACE_DIM
                                ),
                            ),
                        );
                        return;
                    } else {
                        Some(SizeU32 {
                            width: rw.max(1.0) as u32,
                            height: rh.max(1.0) as u32,
                        })
                    }
                }
                _ => None,
            }
        } else {
            None
        };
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
            let explicit_size = validated_scale;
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
        // 外字链不再降级成层末 `TextDraw.image`;`SIZE2/MEIDO/MERGE2`
        // 作为普通命令在表面存储按命令序执行(报告 §2/§12)。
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
        let image_action = action.clone();
        // 官方模糊族把源层 `[+0x86]` 当第 9 个参数(`0x430191`),命令到达时
        // 取值 ⇒ 在命令时刻固定下来(后续层状态变化不影响本次加工)。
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
        // 基数取**执行前**的尺寸并随表面命令记录:命令执行后若按已更新
        // 的矩形重建 1×1 符号表面,会把增量再加一遍。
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
                if new_w >= 1
                    && new_h >= 1
                    && new_w <= i64::from(crate::texture::MAX_SURFACE_DIM)
                {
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
        let full_zero_clear = executable
            && matches!(image_action, ImageAction::RectPaint3)
            && set.as_ref().and_then(EngineValue::as_int) == Some(0)
            && x.is_none()
            && y.is_none()
            && x2.is_none()
            && y2.is_none()
            && !region_from_fixed;
        let target_id = target.as_ref().unwrap_or(&source);
        if executable {
            // 配对 mask 的转场采样依据(旧 v1 `transition_mask_base` /
            // `transition_mask_transform` 的等价增量维护):
            // - `SIZE/SIZE2` 写入配对层:记录源层基图(图案资产本体),
            //   源层表面上的 REVERSE 等显示加工不进入转场;
            // - 配对层自身的 REVERSE/HORIZONTAL/VERTICAL 只翻转采样变换。
            if matches!(
                image_action,
                ImageAction::SizeNearest | ImageAction::SizeBilinear
            ) {
                let base = self
                    .nodes
                    .get(&source)
                    .map(|n| n.layer.texture.clone())
                    .filter(|t| !matches!(t, TextureRef::None | TextureRef::SolidBlack1x1));
                if let Some(base) = base {
                    self.transition_mask_base.insert(target_id.clone(), base);
                }
            }
            match image_action {
                ImageAction::Reverse => {
                    let t = self
                        .transition_mask_transform
                        .entry(target_id.clone())
                        .or_default();
                    t.reverse = !t.reverse;
                }
                ImageAction::Horizontal => {
                    let t = self
                        .transition_mask_transform
                        .entry(target_id.clone())
                        .or_default();
                    t.flip_h = !t.flip_h;
                }
                ImageAction::Vertical => {
                    let t = self
                        .transition_mask_transform
                        .entry(target_id.clone())
                        .or_default();
                    t.flip_v = !t.flip_v;
                }
                _ => {}
            }
        }
        self.emit_image_surface(
            target_id,
            &source,
            None,
            None,
            action.name(),
            set.as_ref(),
            set2.as_ref(),
            sx,
            sy,
            x,
            y,
            x2,
            y2,
            region_from_fixed,
            alpha_aware,
            source_layer_alpha,
            target_layer_alpha,
            status,
        );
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
            if let Some(size) = validated_scale {
                if let Some(t) = target.as_ref() {
                    if let Some(node) = self.nodes.get_mut(t) {
                        let layer = Arc::make_mut(&mut node.layer);
                        layer.kind = LayerKind::Image { size: Some(size) };
                        // SIZE 写目标矩形后,COPY 矩形不再代表当前层。
                        layer.display_rect = None;
                    }
                }
            }
        }
        // 跟踪「目标层当前是否为整层透明清面」:命令时刻更新;任何非清面
        // 可执行写入/文本都会取消该状态。
        if let Some(t) = target.as_ref() {
            if executable {
                if full_zero_clear {
                    self.cleared_layers.insert(t.clone());
                } else {
                    self.cleared_layers.remove(t);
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
            // 已执行的图像加工由 `SurfaceStore` 按命令序改写目标层表面
            // (`CGACT[TEXT]` 也是同一表面上的命令时刻写入,像素不被此分支
            // 改变)。纯颜色滤镜与局部叠加族保留自动文本字形投影,其余
            // 图像加工清理该层的自动文本投影。
            if color_only {
                return;
            }
            if keeps_text_on_composite {
                return;
            }
            if let Some(t) = target {
                self.clear_auto_text_glyphs(&t);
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
                    // 早先按 clamp(REA `0x444620..0x44464a`)把 -1 落成纯黑,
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

    /// 层像素被重写时清理自动文本的已提交字形投影并递增布局修订号。
    ///
    /// 像素本身由 `SurfaceStore` 命令时刻写入;这里只让 `frame.text_layout`
    /// 的自动文本元数据与层表面变化保持同步。
    fn clear_auto_text_glyphs(&mut self, id: &LayerId) {
        if self.text_surface.layer.as_ref() == Some(id) {
            self.text_surface.glyphs.clear();
            self.text_surface.rev = self.text_surface.rev.wrapping_add(1);
        }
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
        self.transition_mask_base.remove(path);
        self.transition_mask_transform.remove(path);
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
        self.create_image_with_blank(path, texture, size, false);
    }

    fn create_image_with_blank(
        &mut self,
        path: &LayerId,
        texture: TextureRef,
        size: Option<SizeU32>,
        blank_transparent: bool,
    ) {
        if self.nodes.contains_key(path) {
            return;
        }
        self.missing_cg_reported.remove(path);
        self.transition_mask_base.remove(path);
        self.transition_mask_transform.remove(path);
        let base = match &texture {
            TextureRef::Asset(k) => crate::surface::SurfaceBase::Asset {
                key: k.clone(),
                format: ImageFormat::Png,
            },
            TextureRef::SolidBlack1x1 => crate::surface::SurfaceBase::Solid {
                fill: Some(if blank_transparent {
                    [0, 0, 0, 0]
                } else {
                    crate::surface::TRANSPARENT_GRAY_RGBA
                }),
                size,
            },
            _ => crate::surface::SurfaceBase::Empty,
        };
        self.surface_create(path, base, size, None);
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
                self.transition_mask_base.remove(&p);
                self.transition_mask_transform.remove(&p);
                // 只移除层节点;历史表面版本由 SurfaceStore/快照引用计数
                // 维护,重新建同名层时创建新 epoch 表面。
                stack.extend(node.children);
            }
        }
        if let Some(parent) = path::parent(path).filter(|p| !path::is_root(p)) {
            if let Some(p) = self.nodes.get_mut(&parent) {
                p.children.remove(path);
            }
        }
        self.prune_snapshot_meta();
        removed
    }

    fn sorted_children(
        &self,
        parent: Option<&LayerId>,
        _cache: &mut ProbeCache,
    ) -> std::rc::Rc<[LayerId]> {
        let key = parent.cloned();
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
        // 子集签名:成员 + (z,seq,id)。签名不变直接复用跨帧排序结果;
        // 结构/z 改变时重排。只扫描直接子层,不重排整棵 500+ 层树。
        let mut sig = 0xcbf2_9ce4_8422_2325u64;
        sig ^= ids.len() as u64;
        sig = sig.wrapping_mul(0x0000_0100_0000_01b3);
        for id in &ids {
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            for b in node.layer.id.as_bytes() {
                sig ^= u64::from(*b);
                sig = sig.wrapping_mul(0x0000_0100_0000_01b3);
            }
            sig ^= node.layer.z as u64;
            sig = sig.wrapping_mul(0x0000_0100_0000_01b3);
            sig ^= node.layer.seq;
            sig = sig.wrapping_mul(0x0000_0100_0000_01b3);
        }
        if let Some((cached_sig, sorted)) = self.sorted_cache.borrow().get(&key) {
            if *cached_sig == sig {
                return std::rc::Rc::clone(sorted);
            }
        }
        // 预先取 (z,seq,id) 键,排序比较期不再查表 / 分配。
        let mut keyed: Vec<(i64, u64, LayerId)> = ids
            .into_iter()
            .filter_map(|id| {
                let layer = &self.nodes.get(&id)?.layer;
                Some((layer.z, layer.seq, id))
            })
            .collect();
        // `seq` 全局唯一 ⇒ 键全序,不稳定排序结果相同(发射顺序不变)。
        keyed.sort_unstable();
        let sorted: std::rc::Rc<[LayerId]> =
            keyed.into_iter().map(|(_, _, id)| id).collect::<Vec<_>>().into();
        self.sorted_cache
            .borrow_mut()
            .insert(key, (sig, std::rc::Rc::clone(&sorted)));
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
    /// `produced` 由调用方算一次传进来:全量扫描可见层/表面来源在组多时
    /// 会退化成本帧 `组数 × 表面数`;`frame()` 期间集合不变,提到循环外
    /// 语义等价。
    fn build_group_passes(
        &self,
        out: &mut Vec<Pass>,
        emitted: &mut rustc_hash::FxHashSet<LayerId>,
        cache: &mut ProbeCache,
    ) {
        // 后序:进入节点时先压“展开”标记,再压子节点;展开时记录组。
        // 普通图像叶子没有离屏 pass，也不可能包含组。带子层的图像仍需遍历。
        let needs_visit = |id: &LayerId| {
            self.nodes
                .get(id)
                .is_some_and(|n| n.layer.is_group() || !n.children.is_empty())
        };
        let mut order: Vec<LayerId> = Vec::new();
        let mut stack: Vec<(LayerId, bool)> = self
            .sorted_children(None, cache)
            .iter()
            .rev()
            .filter(|id| needs_visit(id))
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
                if needs_visit(child) {
                    stack.push((child.clone(), false));
                }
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
            self.emit_children_ops(&id, &mut ops, emitted, cache);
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
        // 叶子无需创建遍历栈，也无需对子层空集排序。
        if node.children.is_empty() {
            self.emit_image_layer(node, out, cache);
        } else {
            self.emit_image_subtree(id, out, emitted, cache);
        }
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
            mask_transform: MaskTransform::default(),
            layer: l,
        }))
    }

    fn emit_children_ops(
        &self,
        parent: &LayerId,
        out: &mut Vec<Op>,
        emitted: &rustc_hash::FxHashSet<LayerId>,
        cache: &mut ProbeCache,
    ) {
        for child in self.sorted_children(Some(parent), cache).iter() {
            self.emit_node_ops(child, out, emitted, cache);
        }
    }


    /// 图像节点及其非组后代的绘制顺序 = 引擎后序:子层全部先于本层。
    /// 组子节点只输出 `Op::Group`(其内部在本组的 Offscreen pass)。
    fn emit_image_subtree(
        &self,
        id: &LayerId,
        out: &mut Vec<Op>,
        emitted: &rustc_hash::FxHashSet<LayerId>,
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
                    self.emit_image_layer(node, out, cache);
                }
            }
        }
    }

    fn emit_image_layer(&self, node: &Node, out: &mut Vec<Op>, cache: &mut ProbeCache) {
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
        let has_surface = !matches!(node.layer.texture, TextureRef::None);
        // `A<=0` + Normal + 无过渡在软合成器里本来就跳过
        // (`compose.rs draw_image`);同样条件在这里直接不进
        // 呈现 op,避免 ERIS 精灵池按脚本建立的数百个 A=0
        // 缓冲层(`es.SP.DRAW` 每批 100 个 `CG[ID=... A=0]`)
        // 每帧占用投影/规划/绘制。保持 status/parts 检查可执行,
        // 不吞掉未实现字段的诊断。
        let transparent_normal = node.layer.alpha <= 0
            && node.layer.transition.is_none()
            && node.layer.blend.engine_effective() == BlendMode::Normal
            && node.layer.parts.is_empty()
            && matches!(node.layer.status, crate::layer::LayerStatus::Executable)
            && matches!(node.layer.texture_status, crate::layer::LayerStatus::Executable);
        if node.layer.visible && has_surface && !transparent_normal {
            out.push(self.op_for_layer(&node.layer, cache));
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
                    // 官方 `YS_Texture2` 取配对层**基图**(层 `+0x21c`),
                    // 不是 CGACT 加工表面(`+0x90`)。配对层是空壳、图案由
                    // SIZE 从另一层做进表面时,基图 = 图案资产本体。
                    let to_base = self.transition_mask_base(tid);
                    // 只有走基图时才需要补 mask 的显示变换;若后端回退到
                    // 加工表面(`to_layer`),那步 REVERSE 已经算在表面里,
                    // 再应用一次会把 mask 反回去。
                    let mask_transform = if to_base.is_some() {
                        self.transition_mask_transform
                            .get(tid)
                            .copied()
                            .unwrap_or_default()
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

    /// 配对层的基图:层自身有真实基图时直接用;空壳层用最近一次可执行
    /// `SIZE/SIZE2` 写入它的源层基图(`SPLTRBUF` 的图案资产本体)。
    fn transition_mask_base(&self, tid: &LayerId) -> Option<TextureRef> {
        let node = self.nodes.get(tid)?;
        if !matches!(
            node.layer.texture,
            TextureRef::None | TextureRef::SolidBlack1x1
        ) {
            return Some(node.layer.texture.clone());
        }
        self.transition_mask_base.get(tid).cloned()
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

    /// 记录表面执行端口错误(诊断,不改变已提交表面)。
    pub fn push_surface_error(&mut self, d: Diag) {
        self.push_diag("surface", d);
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

    #[allow(clippy::too_many_arguments)]
    fn emit_image_surface(
        &mut self,
        target: &LayerId,
        source: &LayerId,
        source2: Option<&LayerId>,
        source3: Option<&LayerId>,
        action: &str,
        set: Option<&EngineValue>,
        set2: Option<&EngineValue>,
        sx: Option<f64>,
        sy: Option<f64>,
        x: Option<f64>,
        y: Option<f64>,
        x2: Option<f64>,
        y2: Option<f64>,
        region_from_fixed: bool,
        alpha_aware: bool,
        source_alpha: i16,
        target_alpha: i16,
        status: OpStatus,
    ) {
        let source = crate::surface::SurfaceSource::Layer(source.clone());
        let source2 = source2.map(|id| crate::surface::SurfaceSource::Layer(id.clone()));
        let source3 = source3.map(|id| crate::surface::SurfaceSource::Layer(id.clone()));
        let executable = status == OpStatus::Executable;
        // `FX/FY/FX2/FY2` 是「源坐标 − 位置小数部分」的定点补偿;命令时刻
        // 按目标层当前位置还原绝对源坐标再交给表面存储。
        let (mut px, mut py, mut px2, mut py2) = (x, y, x2, y2);
        if region_from_fixed {
            if let Some(node) = self.nodes.get(target) {
                let (fx, fy) = (node.layer.transform.x.fract(), node.layer.transform.y.fract());
                px = px.map(|v| v + fx);
                px2 = px2.map(|v| v + fx);
                py = py.map(|v| v + fy);
                py2 = py2.map(|v| v + fy);
            }
        }
        let params = crate::surface::ImageParams {
            set: set.and_then(EngineValue::as_int),
            set2: set2.and_then(EngineValue::as_int),
            sx,
            sy,
            x: px,
            y: py,
            x2: px2,
            y2: py2,
            source_alpha,
            target_alpha,
            alpha_aware,
            executable,
            reject_reason: match status {
                OpStatus::Unimplemented(reason) => Some(reason),
                OpStatus::Executable => None,
            },
        };
        self.surface_image(target, source, source2, source3, action, params);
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

/// 统计同一命令里被置位的图像动作数(不分配 BTreeSet)。
///
/// 旧实现每条 `CGACT` 构造两次 `BTreeSet<&str>`(active_params 被
/// count_image_actions 与 first_image_action 各调一次);参数通常 1–4 个,
/// 直接线性扫描即可,保持“同名动作只计一次”的语义。
fn count_image_actions(params: &[(std::rc::Rc<str>, EngineValue, bool)]) -> usize {
    IMAGE_ACTIONS
        .iter()
        .filter(|(candidate, _)| {
            params
                .iter()
                .any(|(name, v, _)| &**name == *candidate && value_truthy(v))
        })
        .count()
}

fn first_image_action(
    params: &[(std::rc::Rc<str>, EngineValue, bool)],
) -> Option<(&'static str, ImageAction)> {
    // 参数顺序即编译器窗口顺序;取第一个出现的动作。
    for (name, v, _) in params {
        if !value_truthy(v) {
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
        font_name: draw.font_name.clone(),
        font_no: draw.font_no,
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
                if layer.extra.get(&**name) != Some(value) {
                    layer.extra.insert(std::rc::Rc::clone(name), value.clone());
                }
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
