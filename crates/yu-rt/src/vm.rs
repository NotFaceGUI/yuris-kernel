//! 运行核:启动链、按名分派、执行位管理。
//!
//! # 启动链(引擎顺序)
//!
//! 旁线 `format-vm-opcodes.md` §3.1(`FUN_00465214`,0.495 `yu-ris.exe`
//! sha256 `4f5eefa3…`):`yse → ysc(+建 opcode 表) → yst → yst_list → ysv →
//! (校验) → ysl → 查入口标签 → 建任务 → 装载脚本`。
//!
//! 本实现按同一顺序,但**所有表来自工程数据**([`TableSet::load`] 缺表拒启),
//! 入口标签名由 [`BootConfig::entry_label`] 给出(默认 `SYSTEM_START`,
//! 见 `data/script/system_start.yst` 与手册 `other/label.html`)。
//!
//! # 分派
//!
//! 引擎 `DAT_007ace20[opcode]`;opcode = 工程 ysc 表下标。本内核:
//! `opcode → 命令名(工程 ysc)→ 处理器`。表里没有该 opcode ⇒ `rt.cmd.unknown`;
//! 有名字但未注册处理器 ⇒ `rt.cmd.unimplemented`(挂号,不静默)。
//!
//! # 执行位
//!
//! 引擎任务记录自带脚本号/pc/块栈/循环栈(§3.2),链序由单一扁平任务链决定
//! (旁线 §3.2b)。本实现把每个任务的执行位存进 `exec: BTreeMap<TaskId,
//! ExecState>`,单步时取出、执行、放回——这是**工程形态**(参考
//! `<repo-old>/crates/yuris-vm/src/driver.rs` 的 `swap_exec`),不影响可观测语义。

use std::collections::BTreeMap;

use rustc_hash::FxHashMap;
use std::rc::Rc;
use std::time::Instant;

use yu_format::text::{CodecConfig, DisplayConfig};
use yu_log::{Boundary, Diag, LogSink, MemorySink};

use crate::code;
use crate::diag;
use crate::event::VmEvent;
use crate::expr::{Evaluator, LValue, VarAccess};
use crate::input::{InputBinding, InputState, InputTimeline};
use crate::tables::{TableSet, VarRecord, WindowRec};
use crate::task::{
    ChainReport, Effect, Scheduler, StepOutcome, TaskExecutor, TaskNode, TaskSeed, TaskView,
    MAIN_TASK_ID,
};
use crate::value::{ElemType, Value, VarRef, VarSpace, VariableStore};

pub(crate) mod handlers;
mod plan_exec;
pub use handlers::HandlerKind;

/// 事件队列默认容量。按每帧数千事件的量级留足余量,
/// 同时保证长跑有界;需要完整全量事件流的调用方用 [`Vm::take_events`]/
/// [`Vm::drain_events`] 在帧间取走。
pub const DEFAULT_EVENT_CAPACITY: usize = 1 << 20;

/// `VARACT[INIT]` 掩码组合数:3 个类型族 × 4 位(`G_*1..4`)= 2^12。
/// 键 = `masks[0] | masks[1]<<4 | masks[2]<<8`。
const GLOBAL_RESTORE_KEYS: usize = 1 << 12;

/// 表达式窗口解码缓存上限(工程护栏,不是引擎常量):脚本窗口种类有限,
/// 超过即整体清空重建,避免长跑无界增长。
const DECODE_CACHE_CAP: usize = 200_000;
/// 命令缓存按脚本号/pc 直接下标;超出这些上限的畸形输入不走缓存,
/// 交给 `fill_cmd` 的边界检查报错(避免巨型 `Vec` 分配)。
const CMD_CACHE_SCRIPT_MAX: usize = 1 << 16;
const CMD_CACHE_PC_MAX: usize = 1 << 20;

/// 宿主注入的**本地**日期时间(`@_TIME` 的手册语义 = 系统本地时间)。
///
/// 内核不直接读墙钟(A3):宿主启动时读一次系统本地时间,经
/// [`BootConfig::local_time`] 注入。`@_TIME(1,k)` 返回注入值本身,
/// `@_TIME(0,k)` 在其上叠加游戏逻辑流逝时间(`now_ms - start_ms`)。
///
/// `month` 1..=12、`day` 1..=31、`hour` 0..=23、`minute`/`second` 0..=59、
/// `millisecond` 0..=999;越界值由 [`HostLocalTime::new`] 拒绝。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostLocalTime {
    pub year: i64,
    pub month: i64,
    pub day: i64,
    pub hour: i64,
    pub minute: i64,
    pub second: i64,
    pub millisecond: i64,
}

impl HostLocalTime {
    /// 校验并构造。字段越界 ⇒ `None`(宿主必须给合法本地时间,不猜)。
    #[must_use]
    pub fn new(
        year: i64,
        month: i64,
        day: i64,
        hour: i64,
        minute: i64,
        second: i64,
        millisecond: i64,
    ) -> Option<Self> {
        if !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || !(0..=23).contains(&hour)
            || !(0..=59).contains(&minute)
            || !(0..=59).contains(&second)
            || !(0..=999).contains(&millisecond)
        {
            return None;
        }
        Some(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            millisecond,
        })
    }
}

/// 启动配置。
#[derive(Clone, Debug)]
pub struct BootConfig {
    /// 入口标签名(默认 `SYSTEM_START`)。
    pub entry_label: String,
    /// Plan IR 开关(默认关闭 = 旧参考解释器 oracle;opt-in)。
    ///
    /// `record_events=true` / 命令采样 / `debug_mode` 仍强制走旧参考解释器。
    pub plan_ir: bool,
    /// 帧率初值(脚本 `FPS[SET=…]` 可覆盖;手册 `system/fps.html`)。
    pub fps: u32,
    /// 注入时钟起点(毫秒)。
    pub start_ms: u32,
    /// 宿主本地时间基准(`@_TIME` 的年月日时分秒;`None` = 确定性注入时钟)。
    ///
    /// 真实运行宿主(`yu-cli` run/serve/desktop)在启动时读一次系统本地时间
    /// 填入;用例/trace/golden 保持 `None` ⇒ `@_TIME` 继续以 1970-01-01 UTC
    /// 为纪元的注入时钟计算(可复现,DIV-RT-009)。
    pub local_time: Option<HostLocalTime>,
    /// 每逻辑帧毫秒(`WAIT[TIME]` 与 `@_TIME` 同源)。
    pub frame_ms: u32,
    /// 脚本 XOR 密钥(默认 `CRC32("Yu-ris")`)。
    pub script_key: [u8; 4],
    /// `@_DEBUGMODE` 真值(来自工程 `projectconfig.txt`)。
    pub debug_mode: bool,
    /// `@_ARGV` 命令行参数。
    pub argv: Vec<Vec<u8>>,
    /// `@_SCREEN_COLOR` = 当前色深(bpp)。**宿主显示层注入**。
    ///
    /// 手册 `basic/svariable.html`:`@_SCREEN_COLOR | 現在の色数`;
    /// 引擎实现是显示初始化写入的全局 bpp。内核无显示栈 ⇒ 由宿主给值。
    pub screen_color: u32,
    /// 路径类系统变量(宿主注入;None = 未注入 ⇒ `Unimplemented`)。
    pub paths: HostPaths,
    /// 存档根的**真实**宿主路径(`paths.save_path` 是它的 CP932 投影)。
    ///
    /// 脚本字符串是 CP932 字节:含 CP932 外字符(如简体中文)的根在投影里
    /// 已是 `?`,而 `from_utf8_lossy` 解 CP932 字节还会把非 ASCII 换成
    /// `U+FFFD` —— 拿投影当真实路径查盘,`FILEINFO[EXIST]` 对存档恒 0
    /// (存档界面槽列表全空/全部 `New!`,槽号恒默认值)。
    ///
    /// `None` = 宿主未给:退回「投影按脚本编码解码后直接用」(仅当投影无损,
    /// 即路径全在 CP932 内时成立);含 CP932 外字符必须由宿主给真实根。
    pub save_root: Option<std::path::PathBuf>,
    /// 工程根的真实宿主路径(`paths.system_path` 的投影对应物;
    /// `FILEINFO[FOLDER EXIST]` 的相对路径基准)。`None` 语义同 [`Self::save_root`]。
    pub system_root: Option<std::path::PathBuf>,
    /// `@_MEDIA_READONLY`(手册:`読み込み専用メディア…起動した場合に１`)。
    ///
    /// 宿主判定:数据盘/存档盘是否可写。内核自己从不写游戏数据(A2),
    /// 所以这**不是**内核属性,必须由宿主注入。
    pub media_readonly: bool,
    /// `@_OS_SOUND`(手册:サウンド機能が利用可能=1/不可=0)。宿主音频层注入。
    pub os_sound: bool,
    /// `@_DXMODE`(工程 `YSCom.ycd` 声明,手册无页)。
    ///
    /// 语料用法(ERIS `es_first.yst` s10 pc81):`IF[@_DXMODE] { … CG[ID=DXBUF …] }`
    /// —— 非零时走 DirectX 缓冲图层分支。这是**宿主显示能力**,由平台层注入
    /// (wasm 后端应给 0;win 后端按实际 DX 模式给值)。见 DIV-RT-007。
    pub dx_mode: u32,
    /// `@_WINDOW_INIT_POS`(工程 `yscfg.dat` 第 10 个 int;REA `0x460b74` 写
    /// `[0x80133c]`,int getter `0x4276f3` 读)。
    ///
    /// `yscfg.dat` 是「エンジン設定.exe」的外部设置文件,不属于 `data.ypf`;
    /// 内核不读它 ⇒ 由宿主注入(缺省 0,与 ERIS 工程一致)。DIV-RT-047。
    pub window_init_pos: i64,
    /// `@_SAVE_PATH_TYPE`(手册无页;引擎读 `[0x801324]`)。
    ///
    /// 来源 = 游戏根 `yssfs.dat` 偏移 0x54 的 u32(只接受 0..=3,其余 0),
    /// 由宿主读文件后注入:0.495 `FUN_00460c80` 打开 `<app>\yssfs.dat` 用
    /// CRT `fread` 读 0x20 个 u32,取 `puVar2[0x15]` 写全局。int getter
    /// `FUN_00427350` case 112 = `MOVSX EBP,byte [0x801324]`。
    /// 缺省 0 = 文件缺失/全零(两种在官方都等价于 0)。
    pub save_path_type: i64,
    /// 存档盘剩余字节数(v555 `PRODUCT[COM=34]` 的宿主能力)。
    ///
    /// 官方 `0x45c1d0` 是 `GetDiskFreeSpaceExA(path, &free, …)`,结果写 LET。
    /// 该值不是引擎状态,必须由宿主按存档根计算;`None` = 宿主未提供,
    /// `PRODUCT[COM=34]` 写 0 并留 aligned-stub(不猜磁盘容量)。
    pub disk_free_bytes: Option<u64>,
    /// `MATH[RND]` 的 MT19937 种子(引擎用 `GetTickCount`,非确定)。
    /// 缺省 5489 = MT19937 参考种子,保证同输入同输出(DIV-RT-014)。
    pub rng_seed: u32,
    /// `MATH3D` 位置缩放(官方 0.474 HD 构建在投影前把
    /// `F3/F4/F13/F14/F22/F23` 乘 1.28;常量 `0x00572570`,
    /// 6 处引用全在 `FUN_00441a2c` 内)。
    ///
    /// 1.28 = 1024/800:游戏脚本(`es_Sprite` 的 `MAC.FOUT`)按 800×600
    /// 逻辑屏摆位(`(WINDOWINFO/2)/1.28`),官方引擎在 MATH3D 里乘回去。
    /// 0.495 SDK 的 `FUN_00448900` 没有这个缩放(800×600 语料 ⇒ 1.0),
    /// 所以它是**引擎构建级常量**,不是通用规则;默认 1.0。宿主可显式
    /// 覆盖(`math3d_scale`);未给时引擎扫描官方 exe 的构建指纹(唯一
    /// double 1.28 + 恰好 6 处引用,见 `yu_engine::math3d_scale`)自动
    /// 识别(证据:`docs/divergences/DIV-GFX-103` 与官方运行时 `SPL101`
    /// 层实测 `size=(1025,769) pos=(0,0)`)。
    pub math3d_position_scale: f64,
    /// `VARINFO[SJISCODE]` 的汉化补丁伪码(仅当官方 exe 确实把该处理体
    /// 改成固定返回值时由宿主注入)。
    ///
    /// 证据:`<v555-pieces>` 汉化 exe VA `0x455b10` 是 `mov eax,0x824F`,
    /// 官方 v555 原版 exe 仍是 `(lead << 8) | trail`。该伪码是**引擎构建
    /// 差异**,由宿主扫描官方 exe 指纹后注入(`yu_engine::sjis_remap`);
    /// `None` = 官方语义。不能按“词法器脚本里出现 CP932 范围常量”猜:
    /// 官方 v555 的剧本词法器同样按 CP932 前导范围编译,但它的
    /// `全角文字表示処理.txt`(字形页计算)依赖**真实字符码**;
    /// 把伪码全局注入会让所有汉字落到同一字形格(实机表现为一排点)。
    pub sjis_lead_remap: Option<u16>,
    /// 宽松兼容模式:`yscfg.ybn` 的标题长度按文件剩余字节截断,放行
    /// 第三方重打包写出的“长度=缓冲容量”损伤(仅 loose;strict 保持
    /// 官方布局裁决)。由宿主按 `--compat-mode` 注入。
    pub yscf_lenient: bool,
    /// 事件流记录开关(默认开;golden/测试/对拍依赖完整事件流)。嵌入宿主
    /// 跑真实游戏时可关:`Command` 事件的窗口预求值是分派热路径的最大开销
    /// (每个窗口求值两遍)。关闭时 `Diag` 事件与挂号计数照常产出。
    ///
    /// 关闭时还跳过 `Jump`(IF/ELSE/LOOP/LOOPEND 控制流)与 Graphics/Window
    /// `DomainCall` 的入队:前者是场景构建帧的数十万条纯诊断事件,后者已由
    /// 同步图形宿主在命令时刻消费;两者都不影响脚本/画面语义。
    pub record_events: bool,
    /// 三域 codec(执行层全局 `script`,显示默认 `text`,路径 `name`)。
    pub codecs: CodecConfig,
    /// 显示层逐脚本/逐载荷/隧道配置;只进 bytes→Unicode 边界。
    pub display: DisplayConfig,
    /// 运行时翻译表(宿主从 `translate.json` 装载;`None` = 零行为变化)。
    pub translation: Option<crate::translation::TranslationTable>,
}

/// 宿主注入的路径系统变量(`basic/svariable.html`)。
#[derive(Clone, Debug, Default)]
pub struct HostPaths {
    pub system_path: Option<Vec<u8>>,
    pub save_path: Option<Vec<u8>>,
    pub appdata_path: Option<Vec<u8>>,
    pub personal_path: Option<Vec<u8>>,
    pub project_path: Option<Vec<u8>>,
}

impl Default for BootConfig {
    fn default() -> Self {
        Self {
            entry_label: "SYSTEM_START".to_string(),
            plan_ir: false,
            fps: 60,
            start_ms: 0,
            local_time: None,
            frame_ms: 16,
            script_key: crate::tables::DEFAULT_SCRIPT_KEY,
            debug_mode: false,
            argv: Vec::new(),
            screen_color: 32,
            paths: HostPaths::default(),
            save_root: None,
            system_root: None,
            media_readonly: false,
            os_sound: true,
            dx_mode: 0,
            window_init_pos: 0,
            save_path_type: 0,
            disk_free_bytes: None,
            rng_seed: 5489,
            math3d_position_scale: 1.0,
            sjis_lead_remap: None,
            yscf_lenient: false,
            // 事件流记录开关(默认开;结构体字段文档有完整说明)。
            record_events: true,
            codecs: CodecConfig::default(),
            display: DisplayConfig::default(),
            translation: None,
        }
    }
}

/// 运行期错误。
#[derive(Clone, Debug)]
pub enum VmError {
    Fatal(Diag),
    Diag(Diag),
}

impl From<Diag> for VmError {
    fn from(d: Diag) -> Self {
        if matches!(d.severity, yu_log::Severity::Fatal) {
            VmError::Fatal(d)
        } else {
            VmError::Diag(d)
        }
    }
}

impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmError::Fatal(d) | VmError::Diag(d) => write!(f, "{d}"),
        }
    }
}

/// `MOVIE` 族状态(官方全局逐一对应)。
///
/// - `file` 非空 = **影片模式**(官方 `0x7fab00` 的文件名缓冲):此时其他层
///   一律不显示;`MOVIE[PLAY=0]` 只是停止,仍然遮住图层,直到 `MOVIEEND`
///   (手册 `movie/movie.html` 例 3 明示);
/// - `playing` = 官方 `0x801760`(`MOVIEINFO[PLAY]` 的数据源;播放结束时由
///   播放器事件清 0);
/// - `geometry` = 官方 `0x801764/68/6c/70`,**每条 `MOVIE` 都按本次参数
///   重写**(缺省 X/Y=0;缺省 SX/SY 官方取影片原始宽高再按窗口等比换算,
///   等价于铺满 —— 内核不解码,故以 `0` 表示「未指定」交给宿主换算);
/// - `volume` = 官方 `0x5b48a0`;`MOVIEEND` 把它重置为 256(`0x44ba0f`),
///   因此缺省值取 256。
#[derive(Clone, Debug, PartialEq)]
pub struct MovieState {
    /// 已装载的影片路径(非空 = 影片模式)。
    pub file: Option<Vec<u8>>,
    /// 播放中。
    pub playing: bool,
    /// 画面几何(窗口坐标系)。
    pub geometry: crate::event::MovieGeometry,
    /// 音量(官方 0..256,原值保存不裁剪)。
    pub volume: i64,
}

impl Default for MovieState {
    fn default() -> Self {
        Self {
            file: None,
            playing: false,
            geometry: crate::event::MovieGeometry::default(),
            volume: 256,
        }
    }
}

/// v555 商业运行面的参数/返回值表:按类型分开(官方 `_PINT/_PFLT/_PSTR`
/// 各自独立数组),稀疏只存实际出现的槽 `(序号 0..15, 类型 0=Int/Raw 1=Float 2=Str, 值)`。
/// 旧实现 `[Option<Value>; 16] × 6` 每帧 ~3KB,热循环 GOSUB 每次 Box 分配/清零;
/// 稀疏表按需分配,无参调用为 `None`。
#[derive(Clone, Debug, Default)]
pub struct V555Frame {
    pub args: smallvec::SmallVec<[(u8, u8, Value); 4]>,
    pub arg_flags: u16,
    pub ret: smallvec::SmallVec<[(u8, u8, Value); 4]>,
    pub ret_flags: u16,
}

impl V555Frame {
    pub fn clear(&mut self) {
        self.args.clear();
        self.arg_flags = 0;
        self.ret.clear();
        self.ret_flags = 0;
    }

    pub fn arg(&self, index: usize, kind: u8) -> Option<&Value> {
        if index >= 16 {
            return None;
        }
        let index = index as u8;
        self.args
            .iter()
            .find(|(i, k, _)| *i == index && *k == kind)
            .map(|(_, _, v)| v)
    }

    pub fn ret(&self, index: usize, kind: u8) -> Option<&Value> {
        if index >= 16 {
            return None;
        }
        let index = index as u8;
        self.ret
            .iter()
            .find(|(i, k, _)| *i == index && *k == kind)
            .map(|(_, _, v)| v)
    }

    pub fn set_arg(&mut self, index: usize, kind: u8, value: Value) {
        if self.set_arg_value(index, kind, value) {
            self.arg_flags |= 1u16 << (index as u8);
        }
    }

    /// 只写值、不改 `_PFLG` 位(`_PINT` 写入路径用)。
    pub fn set_arg_value(&mut self, index: usize, kind: u8, value: Value) -> bool {
        if index >= 16 {
            return false;
        }
        let index = index as u8;
        if let Some((_, _, slot)) = self
            .args
            .iter_mut()
            .find(|(i, k, _)| *i == index && *k == kind)
        {
            *slot = value;
        } else {
            self.args.push((index, kind, value));
        }
        true
    }

    pub fn set_ret(&mut self, index: usize, kind: u8, value: Value) {
        if index >= 16 {
            return;
        }
        let index = index as u8;
        if let Some((_, _, slot)) = self
            .ret
            .iter_mut()
            .find(|(i, k, _)| *i == index && *k == kind)
        {
            *slot = value;
        } else {
            self.ret.push((index, kind, value));
        }
        self.ret_flags |= 1u16 << index;
    }

    pub fn arg_flag(&self, index: usize) -> bool {
        index < 16 && (self.arg_flags & (1u16 << index)) != 0
    }

    pub fn ret_flag(&self, index: usize) -> bool {
        index < 16 && (self.ret_flags & (1u16 << index)) != 0
    }
}

/// `GOSUB` 一层(引擎命令对象 §3.12 的可执行投影)。
/// 参数/返回值用稀疏表(只存实际传入/返回的槽),避免每次调用零初始化 ~1KB。
pub type FrameValues = smallvec::SmallVec<[(u8, Value); 4]>;

#[derive(Clone, Debug, Default)]
pub struct GosubFrame {
    pub return_script: u32,
    pub return_pc: u32,
    /// 进入时变量域基址 A(引擎 `task+0x3e`)。
    pub base_a: u8,
    /// `PINT/PFLT/PSTR`(编号 1..16;稀疏存放,缺省 = 未传)。
    pub args: FrameValues,
    pub arg_flags: u16,
    /// `RETURN` 填回的 `RINT/RFLT/RSTR`。
    pub ret: FrameValues,
    pub ret_flags: u16,
    /// `GOSUB` 进入时的块/循环栈深度;`RETURN` 截断回该深度。
    ///
    /// 证据:引擎 RETURN 处理器 `0x44b418` 用帧里记录的深度 truncate
    /// IF/循环栈(逆向依据 51.5);块结构按调用层独立,被调脚本里
    /// 未闭合的 `IF`/`LOOP` 不得留在栈上被调用方的 `IFEND`/`LOOPEND`
    /// 弹出。ERIS 启动链实测:被调脚本遗留的 `LOOP` 帧让调用方
    /// `LOOPEND` 跳到被调脚本的 `body_pc`(953),而调用方脚本只有 554 组
    /// ⇒ 主任务 Fatal。
    pub if_depth: usize,
    pub loop_depth: usize,
    /// v555 商业运行面的三组参数/返回值(统一并存于同一调用帧栈;
    /// 共享旧版为 `None`)。
    pub v555: Option<Box<V555Frame>>,
}

impl GosubFrame {
    pub fn new(return_script: u32, return_pc: u32, base_a: u8) -> Self {
        Self {
            return_script,
            return_pc,
            base_a,
            ..Default::default()
        }
    }

    pub fn arg(&self, index: usize) -> Option<&Value> {
        if index >= 16 {
            return None;
        }
        let index = index as u8;
        self.args
            .iter()
            .find(|(i, _)| *i == index)
            .map(|(_, v)| v)
    }

    pub fn ret_value(&self, index: usize) -> Option<&Value> {
        if index >= 16 {
            return None;
        }
        let index = index as u8;
        self.ret
            .iter()
            .find(|(i, _)| *i == index)
            .map(|(_, v)| v)
    }

    pub fn set_arg(&mut self, index: usize, value: Value) {
        if index >= 16 {
            return;
        }
        let index = index as u8;
        if let Some((_, slot)) = self.args.iter_mut().find(|(i, _)| *i == index) {
            *slot = value;
        } else {
            self.args.push((index, value));
        }
        self.arg_flags |= 1u16 << index;
    }

    pub fn set_ret(&mut self, index: usize, value: Value) {
        if index >= 16 {
            return;
        }
        let index = index as u8;
        if let Some((_, slot)) = self.ret.iter_mut().find(|(i, _)| *i == index) {
            *slot = value;
        } else {
            self.ret.push((index, value));
        }
        self.ret_flags |= 1u16 << index;
    }

    pub fn arg_flag(&self, index: usize) -> bool {
        index < 16 && (self.arg_flags & (1u16 << index)) != 0
    }

    pub fn ret_flag(&self, index: usize) -> bool {
        index < 16 && (self.ret_flags & (1u16 << index)) != 0
    }
}

/// `IF` 块帧(引擎块帧 12 字节;§3.13)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IfFrame {
    pub entry_pc: u32,
    pub end_pc: u32,
    pub base_a: u8,
    /// 进入 IF 时的 LOOP 深度(引擎 IF 帧 `+0`;SCRIPTPOS 序列化字段)。
    pub loop_depth: usize,
}

/// `LOOP` 帧(引擎循环栈帧 0x20 字节;§3.13)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopFrame {
    pub body_pc: u32,
    pub end_pc: u32,
    /// 目标轮数(`-1` = 无限;手册:省略 SET = 无限)。
    pub limit: i64,
    /// 已执行轮数(从 1 起算;`_LC` 读它)。
    pub counter: i64,
    pub if_depth: usize,
    pub base_a: u8,
}

/// 一个任务的执行位。
#[derive(Clone, Debug)]
pub struct ExecState {
    pub script_id: u32,
    pub pc: u32,
    /// 变量域基址 A(引擎 `task+0x3e`;同时是块深度)。
    pub base_a: u8,
    /// 最近一次 `RETURNCODE` 的文本行信息(引擎 `task+0xc`)。
    ///
    /// 引擎 `0x44c390` 把当前指令首窗口记录的第一个 dword 原样抄进
    /// `task+0xc`(RETURNCODE 的窗口 `id` = 本脚本文本行计数,`type` = 0),
    /// `TASKINFO[TEXTLINE]`(`0x45272a`)直接读回。这里保存同一个打包值,
    /// 不另行解释 `flag/slot` 位。
    pub text_line: i64,
    /// 最近一次 `RETURNCODE` 的 voice 值(引擎 `task+0x10`)。
    ///
    /// 同一条窗口记录的第二个 dword(记录里的 `length` 字段);
    /// `TASKINFO[NEXTVOICE]`(`0x452708`)直接读回。
    pub next_voice: i64,
    pub frames: Vec<GosubFrame>,
    pub if_stack: Vec<IfFrame>,
    pub loops: Vec<LoopFrame>,
    pub task_ints: [i64; 16],
    pub task_floats: [f64; 16],
    pub task_strs: [Vec<u8>; 16],
}

impl ExecState {
    pub fn new(script_id: u32, pc: u32) -> Self {
        Self {
            script_id,
            pc,
            base_a: 0,
            text_line: 0,
            next_voice: 0,
            frames: vec![GosubFrame::new(script_id, pc, 0)],
            if_stack: Vec::new(),
            loops: Vec::new(),
            task_ints: [0; 16],
            task_floats: [0.0; 16],
            task_strs: std::array::from_fn(|_| Vec::new()),
        }
    }
}

/// 一条命令的视图(已从脚本里取出,避免执行期借用脚本)。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cmd {
    pub opcode: u8,
    pub name: String,
    pub pc: u32,
    pub windows: Vec<CmdWindow>,
    /// 该 opcode 的参数名表(工程 `ysc.ybn` 的静态事实)。
    ///
    /// 按 opcode 共享一份 `Rc`,执行期只是引用计数(旧实现 `param_names`
    /// 每次调用克隆整张表:`VARACT` 在启动帧被调用 2.8 万次、每次约 14 个
    /// `String` 分配)。空 = 工程表里没有该命令(与旧 `unwrap_or_default` 同口径)。
    pub param_names: Rc<[String]>,
    /// `VARACT` 站点的参数名计划(`fill_cmd` 按站点算一次;执行期零名字扫描)。
    ///
    /// 非 `VARACT` 恒 `None`。参数名来自工程 ysc 表,启动后不变 ⇒ 站点级
    /// 静态事实可缓存。
    pub varact_plan: Option<VaractPlan>,
}

/// `VARACT` 的参数名计划(按 ysc 参数名解析一次;槽号在版本间会位移,
/// 因此解析结果按**名字**缓存,不写死槽号)。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VaractPlan {
    pub type_slot: Option<u8>,
    pub init_slot: Option<u8>,
    pub dimsize_slot: Option<u8>,
    /// `DIMSIZE` 窗口的复合赋值码(窗口 `slot` 高字节;静态)。
    pub dimsize_code: u8,
    pub push_slot: Option<u8>,
    pub pop_slot: Option<u8>,
    pub copy_slot: Option<u8>,
    pub cut_slot: Option<u8>,
    /// `COPY/CUT` 的 `POS` / `LENGTH` 辅助槽。
    pub pos_slot: Option<u8>,
    pub length_slot: Option<u8>,
    pub upper_slot: Option<u8>,
    pub upper2_slot: Option<u8>,
    pub lower_slot: Option<u8>,
    pub lower2_slot: Option<u8>,
    pub hantozen_slot: Option<u8>,
    pub zentohan_slot: Option<u8>,
    /// `G_INT/G_FLT/G_STR` 族:槽号 → 掩码位(类型族 0/1/2, 位号 0..3)。
    ///
    /// 所有 `G_*` 前缀的名字都在表里(在场判定用);只有后缀编号可解析且
    /// `<4` 的项带掩码位(`None` = 只用于在场的 `G_*` 名)。
    pub g_slots: Vec<(u8, Option<(u8, u8)>)>,
}

/// 一个窗口 + 其载荷。
#[derive(Clone, Debug, PartialEq)]
pub struct CmdWindow {
    pub rec: WindowRec,
    pub payload: Vec<u8>,
    /// 填充命令时预解码的表达式(脚本字节不变;`None` = 非表达式/解码失败,
    /// 运行时回退到 `decode_cache` 并保留原诊断)。
    pub instrs: Option<Rc<[crate::expr::RawInstr]>>,
    /// 单条字面量窗口的常量值(常量折叠;`None` = 需要正常求值)。
    pub const_value: Option<Value>,
    /// 左值窗口的预编译下标计划(仅首条为变量引用的窗口;`None` = 走通用路径)。
    pub lvalue_plan: Option<crate::expr::LValuePlan>,
    /// 简单值表达式预编译(IF 条件 / LET 右值等;`None` = 走通用栈机)。
    pub simple: Option<crate::expr::SimpleExpr>,
    /// 静态判定:该窗口**求值必失败**(解码失败或含未实现 opcode)。
    ///
    /// 只用于 `eval_arg_windows` 的事件参数省略路径(那里本来就把 `Err`
    /// 当「不产生 arg」丢弃);处理器直接求值窗口时仍走原错误路径,诊断不变。
    pub eval_fails: bool,
}

impl CmdWindow {
    pub fn is_empty(&self) -> bool {
        self.payload.is_empty()
    }
}

/// 运行核。
/// 标签跳转目标(只含跳转需要的标量;`Label` 自带两个堆字符串,
/// 按调用点缓存时复制它会付两份分配,故投影成 `Copy` 形态)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LabelTarget {
    pub script_id: u32,
    pub pc: u32,
    pub base_a: u8,
    pub base_b: u8,
}

/// 实时宿主的命令时刻墙钟锚点。
///
/// `base_ms` = 本 tick 开始时的逻辑毫秒(与 [`Vm::now_ms`] 的 tick 起点一致),
/// `anchor` = 该逻辑时刻对应的宿主单调时刻。查询时返回
/// `base_ms + (Instant::now() - anchor)`,使同一 tick 内执行的命令也能看到
/// 真实流逝的毫秒(官方 `@_OS_TIME(1)` 每次调用 `GetTickCount`)。
///
/// 每 tick 由宿主重新锚定,因此上一 tick 解构/装载的耗时不会被算进淡出
/// 的第一次 `now - t0`(这正是设定/存档淡出被跳过的根因);确定性路径
/// (`Engine::tick`)不注入,保持固定步长。
#[derive(Clone, Copy, Debug)]
pub struct HostClock {
    anchor: std::time::Instant,
    base_ms: u32,
}

impl HostClock {
    pub fn new(anchor: std::time::Instant, base_ms: u32) -> Self {
        Self { anchor, base_ms }
    }

    /// 锚点以来的实时毫秒(饱和到 `u32`;锚点在未来时按 0 计)。
    pub fn now_ms(&self) -> u32 {
        let elapsed = std::time::Instant::now()
            .saturating_duration_since(self.anchor)
            .as_millis();
        self.base_ms
            .saturating_add(u32::try_from(elapsed).unwrap_or(u32::MAX))
    }
}

pub struct Vm {
    src: Box<dyn yu_vfs::DataSource>,
    /// 编译器表回退源(工程根/SDK);脚本与其余表仍从 `src` 读。
    aux: Option<Box<dyn yu_vfs::DataSource>>,
    tables: TableSet,
    /// 已装载表的语义形态(启动时派生一次;行为门控的唯一来源)。
    ///
    /// 处理器不得直接比较 `tables.boot.yscm.version`(见
    /// [`crate::semantics::SemanticProfile`])。
    semantics: crate::semantics::SemanticProfile,
    /// 数据源是否以宽松模式装载(补丁包存在索引校验失配;见
    /// `yu_engine::engine::CompatMode`)。
    ///
    /// 宽松模式下额外允许 `0x4d` 表达式窗口按**自定界**补读:汉化/重打包
    /// 脚本的窗口 `length` 可能停留在旧值,官方引擎不把它当硬边界(与
    /// v555 的 `RecordDelimited` 同一取证结论,见 DIV-RT-068)。
    /// 证据(0.412 汉化样本,`<v555-…>` 同族形态):`確認済.txt:SYSTEM@1`
    /// 窗口 18 字节、首记录 `4d 12 00` 自声明 18 字节负载,结束引号在窗口
    /// 之外;官方 exe 正常启动,严格按窗口切片会误报 `rt.expr.malformed`。
    data_loose: bool,
    plan_ir: bool,
    /// 惰性 Plan IR 缓存(脚本 id → CompiledScript;纯 owned,`Rc` 共享读取)。
    plan_cache: rustc_hash::FxHashMap<u32, std::rc::Rc<crate::plan::CompiledScript>>,
    /// 最近使用脚本的 `Rc` 缓存:同一任务连续执行时避免逐命令哈希查找。
    plan_last: Option<(u32, std::rc::Rc<crate::plan::CompiledScript>)>,
    /// 脚本无关的指纹模板(语义/表/翻译版本一次计算;失效时清空)。
    plan_fp_base: Option<crate::plan::ScriptFingerprint>,
    /// 翻译表版本:每次 `set_translation` 递增(进入指纹)。
    translation_rev: u64,
    /// 编译失败脚本(回退参考解释器,避免逐条重试)。
    plan_failed: rustc_hash::FxHashSet<u32>,
    /// 已确保装载+静态声明应用的脚本:`script_id → group_count + 1`
    /// (0 = 未缓存)。热路径 `GOSUB/RETURN` 跳转免两次 BTreeMap 查找与
    /// 静态声明集合检查;脚本内容装载后不变,脚本号不回收。
    script_meta: Vec<u32>,
    /// v555 GOSUB 参数/返回帧池:热循环 5000+ 次/帧的 Box 分配改为复用。
    v555_frame_pool: Vec<Box<V555Frame>>,
    /// Plan IR 运行分布诊断:FastOp / Slow 回退 / 完全参考路径步数。
    plan_fast_steps: u64,
    plan_slow_steps: u64,
    plan_ref_steps: u64,
    /// 最近一次 `step_command_budget` 实际推进的命令数(调度器计账)。
    batch_stepped: u64,
    /// `GOSUB`/`GO` 常量标签按调用点缓存(`(script_id, pc)` → 目标)。
    /// 标签表在启动装载后不变,窗口内无变量引用 ⇒ 每次结果相同。
    pub(crate) label_cache: rustc_hash::FxHashMap<(u32, u32), LabelTarget>,
    scheduler: Scheduler,
    store: VariableStore,
    /// 任务执行位(`TaskId` → 执行位)。
    ///
    /// `Box`:执行位本身 ~700B(16 组任务寄存器 + 三个栈),旧实现每条命令
    /// `remove_entry` + `insert` 搬两次整块;装箱后只搬指针。
    exec: rustc_hash::FxHashMap<String, Box<ExecState>>,
    /// **当前泵任务**的执行位缓存:同一任务连续推进时不碰哈希表。
    ///
    /// 调度器 `pump_node` 会对同一任务连跑多到上限条命令,逐条
    /// 摘/插哈希表是纯开销(`IFEND` 的 ~30ns 固定成本主要就是它)。
    /// 换任务/任务结束时由 `flush_exec_slot` 还回 `exec`。
    exec_slot: Option<(String, Box<ExecState>)>,
    /// `exec_slot` 对应任务的创建序号(按 u64 比较,替代逐命令的 ID 字符串比较)。
    exec_slot_seq: u64,
    input: InputState,
    binding: InputBinding,
    /// 图形域同步宿主(可选;安装后负责 INFO 查询与状态同步)。
    graphics_host: Option<Box<dyn crate::event::GraphicsHost>>,
    /// 声音域同步宿主(可选;SOUND/SOUNDEND 消费 + SOUNDINFO 查询)。
    sound_host: Option<Box<dyn crate::event::SoundHost>>,
    /// E-mote 域同步宿主(可选;EMOTE 消费 + EMOTEINFO 查询)。
    emote_host: Option<Box<dyn crate::event::EmoteHost>>,
    /// 存档域同步宿主(可选;SAVE 预约/刷盘 + LOAD 拉取)。
    save_host: Option<Box<dyn crate::event::SaveHost>>,
    /// `TASKINFO[SCRIPTPOS]` 的线上格式(按目标存档容器版本由宿主注入;
    /// 版本→格式的**唯一表**在 `yu_save::profile`)。缺省 = 0.480+ 形态。
    scriptpos_wire: crate::scriptpos::ScriptPosWire,
    /// 注册表读取宿主(可选;`REGINFO`,官方 `0x44bd30`)。
    registry_host: Option<Box<dyn crate::event::RegistryHost>>,
    events: Vec<VmEvent>,
    diags: MemorySink,
    pending_effects: Vec<Effect>,
    /// 域命令参数复用缓冲(实时路径 `record_events=false` 且图形宿主同步
    /// 消费时使用;避免每条 CG/CGACT 分配一个 `Vec<ArgValue>`)。
    domain_args_scratch: Vec<crate::event::ArgValue>,
    script_errors: Vec<String>,
    frame: u64,
    now_ms: u32,
    /// 实时路径的命令时刻墙钟(见 [`HostClock`])。
    ///
    /// 官方 `@_OS_TIME` 是每次查询即读 `GetTickCount`,同一条命令批里也会
    /// 前进;`now_ms` 只是本 tick 的起始值,不能代表长脚本执行到某条命令时
    /// 的真实时间(ERIS `es.CGFADEEXEC` 用 `@_OS_TIME` 的差值推进淡出,
    /// 关闭设定/存档时 `SS.RETURN` 的解构在同一 tick 内先跑完,差值会把
    /// 整段解构算进去 ⇒ 淡出一步跳完)。实时宿主在每 tick 起点注入锚点,
    /// 查询时按 `anchor.elapsed()` 前进;headless `tick()` 保持确定性注入钟。
    live_clock: Option<HostClock>,
    start_ms: u32,
    /// 宿主本地时间基准(`@_TIME`;`None` = 确定性注入时钟)。
    local_time: Option<HostLocalTime>,
    frame_ms: u32,
    fps: u32,
    skip: bool,
    sys_count: u16,
    /// 系统变量 id → 语义类别(启动期按 ABI 名字解析一次;读取热路径不再做
    /// 字符串匹配)。
    sysvar_kinds: Vec<crate::sysvar::SysvarKind>,
    /// `@_TEXT_NUM` 的 boot 期求和结果(`yst_list` 启动后不变)。
    text_total: i64,
    screen: (u32, u32),
    debug_mode: bool,
    argv: Vec<Vec<u8>>,
    screen_color: u32,
    paths: HostPaths,
    /// 存档根 / 工程根的真实宿主路径(`paths` 是它们的脚本投影)。
    save_root: Option<std::path::PathBuf>,
    system_root: Option<std::path::PathBuf>,
    /// `FILEINFO` 宿主文件系统端口(默认原生实现;宿主可注入)。
    host_fs: crate::host_fs::HostFsHandle,
    media_readonly: bool,
    os_sound: bool,
    dx_mode: u32,
    /// `MATH3D` 位置缩放(引擎构建级常量;见 [`BootConfig::math3d_position_scale`])。
    math3d_position_scale: f64,
    window_init_pos: i64,
    /// `@_SAVE_PATH_TYPE`(宿主从 `yssfs.dat` 读入;见 `BootConfig`)。
    save_path_type: i64,
    /// 存档盘剩余字节数(v555 `PRODUCT[COM=34]`;宿主注入)。
    disk_free_bytes: Option<u64>,
    /// `MATH[RND]` 的 MT19937(DIV-RT-014)。
    rng: crate::rng::Mt19937,
    record_events: bool,
    /// opcode → 处理器类别表(启动期按工程 yscm 名字解析)。
    handler_of: Vec<crate::vm::handlers::HandlerKind>,
    /// `(opcode, 参数槽)` → (1 基编号, 目标类型):启动期从工程 ysc 表解析一次。
    /// `GOSUB`/`RETURN` 的参数计划直接查表,不再每次扫参数名字符串。
    param_plans: Vec<Vec<(usize, crate::expr::ParamTy)>>,
    /// 命令视图缓存:键 = `(script_id, pc)`。脚本装载后命令字节不变,
    /// 每条命令的窗口载荷只在首次执行时复制一次(Tyn 同思路优化)。
    /// 命令视图缓存:按脚本号 → pc 直接下标(脚本号/pc 都是稠密的)。
    /// 脚本装载后命令字节不变,窗口载荷只复制一次;之后每次执行只做一次
    /// `Rc` 克隆。旧实现用 `FxHashMap<(u32,u32)>` 每命令一次哈希。
    cmd_cache: Vec<Vec<Option<Rc<Cmd>>>>,
    /// 表达式求值复用栈(热路径零分配)。
    eval_scratch: Vec<crate::expr::Slot>,
    /// 命令窗口解码缓存(键 = FNV-1a(payload);碰撞用原始字节二次比较)。
    /// 脚本装载后窗口字节不变,缓存跨帧有效。
    decode_cache: rustc_hash::FxHashMap<u64, Vec<DecodedWindow>>,
    decode_cache_entries: usize,
    texts: BTreeMap<String, Vec<u8>>,
    /// 显示文本层状态(`$_TEXT`/`$_TEXT_FLAG`/`TEXTINFO` 的数据源;
    /// 引擎 `[0x801800]` 的已取证字段,见 [`crate::text`])。
    text: crate::text::TextState,
    /// `TEXT[ID]` 解析探针(引擎 `FUN_00414559`:只解析**已存在**的层)。
    ///
    /// 返回该层当前表面宽高(引擎 `*(L+0x34)` 的 `+0x78/+0x7c`)。引擎
    /// 安装后,`TEXT[ID]` 未命中按官方错误路径中止并保留旧层;未安装
    /// (纯 VM 单测)时按旧行为接受 ID,由宿主自行判定。
    text_layer_probe: Option<Box<dyn FnMut(&[u8]) -> Option<(i64, i64)>>>,
    /// 执行层全局字符串 codec(官方汉化版全局 GBK)。
    script_codec: yu_format::Codec,
    /// `VARINFO[SJISCODE]` 的汉化补丁兼容映射。
    ///
    /// 部分汉化版**没有重编译剧本词法器**(脚本仍按 CP932 前导范围
    /// `0x81..0x9F`/`0xE0..0xFC` 判词),而是在 exe 里把
    /// `VARINFO[SJISCODE]` 的返回值改成 CP932 范围内的伪码
    /// (实测 `<v555-pieces>` 汉化 exe VA `0x455b10`:`mov eax,0x824F`)。
    /// 内核在启动期自检「执行 codec 非 CP932 + 词法器脚本仍是 CP932
    /// 范围」时启用该值;正常 CP932 工程、原生 GBK 词法器工程保持 `None`。
    sjis_lead_remap: Option<u16>,
    /// 路径/文件名 codec(通常 CP932;补丁不改文件名)。
    name_codec: yu_format::Codec,
    /// 显示层配置(逐脚本 codec/隧道;不参与执行)。
    display: DisplayConfig,
    /// 运行时翻译表(三个入口共享;见 [`crate::translation`])。
    pub(crate) translation: Option<crate::translation::TranslationTable>,
    /// `@_MENUCODE`(手册:最後に選択されたメニュー項目の CODE 値;○ 可赋值)。
    menu_code: i64,
    /// `@_WINDOW_EXEC_MAX/MIN/CLOSE/CAPTION`:窗口按钮/尺寸事件的按下状态。
    ///
    /// 官方把这四个做成**连续 4 字节全局**(0.495 `0x801918`/`0x80191c`/
    /// `0x801920`/`0x801924`),读用 `MOVSX`(有符号字节),写用 `MOV byte`
    /// —— 即**存储宽度是 1 字节**。MAX/CLOSE 手册有页(○ 可赋值),
    /// MIN/CAPTION 手册无页(DIV-RT-007)。
    window_exec_max: i64,
    window_exec_min: i64,
    window_exec_close: i64,
    /// `@_WINDOW_EXEC_CAPTION`:窗口尺寸再初始化的一次性宿主事件标志
    /// (DIV-RT-007 的宿主 setter 形态)。
    window_exec_caption: i64,
    executed: u64,
    /// 每条命令(opcode)的执行次数(仅诊断计数开启时维护;默认零写入)。
    /// 下标 = 工程 `ysc.ybn` 的命令序号;长度在启动期固定。
    command_hits: Vec<u64>,
    /// 诊断计数总开关(`set_command_hit_counters` / `set_command_profile`;
    /// 默认关):关闭时热路径不写命令/plan 步数/VARACT 计数。
    command_counters: bool,
    /// `command_hits` 的增量基线(宿主逐帧取「本帧各命令执行次数」的
    /// 诊断游标;与 `command_hits` 同长,只在
    /// `take_command_hit_deltas` 里推进)。
    hit_mark: Vec<u64>,
    /// 逐命令耗时采样开关(`Vm::set_command_profile`;默认关)。
    /// 开启后每条命令两次 `Instant` 采样,只用于定位启动/场景切换卡顿,
    /// 不进正常路径。
    prof_commands: bool,
    /// 采样窗口内每条 opcode 的累计纳秒(`prof_commands` 为 false 时不写)。
    /// **按 1/32 抽样并折算**:逐条 `Instant` 本身要 ~0.2µs,原实现把测量
    /// 开销算进了命令成本(LET 显示 0.21µs 里大半是采样器自己的开销)。
    prof_ns: Vec<u64>,
    /// 采样计数器(每 `prof_sample` 条命令计时一次)。
    prof_calls: u64,
    /// 命令计时采样率(默认 32;`1` = 逐条计时,仅诊断用)。
    prof_sample: u64,
    /// 采样窗口起点对应的 `command_hits` 基线;窗口命中数由
    /// `command_hits - prof_hit_mark` 推导,避免热路径再写一份 `prof_hits`。
    prof_hit_mark: Vec<u64>,
    /// `VARACT[INIT=1 G_*]` 的全局槽镜像(启动期从 ysv 一次性投影)。
    ///
    /// 启动脚本对同一组掩码调用数万次;原实现每次都 clone 全部 ysv 记录、
    /// 重新解码字符串初值再重建槽位(首帧 1.5s 的 82% 在 VARACT)。
    globals_restore: Vec<GlobalRestore>,
    /// 每个掩码组合最近一次恢复后的 `VariableStore::generation()`。
    /// 与当前代号相同 ⇒ 期间没有任何写入,重复恢复可直接跳过。
    last_global_restore: Vec<Option<u64>>,
    /// `VARACT` 分支计数(`--profile-frames` 取证;正常路径只是 6 个 u64)。
    varact_calls: u64,
    varact_init_calls: u64,
    varact_type_calls: u64,
    restore_skips: u64,
    restore_rows: u64,
    /// 采样窗口内 `VARACT` 的调用点 `(script_id, pc) -> hits`。
    prof_varact_sites: BTreeMap<(u32, u32), u64>,
    /// 采样窗口内所有命令的调用点 `(opcode, script_id, pc) -> hits`。
    /// 只在 `prof_commands` 为真时写;用于回答“这 50 万条 LET 来自哪”。
    prof_sites: rustc_hash::FxHashMap<(u8, u32, u32), u64>,
    /// `VARACT` 字符串子操作计数:[COPY, CUT, UPPER, UPPER2, LOWER, LOWER2,
    /// HANTOZEN, ZENTOHAN]。
    varact_ops: [u64; 8],
    /// 字符串子操作处理的源字节总数(判断是否大字符串拷贝)。
    varact_bytes: u64,
    /// 官方默认槽(`0x459e90`)命中次数:每次执行都计入;事件/诊断只发一次
    /// (官方全局 `[0x5e4f84]` 抑制重复错误框;DIV-RT-043)。
    script_slot_hits: u64,
    /// 默认槽错误是否已上报(对应引擎全局错误标志 `[0x5e4f84]`)。
    script_error_reported: bool,
    /// 待回答的 DIALOG(官方模态,理论上至多一条;内核允许排队,
    /// 仍按 id 顺序回答)。见 [`crate::dialog`]。
    dialogs: Vec<crate::dialog::DialogRequest>,
    next_dialog_id: u64,
    /// 剪贴板文本镜像(CP932 原始字节)。`CLIPACT` 写、`CLIPINFO` 读;
    /// 宿主可经 [`Vm::set_clipboard`] 注入外部剪贴板内容。
    clipboard: Vec<u8>,
    /// 独立商业分支运行面状态（仅在精确 555 安装；旧版 None）。
    pub(crate) other: Option<crate::other::State>,
    /// v555 `_DROPFILE` / `_DROPFILE_NUM`:`PRODUCT[COM=21/24]` 的枚举结果
    /// (只有文件名,不含 `PSTR` 目录前缀)。555 的场景加载器用这对系统
    /// 变量把 `scenario/` 下的文件逐个交给 `TEXT[FILE]`/标签表。
    drop_files: Vec<Vec<u8>>,
    /// 最近一次 `TEXT[FILE]` 写入的行数(v555 `PRODUCT[COM=23]` 的行数
    /// 来源;555 的 label lexer 在每份文件后调用 `COM=23` 取行数)。
    last_text_lines: usize,
    /// `ERROR` 的逐命令启用表(引擎 `0x689b00`;默认全 1,REA `0x462124`)。
    command_enable: Vec<u8>,
    unimplemented_cmds: BTreeMap<String, u64>,
    unimplemented_reported: std::collections::BTreeSet<String>,
    /// aligned-stub 命令(MIDI 族/CDDA)的「只报一次」去重集。
    aligned_stub_reported: std::collections::BTreeSet<String>,
    /// `TASKINFO` LET 类型不符诊断的「只报一次」去重集(按 query + 目标类型)。
    /// 引擎每次都会打印错误(`0x465cdc`),但脚本热循环里重复报告只会刷屏。
    taskinfo_type_reported: std::collections::BTreeSet<String>,
    /// v555 自定界补读的分歧记录「只报一次」去重集
    /// (`(script_id, pc, 参数槽)`;见 `SemanticProfile::window_payload`)。
    window_payload_reported: std::collections::BTreeSet<(u32, u32, u16)>,
    /// 事件队列容量上限(有界:长跑不得无界增长)。
    event_capacity: usize,
    /// 因容量上限被丢弃的最旧事件数(可观测,不静默)。
    events_dropped: u64,
    /// 当前正在执行的命令位置(诊断定位用)。
    /// `report()` 在 `Diag.where_ == Loc::None` 时补进 `Loc::Script`。
    /// 命令名按 `(cur_script, cur_pc)` 从取指缓存惰性取,不逐条克隆 Rc。
    cur_script: u32,
    cur_pc: u32,
    /// 当前任务 id。`other` 运行面按借用查 GOSUB 栈(仅首次插入才 clone),
    /// 因此需要 crate 内可见。
    pub(crate) cur_task: String,
    /// `cur_task` 对应的调度器序号(序号不变就不重写字符串)。
    cur_task_seq: u64,
    /// 本步可见的任务链投影(`TASKINFO` 的数据源;泵期间调度器被借出)。
    task_view: Vec<TaskView>,
    /// 资产像素尺寸缓存(键 = `CG[FILE]`;`None` = 探测失败也缓存)。
    asset_size_cache: FxHashMap<Vec<u8>, Option<(u32, u32)>>,
    /// `YMV` 影片元数据缓存(键 = `YMV[FILE]` 原字节;`None` = 资产缺失/
    /// 非 `YSMV`,同样缓存,避免每条命令重复读 6 MB 包内文件)。
    ///
    /// 解析只读容器头与三张表(`yu_format::ymv::Ymv::parse`),不复制平面。
    movie_meta_cache: FxHashMap<Vec<u8>, Option<crate::event::MovieInfo>>,
    /// `MOVIE` 族状态(官方全局 `0x7fab00`/`0x801760`/`0x801764..`/`0x5b48a0`)。
    movie: MovieState,
    /// `MOVIE` 播放端口(宿主实现;解码/呈现全在宿主侧,内核不含平台代码)。
    movie_host: Option<Box<dyn crate::event::MovieHost>>,
}

/// 一个已解码的命令窗口(表达式解码缓存的值)。
struct DecodedWindow {
    payload: Vec<u8>,
    instrs: Rc<[crate::expr::RawInstr]>,
}

/// `VARACT[INIT]` 可恢复的全局变量(启动期投影;ysv 记录不变)。
#[derive(Clone, Debug)]
struct GlobalRestore {
    var: VarRef,
    ty: ElemType,
    dims: Vec<usize>,
    init: Value,
    /// 恢复组号 1..4(`G_INT..G_INT4`);其他组没有否决项。
    group: u8,
    /// 类型族 0=INT / 1=FLT / 2=STR(对应 ysv `value_type` 1/2/3)。
    family: usize,
}

fn window_hash(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    h ^= bytes.len() as u64;
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

impl Vm {
    /// 注入宿主文件系统端口(`FILEINFO[EXIST/SIZE/FOLDER/RELATION]`)。
    pub fn set_host_fs(&mut self, fs: crate::host_fs::HostFsHandle) {
        self.host_fs = fs;
    }

    pub fn set_plan_ir(&mut self, on: bool) {
        self.plan_ir = on;
    }

    /// 取一个清零的 v555 参数/返回帧(优先复用池,避免每次 GOSUB 分配 Box)。
    #[inline]
    pub(crate) fn take_v555_frame(&mut self) -> Box<V555Frame> {
        if let Some(mut frame) = self.v555_frame_pool.pop() {
            frame.clear();
            frame
        } else {
            Box::new(V555Frame::default())
        }
    }

    /// 归还 v555 帧到池(上限 64,避免无界驻留)。
    #[inline]
    pub(crate) fn recycle_v555_frame(&mut self, mut frame: Box<V555Frame>) {
        frame.clear();
        if self.v555_frame_pool.len() < 64 {
            self.v555_frame_pool.push(frame);
        }
    }

    /// Plan IR 指纹/缓存失效(表、翻译、宽松模式变化时)。
    pub(crate) fn invalidate_plan_cache(&mut self) {
        self.plan_cache.clear();
        self.plan_last = None;
        self.plan_fp_base = None;
        self.script_meta.clear();
    }

    pub fn plan_ir_enabled(&self) -> bool {
        self.plan_ir
    }

    /// Plan IR 运行分布:`(fast_steps, slow_steps, reference_steps)`。
    pub fn plan_ir_runtime_counts(&self) -> (u64, u64, u64) {
        (self.plan_fast_steps, self.plan_slow_steps, self.plan_ref_steps)
    }

    /// 编译期 Plan 覆盖诊断:按命令名汇总 `(fast_ops, slow_ops, 原因样本)`。
    pub fn plan_ir_coverage(&self) -> Vec<(String, u64, u64, String)> {
        let mut map: BTreeMap<String, (u64, u64, BTreeMap<String, u64>)> = BTreeMap::new();
        for plan in self.plan_cache.values() {
            for (index, op) in plan.ops.iter().enumerate() {
                let name = plan
                    .opcodes
                    .get(index)
                    .copied()
                    .filter(|opcode| *opcode != u8::MAX)
                    .and_then(|opcode| self.tables.boot.yscm.command(opcode))
                    .map(|decl| decl.name.clone())
                    .unwrap_or_else(|| format!("#{index}"));
                let slot = map.entry(name).or_default();
                match op {
                    crate::plan::FastOp::Slow { reason, .. } => {
                        slot.1 += 1;
                        *slot.2.entry(reason.clone()).or_insert(0) += 1;
                    }
                    _ => slot.0 += 1,
                }
            }
        }
        let mut rows: Vec<(String, u64, u64, String)> = map
            .into_iter()
            .map(|(name, (fast, slow, reasons))| {
                let top = reasons
                    .into_iter()
                    .max_by_key(|(_, count)| *count)
                    .map(|(reason, count)| format!("{reason} x{count}"))
                    .unwrap_or_default();
                (name, fast, slow, top)
            })
            .collect();
        rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        rows
    }
    /// 启动链(表装载 + 入口标签 + 主线任务 + 入口脚本)。
    ///
    /// 单根:`ysbin/*` 与 `system/YSCom/YSCom.ycd` 在同一挂载根下。
    pub fn boot(src: Box<dyn yu_vfs::DataSource>, cfg: BootConfig) -> Result<Self, Diag> {
        Self::boot_with_aux(src, None, cfg)
    }

    /// 双根启动:编译产物在 `src`,编译器表(`YSCom.ycd`)可回退到 `aux`。
    ///
    /// 现实布局:`<project>/data/ysbin/*` + `<project>/system/YSCom/YSCom.ycd`,
    /// 或 SDK 目录。详见 [`TableSet::load_from`]。
    pub fn boot_with_aux(
        src: Box<dyn yu_vfs::DataSource>,
        aux: Option<Box<dyn yu_vfs::DataSource>>,
        cfg: BootConfig,
    ) -> Result<Self, Diag> {
        Self::boot_inner(src, aux, cfg)
    }

    fn boot_inner(
        src: Box<dyn yu_vfs::DataSource>,
        aux: Option<Box<dyn yu_vfs::DataSource>>,
        cfg: BootConfig,
    ) -> Result<Self, Diag> {
        let mut tables = if cfg.yscf_lenient {
            TableSet::load_from_lenient(src.as_ref(), aux.as_deref(), cfg.script_key)?
        } else {
            TableSet::load_from(src.as_ref(), aux.as_deref(), cfg.script_key)?
        };
        let semantics = crate::semantics::SemanticProfile::from_boot(&tables.boot);
        let handler_of =
            crate::vm::handlers::build_handler_table(&tables.boot.yscm, &semantics);
        let param_plans = build_param_plans(&tables.boot.yscm);

        // 入口标签(引擎 `FUN_00451e90` 按名字查 ysl;strcmp 字节级)。
        //
        // 标签名在 ysl 里是**原始 CP932 字节**:语料的演示标签有
        // `フェイスウィンドウサンプル` 这类非 ASCII 名。`LabelTable::get`
        // 只做 ASCII 等值(见 `tables.rs`),所以这里先用 CP932 编码再走
        // 字节级 `get_bytes`;ASCII 名的编码结果与原文相同,行为不变。
        let entry_name = match yu_format::Codec::Cp932.encode(&cfg.entry_label, b"entry") {
            Ok(bytes) => bytes,
            Err(_) => cfg.entry_label.as_bytes().to_vec(),
        };
        let label = tables
            .boot
            .labels
            .get_bytes(&entry_name)
            .ok_or_else(|| {
                diag::fatal(
                    code::rt::LABEL,
                    Boundary::Script,
                    format!("入口标签 `{}` 不在工程 ysl.ybn(拒绝启动)", cfg.entry_label),
                )
                .at_table("ysl.ybn")
            })?
            .clone();
        let script_id = label.script_id as u32;
        let pc = label.pc;
        {
            let script = tables.load_script(src.as_ref(), script_id)?;
            if pc as usize >= script.group_count() {
                return Err(diag::fatal(
                    code::rt::LABEL,
                    Boundary::Script,
                    format!(
                        "入口标签 `{}` 指向 s{script_id} pc={pc},脚本仅 {} 组",
                        cfg.entry_label,
                        script.group_count()
                    ),
                )
                .at_table("ysl.ybn"));
            }
        }

        let sys_count = tables.boot.sysvars.len() as u16;
        let sysvar_kinds: Vec<crate::sysvar::SysvarKind> = tables
            .boot
            .sysvars
            .decls
            .iter()
            .map(|d| crate::sysvar::SysvarKind::from_name(&d.name))
            .collect();
        let screen = (tables.boot.config.width, tables.boot.config.height);
        let binding = InputBinding::from_sysvars(&tables.boot.sysvars);
        // `@_TEXT_NUM`:工程文本总数在 boot 时求和一次(`yst_list` 启动后不变)。
        // 缺产物的脚本用 `u32::MAX` 哨兵(DIV-RT-016):不计入总数。
        let text_total: i64 = {
            let total: u64 = tables
                .boot
                .scripts
                .entries
                .iter()
                .map(|e| u64::from(e.text_count))
                .filter(|n| *n != u64::from(u32::MAX))
                .sum();
            total.min(i64::MAX as u64) as i64
        };
        // 逐命令命中计数按工程 yscm 的命令数开表(下标 = opcode)。
        let command_hits = vec![0u64; handler_of.len()];
        let handler_len = command_hits.len();

        let mut vm = Vm {
            src,
            aux,
            tables,
            semantics,
            data_loose: false,
            plan_ir: cfg.plan_ir,
            plan_cache: rustc_hash::FxHashMap::default(),
            plan_last: None,
            plan_fp_base: None,
            translation_rev: 0,
            plan_failed: rustc_hash::FxHashSet::default(),
            script_meta: Vec::new(),
            v555_frame_pool: Vec::new(),
            plan_fast_steps: 0,
            plan_slow_steps: 0,
            plan_ref_steps: 0,
            batch_stepped: 1,
            label_cache: rustc_hash::FxHashMap::default(),
            scheduler: Scheduler::new(),
            store: {
                let mut store = VariableStore::new();
                store.partial_index = semantics.partial_index;
                store
            },
            exec: rustc_hash::FxHashMap::default(),
            exec_slot: None,
            exec_slot_seq: u64::MAX,
            input: InputState::new(),
            binding,
            graphics_host: None,
            sound_host: None,
            emote_host: None,
            scriptpos_wire: crate::scriptpos::WIRE_GOSUB_U8,
            save_host: None,
            registry_host: None,
            events: Vec::new(),
            diags: MemorySink::new(),
            pending_effects: Vec::new(),
            domain_args_scratch: Vec::new(),
            script_errors: Vec::new(),
            frame: 0,
            now_ms: cfg.start_ms,
            live_clock: None,
            start_ms: cfg.start_ms,
            local_time: cfg.local_time,
            frame_ms: cfg.frame_ms,
            fps: cfg.fps,
            skip: false,
            sys_count,
            sysvar_kinds,
            text_total,
            screen,
            debug_mode: cfg.debug_mode,
            argv: cfg.argv,
            screen_color: cfg.screen_color,
            paths: cfg.paths,
            save_root: cfg.save_root,
            system_root: cfg.system_root,
            host_fs: crate::host_fs::HostFsHandle::default(),
            media_readonly: cfg.media_readonly,
            os_sound: cfg.os_sound,
            dx_mode: cfg.dx_mode,
            math3d_position_scale: cfg.math3d_position_scale,
            window_init_pos: cfg.window_init_pos,
            save_path_type: cfg.save_path_type,
            disk_free_bytes: cfg.disk_free_bytes,
            rng: crate::rng::Mt19937::new(cfg.rng_seed),
            record_events: cfg.record_events,
            handler_of,
            param_plans,
            cmd_cache: Vec::new(),
            eval_scratch: Vec::new(),
            decode_cache: rustc_hash::FxHashMap::default(),
            decode_cache_entries: 0,
            texts: BTreeMap::new(),
            text: crate::text::TextState::with_codec(cfg.display.default),
            text_layer_probe: None,
            script_codec: cfg.codecs.script,
            sjis_lead_remap: cfg.sjis_lead_remap,
            name_codec: cfg.codecs.name,
            display: cfg.display,
            translation: cfg.translation,
            menu_code: 0,
            window_exec_max: 0,
            window_exec_min: 0,
            window_exec_close: 0,
            window_exec_caption: 0,
            executed: 0,
            command_hits,
            command_counters: false,
            hit_mark: vec![0u64; handler_len],
            prof_commands: false,
            prof_ns: vec![0u64; handler_len],
            prof_calls: 0,
            prof_sample: 32,
            prof_hit_mark: vec![0u64; handler_len],
            globals_restore: Vec::new(),
            last_global_restore: vec![None; GLOBAL_RESTORE_KEYS],
            varact_calls: 0,
            varact_init_calls: 0,
            varact_type_calls: 0,
            restore_skips: 0,
            restore_rows: 0,
            prof_varact_sites: BTreeMap::new(),
            prof_sites: rustc_hash::FxHashMap::default(),
            varact_ops: [0; 8],
            varact_bytes: 0,
            script_slot_hits: 0,
            script_error_reported: false,
            dialogs: Vec::new(),
            next_dialog_id: 1,
            clipboard: Vec::new(),
            other: None,
            drop_files: Vec::new(),
            last_text_lines: 0,
            command_enable: vec![1u8; 128],
            unimplemented_cmds: BTreeMap::new(),
            unimplemented_reported: std::collections::BTreeSet::new(),
            aligned_stub_reported: std::collections::BTreeSet::new(),
            taskinfo_type_reported: std::collections::BTreeSet::new(),
            window_payload_reported: std::collections::BTreeSet::new(),
            event_capacity: DEFAULT_EVENT_CAPACITY,
            events_dropped: 0,
            cur_script: script_id,
            cur_pc: pc,
            cur_task: MAIN_TASK_ID.to_string(),
            cur_task_seq: u64::MAX,
            task_view: Vec::new(),
            asset_size_cache: FxHashMap::default(),
            movie_meta_cache: FxHashMap::default(),
            movie: MovieState::default(),
            movie_host: None,
        };
        vm.apply_global_initial_values();
        let restore = vm.build_globals_restore();
        vm.globals_restore = restore;
        vm.apply_script_locals(script_id);

        vm.exec.insert(
            MAIN_TASK_ID.to_string(),
            Box::new(ExecState::new(script_id, pc)),
        );
        vm.scheduler.spawn(TaskSeed::main(script_id, pc));
        vm.events.push(VmEvent::TaskSpawn {
            frame: 0,
            id: MAIN_TASK_ID.to_string(),
            script: script_id,
            pc,
            enabled: true,
            main: true,
        });
        // 兜底日志(非 Fatal,进诊断汇不进事件流——事件流是对齐对象,
        // 宿主经 `Vm::diags`/`take_diags` 可见;表来源另见
        // `table_provenance` 的 `sysvars: … <- …` 行):
        // 商业发行版不带编译器定义,系统变量按工程 ysv 指纹选 ABI 族,
        // 已用**工程自己的 ysv.ybn 逐项校验**(DIV-RT-016);命令表/
        // 参数名始终来自工程 ysc.ybn(数据驱动,无版本兜底)。
        if vm.tables.boot.ycd.is_none() {
            vm.emit_diag(
                diag::info(
                    code::table::FALLBACK,
                    Boundary::Table,
                    format!(
                        "工程无 system/YSCom/YSCom.ycd(商业发行版常态):按工程 ysv.ybn 指纹选择系统变量 ABI 族 {} (前缀已逐项校验通过,DIV-RT-016;表来自官方 ycd 或按工程 ysv 派生,见 profile 描述)。命令表/参数名来自 ysc.ybn,无版本兜底。",
                        vm.tables.boot.sysvars.describe()
                    ),
                )
                .at_table("YSCom.ycd"),
            );
        }
        Ok(vm)
    }

    /// `ysv.ybn` 一条记录的初值 → 运行值。
    ///
    /// **串初值是 YSTB 参数数据,要在装载时求值,不是按字面存字节。**
    /// 证据(0.481 商业引擎 `FUN_00456e50`,`0x456f61` 调用点):
    /// ```text
    /// uVar3 = *puVar11;                                  // u16 长度
    /// uVar8 = (*DAT_008097e0)(pvVar6, puVar11 + 1, uVar3); // 窗口求值器
    /// FUN_00465654(uVar10, pvVar6, uVar8);                // 写变量
    /// ```
    /// 同一条目里数值初值走 `FUN_004658e0`(int)/`FUN_00465800`(float)
    /// 直写,只有串初值过求值器 —— 因为 `0x4d` 字面量与 `$1143[38,21]`
    /// 这类表达式在字节层是同一种东西(命令参数形态)。
    ///
    /// 只认字面量的实现会把 `$1143[38,21]` 的**字节码本身**当字符串存进
    /// 变量,随后被脚本拼进资源路径(实测:`cg/face/` 类前缀位置出现
    /// `56 03 00 24 77 04 …`,VFS 报 `NUL byte in lookup key`)。
    fn ysv_init_value(&mut self, r: &VarRecord, ty: ElemType, script_id: u32) -> Value {
        if let Some(raw) = r.str_init_bytes().filter(|_| r.str_init_needs_eval()) {
            return match self.eval_init_expr(raw, script_id) {
                // 串槽位:结果按串口径归一(与参数槽同一套 coerce)。
                Ok(v) => crate::expr::ParamTy::Str.coerce(v),
                Err(d) => {
                    // 求值失败不猜:留痕后按空串建槽(与「未声明初值」同
                    // 口径),避免把字节码当内容继续传播。
                    self.report(d);
                    Value::Str(Vec::new())
                }
            };
        }
        r.init_value().unwrap_or_else(|| ty.default_value())
    }

    /// 求值一条 `ysv` 串初值窗口(装载期,无当前任务)。
    fn eval_init_expr(&mut self, raw: &[u8], script_id: u32) -> Result<Value, Diag> {
        let instrs = self.decoded_window(raw)?;
        if let Some(var) = crate::expr::single_value_var(&instrs) {
            let st = ExecState::new(script_id, 0);
            let mut access = VmAccess { vm: self, st: &st };
            return access.read(var, &[]);
        }
        let mut stack = std::mem::take(&mut self.eval_scratch);
        let st = ExecState::new(script_id, 0);
        let mut access = VmAccess { vm: self, st: &st };
        let r = Evaluator::with_codec(&mut access, self.script_codec)
            .eval_value_instrs(&instrs, &mut stack);
        self.eval_scratch = stack;
        r
    }

    fn apply_global_initial_values(&mut self) {
        let sys_count = self.sys_count;
        let records: Vec<_> = self
            .tables
            .boot
            .vars
            .records
            .iter()
            .filter(|r| matches!(r.kind, 1 | 3))
            .cloned()
            .collect();
        for r in records {
            let Some(ty) = r.elem_type() else { continue };
            if r.var_id < sys_count {
                // 前 sys_count 条 kind=1 是系统变量的镜像声明
                // (0.495 实测 548/548);系统变量由运行核按语义计算。
                continue;
            }
            let dims: Vec<usize> = r.dims.iter().map(|&d| d as usize).collect();
            let init = self.ysv_init_value(&r, ty, 0);
            self.store.declare(
                VarRef::new(VarSpace::for_elem(ty), r.var_id),
                ty,
                &dims,
                &init,
            );
        }
    }

    /// 启动期投影 `VARACT[INIT]` 需要的全局记录(ysv 在本进程内不变)。
    ///
    /// 过滤条件与 `restore_globals` 的可观察条件一致:`kind == 1`、
    /// 非系统变量镜像、类型可解析。初值在这里解码一次,之后每次恢复
    /// 只按 `ty/dims/init` 重置槽位。
    fn build_globals_restore(&mut self) -> Vec<GlobalRestore> {
        let sys_count = self.sys_count;
        let records: Vec<_> = self
            .tables
            .boot
            .vars
            .records
            .iter()
            .filter(|r| r.kind == 1 && r.var_id >= sys_count)
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(records.len());
        for r in records {
            let Some(ty) = r.elem_type() else { continue };
            let init = self.ysv_init_value(&r, ty, 0);
            let family = match r.value_type {
                2 => 1,
                3 => 2,
                _ => 0,
            };
            out.push(GlobalRestore {
                var: VarRef::new(VarSpace::for_elem(ty), r.var_id),
                ty,
                dims: r.dims.iter().map(|&d| d as usize).collect(),
                init,
                group: r.group,
                family,
            });
        }
        out
    }

    fn apply_script_locals(&mut self, script_id: u32) {
        let records: Vec<_> = self
            .tables
            .boot
            .vars
            .locals_of(script_id as u16)
            .cloned()
            .collect();
        for r in records {
            let Some(ty) = r.elem_type() else { continue };
            let dims: Vec<usize> = r.dims.iter().map(|&d| d as usize).collect();
            let init = self.ysv_init_value(&r, ty, script_id);
            // 局部变量的声明指令会建槽;YSVR 只补初值镜像,不覆盖已建槽。
            self.store.declare_if_absent(
                VarRef::new(VarSpace::for_elem(ty), r.var_id),
                ty,
                &dims,
                &init,
            );
        }
    }

    // ---------------------------------------------------------- 访问器

    pub fn tables(&self) -> &TableSet {
        &self.tables
    }

    /// 已装载表的语义形态(启动时派生一次;行为门控的唯一来源)。
    ///
    /// 处理器/宿主判断跨版本语义时用本访问器,不要直接比较
    /// `tables().boot.yscm.version`。
    pub fn semantics(&self) -> crate::semantics::SemanticProfile {
        self.semantics
    }

    /// 标记数据源以宽松模式装载(`CompatMode::Loose`)。
    ///
    /// 只在**已确认存在补丁负载**(索引校验失配)时由引擎在启动后注入;
    /// 影响 `fill_cmd` 的 `0x4d` 窗口自定界补读(见 [`Vm::data_loose`])。
    /// 严格/原始数据保持 `false`,遇坏窗口仍按 `rt.expr.malformed` 报错。
    pub fn set_data_loose(&mut self, loose: bool) {
        if self.data_loose != loose {
            self.data_loose = loose;
            self.invalidate_plan_cache();
        }
    }

    /// 当前是否按宽松数据模式运行。
    pub fn data_loose(&self) -> bool {
        self.data_loose
    }

    /// 可变表集合(预装载脚本 / 诊断用)。
    ///
    /// **不要替换 `boot.yscm`**:`semantics()` 是 boot 时按 `yscm` 头版本
    /// 派生的快照,替换命令表会让门控与表事实脱节。需要换表请重新 boot。
    pub fn tables_mut(&mut self) -> &mut TableSet {
        // 表可被调用方修改:Plan IR 的指纹/编译结果全部作废。
        self.invalidate_plan_cache();
        &mut self.tables
    }

    pub fn events(&self) -> &[VmEvent] {
        &self.events
    }

    /// 取走已排队事件(调用方消费式读取;长跑应每帧或定期调用)。
    pub fn take_events(&mut self) -> Vec<VmEvent> {
        std::mem::take(&mut self.events)
    }

    /// 取走已排队事件并追加到调用方缓冲(避免每次分配)。
    pub fn drain_events(&mut self, out: &mut Vec<VmEvent>) {
        out.append(&mut self.events);
    }

    /// 调事件队列容量(0 = 不保留事件)。
    pub fn with_event_capacity(mut self, cap: usize) -> Self {
        self.event_capacity = cap.max(1);
        self.events.truncate(self.event_capacity);
        self
    }

    /// 安装图形域同步宿主。
    ///
    /// 安装后,图形/窗口/文本/帧事件在产生时同步送给宿主;INFO 命令通过
    /// [`crate::event::GraphicsHost::query`] 在脚本执行期取状态并写 `LET`。
    /// **调用方不得再把同一批事件 drain 后喂给同一个宿主**(会重复应用)。
    pub fn set_graphics_host(&mut self, host: Box<dyn crate::event::GraphicsHost>) {
        self.graphics_host = Some(host);
    }

    /// 取走图形宿主(便于宿主自己持有 `Rc` 状态)。
    pub fn take_graphics_host(&mut self) -> Option<Box<dyn crate::event::GraphicsHost>> {
        self.graphics_host.take()
    }

    /// 安装影片播放端口(宿主实现;内核只做语义,见
    /// [`crate::event::MovieHost`])。
    ///
    /// 未安装时 `MOVIE` 仍更新内核状态(脚本可见的 `MOVIEINFO` 全部可答),
    /// 只是没有画面;`MOVIEINFO[PLAY]` 退回内核记录的播放意图。
    pub fn set_movie_host(&mut self, host: Box<dyn crate::event::MovieHost>) {
        self.movie_host = Some(host);
    }

    /// 取走影片播放端口。
    pub fn take_movie_host(&mut self) -> Option<Box<dyn crate::event::MovieHost>> {
        self.movie_host.take()
    }

    /// 借用影片播放端口(宿主每帧取帧用;端口仍由 VM 持有)。
    pub fn movie_host_mut(&mut self) -> Option<&mut (dyn crate::event::MovieHost + 'static)> {
        self.movie_host.as_deref_mut()
    }

    /// 是否处于**影片模式**(官方 `0x7fab00` 非空)。
    ///
    /// 影片模式下其他层一律不显示;`MOVIE[PLAY=0]` 只停止播放,仍遮住图层,
    /// 直到 `MOVIEEND`(手册 `movie/movie.html` 例 3)。宿主据此决定是否
    /// 只呈现影片画面。
    pub fn movie_mode(&self) -> bool {
        self.movie.file.is_some()
    }

    /// 影片族当前状态(宿主/诊断用;`MOVIEINFO` 的数据源)。
    pub fn movie_state(&self) -> &MovieState {
        &self.movie
    }

    /// 安装声音域同步宿主。安装后 `Domain::Sound` 事件同步进入宿主；
    /// `SOUNDINFO` 通过 [`crate::event::SoundHost::query`] 取状态并写 `LET`。
    /// **调用方不得再把同一批事件 drain 后喂给同一个宿主**。
    pub fn set_sound_host(&mut self, host: Box<dyn crate::event::SoundHost>) {
        self.sound_host = Some(host);
    }

    /// 注入 `TASKINFO[SCRIPTPOS]` 的线格式(宿主按存档容器版本选定)。
    pub fn set_scriptpos_wire(&mut self, wire: crate::scriptpos::ScriptPosWire) {
        self.scriptpos_wire = wire;
    }

    /// 当前 `TASKINFO[SCRIPTPOS]` 线格式。
    pub fn scriptpos_wire(&self) -> crate::scriptpos::ScriptPosWire {
        self.scriptpos_wire
    }

    /// 取走声音宿主(便于宿主自己持有 `Rc` 状态)。
    pub fn take_sound_host(&mut self) -> Option<Box<dyn crate::event::SoundHost>> {
        self.sound_host.take()
    }

    /// 安装 E-mote 域同步宿主。安装后 `EMOTE` 在**命令时刻**同步进入
    /// 宿主;`EMOTEINFO` 通过 [`crate::event::EmoteHost::query`] 取状态并
    /// 写 `LET`;`SYSTEMINFO[EMOTE]` 读宿主能力位。
    /// **调用方不得再把同一批事件 drain 后喂给同一个宿主**。
    pub fn set_emote_host(&mut self, host: Box<dyn crate::event::EmoteHost>) {
        self.emote_host = Some(host);
    }

    /// 取走 E-mote 宿主(便于宿主自己持有 `Rc` 状态)。
    pub fn take_emote_host(&mut self) -> Option<Box<dyn crate::event::EmoteHost>> {
        self.emote_host.take()
    }

    /// 安装存档域同步宿主。安装后 `SAVE`/`LOAD`/`SAVEEND` 在**命令
    /// 时刻**走 [`crate::event::SaveHost`] 的预约/刷盘/拉取契约;
    /// `FILEACT`/`FILEINFO`/`SAVEINFO` 的 DomainCall 也在 [`Vm::emit`] 里
    /// **同步**喂给宿主(与 Graphics/Sound 同口径,官方处理体就是命令时刻
    /// 执行)。事件照常入队供 trace 记录,因此**调用方不得再把 drain 出来的
    /// 同一批事件喂给宿主**(会重复应用)。
    pub fn set_save_host(&mut self, host: Box<dyn crate::event::SaveHost>) {
        self.save_host = Some(host);
    }

    /// 安装独立运行面（仅精确 555 由引擎调用；旧版不调用）。
    pub fn install_other_runtime(&mut self) {
        crate::other::install(self);
        // 安装前缓存过的脚本未跑过独立运行面静态声明:清掉缓存,下一次
        // ensure_script 会补跑(入口脚本由 apply_initial_script_statics 处理)。
        self.script_meta.clear();
        crate::other::apply_initial_script_statics(self);
    }

    pub(crate) fn main_script_id(&self) -> Option<u32> {
        self.exec.get(MAIN_TASK_ID).map(|st| st.script_id)
    }

    /// 取走存档宿主。
    pub fn take_save_host(&mut self) -> Option<Box<dyn crate::event::SaveHost>> {
        self.save_host.take()
    }

    /// 安装注册表读取宿主(`REGINFO`;桌面宿主持有 Windows 注册表能力)。
    pub fn set_registry_host(&mut self, host: Box<dyn crate::event::RegistryHost>) {
        self.registry_host = Some(host);
    }

    /// 因容量上限被丢弃的最旧事件数。
    pub fn events_dropped(&self) -> u64 {
        self.events_dropped
    }

    pub fn event_jsonl(&self) -> String {
        crate::json::to_jsonl(&self.events)
    }

    pub fn diags(&self) -> &[Diag] {
        self.diags.records()
    }

    pub fn take_diags(&mut self) -> Vec<Diag> {
        self.diags.take()
    }

    /// 丢弃当前诊断但保留缓冲容量(服务端无 `/diag` 订阅者时用)。
    pub fn clear_diags(&mut self) {
        self.diags.clear();
    }

    pub fn script_errors(&self) -> &[String] {
        &self.script_errors
    }

    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }

    /// 本步任务链投影(`TASKINFO` 数据源)。
    pub(crate) fn task_view(&self) -> &[TaskView] {
        &self.task_view
    }

    pub fn store(&self) -> &VariableStore {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut VariableStore {
        &mut self.store
    }

    pub fn input(&self) -> &InputState {
        &self.input
    }

    pub fn binding(&self) -> &InputBinding {
        &self.binding
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn skip(&self) -> bool {
        self.skip
    }

    pub fn now_ms(&self) -> u32 {
        self.live_clock.map_or(self.now_ms, |clock| clock.now_ms())
    }

    /// 实时宿主注入命令时刻墙钟;`None` = 确定性 tick 起点(`Engine::tick`)。
    pub fn set_live_clock(&mut self, clock: Option<HostClock>) {
        self.live_clock = clock;
    }

    /// 本 tick 起点(确定性时钟值;诊断/调度比较用)。
    pub fn tick_now_ms(&self) -> u32 {
        self.now_ms
    }

    pub fn start_ms(&self) -> u32 {
        self.start_ms
    }

    /// 只读系统变量(证据/诊断用;不执行脚本、不改脚本/变量状态;
    /// 只清空读侧诊断队列,避免污染下一条命令的位置)。
    pub fn debug_sysvar(&self, id: u16, indices: &[i64]) -> Result<Value, yu_log::Diag> {
        let st = ExecState::new(0, 0);
        let result = crate::sysvar::read(
            self,
            &st,
            crate::value::VarRef::new(crate::value::VarSpace::At, id),
            indices,
        );
        // 诊断读取不在命令上下文:读侧静默回退的入队诊断若留到下一次
        // `step_command` 会被挂到错误的 script/pc。这里读出即丢弃,
        // 避免污染;脚本路径的诊断仍由 `step_command` 正常发出。
        if let Some(state) = self.other.as_ref() {
            state.read_diags.borrow_mut().clear();
        }
        result
    }

    /// 宿主注入的本地时间基准(`@_TIME`;`None` = 确定性注入时钟)。
    pub fn local_time(&self) -> Option<HostLocalTime> {
        self.local_time
    }

    pub fn debug_mode(&self) -> bool {
        self.debug_mode
    }

    pub fn argv(&self) -> &[Vec<u8>] {
        &self.argv
    }

    /// v555 `_DROPFILE_NUM`:最近一次 `PRODUCT[COM=21/24]` 枚举的文件数。
    #[must_use]
    pub fn drop_files_len(&self) -> usize {
        self.other
            .as_ref()
            .map_or(self.drop_files.len(), |state| state.drop_files.len())
    }

    /// v555 `_DROPFILE(i)`:枚举结果第 `i` 个**文件名**(不含目录前缀)。
    #[must_use]
    pub fn drop_file(&self, index: usize) -> Option<&[u8]> {
        match self.other.as_ref() {
            Some(state) => state.drop_files.get(index).map(Vec::as_slice),
            None => self.drop_files.get(index).map(Vec::as_slice),
        }
    }

    /// 最近一次 `TEXT[FILE]` 的行数(v555 `PRODUCT[COM=23]` 来源)。
    #[must_use]
    pub fn last_text_lines(&self) -> usize {
        self.other
            .as_ref()
            .map_or(self.last_text_lines, |state| state.last_text_lines)
    }

    /// 仍在链上、可被调度的任务数(宿主判“主任务走完但子任务仍在跑”用)。
    #[must_use]
    pub fn live_tasks(&self) -> usize {
        self.scheduler.live_tasks()
    }

    /// 有执行栈的任务快照 `(任务名, 脚本号, pc)`(诊断/取证用)。
    ///
    /// 只读观察:不改变调度、不推进 pc。按键名排序,保证同一状态输出稳定。
    #[must_use]
    pub fn task_positions(&self) -> Vec<(String, u32, u32)> {
        let mut out: Vec<(String, u32, u32)> = self
            .exec
            .iter()
            .map(|(name, state)| (name.clone(), state.script_id, state.pc))
            .collect();
        out.sort();
        out
    }

    /// 当前正在执行的任务 id(独立运行面按任务分栈用)。
    #[allow(dead_code)]
    pub(crate) fn current_task(&self) -> &str {
        &self.cur_task
    }

    /// v555 `PRODUCT[COM=21/24]`:按 VFS 目录前缀填充 `_DROPFILE` 表。
    ///
    /// 官方处理体在宿主文件系统/引擎路径表上枚举(COM 21 `FindFirstFileA`、
    /// COM 24 扫描引擎文件表);本内核把同一语义落到**已挂载数据源**
    /// (`src` → `aux`),这样封包内的 `scenario/` 与散盘覆盖层都能看到。
    /// 只返回直接子文件的名字(与官方 `cFileName` 一致;目录项按官方
    /// COM 21 的写法带 `/` 后缀,本函数保留,调用方自会拼接)。
    ///
    /// 上限 0x2000 与官方拖放表一致(`FUN_0045a785` 的比较常量)。
    /// 读取已挂载数据源(`src` → `aux`)某前缀下的直接子文件。
    ///
    /// 中性能力:旧版不调用;独立运行面 `PRODUCT[COM=21/24]` 用它填充
    /// `_DROPFILE`。上限 0x2000 与官方拖放表一致。
    pub(crate) fn list_asset_dir(&self, prefix: &[u8]) -> Vec<Vec<u8>> {
        let Ok(key) = yu_vfs::LookupKey::new(prefix, yu_vfs::Codec::Cp932) else {
            return Vec::new();
        };
        let entries = match self.src.list(&key) {
            Ok(entries) => entries,
            Err(_) => match self.aux.as_ref().map(|aux| aux.list(&key)) {
                Some(Ok(entries)) => entries,
                _ => return Vec::new(),
            },
        };
        entries
            .into_iter()
            .filter(|e| !matches!(e.kind, yu_vfs::EntryKind::Dir))
            .map(|e| e.name)
            .take(0x2000)
            .collect()
    }

    pub fn screen(&self) -> (u32, u32) {
        self.screen
    }

    /// 运行期改写引擎屏幕尺寸(`SYSTEM[SX,SY]`,官方 `0x47f2f4`)。
    ///
    /// 只改 VM 侧事实(`_SCREEN_SIZE_X/Y` 的读取源);渲染目标的重建由宿主
    /// 消费域事件完成(官方同时重建后缓冲,本内核端口尚未接线)。
    pub fn set_screen(&mut self, width: u32, height: u32) {
        self.screen = (width, height);
    }

    /// 取某任务的执行位快照(诊断 / TASKINFO 用)。
    ///
    /// 正在泵的任务,执行位在 `exec_slot` 而不是 `exec` 里 —— 漏查会让
    /// `TASKINFO` 读到旧状态(脚本可见)。
    pub(crate) fn exec_of(&self, id: &str) -> Option<&ExecState> {
        if let Some((slot_id, st)) = &self.exec_slot {
            if slot_id == id {
                return Some(st);
            }
        }
        self.exec.get(id).map(|st| &**st)
    }

    /// 把缓存里的执行位还回 `exec`(换任务 / 任务结束 / 需要遍历时)。
    fn flush_exec_slot(&mut self) {
        if let Some((id, st)) = self.exec_slot.take() {
            self.exec.insert(id, st);
        }
        self.exec_slot_seq = u64::MAX;
    }

    /// 输入状态的可变借用(写入输入系统变量)。
    /// 可变输入状态(宿主注入与测试用)。
    pub fn input_state_mut(&mut self) -> &mut InputState {
        &mut self.input
    }

    /// `@_SCREEN_COLOR`(宿主注入的色深)。
    pub fn screen_color(&self) -> u32 {
        self.screen_color
    }

    /// 路径类系统变量(宿主注入)。
    pub fn host_paths(&self) -> &HostPaths {
        &self.paths
    }

    /// `@_MEDIA_READONLY`(宿主注入)。
    pub fn media_readonly(&self) -> bool {
        self.media_readonly
    }

    /// `@_OS_SOUND`(宿主注入)。
    pub fn os_sound(&self) -> bool {
        self.os_sound
    }

    /// `@_DXMODE`(宿主注入)。
    pub fn dx_mode(&self) -> u32 {
        self.dx_mode
    }

    /// `@_WINDOW_INIT_POS`(宿主从 `yscfg.dat` 第 10 项注入;DIV-RT-047)。
    pub fn window_init_pos(&self) -> i64 {
        self.window_init_pos
    }

    /// `@_SAVE_PATH_TYPE`(宿主从 `yssfs.dat` 偏移 0x54 读入)。
    pub fn save_path_type(&self) -> i64 {
        self.save_path_type
    }

    /// 存档盘剩余字节数(宿主注入;`None` = 未提供)。
    pub fn disk_free_bytes(&self) -> Option<u64> {
        self.disk_free_bytes
    }

    /// `@_TEXT_NUM`:工程文本总数。
    ///
    /// 引擎在装载 `ysbin/yst.ybn` 时把其头部的 text_total 写进 `[0x80174c]`
    /// (REA `0x45d73f`),getter `0x4276e3` 直接读它。内核不装载 `yst.ybn`,
    /// 改用 `yst_list` 逐脚本 `text_count` 求和 —— ERIS 0.495 实测两者都是
    /// **396**(见 DIV-RT-048)。两者若在其它工程分歧,以引擎口径为准的
    /// `yst.ybn` 头部尚未接入,按已知偏差记录。
    pub fn text_total(&self) -> i64 {
        // boot 时已求和(缺产物脚本的 `u32::MAX` 哨兵已剔除)。
        self.text_total
    }

    /// `@_SYSTEM_VERSION` 的引擎版本号。
    ///
    /// 与行为门控共用 [`Self::semantics`] 的派生值(同一来源),不另行
    /// 读取 `tables.boot.yscm.version`。
    pub fn engine_version(&self) -> u32 {
        self.semantics.ysc_version
    }

    /// 系统变量 ABI 表(名字/类型/维数)。
    pub fn sysvars(&self) -> &crate::sysvar_abi::SysVarTable {
        &self.tables.boot.sysvars
    }

    /// 系统变量 id → 启动期预解析的语义类别(O(1) 数组索引)。
    #[inline]
    pub(crate) fn sysvar_kind(&self, id: u16) -> crate::sysvar::SysvarKind {
        self.sysvar_kinds
            .get(usize::from(id))
            .copied()
            .unwrap_or(crate::sysvar::SysvarKind::Unknown)
    }

    /// 表来源描述(进 golden 头/trace,可审计)。
    pub fn table_provenance(&self) -> Vec<String> {
        let mut out = vec![
            format!(
                "ysc: v{} ({} 命令)",
                self.tables.boot.yscm.version,
                self.tables.boot.yscm.len()
            ),
            format!(
                "ysl: v{} ({} 标签)",
                self.tables.boot.labels.version,
                self.tables.boot.labels.len()
            ),
            format!(
                "ysv: v{} ({} 记录)",
                self.tables.boot.vars.version,
                self.tables.boot.vars.records.len()
            ),
            format!(
                "yst_list: v{} ({} 条)",
                self.tables.boot.scripts.version,
                self.tables.boot.scripts.len()
            ),
            format!(
                "yscfg: v{} ({}x{})",
                self.tables.boot.config.version,
                self.tables.boot.config.width,
                self.tables.boot.config.height
            ),
            format!(
                "sysvars: {} 项 <- {}",
                self.tables.boot.sysvars.len(),
                self.tables.boot.sysvars.source.describe()
            ),
        ];
        if let Some(ycd) = &self.tables.boot.ycd {
            out.push(format!(
                "ycd: v{} ({} 命令)",
                ycd.version,
                ycd.commands.len()
            ));
        } else {
            out.push("ycd: 不存在(商业发行版;系统变量改用引擎 ABI 表 + ysv 校验)".to_string());
        }
        out
    }

    pub fn texts(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.texts
    }

    /// 当前显示文本(默认层;`WORD`/`_` 追加,`$_TEXT` 写入替换)。
    pub fn current_text(&self) -> Vec<u8> {
        self.text.bytes.clone()
    }

    /// `$_TEXT_FLAG` 控制字节流(引擎 `[state+0x3c]`;见 [`crate::text::flag`])。
    pub fn text_flags(&self) -> Vec<u8> {
        self.text.flags.clone()
    }

    /// `$_TEXT` 的**借用**读取(只读消费者;`Value` 口径仍走 [`Self::current_text`])。
    pub fn text_bytes(&self) -> &[u8] {
        &self.text.bytes
    }

    /// `$_TEXT_FLAG` 的借用读取(只读消费者)。
    pub fn text_flags_ref(&self) -> &[u8] {
        &self.text.flags
    }

    /// 当前文本输出模式(引擎 `[state+0x1c]`):1 = 自动,其余 = 手动。
    pub fn text_output_mode(&self) -> u8 {
        self.text.output_mode
    }

    /// 文本层状态快照(诊断/探针;渲染走 [`Self::text_frame`])。
    pub(crate) fn text_window_none(&self) -> bool {
        self.text.window().is_none()
    }

    pub(crate) fn text_line_complete_now(&self) -> bool {
        self.text.line_complete()
    }

    pub fn text_state(&self) -> crate::text::TextSnapshot {
        crate::text::TextSnapshot::from(&self.text)
    }

    /// 文本增量(引擎 `FUN_00404914` 的 step 日志;`since` = 已应用步数)。
    pub fn text_frame(&self, since: usize) -> crate::text::TextFrame {
        self.text.text_frame(since)
    }

    /// 当前页已产生的 step 总数(增量拉取的游标上限)。
    pub fn text_steps_len(&self) -> usize {
        self.text.steps_len()
    }

    /// `'P'` 换页代数(gfx 据此重置已提交字形)。
    pub fn text_page_clear_seq(&self) -> u64 {
        self.text.page_clear_seq
    }

    /// 官方 `FUN_004046fc` 的按钮拆分:pre-layout 只用 skip,post 用 click|skip。
    fn text_advance_buttons(&self) -> (bool, bool) {
        (
            self.input.text_click_requested(&self.text.click_buttons),
            self.input.text_skip_requested(&self.text.skip_buttons),
        )
    }

    /// 当前文本层 ID 原始字节(引擎 `state+0x00` 的来源;gfx 按路径规范化)。
    pub fn text_layer_id(&self) -> &[u8] {
        &self.text.layer_id
    }

    /// 安装 `TEXT[ID]` 解析探针(引擎在 gfx 就绪后注入)。
    pub fn set_text_layer_probe(
        &mut self,
        probe: Option<Box<dyn FnMut(&[u8]) -> Option<(i64, i64)>>>,
    ) {
        self.text_layer_probe = probe;
    }

    /// 注入/替换运行时翻译表(`None` 恢复原文行为)。
    ///
    /// 只影响之后执行的 `WORD`/`GOSUB` 与随后装载的 `TEXT[FILE]`;已经
    /// 进入 `$_TEXT` 的字节不回溯改写。
    pub fn set_translation(&mut self, translation: Option<crate::translation::TranslationTable>) {
        self.translation = translation;
        self.translation_rev = self.translation_rev.wrapping_add(1);
        // 文本常量在 fill_cmd 构建缓存时重写;换表后必须让缓存重建。
        self.cmd_cache.clear();
        self.invalidate_plan_cache();
    }

    /// 当前翻译表统计(`None` = 未装载翻译)。
    #[must_use]
    pub fn translation_stats(&self) -> Option<crate::translation::TranslationStats> {
        self.translation
            .as_ref()
            .map(crate::translation::TranslationTable::stats)
    }

    /// 翻译表规模:`(WORD 条数, 剧本行条数, GOSUB 调用点条数)`。
    #[must_use]
    pub fn translation_counts(&self) -> Option<(usize, usize, usize)> {
        self.translation.as_ref().map(|table| {
            (
                table.word_count(),
                table.scenario_count(),
                table.call_count(),
            )
        })
    }

    /// 注入目标层表面宽高(引擎每 tick 从 gfx 当前状态查询后推入)。
    pub fn set_text_window(&mut self, size: Option<(i64, i64)>) {
        self.text.set_window(size);
    }

    /// 宿主渲染器到达点击等待标志后推入(`TEXTINFO[CLICK]` 的数据源)。
    pub fn set_text_click(&mut self, click: bool) {
        self.text.click = click;
    }

    /// 追加显示文本(`WORD` 文本段 / `_` 式值;手册 `basic/svariable.html`:
    /// `$_TEXT` = 現在表示されているテキストの内容)。同时按字符写
    /// `$_TEXT_FLAG` 的 `'1'`/`'2'`(REA `0x458d44`)。
    /// 按当前脚本的显示 codec 追加文本(逐脚本覆盖;默认 display.default)。
    pub(crate) fn append_text_for_script(
        &mut self,
        script_id: u32,
        bytes: &[u8],
    ) -> yu_format::Codec {
        let _ = script_id;
        let codec = self.display.codec();
        self.text.append_text_with_codec(codec, bytes);
        codec
    }

    /// 执行层全局 codec(字符串操作/标签/存档;不按脚本切)。
    pub(crate) fn script_text_codec(&self, _script_id: u32) -> yu_format::Codec {
        self.script_codec
    }

    /// 路径/文件名 codec。
    pub(crate) fn name_text_codec(&self) -> yu_format::Codec {
        self.name_codec
    }

    /// 替换显示文本(`$_TEXT` 写入;手册 ○ 可赋值 = 覆盖当前内容)。
    /// 标志流不在此重建:引擎写入路径未取证(`DIV-RT-032` 仍挂写入)。
    pub(crate) fn set_text(&mut self, bytes: Vec<u8>) {
        // 官方 `0x446b98`(id 0x7a)只把 RHS 逐字节拷进 `[state+0x38]`,
        // 不重建 `+0x3c/+0x40..+0x5c` 表、不动游标(DIV-RT-032)。
        self.text.bytes = bytes;
    }

    /// 清系统文本缓冲(`TEXT[CLEAR=1]` 的通用能力;独立运行面的
    /// `TEXT[FILE,CLEAR]` 也复用同一状态操作)。
    pub(crate) fn clear_text(&mut self) {
        self.text.clear();
    }

    /// 替换 `$_TEXT_FLAG` 控制字节流。
    ///
    /// REA `0x446b98..0x446bb5`(id 0x7b):把 RHS 字符串**逐字节拷进**
    /// `[state+0x3c]` 已有的标志缓冲;不改文本缓冲(`+0x38`)、不重建文本、
    /// 不按字符重算标志。按 DIV-RT-032 的写入路径。
    pub(crate) fn set_text_flags(&mut self, bytes: Vec<u8>) {
        // 官方同族写入(0x446b98..)：只拷字节;逐字符表/游标保持原样。
        self.text.flags = bytes;
    }

    /// `@_MENUCODE` 读取(菜单域宿主选中项后应经 [`Vm::set_menu_code`] 推入)。
    pub(crate) fn menu_code(&self) -> i64 {
        self.menu_code
    }

    /// `@_MENUCODE` 写入(手册 ○;菜单域宿主)。
    pub fn set_menu_code(&mut self, code: i64) {
        self.menu_code = code;
    }

    /// `@_WINDOW_EXEC_MAX/MIN/CLOSE/CAPTION` 读写(MAX/CLOSE 手册 ○;
    /// MIN/CAPTION 手册无页,按 REA 落地)。
    ///
    /// 官方存储是**有符号字节**(0.495 getter `FUN_00427350` case
    /// 117/118/119/120 = `MOVSX EBP,byte ptr [0x801918/1c/20/24]`;
    /// 写入 `MOV byte ptr [0x80191c],DL`),所以这里按 `i8` 截断后再
    /// 符号扩展 —— 脚本写 300 读回 44,写 -1 读回 -1。
    pub(crate) fn window_exec(&self, which: &str) -> i64 {
        match which {
            "MAX" => self.window_exec_max,
            "MIN" => self.window_exec_min,
            "CAPTION" => self.window_exec_caption,
            // 剩下的只有 "CLOSE"(调用方都按名字先过滤过)。
            _ => self.window_exec_close,
        }
    }

    pub(crate) fn set_window_exec(&mut self, which: &str, v: i64) {
        let v = i64::from(v as i8);
        match which {
            "MAX" => self.window_exec_max = v,
            "MIN" => self.window_exec_min = v,
            "CAPTION" => self.window_exec_caption = v,
            _ => self.window_exec_close = v,
        }
    }

    /// 宿主窗口的“关闭”按钮被按下(手册 `○@_WINDOW_EXEC_CLOSE`)。
    ///
    /// 引擎窗口过程把 WM_CLOSE 变成脚本可读的 0/1 状态,由脚本决定是否
    /// `END`;宿主**不得**直接退出进程。重复调用保持为 1。
    pub fn request_window_close(&mut self) {
        self.set_window_exec("CLOSE", 1);
    }

    /// 宿主要求的最大化状态(与 `request_window_close` 同型)。
    pub fn request_window_maximize(&mut self) {
        self.set_window_exec("MAX", 1);
    }

    /// 宿主窗口的「最小化」按钮被按下(手册无页;REA 落地,`fixed(no-manual)`)。
    ///
    /// 官方窗口过程 `FUN_0045acdc`(0.495)在 `WM_SYSCOMMAND`(`& 0xFFF0`)
    /// 分支 `SC_MINIMIZE (0xF020)` 写 `DAT_0080191c = (char)*ecx + 1`
    /// —— 即 `_WINDOW_EXEC_MIN = 窗口槽号 + 1`(主窗口槽 0 ⇒ 1);
    /// 同函数 `SC_MAXIMIZE (0xF030)` 写 `_WINDOW_EXEC_MAX`、
    /// `SC_CLOSE (0xF060)` 写 `_WINDOW_EXEC_CLOSE = 1`。
    /// 内核只持有状态,窗口动作由宿主决定。
    pub fn request_window_minimize(&mut self) {
        self.set_window_exec("MIN", 1);
    }

    /// 宿主窗口的「尺寸再初始化」事件(手册无页;DIV-RT-007)。
    ///
    /// 语料语义(`es_Scenario.yst`):`@_WINDOW_EXEC_CAPTION == 1` ⇒ 脚本
    /// 写回 0 并按新尺寸重建窗口。内核只持有这个一次性标志;触发条件
    /// (`WM_SYSCOMMAND` 路径里 `*ecx` 的来源)未取证,因此**只能由宿主**
    /// 在它认为需要重建窗口时调用本 setter,VM 不猜。
    pub fn request_window_caption(&mut self) {
        self.set_window_exec("CAPTION", 1);
    }

    // ---------------------------------------------------------- DIALOG

    /// 当前待回答的 DIALOG(按发起顺序)。宿主应逐个呈现并调用
    /// [`Vm::answer_dialog`];官方 MessageBox 是模态的,正常至多一条。
    pub fn pending_dialogs(&self) -> &[crate::dialog::DialogRequest] {
        &self.dialogs
    }

    /// 某任务当前挂起的 DIALOG id。
    pub fn dialog_of_task(&self, task: &str) -> Option<u64> {
        self.dialogs.iter().find(|d| d.task == task).map(|d| d.id)
    }

    // ---------------------------------------------------------- 剪贴板

    /// 内核侧剪贴板文本镜像(CP932 原始字节;`CLIPACT` 写、`CLIPINFO` 读)。
    pub fn clipboard(&self) -> &[u8] {
        &self.clipboard
    }

    /// 宿主注入外部剪贴板内容(OS 剪贴板是宿主状态;内核只保存镜像)。
    pub fn set_clipboard(&mut self, bytes: Vec<u8>) {
        self.clipboard = bytes;
    }

    /// `ERROR` 设置的逐命令启用表(引擎 `0x689b00`;默认全 1)。
    ///
    /// **未取证**:该表在引擎里的消费者未定位(REA 只找到初始化
    /// `0x462124`),因此内核只保存它、不据此改变分派(DIV-RT-046)。
    pub fn command_enable(&self) -> &[u8] {
        &self.command_enable
    }

    /// 回答一条 DIALOG。
    ///
    /// - `button`:1 基按钮序号(OK/Yes/No/Cancel 的位置,见
    ///   [`crate::dialog::DialogButtons`]);写回 `LET`。
    /// - `text`:`INPUT=1` 时的输入文本(CP932 原始字节),写回 `LETSTR`;
    ///   非 INPUT 模式忽略。
    ///
    /// 官方是同步模态(宿主线程被 MessageBox 阻塞);内核改为任务挂起 +
    /// 本方法回答,回答后任务在下一个逻辑帧从 `DIALOG` 的下一条继续
    /// (pc 在分派前已前进,与引擎一致)。
    pub fn answer_dialog(
        &mut self,
        id: u64,
        button: u8,
        text: Option<&[u8]>,
    ) -> Result<(), yu_log::Diag> {
        let Some(pos) = self.dialogs.iter().position(|d| d.id == id) else {
            return Err(diag::recoverable(
                code::rt::CMD_SLOT,
                Boundary::Script,
                format!("DIALOG#{id} 不存在或已回答"),
            ));
        };
        let request = &self.dialogs[pos];
        if !request.accepts_button(button) {
            return Err(diag::recoverable(
                code::rt::CMD_SLOT,
                Boundary::Script,
                format!(
                    "DIALOG#{id} 按钮序号 {button} 越界({} 的合法范围 1..={})",
                    request.buttons.as_str(),
                    request.buttons.count()
                ),
            ));
        }
        if request.requires_text() && text.is_none() {
            return Err(diag::recoverable(
                code::rt::CMD_SLOT,
                Boundary::Script,
                format!("DIALOG#{id} 是文本输入框,回答必须带文本(空串用 Some(b\"\"))"),
            ));
        }
        let request = self.dialogs.remove(pos);
        // LET = 左起第几个按钮(REA 0x440056/0x4400ea/0x44017e/0x440212/0x4402a6)。
        if let Some(target) = &request.let_target {
            let var = self.canonical_var(target.var);
            self.store
                .write(var, &target.indices, &Value::Int(i64::from(button)))
                .map_err(|d| self.locate(d))?;
        }
        // LETSTR = 输入框文本(仅 INPUT 模式;REA 0x440001 → 0x43f0d8)。
        if request.input {
            if let (Some(target), Some(bytes)) = (&request.letstr_target, text) {
                let var = self.canonical_var(target.var);
                self.store
                    .write(var, &target.indices, &Value::Str(bytes.to_vec()))
                    .map_err(|d| self.locate(d))?;
            }
        }
        // 唤醒发起任务(下一个逻辑帧继续 DIALOG 之后的指令):请求已从
        // `dialogs` 移除,调度器的 `dialog_pending` 查询自然变为 false。
        Ok(())
    }

    /// 脚本可见的输入设置(宿主用于光标显示/形状)。
    pub fn input_settings(&self) -> &crate::input::InputSettings {
        self.input.settings()
    }

    pub fn unimplemented_cmds(&self) -> &BTreeMap<String, u64> {
        &self.unimplemented_cmds
    }

    pub fn executed_commands(&self) -> u64 {
        self.executed
    }

    /// 每条命令(opcode 下标)的**执行次数**。与 [`Vm::executed_commands`]
    /// 不同,本计数不依赖 `record_events`,可在 `record_events=false` 的
    /// 热路径上用于覆盖普查。下标对应工程 `ysc.ybn` 序号。
    pub fn command_hits(&self) -> &[u64] {
        &self.command_hits
    }

    /// 官方默认槽(`0x459e90`,脚本执行错误)的命中次数。
    ///
    /// 每次执行都计数;事件流里的 `rt.script.error` 诊断只出现一次
    /// (对应引擎全局错误标志 `[0x5e4f84]` 的「只弹一次」语义;DIV-RT-043)。
    pub fn script_slot_hits(&self) -> u64 {
        self.script_slot_hits
    }

    /// 默认槽错误是否已上报(诊断/普查用)。
    pub fn script_error_reported(&self) -> bool {
        self.script_error_reported
    }

    /// 记录一次默认槽命中(处理器内部使用)。
    pub(crate) fn note_script_slot(&mut self) {
        self.script_slot_hits = self.script_slot_hits.saturating_add(1);
    }

    /// 标记默认槽错误已上报(对应引擎 `[0x5e4f84] = 1`)。
    pub(crate) fn mark_script_error_reported(&mut self) {
        self.script_error_reported = true;
    }

    /// 按执行次数排序的命令名(启动/卡顿诊断用)。
    pub fn top_commands(&self, limit: usize) -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> = self
            .command_hits
            .iter()
            .enumerate()
            .filter(|(_, hits)| **hits > 0)
            .map(|(index, hits)| {
                let name = u8::try_from(index)
                    .ok()
                    .and_then(|index| self.tables.boot.yscm.command(index))
                    .map(|decl| decl.name.clone())
                    .unwrap_or_else(|| format!("#{index}"));
                (name, *hits)
            })
            .collect();
        out.sort_by_key(|x| std::cmp::Reverse(x.1));
        out.truncate(limit);
        out
    }

    /// opcode 对应的处理器类别(启动期按工程 `ysc.ybn` 解析;覆盖普查
    /// 用它区分「已实现 / 域事件 / 无处理器」,不靠名字猜测)。
    pub fn handler_kind(&self, opcode: u8) -> Option<HandlerKind> {
        self.handler_of.get(opcode as usize).copied()
    }

    /// 取走「距上次调用」各命令的执行次数增量(宿主长帧取证的逐帧口径)。
    ///
    /// 只扫一遍 `command_hits`(数百项),不解析命令名、不分配字符串;
    /// 调用方按需把 opcode 映射成名字([`Vm::command_name`])。宿主每帧
    /// 调用一次 ⇒ 返回值严格是**这一帧**的命令构成,而不是累计值。
    pub fn take_command_hit_deltas(&mut self) -> Vec<(u8, u64)> {
        if !self.command_counters {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (index, total) in self.command_hits.iter().copied().enumerate() {
            let Some(mark) = self.hit_mark.get_mut(index) else {
                continue;
            };
            if total != *mark {
                let delta = total.saturating_sub(*mark);
                *mark = total;
                if let Ok(opcode) = u8::try_from(index) {
                    out.push((opcode, delta));
                }
            }
        }
        out
    }

    /// opcode → 命令名(诊断;未声明退回 `#N`)。
    pub fn command_name(&self, opcode: u8) -> String {
        self.tables
            .boot
            .yscm
            .command(opcode)
            .map(|decl| decl.name.clone())
            .unwrap_or_else(|| format!("#{opcode}"))
    }

    #[inline]
    pub(crate) fn note_varact_call(&mut self) {
        if self.command_counters {
            self.varact_calls = self.varact_calls.saturating_add(1);
        }
    }

    #[inline]
    pub(crate) fn note_varact_type(&mut self) {
        if self.command_counters {
            self.varact_type_calls = self.varact_type_calls.saturating_add(1);
        }
    }

    #[inline]
    pub(crate) fn note_varact_init(&mut self) {
        if self.command_counters {
            self.varact_init_calls = self.varact_init_calls.saturating_add(1);
        }
    }

    #[inline]
    pub(crate) fn note_varact_restore_skip(&mut self) {
        if self.command_counters {
            self.restore_skips = self.restore_skips.saturating_add(1);
        }
    }

    #[inline]
    pub(crate) fn note_varact_restore_rows(&mut self, rows: u64) {
        if self.command_counters {
            self.restore_rows = self.restore_rows.saturating_add(rows);
        }
    }

    #[inline]
    pub(crate) fn note_varact_text(&mut self, bytes: usize, op: usize) {
        if self.command_counters {
            self.varact_bytes = self.varact_bytes.saturating_add(bytes as u64);
            if let Some(slot) = self.varact_ops.get_mut(op) {
                *slot = slot.saturating_add(1);
            }
        }
    }

    /// `VARACT` 取证计数:[调用, INIT, TYPE, 其他, 恢复跳过, 恢复行数]。
    pub fn varact_stats(&self) -> [u64; 6] {
        let other = self
            .varact_calls
            .saturating_sub(self.varact_init_calls)
            .saturating_sub(self.varact_type_calls);
        [
            self.varact_calls,
            self.varact_init_calls,
            self.varact_type_calls,
            other,
            self.restore_skips,
            self.restore_rows,
        ]
    }

    /// 取走采样窗口内 `VARACT` 的调用点(按次数降序),并清零。
    pub fn take_varact_sites(&mut self, limit: usize) -> Vec<((u32, u32), u64)> {
        let mut out: Vec<((u32, u32), u64)> = self
            .prof_varact_sites
            .iter()
            .map(|(k, v)| (*k, *v))
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.truncate(limit);
        self.prof_varact_sites.clear();
        out
    }

    /// `VARACT` 字符串子操作计数与源字节总量(诊断用)。
    pub fn varact_op_stats(&self) -> ([u64; 8], u64) {
        (self.varact_ops, self.varact_bytes)
    }

    /// 开关逐命令耗时采样(默认关;只给启动/场景切换卡顿定位用)。
    /// 采样率(每 N 条计时一次并折算;`1` = 逐条,计时开销会算进成本)。
    pub fn set_command_profile_sample(&mut self, sample: u64) {
        self.prof_sample = sample.max(1);
    }

    pub fn set_command_profile(&mut self, on: bool) {
        if on && !self.prof_commands {
            self.prof_hit_mark.copy_from_slice(&self.command_hits);
        }
        self.prof_commands = on;
        self.command_counters = on;
    }

    /// 只开启/关闭诊断计数(不做逐条计时采样)。
    pub fn set_command_hit_counters(&mut self, on: bool) {
        if on && !self.command_counters {
            self.prof_hit_mark.copy_from_slice(&self.command_hits);
        }
        self.command_counters = on;
    }

    /// 取走采样窗口内的命令耗时,按累计纳秒降序。
    ///
    /// 返回 `(rows, total_ns)`;`rows` 每项 `(命令名, 命中数, 累计纳秒)`。
    /// 取走后窗口清零(下一次调用只反映新窗口)。
    /// 清空采样窗口(宿主每帧调用,使 `--profile-frames` 的读数是
    /// **单帧**而不是“自上次打印以来”的累计)。
    pub fn reset_command_profile(&mut self) {
        self.prof_ns.fill(0);
        if self.prof_hit_mark.len() == self.command_hits.len() {
            self.prof_hit_mark.copy_from_slice(&self.command_hits);
        }
        self.prof_calls = 0;
        self.prof_varact_sites.clear();
        self.prof_sites.clear();
        self.varact_calls = 0;
        self.varact_init_calls = 0;
        self.varact_type_calls = 0;
        self.restore_skips = 0;
        self.restore_rows = 0;
        self.varact_ops = [0; 8];
        self.varact_bytes = 0;
    }

    pub fn take_command_profile(&mut self, limit: usize) -> (Vec<(String, u64, u64)>, u64) {
        let total_ns = self.prof_ns.iter().copied().fold(0u64, u64::saturating_add);
        let mut rows: Vec<(String, u64, u64)> = self
            .prof_ns
            .iter()
            .enumerate()
            .filter(|(_, ns)| **ns > 0)
            .map(|(index, ns)| {
                let name = u8::try_from(index)
                    .ok()
                    .and_then(|index| self.tables.boot.yscm.command(index))
                    .map(|decl| decl.name.clone())
                    .unwrap_or_else(|| format!("#{index}"));
                let hits = self
                    .command_hits
                    .get(index)
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(self.prof_hit_mark.get(index).copied().unwrap_or(0));
                (name, hits, *ns)
            })
            .collect();
        rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        rows.truncate(limit);
        self.prof_ns.fill(0);
        if self.prof_hit_mark.len() == self.command_hits.len() {
            self.prof_hit_mark.copy_from_slice(&self.command_hits);
        }
        self.prof_calls = 0;
        (rows, total_ns)
    }

    // ---------------------------------------------------------- 帧推进

    /// 推进一个 vsync 链(输入 → 调度器 → 推进注入时钟)。
    pub fn tick(&mut self, timeline: &InputTimeline) -> ChainReport {
        let next_frame = self.scheduler.frame().wrapping_add(1);
        self.input.advance(next_frame, timeline);
        self.frame = next_frame;
        let now = self.now_ms;
        if let Some(host) = self.sound_host.as_mut() {
            host.advance(now);
        }
        if let Some(host) = self.emote_host.as_mut() {
            host.advance(now);
        }
        let mut sched = std::mem::take(&mut self.scheduler);
        let report = sched.tick_frame(self, now);
        self.scheduler = sched;
        // 帧时长:0 fps 时退回配置的 frame_ms(引擎除零守护)。
        let step = 1000u32.checked_div(self.fps).unwrap_or(self.frame_ms); // silent-ok: 0 fps 用 frame_ms
        self.now_ms = self.now_ms.wrapping_add(step);
        report
    }

    /// 每个任务每次泵的命令上限(宿主 `--pump-cap`;`None` = 无限泵)。
    /// 只影响调度让出点,不改变任何命令语义;但会改变脚本的帧原子性
    /// (DIV-HOST-002)。
    pub fn set_pump_cap(&mut self, cap: Option<usize>) {
        self.scheduler.set_pump_cap(cap);
    }

    /// 时钟严格固定的单帧(对拍/测试)。
    pub fn tick_at(&mut self, now_ms: u32, timeline: &InputTimeline) -> ChainReport {
        let next_frame = self.scheduler.frame().wrapping_add(1);
        self.input.advance(next_frame, timeline);
        self.now_ms = now_ms;
        if let Some(host) = self.sound_host.as_mut() {
            host.advance(now_ms);
        }
        if let Some(host) = self.emote_host.as_mut() {
            host.advance(now_ms);
        }
        // 官方 `FUN_004046fc`(0x4046fc)在每帧调度前推进文本;只对停在
        // `task+9` 的文本任务调用。内核用 `tick_at(now_ms)` 的毫秒做时钟
        // (与 `timeGetTime()` 同单位,REA 0x404c21),不读墙钟。
        // 点击/跳过按钮的“推进”语义也在这里消费(官方同函数先处理按钮)。
        if self.scheduler.text_waiting() {
            let (click, skip) = self.text_advance_buttons();
            if let Some(bad) = self.text.advance_reveal(now_ms, click, skip) {
                self.report(diag::recoverable(
                    code::rt::TEXT_FLAG,
                    Boundary::Script,
                    format!(
                        "`_TEXT_FLAG` 含未知控制字节 0x{bad:02x};\
                         官方 `FUN_00404914` 报错误 0xdbbaa 并停止布局"
                    ),
                ));
            }
        }
        let mut sched = std::mem::take(&mut self.scheduler);
        let report = sched.tick_frame(self, now_ms);
        self.scheduler = sched;
        report
    }

    // ---------------------------------------------------------- 诊断

    /// 事件入队。事件流是**有界**的:超过容量时丢最旧事件并
    /// 记账,长跑不会无界增长。容量可通过 [`Vm::with_event_capacity`] 调整。
    /// 发域事件,并附当前命令的脚本坐标(`DomainCall.script/pc` 可选)。
    pub(crate) fn emit_domain(
        &mut self,
        domain: crate::event::Domain,
        name: impl Into<String>,
        args: Vec<crate::event::ArgValue>,
    ) {
        let frame = self.frame();
        let script = Some(self.cur_script);
        let pc = Some(self.cur_pc);
        self.emit(VmEvent::DomainCall {
            frame,
            domain,
            name: name.into(),
            args,
            script,
            pc,
        });
    }

    /// 域事件的借用形态入口(#39):`record_events=false` 且 Graphics/Window
    /// 域事件只被同步图形宿主消费时,直接走
    /// [`GraphicsHost::apply_domain`],连命令名与事件结构都不再构造。
    ///
    /// 丢弃条件与 [`Vm::emit`] 完全一致(`!record_events && consumed_by_host`
    /// 且域是 Graphics/Window);其余情形仍走 [`Vm::emit_domain`] 的入队路径。
    pub(crate) fn emit_domain_borrowed(
        &mut self,
        domain: crate::event::Domain,
        name: &str,
        args: Vec<crate::event::ArgValue>,
    ) {
        if !self.record_events
            && matches!(
                domain,
                crate::event::Domain::Graphics | crate::event::Domain::Window
            )
            && self.graphics_host.is_some()
        {
            let frame = self.frame;
            let script = Some(self.cur_script);
            let pc = Some(self.cur_pc);
            if let Some(host) = self.graphics_host.as_mut() {
                host.apply_domain(domain, name, &args, frame, script, pc);
            }
            return;
        }
        self.emit_domain(domain, name, args);
    }

    /// 控制流事件(`Jump`):只在事件流开启时入队。
    ///
    /// `record_events=false` 时引擎只统计事件条数,不读取 `Jump`;而场景
    /// 构建帧的 LOOPEND/IF/ELSE 可达数十万条,逐条入队 + 队满裁剪是 tick
    /// 尖峰的主要来源。图形/声音/存档宿主同步路径与 `Jump` 无关,跳过不改变
    /// 可观测语义。
    pub(crate) fn emit_flow(&mut self, ev: VmEvent) {
        if self.record_events {
            self.emit(ev);
        }
    }

    pub(crate) fn emit(&mut self, ev: VmEvent) {
        // 图形宿主必须**同步**看到状态事件:同一帧 `CG[...]` 之后的 `CGINFO`
        // 才能读到最新图层。仅转发宿主关心的类别,避免 Command 热路径开销。
        let graphics_relevant = matches!(
            &ev,
            VmEvent::FrameStart { .. }
                | VmEvent::FrameEnd { .. }
                | VmEvent::Text { .. }
                | VmEvent::DomainCall {
                    // `Movie` 域(`YMV`/`YMVEND`)改的是**图层画面**
                    // (纹理引用 + 影片状态),与 Graphics 同一条同步通道:
                    // 官方 `YMV[FRAME]` 之后同 tick 的 `CGINFO`/`YMVINFO`
                    // 必须读到新画面(REA `0x45934c` 命令内即写层表面)。
                    domain: crate::event::Domain::Graphics
                        | crate::event::Domain::Window
                        | crate::event::Domain::Movie,
                    ..
                }
        );
        let mut consumed_by_host = false;
        if graphics_relevant {
            if let Some(host) = self.graphics_host.as_mut() {
                host.apply_event(&ev);
                // 只有同步宿主确实消费过,才能安全跳过入队;没有宿主的
                // 测试/探针仍依赖 `drain_events` 驱动 `GfxState`。
                consumed_by_host = true;
            }
        }
        // 图形/窗口域事件已由同步宿主在命令时刻消费;`record_events=false`
        // 时事件队列只被引擎统计后丢弃,不再入队(场景构建帧可达数万条)。
        // Text/FrameStart/FrameEnd 不在此列:它们仍可能被事件流消费者读取。
        if !self.record_events
            && consumed_by_host
            && matches!(
                &ev,
                VmEvent::DomainCall {
                    domain: crate::event::Domain::Graphics | crate::event::Domain::Window,
                    ..
                }
            )
        {
            return;
        }
        let sound_relevant = matches!(
            &ev,
            VmEvent::FrameStart { .. }
                | VmEvent::FrameEnd { .. }
                | VmEvent::DomainCall {
                    domain: crate::event::Domain::Sound,
                    ..
                }
        );
        if sound_relevant {
            if let Some(host) = self.sound_host.as_mut() {
                host.apply_event(&ev);
            }
        }
        // 存档/文件域事实(`FILEACT`/`FILEINFO`/`SAVEINFO`)同样在**命令时刻**
        // 落地:官方 `FILEACT` 处理体就地删除/复制。若推迟到帧末 drain,
        // 存档脚本「先删旧槽、再 `SAVE[FILE]` 同步刷盘」会让删除落在写盘
        // 之后,刚写出的存档被删。事件仍入队供 trace/golden 记录。
        let save_relevant = matches!(
            &ev,
            VmEvent::DomainCall {
                domain: crate::event::Domain::Save | crate::event::Domain::File,
                ..
            }
        );
        if save_relevant {
            if let Some(host) = self.save_host.as_mut() {
                host.apply_event(&ev);
            }
        }
        if self.events.len() >= self.event_capacity {
            // 批量丢弃最旧的四分之一:`Vec::remove(0)` 是 O(len),队满后逐条
            // 搬移会退化成 O(n²)(ERIS 首帧 130 万条事件实测卡死)。批量 drain
            // 摊还到每次推入仍是 O(1)。
            let batch = (self.event_capacity / 4).max(1);
            let n = batch.min(self.events.len());
            self.events.drain(..n);
            self.events_dropped += n as u64;
        }
        self.events.push(ev);
    }

    /// 诊断入库(不做容量裁剪:诊断本身已有每命令去重)。
    pub(crate) fn emit_diag(&mut self, d: Diag) {
        // MemorySink::emit 只做 Vec::push,不会失败;丢弃的是 Result 形参
        // (良性静默,Q1 自查 b 类)。
        let _ = self.diags.emit(&d);
    }

    pub(crate) fn report(&mut self, d: Diag) {
        // 脚本定位:调用点没给位置时补当前命令的 script/pc/命令名。
        let d = self.locate(d);
        let code = d.code.to_string();
        let detail = d.detail.clone();
        self.emit(VmEvent::Diag {
            frame: self.frame,
            code,
            detail,
        });
        self.emit_diag(d);
    }

    /// 当前命令(诊断用):按执行位从取指缓存取,不持有额外 `Rc`。
    fn current_cmd(&self) -> Option<Rc<Cmd>> {
        let script = self.cur_script as usize;
        let pc = self.cur_pc as usize;
        self.cmd_cache
            .get(script)
            .and_then(|list| list.get(pc))
            .and_then(Option::as_ref)
            .map(Rc::clone)
    }

    /// 给诊断补脚本位置(仅当调用点没给 `Loc`)。
    pub(crate) fn locate(&self, d: Diag) -> Diag {
        if !matches!(d.where_, yu_log::Loc::None) {
            return d;
        }
        let file = self.script_name(self.cur_script);
        let task = (!self.cur_task.is_empty()).then(|| self.cur_task.clone());
        let cmd = self.current_cmd().map(|cmd| cmd.name.clone());
        diag::at_script_task(d, file, task, self.cur_pc, cmd)
    }

    /// 未实现命令挂号(每个命令名只进事件流一次,计数全部)。
    ///
    /// #79:计数先 `get_mut`、miss 才 insert;只报一次用 `contains(&str)`
    /// 判断;`detail` 是借用文案,首次上报时才拼进 `Diag`。
    pub(crate) fn report_unimplemented(&mut self, name: &str, detail: &str) {
        match self.unimplemented_cmds.get_mut(name) {
            Some(hit) => *hit += 1,
            None => {
                self.unimplemented_cmds.insert(name.to_string(), 1);
            }
        }
        if !self.unimplemented_reported.contains(name) {
            self.unimplemented_reported.insert(name.to_string());
            self.report(diag::cmd_unimplemented(name, detail.to_string()));
        }
    }

    /// 同一条命令的**不同变体**(如 `PRODUCT` 的 `COM=`)各只报一次,
    /// 但命令计数仍记在原命令名下。
    pub(crate) fn report_unimplemented_variant(
        &mut self,
        command: &str,
        variant: &str,
        detail: &str,
    ) {
        match self.unimplemented_cmds.get_mut(command) {
            Some(hit) => *hit += 1,
            None => {
                self.unimplemented_cmds.insert(command.to_string(), 1);
            }
        }
        let key = format!("{command}/{variant}");
        if self.unimplemented_reported.insert(key) {
            self.report(diag::cmd_unimplemented(command, detail.to_string()));
        }
    }

    /// aligned-stub 命令(MIDI 族 `0x44aa40/60/80`、CDDA `0x429fb0`):
    /// 官方 0.495 处理体是空桩,内核同型对齐 —— **不计挂号表**(它不是
    /// 未实现),只以 Info 诊断标注归属,每个命令名只报一次(事件流不刷屏)。
    pub(crate) fn report_aligned_stub(&mut self, name: &str, detail: &str) {
        if !self.aligned_stub_reported.contains(name) {
            self.aligned_stub_reported.insert(name.to_string());
            self.report(diag::info(
                code::rt::CMD_ALIGNED_STUB,
                Boundary::Script,
                format!("{name}: {detail}"),
            ));
        }
    }

    /// 处理器内部产生的 `Unimplemented` 也计入命令挂号表:
    /// 这类诊断在 `step_command` 的错误路径里发出,不经过
    /// [`Vm::report_unimplemented`],所以单独记账。
    pub(crate) fn note_unimplemented(&mut self, name: &str) {
        match self.unimplemented_cmds.get_mut(name) {
            Some(hit) => *hit += 1,
            None => {
                self.unimplemented_cmds.insert(name.to_string(), 1);
            }
        }
    }

    // ---------------------------------------------------------- 脚本/求值

    fn ensure_script(&mut self, script_id: u32) -> Result<(), Diag> {
        if self
            .script_meta
            .get(script_id as usize)
            .copied()
            .unwrap_or(0)
            != 0
        {
            return Ok(());
        }
        if self.tables.script(script_id).is_none() {
            self.tables.load_script(self.src.as_ref(), script_id)?;
            self.apply_script_locals(script_id);
        }
        if let Some(result) = self.other_on_script_loaded(script_id) {
            result?;
        }
        let group_count = self
            .tables
            .script(script_id)
            .map(|s| s.group_count() as u32)
            .unwrap_or(0);
        if self.script_meta.len() <= script_id as usize {
            self.script_meta.resize(script_id as usize + 1, 0);
        }
        self.script_meta[script_id as usize] = group_count.saturating_add(1);
        Ok(())
    }

    /// 已缓存脚本的组数(未缓存返回 `None`);由 `ensure_script` 维护。
    pub(crate) fn cached_script_groups(&self, script_id: u32) -> Option<u32> {
        match self.script_meta.get(script_id as usize).copied() {
            Some(meta) if meta != 0 => Some(meta - 1),
            _ => None,
        }
    }

    /// 取出当前 pc 的命令视图(写入复用缓冲;每命令零次 Vec/String 分配)。
    fn fill_cmd(&mut self, st: &ExecState, cmd: &mut Cmd) -> Result<(), Diag> {
        self.ensure_script(st.script_id)?;
        // 先取走译文:下面 `script` 借用 `self.tables` 到循环结束,期间不能再
        // 可变借用 `self`。文本常量是站点级数据,克隆成本只在缓存首次构建。
        let literal_entries = self
            .translation
            .as_ref()
            .map(|table| table.literals_for(st.script_id, st.pc))
            .unwrap_or_default();
        let mut literal_applied = 0usize;
        let mut literal_missing = 0usize;
        let mut literal_errors: Vec<String> = Vec::new();
        let script = self.tables.script(st.script_id).expect("刚刚装载");
        let Some(group) = script.group(st.pc as usize) else {
            return Err(diag::fatal(
                code::rt::SCRIPT_ERROR,
                Boundary::Script,
                format!(
                    "s{} pc={} 越界(脚本 {} 组)",
                    st.script_id,
                    st.pc,
                    script.group_count()
                ),
            ));
        };
        // 参数名表随命令缓存一次(每个 (script,pc) 站点一份;执行期只 bump
        // 引用计数)。工程 ysc 表在启动后不变。
        cmd.param_names = self
            .tables
            .boot
            .yscm
            .command(group.opcode)
            .map(|c| c.params.iter().map(|p| p.name.clone()).collect::<Vec<_>>())
            .unwrap_or_default() // silent-ok:无该命令 ⇒ 空表(与旧 `param_names` 同口径)
            .into();
        let name = match self.tables.boot.yscm.command(group.opcode) {
            Some(decl) => decl.name.as_str(),
            None => {
                return Err(diag::fatal(
                    code::rt::CMD_UNKNOWN,
                    Boundary::Script,
                    format!(
                        "s{} pc={}:opcode {} 不在工程 ysc.ybn({} 条命令)",
                        st.script_id,
                        st.pc,
                        group.opcode,
                        self.tables.boot.yscm.len()
                    ),
                ))
            }
        };
        cmd.windows.clear();
        let record_delimited = self.semantics.window_payload
            == crate::semantics::WindowPayloadMode::RecordDelimited
            || self.data_loose;
        let window_codec = self.script_codec;
        // 555 自定界补读的窗口(只报一次;记录 (参数槽, 声明长度, 实际长度))。
        let mut stale_windows: Vec<(u8, u32, u32)> = Vec::new();
        for (window_index, rec) in script.group_windows(st.pc as usize).iter().enumerate() {
            let strict = script.window_payload(rec).ok_or_else(|| {
                diag::fatal(
                    code::fmt::OUT_OF_BOUNDS,
                    Boundary::Format,
                    format!(
                        "s{} pc={}:窗口载荷 {}+{} 超出共享池",
                        st.script_id, st.pc, rec.offset, rec.length
                    ),
                )
            })?;
            let mut instrs = crate::expr::decode(strict)
                .ok()
                .map(Rc::<[crate::expr::RawInstr]>::from);
            let mut extended: Option<Vec<u8>> = None;
            if record_delimited {
                // 只在“窗口首记录就是字符串”时走自定界重解:过期长度/被截短
                // 的字符串参数都是这种形态;跳转槽等非表达式窗口保持原样,
                // 避免把目标组号当载荷去补读。
                let retry = strict.first() == Some(&0x4d)
                    && match &instrs {
                        Some(_) => crate::expr::window_literal_unclosed(strict, window_codec),
                        None => true,
                    };
                if retry {
                    if let Some((window, tail)) = script.window_payload_with_tail(rec) {
                        if let Some((records, new_len)) =
                            crate::expr::decode_self_delimited(window, tail, window_codec)
                        {
                            if new_len > window.len() {
                                let start = rec.offset as usize;
                                if let Some(bytes) = script.pool().get(start..start + new_len) {
                                    extended = Some(bytes.to_vec());
                                    stale_windows.push((rec.kind, rec.length, new_len as u32));
                                }
                            }
                            instrs = Some(Rc::<[crate::expr::RawInstr]>::from(records));
                        }
                    }
                }
            }
            let mut payload: &[u8] = extended.as_deref().unwrap_or(strict);
            // 文本常量(按钮/菜单/选项标签):按 (sid,pc,window,segment)
            // 在**命令缓存首次构建**时重写;之后所有求值都用译文。
            let mut rewritten_payload: Option<Vec<u8>> = None;
            if let Some(entries) = literal_entries
                .iter()
                .find(|(window, _)| usize::from(*window) == window_index)
                .map(|(_, entries)| entries)
            {
                let replacements: Vec<yu_format::literal::Replacement<'_>> = entries
                    .iter()
                    .map(|entry| yu_format::literal::Replacement {
                        segment: entry.segment,
                        bytes: &entry.bytes,
                    })
                    .collect();
                match yu_format::literal::rewrite_payload(window_codec, payload, &replacements) {
                    Ok(result) => {
                        literal_applied += result.applied;
                        literal_missing += result.missing;
                        if let Some(bytes) = result.payload {
                            instrs = crate::expr::decode(&bytes)
                                .ok()
                                .map(Rc::<[crate::expr::RawInstr]>::from);
                            rewritten_payload = Some(bytes);
                        }
                    }
                    Err(error) => literal_errors.push(format!(
                        "s{} pc{} 窗口 {window_index} 翻译常量重写失败: {error}(保留原文)",
                        st.script_id, st.pc
                    )),
                }
            }
            if let Some(bytes) = rewritten_payload.as_deref() {
                payload = bytes;
            }
            let const_value = instrs.as_deref().and_then(crate::expr::const_value_instrs);
            let lvalue_plan = instrs.as_deref().and_then(crate::expr::lvalue_plan);
            let simple = instrs.as_deref().and_then(crate::expr::simple_expr);
            // 解码失败,或含「执行到必然 Err」的指令 ⇒ 事件参数求值可直接跳过
            // (该窗口在 `eval_arg_windows` 里本来就只会被丢弃)。
            let eval_fails = match &instrs {
                None => !payload.is_empty(),
                Some(instrs) => !instrs.iter().all(crate::expr::instr_supported),
            };
            cmd.windows.push(CmdWindow {
                rec: *rec,
                payload: payload.to_vec(),
                instrs,
                const_value,
                lvalue_plan,
                simple,
                eval_fails,
            });
        }
        cmd.opcode = group.opcode;
        cmd.name.clear();
        cmd.name.push_str(name);
        cmd.pc = st.pc;
        // `VARACT` 的参数名计划:站点级静态事实,执行期不再逐次扫描参数名。
        cmd.varact_plan = (name == "VARACT")
            .then(|| handlers::build_varact_plan(&cmd.param_names, &cmd.windows));
        if literal_applied > 0 || literal_missing > 0 {
            if let Some(table) = self.translation.as_mut() {
                table.note_literal_rewrite(literal_applied, literal_missing);
            }
        }
        for error in literal_errors {
            self.report(diag::verbose(
                code::rt::SCRIPT_ERROR,
                Boundary::Script,
                error,
            ));
        }
        for (kind, declared, actual) in stale_windows {
            let key = (st.script_id, st.pc, u16::from(kind));
            if self.window_payload_reported.insert(key) {
                self.report(diag::verbose(
                    code::rt::WINDOW_LENGTH_STALE,
                    Boundary::Format,
                    format!(
                        "s{} pc={}:窗口参数 {kind} 的 length={declared} 小于记录自定界 \
                         {actual} 字节;已按界定符补读(汉化/重打包遗留元数据,\
                         见 DIV-RT-068)",
                        st.script_id, st.pc
                    ),
                ));
            }
        }
        Ok(())
    }

    /// 读变量(系统变量与普通变量统一通路)。
    ///
    /// `VARACT`/`VARINFO` 的 `SET` 可以是系统变量——ERIS `stdlib/ystdlib.yst`
    /// 的 `_strlen($_PSTR(1))` 等共 29 处实测如此(`_PSTR`=55)。
    pub(crate) fn read_var(
        &self,
        st: &ExecState,
        var: VarRef,
        indices: &[i64],
    ) -> Result<Value, Diag> {
        if var.id < self.sys_count {
            return crate::sysvar::read(self, st, var, indices);
        }
        self.store.read(var, indices)
    }

    /// 把 ERIS 旧式变量空间(0x60 数值 / 0x23 字符串)归一化到实际存储空间。
    ///
    /// `@G(n)`/`@L(n)` 编译成前缀 0x60,`$G(n)`/`$L(n)` 编译成 0x23;
    /// id 本身唯一,类型由工程 `ysv.ybn` 声明(DIV-RT-017)。找不到声明时
    /// 原样返回(上层会报未声明)。
    #[inline]
    pub(crate) fn canonical_var(&self, var: VarRef) -> VarRef {
        if !var.space.is_legacy() {
            return var;
        }
        // id 唯一 ⇒ 直接查两种存储空间(不走 `var_shape`,避免递归)。
        let ty = if self
            .store
            .shape(VarRef::new(VarSpace::At, var.id))
            .is_some()
        {
            crate::value::ElemType::Int
        } else if self
            .store
            .shape(VarRef::new(VarSpace::Dollar, var.id))
            .is_some()
        {
            crate::value::ElemType::Str
        } else if var.id < self.sys_count {
            match self.sysvars().get(var.id).map(|d| d.value_type) {
                Some(3) => crate::value::ElemType::Str,
                Some(2) => crate::value::ElemType::Float,
                _ => crate::value::ElemType::Int,
            }
        } else {
            // 声明缺失:按空间语义兜底(0x60=数值 / 0x23=字符串)。
            match var.space {
                VarSpace::LegacyStr => crate::value::ElemType::Str,
                _ => crate::value::ElemType::Int,
            }
        };
        VarRef::new(VarSpace::for_elem(ty), var.id)
    }

    /// 脚本是否为 V2 布局(`200 < version < 300`)。
    ///
    /// V2 的变量引用前缀 `0x23` 是 `$@`(数值变量转字符串),与 V300+ 的
    /// `&$`/旧式字符串空间**同字节不同义**;读取侧按脚本版本分支。
    #[inline]
    pub(crate) fn script_is_v2(&self, script_id: u32) -> bool {
        self.tables
            .script(script_id)
            .is_some_and(crate::tables::ScriptFile::is_v2)
    }

    /// 变量的形状(系统变量取工程 ABI 表声明;普通变量取变量域)。
    pub(crate) fn var_shape(
        &self,
        var: VarRef,
    ) -> Option<(crate::value::ElemType, smallvec::SmallVec<[usize; 4]>)> {
        if var.id < self.sys_count {
            let d = self.sysvars().get(var.id)?;
            let ty = match d.value_type {
                2 => crate::value::ElemType::Float,
                3 => crate::value::ElemType::Str,
                _ => crate::value::ElemType::Int,
            };
            return Some((ty, d.dims.iter().map(|&x| x as usize).collect()));
        }
        if !var.space.is_legacy() {
            return self
                .store
                .shape(var)
                .map(|(ty, dims)| (ty, dims.iter().copied().collect()));
        }
        let canonical = self.canonical_var(var);
        self.store
            .shape(canonical)
            .map(|(ty, dims)| (ty, dims.iter().copied().collect()))
    }

    /// 解码一个命令窗口;同一窗口字节只解码一次。
    ///
    /// 这是 Tyn `decode_cached_slot` 的同思路优化:脚本装载后窗口字节不变,
    /// 启动链/标题热路径每帧成千上万次求值命中缓存后不再分配/解码。
    fn decoded_window(&mut self, payload: &[u8]) -> Result<Rc<[crate::expr::RawInstr]>, Diag> {
        let key = window_hash(payload);
        if let Some(bucket) = self.decode_cache.get(&key) {
            if let Some(hit) = bucket.iter().find(|entry| entry.payload == payload) {
                return Ok(Rc::clone(&hit.instrs));
            }
        }
        let decoded: Rc<[crate::expr::RawInstr]> = crate::expr::decode(payload)?.into();
        if self.decode_cache_entries >= DECODE_CACHE_CAP {
            self.decode_cache.clear();
            self.decode_cache_entries = 0;
        }
        self.decode_cache
            .entry(key)
            .or_default()
            .push(DecodedWindow {
                payload: payload.to_vec(),
                instrs: Rc::clone(&decoded),
            });
        self.decode_cache_entries += 1;
        Ok(decoded)
    }

    /// 已填充命令窗口的求值(优先用 `fill_cmd` 时的预解码/常量折叠)。
    pub(crate) fn eval_window(&mut self, st: &ExecState, w: &CmdWindow) -> Result<Value, Diag> {
        if let Some(value) = &w.const_value {
            return Ok(value.clone());
        }
        if let Some(simple) = w.simple {
            let codec = self.script_codec;
            let mut access = VmAccess { vm: self, st };
            return Evaluator::with_codec(&mut access, codec).eval_simple(&simple);
        }
        let instrs = match &w.instrs {
            Some(instrs) => Rc::clone(instrs),
            None => self.decoded_window(&w.payload)?,
        };
        if let Some(var) = crate::expr::single_value_var(&instrs) {
            let mut access = VmAccess { vm: self, st };
            return access.read(var, &[]);
        }
        let mut stack = std::mem::take(&mut self.eval_scratch);
        let mut access = VmAccess { vm: self, st };
        let r = Evaluator::with_codec(&mut access, self.script_codec)
            .eval_value_instrs(&instrs, &mut stack);
        self.eval_scratch = stack;
        r
    }

    /// 按官方「整数路径」求值单个参数窗口,得到计数/索引用的 i64。
    ///
    /// 证据(0.495 `yu-ris.exe`):ysc 参数类型 3(`ParamKind::Other(3)`,
    /// `LOOP` 的 `SET` 即此型)在 `0x4620b8` 的求值表里映射到 `0x426870`;
    /// 该 wrapper 置 `0x7b99c4=1`(整数系)后调表达式机。整数系中 f64
    /// 常量由 `0x4287e8` 的 `or 0xC00 + fistp qword` **向零截断**,
    /// `/`/`%` 走 i64 分支(`0x4294ec`/`0x4295a0`)。
    ///
    /// 这里与 [`Vm::eval_window`] 的差别只在求值系;常量/单变量快路径同样
    /// 收口到 [`Value::to_int_param`],避免 FLT 变量绕过截断。
    pub(crate) fn eval_window_int(
        &mut self,
        st: &ExecState,
        w: &CmdWindow,
    ) -> Result<i64, Diag> {
        if let Some(value) = &w.const_value {
            return value.to_int_param();
        }
        if let Some(simple) = w.simple {
            let codec = self.script_codec;
            let mut access = VmAccess { vm: self, st };
            return Evaluator::with_codec(&mut access, codec)
                .eval_simple(&simple)?
                .to_int_param();
        }
        let instrs = match &w.instrs {
            Some(instrs) => Rc::clone(instrs),
            None => self.decoded_window(&w.payload)?,
        };
        if let Some(var) = crate::expr::single_value_var(&instrs) {
            let mut access = VmAccess { vm: self, st };
            return access.read(var, &[])?.to_int_param();
        }
        let mut stack = std::mem::take(&mut self.eval_scratch);
        let mut access = VmAccess { vm: self, st };
        let r = Evaluator::with_codec(&mut access, self.script_codec)
            .with_int_flavor()
            .eval_value_instrs(&instrs, &mut stack)
            .and_then(|v| v.to_int_param());
        self.eval_scratch = stack;
        r
    }

    /// 只读消费者的求值入口:常量窗口直接借用 `fill_cmd` 的折叠值,不再克隆。
    ///
    /// 语义与 [`Vm::eval_window`] 完全一致(常量/简单表达式/通用栈机同一条
    /// 路径);只有常量命中时省掉一次 `Value` 克隆(字符串即整段字节复制)。
    pub(crate) fn eval_window_ref<'a>(
        &mut self,
        st: &ExecState,
        w: &'a CmdWindow,
    ) -> Result<std::borrow::Cow<'a, Value>, Diag> {
        if let Some(value) = &w.const_value {
            return Ok(std::borrow::Cow::Borrowed(value));
        }
        Ok(std::borrow::Cow::Owned(self.eval_window(st, w)?))
    }

    /// 已填充命令窗口的左值解析(预解码命中路径)。
    pub(crate) fn eval_lvalue_window(
        &mut self,
        st: &ExecState,
        w: &CmdWindow,
    ) -> Result<LValue, Diag> {
        if let Some(plan) = &w.lvalue_plan {
            let codec = self.script_codec;
            let mut access = VmAccess { vm: self, st };
            return Evaluator::with_codec(&mut access, codec).eval_lvalue_plan(plan);
        }
        let instrs = match &w.instrs {
            Some(instrs) => Rc::clone(instrs),
            None => self.decoded_window(&w.payload)?,
        };
        if let Some(var) = crate::expr::single_var(&instrs) {
            return Ok(crate::expr::LValue {
                var,
                indices: smallvec::SmallVec::new(),
            });
        }
        let mut stack = std::mem::take(&mut self.eval_scratch);
        let mut access = VmAccess { vm: self, st };
        let r = Evaluator::with_codec(&mut access, self.script_codec)
            .eval_lvalue_instrs_with(&instrs, &mut stack);
        self.eval_scratch = stack;
        r
    }

    /// 参数槽 → (1 基编号, 目标类型),零分配。
    ///
    /// 旧路径每次 `GOSUB`/`RETURN` 都 `param_name` 克隆一个 `String`,
    /// 再用 `param_index_of` 把名字尾部数字做两次 `String` 收集 + `parse`;
    /// 参数名来自工程 ysc 表(启动后不变),这些分配纯属浪费。
    /// 现改为启动期建好的 `param_plans` 表直查(`GOSUB` 是最高频命令)。
    pub(crate) fn param_plan(&self, opcode: u8, slot: u8) -> (usize, crate::expr::ParamTy) {
        self.param_plans
            .get(usize::from(opcode))
            .and_then(|plan| plan.get(usize::from(slot)))
            .copied()
            // 缺省: 与旧路径一致,缺声明 ⇒ 空名 ⇒ 编号 1、类型不转换。
            .unwrap_or((1, crate::expr::ParamTy::Raw))
    }

    /// 参数声明名(工程 ysc;`None` = 该序号未声明)。诊断路径用。
    pub(crate) fn param_name(&self, opcode: u8, slot: u8) -> Option<String> {
        self.tables
            .boot
            .yscm
            .param(opcode, slot)
            .map(|p| p.name.clone())
    }

    /// 脚本文件显示名(诊断/事件头)。
    pub fn script_name(&self, script_id: u32) -> String {
        self.tables.script_path(script_id)
    }

    /// 脚本 pc → 源码行(诊断;未知返回 `None`)。
    pub fn script_position(&self, script_id: u32, pc: u32) -> Option<u32> {
        self.tables
            .script(script_id)
            .and_then(|script| script.source_position(pc as usize))
    }

    /// 资产预取候选:**只读**扫描存活任务的脚本及其常量 `GOSUB`/`GO`
    /// 目标脚本,收集 `CG[FILE=字面量]` 的 key(声明链)。
    ///
    /// 这是宿主性能优化用的预测接口,不是命令语义:
    ///
    /// - 不执行命令、不改 VM 状态、不装载未装载脚本;
    /// - 只对**字面量** `FILE` 生效(变量/表达式由运行时决定,无法预知);
    /// - 每个脚本只扫一次、跟随常量标签(深度 ≤4),**按整个脚本**扫描
    ///   (不做控制流求值),因此可能多取 —— 由预取池预算与 LRU 兜底;
    /// - 真正的 `CG[FILE]` 到来时仍走原来的同步装载,未命中/多取都不改变
    ///   任何一帧的像素。
    ///
    /// 空 key(`FILE=""` = 1×1 黑图)不返回。
    #[must_use]
    pub fn prefetch_declarations(&self, window: usize) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        if window == 0 {
            return out;
        }
        let mut seen_keys = std::collections::BTreeSet::new();
        let mut seen_scripts = std::collections::BTreeSet::new();
        let mut seen_labels = std::collections::BTreeSet::new();
        for node in self.scheduler.nodes() {
            if node.finished {
                continue;
            }
            // 每个任务独立预算:否则高优先级任务的扫描会把预算吃光,
            // 后面的任务(常常才是当前场景)永远看不到。
            let mut budget = 4096usize;
            self.scan_prefetch(
                node.script_id,
                window,
                0,
                &mut budget,
                &mut seen_scripts,
                &mut seen_labels,
                &mut seen_keys,
                &mut out,
            );
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_prefetch(
        &self,
        script_id: u32,
        window: usize,
        depth: u32,
        budget: &mut usize,
        seen_scripts: &mut std::collections::BTreeSet<u32>,
        seen_labels: &mut std::collections::BTreeSet<(u16, u32)>,
        seen_keys: &mut std::collections::BTreeSet<Vec<u8>>,
        out: &mut Vec<Vec<u8>>,
    ) {
        if depth > 4 || *budget == 0 {
            return;
        }
        let Some(script) = self.tables.script(script_id) else {
            // 未装载的脚本不在这里做 I/O;但不能标记为已扫描,
            // 否则该脚本稍后被装载就永远不再进入预取扫描。
            return;
        };
        if !seen_scripts.insert(script_id) {
            return;
        }
        let end = window.min(script.group_count());
        for pc in 0..end {
            if *budget == 0 {
                break;
            }
            *budget -= 1;
            let Some(group) = script.group(pc) else {
                break;
            };
            let Some(decl) = self.tables.boot.yscm.command(group.opcode) else {
                continue;
            };
            match decl.name.as_str() {
                "CG" => {
                    for rec in script.group_windows(pc) {
                        // `rec.slot` 才是参数表下标:命令只编码实际给出的
                        // 窗口,不能用窗口序号当参数序号。
                        let Some(param) = decl.params.get(rec.slot as usize) else {
                            continue;
                        };
                        if param.name != "FILE" {
                            continue;
                        }
                        let Some(payload) = script.window_payload(rec) else {
                            continue;
                        };
                        let value = crate::expr::decode(payload).ok().and_then(|instrs| {
                            crate::expr::const_value_instrs(&instrs)
                                .or_else(|| self.prefetch_var_value(&instrs))
                        });
                        let Some(Value::Str(key)) = value else {
                            continue;
                        };
                        if key.is_empty() {
                            continue;
                        }
                        if seen_keys.insert(key.clone()) {
                            out.push(key);
                        }
                    }
                }
                "GOSUB" | "GO" => {
                    if let Some(label) = self.static_label(script, pc) {
                        let target = (label.script_id, label.pc);
                        if seen_labels.insert(target) {
                            self.scan_prefetch(
                                u32::from(label.script_id),
                                window,
                                depth + 1,
                                budget,
                                seen_scripts,
                                seen_labels,
                                seen_keys,
                                out,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// 预取前瞻:把 `FILE = <单变量>` 的窗口按**当前变量值**解析成字符串 key。
    ///
    /// 脚本资源路径多为 `$path` 变量(`es.CGCASH`/`es_Sprite` 动态拼装),
    /// 只认常量会让预取漏掉真实大图;解析失败/非字符串一律返回 `None`,
    /// 真实命令处仍走原装载与诊断路径,预取不改变语义。
    fn prefetch_var_value(&self, instrs: &[crate::expr::RawInstr]) -> Option<Value> {
        let [ins] = instrs else {
            return None;
        };
        if ins.op != 0x48 || ins.payload.len() != 3 {
            return None;
        }
        let var = crate::value::VarRef::new(
            crate::value::VarSpace::from_prefix(ins.payload[0]),
            u16::from_le_bytes([ins.payload[1], ins.payload[2]]),
        );
        if var.space.is_legacy()
            || matches!(var.space, crate::value::VarSpace::Other(_))
            || var.id < self.sys_count
        {
            return None;
        }
        match self.store.read(var, &[]).ok()? {
            Value::Str(bytes) if !bytes.is_empty() => Some(Value::Str(bytes)),
            _ => None,
        }
    }

    /// 静态解析 `GOSUB`/`GO` 的首窗口标签(仅字面量;变量标签返回 `None`)。
    fn static_label(
        &self,
        script: &crate::tables::ScriptFile,
        pc: usize,
    ) -> Option<crate::tables::Label> {
        let rec = script.group_windows(pc).first()?;
        let payload = script.window_payload(rec)?;
        let value = crate::expr::decode(payload)
            .ok()
            .and_then(|instrs| crate::expr::const_value_instrs(&instrs))?;
        let Value::Str(name) = value else {
            return None;
        };
        self.find_label(&name)
    }

    /// 最近一条已执行命令的落点(诊断:脚本显示名、pc、任务名)。
    ///
    /// 长帧取证用:和 `take_command_hit_deltas` 一起回答「这一帧在跑谁」。
    pub fn current_position(&self) -> (String, u32, String) {
        (
            self.script_name(self.cur_script),
            self.cur_pc,
            self.cur_task.clone(),
        )
    }

    /// 取走采样窗口内的命令调用点(按命中数降序),并清零。
    pub fn take_profile_sites(&mut self, limit: usize) -> Vec<(String, u32, u32, u64)> {
        let mut rows: Vec<(String, u32, u32, u64)> = self
            .prof_sites
            .iter()
            .map(|(&(opcode, script, pc), &hits)| {
                let name = self
                    .tables
                    .boot
                    .yscm
                    .command(opcode)
                    .map(|decl| decl.name.clone())
                    .unwrap_or_else(|| format!("#{opcode}"));
                (name, script, pc, hits)
            })
            .collect();
        rows.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        rows.truncate(limit);
        self.prof_sites.clear();
        rows
    }

    /// 编译器表回退源是否在位(诊断)。
    pub fn has_aux_source(&self) -> bool {
        self.aux.is_some()
    }

    /// 标签按名解析(字节精确)。
    pub(crate) fn find_label(&self, name: &[u8]) -> Option<crate::tables::Label> {
        self.tables.boot.labels.get_bytes(name).cloned()
    }

    /// 标签按名解析为**无堆分配的跳转目标**(`LabelTarget` 是 `Copy`)。
    ///
    /// `GOSUB`/`GO`/`LABELINFO EXIST` 只需脚本号/pc/base_a/base_b;旧路径
    /// `find_label` 会把 `Label` 的两个堆字符串各克隆一次。
    pub(crate) fn find_label_target(&self, name: &[u8]) -> Option<LabelTarget> {
        let label = self.tables.boot.labels.get_bytes(name)?;
        Some(LabelTarget {
            script_id: u32::from(label.script_id),
            pc: label.pc,
            base_a: label.base_a,
            base_b: label.base_b,
        })
    }

    pub(crate) fn record_command(
        &mut self,
        st: &ExecState,
        cmd: &Cmd,
        args: Vec<crate::event::ArgValue>,
    ) {
        // 诊断计数按需维护(默认关,热路径零写入)。
        if self.command_counters {
            if let Some(hit) = self.command_hits.get_mut(cmd.opcode as usize) {
                *hit = hit.saturating_add(1);
            }
        }
        if !self.record_events {
            return;
        }
        self.executed += 1;
        self.emit(VmEvent::Command {
            frame: self.frame,
            script: st.script_id,
            pc: cmd.pc,
            name: cmd.name.clone(),
            args,
        });
    }

    pub(crate) fn push_effect(&mut self, e: Effect) {
        self.pending_effects.push(e);
    }

    pub(crate) fn set_fps(&mut self, fps: u32, skip: bool) {
        self.fps = fps;
        self.skip = skip;
    }

    pub(crate) fn frame(&self) -> u64 {
        self.frame
    }
}

/// 求值期的变量访问适配器(变量域 + 系统变量)。
struct VmAccess<'a> {
    vm: &'a Vm,
    st: &'a ExecState,
}

impl VarAccess for VmAccess<'_> {
    fn read(&mut self, var: VarRef, indices: &[i64]) -> Result<Value, Diag> {
        // 一次空间判别覆盖三种情况:`@`/`$` 直通、ERIS 旧式空间
        // (`@G`/`@L`/`$G`/`$L`)按 id 的声明类型归一化、未知前缀挂号继续
        // (DIV-RT-017)。旧写法先无条件调 `canonical_var` 再做一次 matches,
        // 热路径(每帧 ~1.6 万次读)上多一次函数调用。
        //
        // V2(200<version<300):前缀 0x23 是 `$@`(数值变量转字符串),
        // 不是 V300+ 的旧式字符串空间;读值后按字符串返回(ID 的存储类型
        // 仍由声明决定,转换只作用于本次读取)。
        // 来源:`yuris_decompiler`(MIT)`InsTyqV200/V300` 的 tyq 映射;
        // 两套官方语料的 0x23 变量 id 在 ysv 中均为 INT/FLT(见 DIV-013)。
        let dollar_at =
            var.space == VarSpace::LegacyStr && self.vm.script_is_v2(self.st.script_id);
        let var = if var.space.is_legacy() {
            self.vm.canonical_var(var)
        } else {
            var
        };
        if matches!(var.space, VarSpace::Other(_)) {
            return Err(diag::unimplemented(
                code::rt::EXPR_UNSUPPORTED,
                Boundary::Script,
                format!(
                    "变量空间前缀 {:#04x}({})未取证:手册只定义 `@`/`$`(DIV-RT-017)",
                    var.space.prefix(),
                    var.display()
                ),
            ));
        }
        // 引擎 §3.10 结论三:槽位 id < sys_count 走系统变量通路。
        let value = if var.id < self.vm.sys_count {
            crate::sysvar::read(self.vm, self.st, var, indices)?
        } else {
            self.vm.store.read(var, indices)?
        };
        if dollar_at {
            Ok(Value::Str(value.to_event_repr().into_bytes()))
        } else {
            Ok(value)
        }
    }

    fn read_scalar_int(&mut self, var: VarRef) -> Result<Option<i64>, Diag> {
        // V2 的 `$@` 必须走 `read` 的字符串转换;快速整数路径不适用。
        if var.space == VarSpace::LegacyStr && self.vm.script_is_v2(self.st.script_id) {
            return Ok(None);
        }
        let var = if var.space.is_legacy() {
            self.vm.canonical_var(var)
        } else {
            var
        };
        if matches!(var.space, VarSpace::Other(_)) {
            return Err(diag::unimplemented(
                code::rt::EXPR_UNSUPPORTED,
                Boundary::Script,
                format!(
                    "变量空间前缀 {:#04x}({})未取证:手册只定义 `@`/`$`(DIV-RT-017)",
                    var.space.prefix(),
                    var.display()
                ),
            ));
        }
        if var.id < self.vm.sys_count {
            return Ok(crate::sysvar::read(self.vm, self.st, var, &[])?.as_int());
        }
        Ok(self.vm.store.scalar_int(var))
    }
}

impl TaskExecutor for Vm {
    fn begin_logical_frame(&mut self, frame: u64) {
        self.frame = frame;
        let (x, y) = self.input.cursor();
        if let Some(host) = self.graphics_host.as_mut() {
            host.set_pointer(x, y);
        }
        self.emit(VmEvent::FrameStart { frame });
    }

    fn end_logical_frame(&mut self, frame: u64) {
        // architecture §3 / A3:一帧事件以 `FrameStart` 开始、`FrameEnd` 结束。
        self.emit(VmEvent::FrameEnd { frame });
    }

    fn step_command(&mut self, task: &mut TaskNode) -> Result<StepOutcome, String> {
        self.step_command_budget(task, 1)
    }

    fn step_command_budget(
        &mut self,
        task: &mut TaskNode,
        budget: usize,
    ) -> Result<StepOutcome, String> {
        self.batch_stepped = 1;
        // 同一任务连续推进时执行位留在 `exec_slot`;首次/换任务才查表。
        // 按调度器创建序号(`u64`)比较,不再逐命令比较 ID 字符串(#47)。
        let cached = self.exec_slot.is_some() && self.exec_slot_seq == task.seq;
        if !cached {
            self.flush_exec_slot();
            let Some((id, st)) = self.exec.remove_entry(&task.id) else {
                return Ok(StepOutcome::Finish);
            };
            self.exec_slot = Some((id, st));
            self.exec_slot_seq = task.seq;
        }
        // 执行位必须临时移出 `self`,才能同时借 `&mut self` 跑脚本。
        // 装箱后这次移动只有指针 + 键,不再是 700B 整块。
        let (id, mut st) = self.exec_slot.take().expect("刚刚填过");
        let use_batch = self.plan_ir
            && !self.record_events
            && !self.debug_mode
            && budget > 1;
        let res = if use_batch {
            self.batch_stepped = 0;
            self.step_plan_batch(&mut st, task, budget)
        } else {
            self.step_one(&mut st, task)
        };
        // 同步任务记录(pc/脚本号;引擎 `task+0x20/+0x3c`)。
        task.pc = st.pc;
        task.script_id = st.script_id;

        match res {
            Ok(out) => {
                // `END` 也结束执行者本身(全程序退出由调度器收束整条链),
                // 执行位与 `TaskFinish` 事件口径与基帧 RETURN 一致。
                let finishing =
                    matches!(out, StepOutcome::Finish | StepOutcome::ExitProgram { .. });
                if !finishing {
                    self.exec_slot = Some((id, st));
                    // 文本行尾让出:任务级等待(引擎 `task+9`)由调度器记录,
                    // 推进输入出现时清标志(REA 0x44c451 / 0x4046fc)。
                } else {
                    self.emit(VmEvent::TaskFinish {
                        frame: self.frame,
                        id: id.clone(),
                    });
                }
                Ok(out)
            }
            Err(e) => {
                // 错误也是事件(architecture §8);带脚本位置(R11)。
                let (VmError::Fatal(d) | VmError::Diag(d)) = &e;
                let code = d.code.to_string();
                let detail = d.detail.clone();
                let recoverable = matches!(
                    d.severity,
                    yu_log::Severity::Unimplemented | yu_log::Severity::Recoverable
                );
                if matches!(d.severity, yu_log::Severity::Unimplemented) {
                    let name = self
                        .current_cmd()
                        .map(|cmd| cmd.name.clone())
                        .unwrap_or_default();
                    self.note_unimplemented(&name);
                }
                let positioned = self.locate(d.clone());
                self.events.push(VmEvent::Diag {
                    frame: self.frame,
                    code,
                    detail,
                });
                self.emit_diag(positioned);
                if recoverable {
                    // `Unimplemented`/`Recoverable` = 挂号留痕后**继续**执行下一条
                    // (该命令按未实装处理,无副作用)。architecture §8。
                    self.exec_slot = Some((id, st));
                    Ok(StepOutcome::Continue)
                } else {
                    // `Fatal`:任务终止(官方继续策略未取证 ⇒ DIV-RT-005)。
                    self.events.push(VmEvent::TaskFinish {
                        frame: self.frame,
                        id: id.clone(),
                    });
                    Err(e.to_string())
                }
            }
        }
    }

    fn drain_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.pending_effects)
    }

    fn take_commands_stepped(&mut self) -> usize {
        let stepped = std::mem::replace(&mut self.batch_stepped, 1);
        usize::try_from(stepped).unwrap_or(usize::MAX)
    }

    fn task_removed(&mut self, id: &str) {
        // `TASKEND[ID=其他任务]`:摘链由调度器完成,这里回收执行位并落事件。
        let cached_hit = matches!(&self.exec_slot, Some((slot_id, _)) if slot_id == id);
        if cached_hit {
            self.exec_slot = None;
            self.exec_slot_seq = u64::MAX;
        }
        if cached_hit || self.exec.remove(id).is_some() {
            self.emit(VmEvent::TaskFinish {
                frame: self.frame,
                id: id.to_string(),
            });
        }
    }

    fn text_advance_requested(&self) -> bool {
        self.input
            .text_advance_requested(&self.text.click_buttons, &self.text.skip_buttons)
    }


    /// `TEXT[OUTPUTMODE]`(= 引擎文本状态 `+0x1c`):1 = 自动,其余 = 手动。
    ///
    /// 调度器用它决定 `task+9` 的恢复判据(引擎 `FUN_004046fc`
    /// `0x404711 CMP byte[state+0x1c],1` / `0x404715 JNE`):手动模式一帧即恢复,
    /// 只有自动模式才等推进输入。见 `task::TaskExecutor::text_auto_mode`。
    fn text_auto_mode(&self) -> bool {
        self.text.output_mode == 1
    }

    /// 释放文本任务时消费 `+0x36` 清待显示缓冲请求。
    ///
    /// 官方 `FUN_004046fc` 两种模式最终都走 `0x404828 call 0x4638e4`;
    /// 该例程只在 `+0x36` 在位时清 `$_TEXT`/`$_TEXT_FLAG` 与四个游标,
    /// **不触碰**光标/点击状态/图层表面。
    fn consume_text_clear_request(&mut self) {
        self.text.consume_clear_request();
    }

    /// 自动模式当前显示段是否已推进到缓冲末尾(`FUN_004046fc` 收尾判据
    /// `0x404818`:游标 >= 标志总数)。停在 `'C'` 时返回 false,等点击。
    fn text_reveal_complete(&self) -> bool {
        if let Some(v) = self.other_text_reveal_complete() {
            return v;
        }
        self.text.line_complete()
    }

    fn dialog_pending(&self, task: &str) -> bool {
        self.dialogs.iter().any(|d| d.task == task)
    }

    fn sync_task_view(&mut self, view: Vec<TaskView>) {
        // 调度器产出的投影直接接管(旧实现 clear + extend_from_slice 再复制一遍)。
        self.task_view = view;
    }
}

impl Vm {
    fn step_one(
        &mut self,
        st: &mut ExecState,
        task: &mut TaskNode,
    ) -> Result<StepOutcome, VmError> {
        self.step_one_plan_or_reference(st, task)
    }

    fn step_one_reference(
        &mut self,
        st: &mut ExecState,
        task: &mut TaskNode,
    ) -> Result<StepOutcome, VmError> {
        // pc 越界 = 脚本尾(引擎:任务体走完)。
        let cmd = self.cached_cmd(st)?;
        self.step_one_reference_cmd(st, task, &cmd)
    }

    /// 用调用方已取到的命令视图执行一步(Plan Slow 站点把预编译
    /// `Cmd` 随 `CompiledScript` 携带,省掉逐次 `cmd_cache` 查找与
    /// `Rc` 克隆)。
    pub(super) fn step_one_reference_cmd(
        &mut self,
        st: &mut ExecState,
        task: &mut TaskNode,
        cmd: &Cmd,
    ) -> Result<StepOutcome, VmError> {
        // 诊断定位:记住「当前正在执行的命令」(R11)。命令名只存 Rc
        // (取指缓存已有),不逐条复制字符串;任务名只在任务切换时重写。
        self.cur_script = st.script_id;
        self.cur_pc = cmd.pc;
        if self.cur_task_seq != task.seq {
            self.cur_task_seq = task.seq;
            self.cur_task.clear();
            self.cur_task.push_str(&task.id);
        }
        // 取指后先自增(引擎 §3.2b:先取后加;处理体写 pc 即跳转)。
        st.pc = st.pc.wrapping_add(1);
        // 逐条计时采样只在诊断开启时进入;关闭时零写入/零 Instant。
        let profile_started = self.prof_commands.then(|| {
            let rate = self.prof_sample;
            let sample = self.prof_calls % rate == 0;
            self.prof_calls = self.prof_calls.wrapping_add(1);
            if sample {
                *self
                    .prof_sites
                    .entry((cmd.opcode, st.script_id, cmd.pc))
                    .or_insert(0) += 1;
                Some(Instant::now())
            } else {
                None
            }
        });
        let profile_started = profile_started.flatten();
        let out = self.dispatch(st, task, cmd);
        // v555 独立运行面的 `_STR`/`_INT` 读路径只有 `&Vm`,读侧把
        // 未声明/错型/非字符串系统变量等静默回退先入队;命令结束后
        // 统一带 script/pc 发出(否则这些差异完全没有痕迹)。
        self.drain_other_read_diags();
        if let Some(started) = profile_started {
            let rate = self.prof_sample;
            let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            if let Some(slot) = self.prof_ns.get_mut(cmd.opcode as usize) {
                *slot = slot.saturating_add(ns.saturating_mul(rate));
            }
        }
        out
    }

    /// 把已构建的命令视图登记到取指缓存(Plan 预编译 Slow 站点也共用
    /// 同一份 `Rc`,保证 `current_cmd()`/诊断定位可查)。
    fn insert_cmd_cache(&mut self, script: usize, pc: usize, cmd: &Rc<Cmd>) {
        if script >= CMD_CACHE_SCRIPT_MAX || pc >= CMD_CACHE_PC_MAX {
            return;
        }
        if self.cmd_cache.len() <= script {
            self.cmd_cache.resize_with(script + 1, Vec::new);
        }
        if self.cmd_cache[script].len() <= pc {
            self.cmd_cache[script].resize_with(pc + 1, || None);
        }
        self.cmd_cache[script][pc] = Some(Rc::clone(cmd));
    }

    /// 取一条命令的缓存视图。脚本装载后 `(script_id, pc)` 的命令字节不变,
    /// 窗口载荷只复制一次;之后每次执行只做一次 `Rc` 克隆。
    fn cached_cmd(&mut self, st: &ExecState) -> Result<Rc<Cmd>, Diag> {
        let script = st.script_id as usize;
        let pc = st.pc as usize;
        if script >= CMD_CACHE_SCRIPT_MAX || pc >= CMD_CACHE_PC_MAX {
            // 畸形输入:不建巨型缓存,交给 fill_cmd 的边界检查报错。
            let mut cmd = Cmd::default();
            self.fill_cmd(st, &mut cmd)?;
            return Ok(Rc::new(cmd));
        }
        if let Some(hit) = self
            .cmd_cache
            .get(script)
            .and_then(|list| list.get(pc))
            .and_then(Option::as_ref)
        {
            return Ok(Rc::clone(hit));
        }
        let mut cmd = Cmd::default();
        self.fill_cmd(st, &mut cmd)?;
        let cmd = Rc::new(cmd);
        self.insert_cmd_cache(script, pc, &cmd);
        Ok(cmd)
    }
}

/// 按工程 ysc 表构建 `(opcode, 参数槽) → (编号, 类型)` 计划表(启动期一次)。
fn build_param_plans(
    yscm: &crate::tables::YscmTable,
) -> Vec<Vec<(usize, crate::expr::ParamTy)>> {
    (0..yscm.len())
        .map(|index| {
            let Ok(opcode) = u8::try_from(index) else {
                return Vec::new();
            };
            let Some(decl) = yscm.command(opcode) else {
                return Vec::new();
            };
            decl.params
                .iter()
                .map(|param| {
                    let name = param.name.as_str();
                    let n = handlers::helpers::param_index_of_bytes(name.as_bytes()).unwrap_or(1);
                    let ty = if name.starts_with("PFLT") || name.starts_with("RFLT") {
                        crate::expr::ParamTy::Float
                    } else if name.starts_with("PSTR") || name.starts_with("RSTR") {
                        crate::expr::ParamTy::Str
                    } else if name.starts_with("PINT") || name.starts_with("RINT") {
                        crate::expr::ParamTy::Int
                    } else {
                        crate::expr::ParamTy::Raw
                    };
                    (n, ty)
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_state_starts_with_one_frame() {
        let st = ExecState::new(3, 7);
        assert_eq!(st.frames.len(), 1);
        assert_eq!(st.pc, 7);
        assert_eq!(st.script_id, 3);
    }

    #[test]
    fn host_clock_advances_with_wall_time() {
        let anchor = std::time::Instant::now() - std::time::Duration::from_millis(50);
        let clock = HostClock::new(anchor, 1_000);
        let now = clock.now_ms();
        assert!(
            (1_050..1_500).contains(&now),
            "锚点应把 50ms 墙钟加到 base_ms 上,实际 {now}"
        );
    }

}
