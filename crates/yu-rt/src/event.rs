//! 事件流(`VmEvent`)。golden 对拍的**核心可比对物**。
//!
//! # 设计
//!
//! - 事件是**确定性数据**:不含墙钟、不含指针、不含 `HashMap` 迭代序;
//!   序列化用 [`crate::json`] 的稳定输出(字段顺序固定)。
//! - 字段只记**可观测值**:命令名(来自游戏 ysc 表)、参数求值结果、
//!   跳转目标、变量的新值。不记内部猜测。
//! - 与 `docs/oracle.md` 的 trace 草案同构:`frame` + `sub` + `kind` + `payload`。
//!
//! # 真值边界
//!
//! 官方 trace 采集(0.479 引擎)尚未在本会话产出;本事件流是**内核侧**的
//! 规范形式,字段集合按「官方可观测行为能表达」设计。凡是官方观测不到的
//! 内部量一律不出现在事件里。

use std::fmt;
use std::sync::Arc;

use crate::value::{ElemType, Value, VarRef};
use yu_log::Diag;

/// 事件流中的一条记录。
#[derive(Clone, Debug, PartialEq)]
pub enum VmEvent {
    /// 逻辑帧开始(帧号从 0 起;一个 vsync 链可含多逻辑帧)。
    FrameStart { frame: u64 },
    /// 逻辑帧结束(本帧所有任务已让出 ⇒ 调用方可渲染一次)。
    FrameEnd { frame: u64 },
    /// 一组命令被执行(含求值后的参数)。
    Command {
        frame: u64,
        script: u32,
        pc: u32,
        /// 命令名(来自工程 `ysc.ybn`;查不到表时为 `None` 并已报 Diag)。
        name: String,
        /// 按参数序号(窗口 `kind`)给出求值结果。
        args: Vec<ArgValue>,
    },
    /// 控制流跳转(GO/GOSUB/RETURN/IF 假分支/循环回边)。
    Jump {
        frame: u64,
        script: u32,
        pc: u32,
        to_pc: u32,
        to_script: u32,
        kind: JumpKind,
    },
    /// 任务被创建/重配置。
    TaskSpawn {
        frame: u64,
        id: String,
        script: u32,
        pc: u32,
        enabled: bool,
        /// 是否主线(= 启动链建的系统任务)。
        main: bool,
    },
    /// 任务结束(TASKEND / RETURN 到基帧 / END)。
    TaskFinish { frame: u64, id: String },
    /// 暂停(WAIT):本任务让出,直到帧计数或时钟到期。
    Wait {
        frame: u64,
        task: String,
        frames: Option<u32>,
        time_ms: Option<u32>,
    },
    /// 文本输出到文本层(`TEXT`/`_` 的可见效果)。
    Text {
        frame: u64,
        /// 文本层 ID(脚本给的 `ID` 参数,**CP932 原始字节**;空 = 默认层)。
        ///
        /// 引擎按字节哈希 + 逐字节比较解析图层(REA `0x414559`),不校验
        /// UTF-8;因此事件必须保留字节,不能先转 `String`。
        id: Vec<u8>,
        /// 本次追加的文本(原始字节;编码由全局显示 codec 决定)。
        bytes: Vec<u8>,
    },
    /// 一行文本结束(`RETURNCODE`;`line` = 编译器写入的本脚本内改行计数)。
    ReturnCode { frame: u64, line: u32 },
    /// FPS 由脚本设定。
    Fps { frame: u64, fps: u32, skip: bool },
    /// 引擎设置被脚本覆盖(SYSTEM 等);只记事件,不在此执行。
    SystemCall {
        frame: u64,
        name: String,
        args: Vec<ArgValue>,
    },
    /// 显示/图形/声音等域命令:交宿主域状态机,事件流只记事实。
    ///
    /// `script`/`pc` 为**可选**定位(`COV-M-05`):内核发出的域事件总是
    /// `Some`;外部构造/旧 golden 可给 `None`。宿主可据此把域命令定位回
    /// 脚本(与 `Command` 事件同坐标),不再依赖事件顺序猜位置。
    DomainCall {
        frame: u64,
        domain: Domain,
        name: String,
        args: Vec<ArgValue>,
        script: Option<u32>,
        pc: Option<u32>,
    },
    /// 引擎 `END` 被执行(可带 RESTART)。
    End { frame: u64, restart: bool },
    /// 诊断(挂号/未实现/可恢复错误),与 `yu-log::Diag` 一一对应。
    Diag {
        frame: u64,
        code: String,
        detail: String,
    },
}

/// 参数求值结果(按 `kind` 序号)。
///
/// `reference` = 引用型参数槽(SAVE[SET]/LOAD[LET]/FILEINFO[LET]/
/// SOUNDINFO[LET])保留的**变量身份**(DIV-RT-042):引擎把
/// `SET=`/`LET=` 当变量地址执行(REA `0x44c45c`/`0x44708c`:引用经
/// `0x683a60/0x683c00/0x683da0[slot]` 三表传递),只带求值结果会让宿主
/// 写不出/恢复不了忠实块。`None` = 非引用槽或旧事件流(向后兼容)。
#[derive(Clone, Debug, PartialEq)]
pub struct ArgValue {
    pub slot: u8,
    pub value: Value,
    pub reference: Option<VarRef>,
    /// 参数窗口高字节非 0,即「相对当前值」而不是赋值。
    ///
    /// 证据(0.495 官方编译产物 + 引擎算子表):
    /// - 窗口 `+2` 的 u16 高字节 = 官方参数种类字节:**0 = 赋值**
    ///   (`CG[… X=…]` → `0x0001`)、**1 = `+=`**(`es_Sprite.yst:8173
    ///   CG[… X+=(…)]` → `0x0101`)、**2 = `-=`**(`es_SaveLoad.yst:623
    ///   CG[ID=$id A-=8]` → `0x0202`);
    /// - `-=` 在 `compose_window_arg` 里已把值取负,因此消费方
    ///   (`gfx::apply_layer_params`) 一律做 `当前值 + v`,净效果与引擎
    ///   算子表 `0x42bd3c` 的 `op1 = old+new` / `op2 = old−new` 一致;
    /// - 若把两种算子都当赋值/都当加法:`es_Sprite.yst:8173` 的旋转画布
    ///   补偿会把位置清成补偿值本身;`A-=8` 会把 alpha 从 256 加到 512,
    ///   全屏读档幕布永远淡不掉(2026-10-27 实测)。
    pub offset: bool,
    /// 批量槽的额外元素(`EMOTE[VAR/VAR2 VARNUM=n]`)。
    ///
    /// `VAR`/`VAR2` 是数组引用时按 `VARNUM` 消费多个元素;通用 `Value`
    /// 只有标量,批量元素单独携带。`None` = 标量槽/旧事件。首个元素仍是
    /// `value`,消费方按 `array.as_deref().unwrap_or(&[value])` 统一读取。
    pub array: Option<Vec<Value>>,
}

impl ArgValue {
    pub fn new(slot: u8, value: Value) -> Self {
        Self {
            slot,
            value,
            reference: None,
            offset: false,
            array: None,
        }
    }

    /// 引用型槽:值 + 变量身份一起携带(`var` 应为归一化后的引用)。
    pub fn with_ref(slot: u8, value: Value, var: VarRef) -> Self {
        Self {
            slot,
            value,
            reference: Some(var),
            offset: false,
            array: None,
        }
    }

    /// 批量槽:附上完整元素表(`EMOTE` 的 `VAR`/`VAR2`)。
    pub fn with_array(mut self, values: Vec<Value>) -> Self {
        self.array = Some(values);
        self
    }
}

/// 域事件参数的数据驱动视图:槽号 + 工程 ysc 参数名 + 求值结果。
#[derive(Clone, Debug, PartialEq)]
pub struct DomainArg<'a> {
    /// 工程 `ysc.ybn` 中该命令的参数名(查不到时为 `@<slot>`)。
    pub name: std::borrow::Cow<'a, str>,
    /// 参数序号(= 事件里的 `ArgValue::slot`)。
    pub slot: u8,
    /// 求值结果。引用型槽(SAVE[SET]/LOAD[LET] 等)的变量身份在
    /// `ArgValue::reference`(DIV-RT-042);本视图仍只给值,
    /// 需要身份的宿主走 `SaveHost` 同步契约。
    pub value: &'a Value,
}

/// 跳转类型(与旧线 `JumpKind` 同构,便于人工比对)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpKind {
    Go,
    Gosub,
    Return,
    IfFalse,
    Else,
    LoopBack,
    LoopBreak,
    LoopContinue,
    IfBreak,
    IfContinue,
    TaskStart,
}

impl JumpKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            JumpKind::Go => "go",
            JumpKind::Gosub => "gosub",
            JumpKind::Return => "return",
            JumpKind::IfFalse => "if_false",
            JumpKind::Else => "else",
            JumpKind::LoopBack => "loop_back",
            JumpKind::LoopBreak => "loop_break",
            JumpKind::LoopContinue => "loop_continue",
            JumpKind::IfBreak => "if_break",
            JumpKind::IfContinue => "if_continue",
            JumpKind::TaskStart => "task_start",
        }
    }
}

/// 域分类(命令语义不属于运行核时的事件归属)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    Graphics,
    Sound,
    Input,
    File,
    Save,
    Menu,
    Window,
    Movie,
    Flash,
    Emote,
    System,
    Other,
}

impl Domain {
    pub const fn as_str(self) -> &'static str {
        match self {
            Domain::Graphics => "graphics",
            Domain::Sound => "sound",
            Domain::Input => "input",
            Domain::File => "file",
            Domain::Save => "save",
            Domain::Menu => "menu",
            Domain::Window => "window",
            Domain::Movie => "movie",
            Domain::Flash => "flash",
            Domain::Emote => "emote",
            Domain::System => "system",
            Domain::Other => "other",
        }
    }
}

impl VmEvent {
    /// 把 `DomainCall` 的参数槽号按工程 `ysc.ybn` 映射成参数名。
    ///
    /// 非 `DomainCall` 返回 `None`。命令名不在工程表时仍返回全部参数,
    /// 名字用 `@<slot>`(不猜)。这是宿主域状态机消费事件的推荐入口:
    /// 槽号不是跨版本稳定的数字,参数名 + 顺序才是。
    ///
    /// 台账:`COV-M-04`;契约与缺口见 `docs/domain-event-contracts.md`。
    pub fn domain_args<'a>(
        &'a self,
        yscm: &'a crate::tables::YscmTable,
    ) -> Option<Vec<DomainArg<'a>>> {
        let VmEvent::DomainCall { name, args, .. } = self else {
            return None;
        };
        let opcode = yscm.index_of(name);
        Some(
            args.iter()
                .map(|a| {
                    let pname = opcode
                        .and_then(|i| yscm.param(i as u8, a.slot))
                        .map(|p| std::borrow::Cow::Borrowed(p.name.as_str()))
                        .unwrap_or_else(|| std::borrow::Cow::Owned(format!("@{}", a.slot)));
                    DomainArg {
                        name: pname,
                        slot: a.slot,
                        value: &a.value,
                    }
                })
                .collect(),
        )
    }

    /// `sub` 字段:与 `docs/oracle.md` 的子系统命名一致。
    pub fn sub(&self) -> &'static str {
        match self {
            VmEvent::FrameStart { .. } | VmEvent::FrameEnd { .. } => "frame",
            VmEvent::Command { .. } | VmEvent::Jump { .. } => "vm",
            VmEvent::TaskSpawn { .. } | VmEvent::TaskFinish { .. } | VmEvent::Wait { .. } => "task",
            VmEvent::Text { .. } | VmEvent::ReturnCode { .. } => "text",
            VmEvent::Fps { .. } => "system",
            VmEvent::SystemCall { .. } => "system",
            VmEvent::DomainCall { domain, .. } => domain.as_str(),
            VmEvent::End { .. } => "system",
            VmEvent::Diag { .. } => "diag",
        }
    }

    /// 事件种类(kind 字段;稳定)。
    pub fn kind(&self) -> &'static str {
        match self {
            VmEvent::FrameStart { .. } => "frame_start",
            VmEvent::FrameEnd { .. } => "frame_end",
            VmEvent::Command { .. } => "command",
            VmEvent::Jump { .. } => "jump",
            VmEvent::TaskSpawn { .. } => "task_spawn",
            VmEvent::TaskFinish { .. } => "task_finish",
            VmEvent::Wait { .. } => "wait",
            VmEvent::Text { .. } => "text",
            VmEvent::ReturnCode { .. } => "return_code",
            VmEvent::Fps { .. } => "fps",
            VmEvent::SystemCall { .. } => "system_call",
            VmEvent::DomainCall { .. } => "domain_call",
            VmEvent::End { .. } => "end",
            VmEvent::Diag { .. } => "diag",
        }
    }

    /// 事件所属帧号。
    pub fn frame(&self) -> u64 {
        match self {
            VmEvent::FrameStart { frame }
            | VmEvent::FrameEnd { frame }
            | VmEvent::Command { frame, .. }
            | VmEvent::Jump { frame, .. }
            | VmEvent::TaskSpawn { frame, .. }
            | VmEvent::TaskFinish { frame, .. }
            | VmEvent::Wait { frame, .. }
            | VmEvent::Text { frame, .. }
            | VmEvent::ReturnCode { frame, .. }
            | VmEvent::Fps { frame, .. }
            | VmEvent::SystemCall { frame, .. }
            | VmEvent::DomainCall { frame, .. }
            | VmEvent::End { frame, .. }
            | VmEvent::Diag { frame, .. } => *frame,
        }
    }
}

/// `YMV` 影片元数据(官方图层影片结构 `+0x00..+0x10`)。
///
/// 由 VM 解析 `YSMV` 容器头(`yu-format::ymv`)后经
/// [`GraphicsHost::note_movie`] 推给图形域:gfx 不读文件,`YMVINFO` 直接
/// 回读这四个字段(官方 `0x459b98` 读的就是挂好的结构)。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MovieInfo {
    /// `+0x08` 帧数。
    pub frames: u32,
    /// `+0x10` 宽。
    pub width: u32,
    /// `+0x14` 高。
    pub height: u32,
    /// `+0x18` fps(官方上限 30,由制作工具约束;引擎原样返回)。
    pub fps: u32,
    /// `+0x0C == 1`:第二平面存在且为 alpha(官方置层 `+0x86`)。
    pub has_alpha: bool,
}

/// 图形域同步宿主。
///
/// 为什么需要它:`CGINFO/FONTINFO/WINDOWINFO` 的 `LET` 必须在**脚本执行期**
/// 读取图形状态。`VmEvent::DomainCall` 只是异步事件流,宿主 tick 后才消费,
/// 同一帧里 `CG[...]` 后紧跟的 `CGINFO` 会读到旧状态。安装本接口后:
///
/// 1. `Vm` 在**产生**图形/窗口/文本/帧事件时同步调用 [`apply_event`];
/// 2. INFO 命令通过 [`query`] 同步取当前状态并写回 `LET`;
/// 3. 调用方**不得**再把已同步喂过的事件重复喂给同一个宿主。
///
/// 未安装宿主时,INFO 命令保持 `Unimplemented` 诊断(不猜)。
pub trait GraphicsHost {
    /// 同步应用一条事件(仅 FrameStart/FrameEnd/Text/Graphics|Window DomainCall)。
    fn apply_event(&mut self, ev: &VmEvent);

    /// 同步应用一条域事件(**借用形态**;`record_events=false` 且事件只被
    /// 本宿主消费时,VM 走这个入口,省掉命令名与参数向量的克隆)。
    ///
    /// 默认实现构造与 [`VmEvent::DomainCall`] 逐字段相同的临时事件后转调
    /// [`Self::apply_event`] —— 不覆写时行为与旧路径完全一致;镜像宿主可覆写
    /// 以直接消费借用数据。
    fn apply_domain(
        &mut self,
        domain: Domain,
        name: &str,
        args: &[ArgValue],
        frame: u64,
        script: Option<u32>,
        pc: Option<u32>,
    ) {
        self.apply_event(&VmEvent::DomainCall {
            frame,
            domain,
            name: name.to_string(),
            args: args.to_vec(),
            script,
            pc,
        });
    }

    /// `CG[ID,LINT]` 常见更新形态的借用快路径(仅 Plan IR 专用形态调用)。
    ///
    /// 返回 `true` = 宿主已按 `CG` 语义完成更新;返回 `false` = 调用方必须
    /// 回落完整 [`Self::apply_domain`] 路径(保持诊断/状态逐字一致)。
    fn apply_cg_lint_fast(
        &mut self,
        _id: &[u8],
        _lint: i64,
        _frame: u64,
        _script: Option<u32>,
        _pc: Option<u32>,
    ) -> bool {
        false
    }

    /// 回答一条 INFO 查询;返回写入 `LET` 的值。
    ///
    /// 单值返回:查询方必须只请求一个字段;多字段顺序未取证时返回错误,
    /// 由 VM 报 `Unimplemented` 并**不写** `LET`。
    fn query(&mut self, command: &str, args: &[ArgValue]) -> Result<Value, Diag>;

    /// VM 解析出资产像素尺寸后回填宿主(默认忽略)。
    ///
    ///
    /// `CGINFO[SX/SY]` 在引擎里读的是**已装载纹理**的尺寸;本内核的 gfx
    /// 不做文件 I/O,因此由持有数据源的 VM 解析图像头并在此回填,
    /// 供后续同键查询与 COPY 快照继承(DIV-GFX-024 / EVID-J3-03)。
    fn note_asset_size(&mut self, _key: &[u8], _width: u32, _height: u32) {}

    /// VM 解析出 `YSMV` 影片元数据后回填宿主(默认忽略)。
    ///
    /// 与 [`Self::note_asset_size`] 同型,但必须在 `YMV` 域事件**之前**调用:
    /// 官方 `YMV[FILE]` 在命令处理体内就挂好了影片结构,同一 tick 紧随的
    /// `YMVINFO` 能立即读到 `NUM/SX/SY/FPS`(`0x459b98`)。
    fn note_movie(&mut self, _key: &[u8], _info: MovieInfo) {}

    /// 每个逻辑帧开始时的光标逻辑坐标(供 `CGINFO[ONMOUSE*]` 命中测试)。
    ///
    /// 引擎的 `ONMOUSE*` 直接读窗口的鼠标位置(`app+0x5b8/0x5bc`),不是一个
    /// 事件;因此这里由 VM 在帧边界同步一次,而不是伪造 DomainCall。
    fn set_pointer(&mut self, _x: i64, _y: i64) {}

    /// `SAVE[DNO=n ID=图层]`:取图层在**命令时刻**的表面像素。
    ///
    /// 引擎在 `SAVE` 处理体里直接读图层表面(REA `0x4477c0` 读取端按首
    /// u32 = `0x640` 校验);本内核由图形宿主读取命令时刻的表面版本取得
    /// 同一份像素。`Ok(None)` = 宿主不具备该能力(VM 报 Unimplemented,
    /// 不猜内容)。
    fn capture_layer(&mut self, _id: &[u8]) -> Result<Option<CapturedImage>, Diag> {
        Ok(None)
    }

    /// `LOAD[FILE DNO=n ID=图层]`:把图像装回图层表面。
    ///
    /// `Ok(false)` = 宿主不具备该能力(VM 报 Unimplemented)。
    fn restore_layer(&mut self, _id: &[u8], _image: &CapturedImage) -> Result<bool, Diag> {
        Ok(false)
    }
}

/// 影片画面在**窗口坐标系**下的位置与尺寸(官方 `0x801764..0x801770`)。
///
/// `sx/sy == 0` = 该 MOVIE 命令没给 SX/SY:官方此时用**影片原始宽高**再按窗口
/// 等比换算(`0x44b418`:`目标宽 = SX * 窗口宽 / 影片宽`),等价于「铺满窗口」。
/// 内核不解码、不知道影片尺寸,因此把「未指定」原样交给宿主换算。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MovieGeometry {
    /// `+X`(官方缺省 0)。
    pub x: f64,
    /// `+Y`(官方缺省 0)。
    pub y: f64,
    /// `SX`;`0` = 未指定(宿主按影片原尺寸铺满窗口)。
    pub sx: f64,
    /// `SY`;`0` = 未指定。
    pub sy: f64,
}

/// 影片的一帧画面(RGBA8,行优先,`width * height * 4` 字节)。
#[derive(Clone, Copy, Debug)]
pub struct MovieFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

/// 影片音频格式(`MovieHost::take_audio` 的交付描述)。
///
/// 样本是**交错 i16**;`channels` 目前恒为 2(pl_mpeg 把单声道也写成
/// 双声道)。混音/重采样在声音域(`yu-sound`)按输出设备格式做。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MovieAudioInfo {
    /// 影片音轨采样率(MP2: 32000/44100/48000)。
    pub sample_rate: u32,
    /// 声道数(当前后端恒 2)。
    pub channels: u16,
}

/// 影片解码后端选择(跨平台设置)。
///
/// - [`Self::Auto`]:优先宿主注入的外置后端;`open` 失败时回退内置
///   pl_mpeg,并记一条 info 日志(官方 MPEG-1 语料仍可播)。
/// - [`Self::Builtin`]:只用内核自带的内嵌 pl_mpeg(纯软件 MPEG-1)。
/// - [`Self::External`]:只用宿主注入的外置后端(如 Android
///   MediaExtractor + MediaCodec)。**不静默回退** —— 文件不受设备支持
///   时返回诊断,由脚本/日志可见;宿主没提供后端时同样显式失败。
///
/// 默认 `Auto`:有外置能力就用,没有就退回既有内置路径。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MovieBackend {
    #[default]
    Auto,
    Builtin,
    External,
}

impl MovieBackend {
    /// 取值解析(JSON 键 `movie_backend` 与 CLI `--movie-backend` 共用)。
    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "builtin" => Ok(Self::Builtin),
            "external" => Ok(Self::External),
            other => Err(format!(
                "movie_backend 只接受 auto|builtin|external,收到 `{other}`"
            )),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Builtin => "builtin",
            Self::External => "external",
        }
    }
}

/// 外置影片后端的宿主注入口(跨平台)。
///
/// 宿主把平台能力包成工厂塞进 `EngineOptions.movie_external_factory`;
/// 引擎在每次 boot/restart 时调用
/// [`Self::create`] 重新建一个干净的后端。工厂本身可克隆(`Arc`),因为
/// `EngineOptions` 需要 `Clone`(桌面宿主与 `Engine::restart` 都会克隆)。
///
/// 不在核心层绑定任何平台 API:Android 用 MediaCodec,桌面将来可以接
/// FFmpeg/系统媒体栈;没有实现的宿主保持 `None`,选择 `External` 时
/// 由[`MovieHost`]返回明确诊断。
#[derive(Clone)]
pub struct MovieHostFactory(Arc<dyn Fn() -> Box<dyn MovieHost>>);

impl MovieHostFactory {
    #[must_use]
    pub fn new(create: impl Fn() -> Box<dyn MovieHost> + 'static) -> Self {
        Self(Arc::new(create))
    }

    /// 新建一个后端实例(每次 boot/restart 都从干净状态开始)。
    #[must_use]
    pub fn create(&self) -> Box<dyn MovieHost> {
        (self.0)()
    }
}

impl fmt::Debug for MovieHostFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MovieHostFactory")
    }
}

/// 影片播放端口:**宿主实现,内核只做语义**。
///
/// 取证结论(0.495):官方 `MOVIE` 把解码与呈现整体交给**系统媒体栈** ——
/// `winmm!mciSendString`(别名 `ysmcimovie`,类型 `MPEGVideo`,`setaudio …
/// volume to`)与 COM(`IBasicAudio::put_Volume`,`0x44b664` 的 `[ecx+0x1c]`)。
/// 因此本 trait **不绑定任何平台 API**:
///
/// - 桌面可用系统栈(MCI / Media Foundation)或统一解码库(FFmpeg 等);
/// - Android 可用 `MediaPlayer`/`MediaCodec`(JNI);
/// - 无可用后端时返回 [`Diag`] 说明能力缺失,内核记诊断而不是假装播放。
///
/// 内核职责:状态机(`MOVIE`/`MOVIEEND`/`MOVIEINFO`)、`CODEC` 探测、
/// 影片模式标志;呈现与解码全在本端口之后。
pub trait MovieHost {
    /// 装载影片(`MOVIE[FILE]`)。`Ok(())` 表示可以进入影片模式。
    ///
    /// 官方先 `fopen` 验证文件存在(`0x44b308`),成功才记文件名;失败时
    /// 文件名保持原值、不进入影片模式。
    ///
    /// `bytes` 是 VM 从工程数据源(封包/散盘)读出的完整影片;**后端不碰
    /// VFS**(跨平台后端只需解码,Android 可写临时文件或直接喂 fd)。
    fn open(&mut self, file: &[u8], bytes: &[u8]) -> Result<(), Diag>;

    /// `MOVIE[PLAY=1/0]`。
    fn set_playing(&mut self, playing: bool) -> Result<(), Diag>;

    /// `MOVIE[VOLUME=n]`(官方 0..256,原值传入不裁剪)。
    fn set_volume(&mut self, volume: i64);

    /// 画面几何;每次 `MOVIE` 命令都下发一次(官方缺省值同样覆盖)。
    fn set_geometry(&mut self, geometry: MovieGeometry);

    /// 当前是否在播放。
    ///
    /// 官方 `MOVIEINFO[PLAY]` 读 `[0x801760]`,该标志在播放器结束事件里被
    /// 清 0(`es_MoviePlay` 靠它判断「播完了」)⇒ **真实状态以后端为准**。
    /// 默认实现返回内核记录的播放意图(后端不回报时仍自洽)。
    fn is_playing(&mut self) -> bool {
        true
    }

    /// 影片原始尺寸(打开成功后才可知;宿主按官方 `0x44b418` 的规则
    /// 「目标宽 = SX * 窗口宽 / 影片宽」换算显示尺寸)。默认未知。
    fn media_size(&mut self) -> Option<(u32, u32)> {
        None
    }

    /// 取本 tick 应显示的帧;`now_ms` 是宿主单调时钟(同一条时间轴即可)。
    ///
    /// 返回 `None` = 本 tick 没有新画面(未播放/未打开,或画面未变化)。
    /// 画面未变化时调用方保留上一帧纹理,不必重传。
    /// 暂停时应保持最后一帧可见(官方 `MOVIE[PLAY=0]` 停止后画面仍在,
    /// 直到 `MOVIEEND`)。
    /// 默认不产帧(后端只做控制、不做呈现时使用)。
    fn frame(&mut self, _now_ms: u64) -> Option<MovieFrame<'_>> {
        None
    }

    /// 取本 tick 应显示的帧并**移交像素所有权**(默认实现拷贝一份)。
    ///
    /// 影片帧是 8.3MB 级(1080p RGBA);后端能移动缓冲时覆写本方法,
    /// 避免每帧一次大拷贝。返回值与 [`Self::frame`] 的语义一致:
    /// `None` = 画面未变化。
    fn take_frame(&mut self, now_ms: u64) -> Option<(u32, u32, Vec<u8>)> {
        let frame = self.frame(now_ms)?;
        Some((frame.width, frame.height, frame.rgba.to_vec()))
    }

    /// 归还一块已不再使用的帧缓冲(默认丢弃)。
    ///
    /// 引擎在纹理上传完成后调用;后端可把它放回复用池,下一帧直接写,
    /// 避免每帧 8.3MB 的分配/释放。
    fn recycle_frame_buffer(&mut self, _rgba: Vec<u8>) {}

    /// 已交付到声音域的音频末端 PTS(秒;影片时间轴)。
    ///
    /// 音画同步的主时钟来源:引擎按
    /// `已写 PTS − (影片环 + 设备环)` 得到"此刻可听的音频位置",
    /// 画面跟随它呈现(ffplay/mpv 的 audio-master 模型)。
    /// `None` = 本片无可用音轨 ⇒ 调用方回退墙钟。
    fn audio_written_pts(&self) -> Option<f64> {
        None
    }

    /// 引擎每 tick 注入"当前可听音频位置"(毫秒,影片时间轴)。
    ///
    /// `None` = 无音频,按墙钟呈现。后端应冻结暂停时刻、保持单调不回退。
    fn set_av_clock(&mut self, _clock_ms: Option<u64>) {}

    /// 取走自上次调用以来解码的影片音频(交错 i16,`info.channels` 声道)。
    ///
    /// 官方音频由系统媒体栈与画面一起播放;内核只把 PCM 交给声音域,
    /// 由 `yu-sound` 按 `MOVIE[VOLUME]`(COM `DSBVOLUME` 曲线:
    /// 振幅 = `(v/256)^2`)与设备格式混音。默认不产音频。
    fn take_audio(&mut self, _out: &mut Vec<i16>) -> Option<MovieAudioInfo> {
        None
    }

    /// 同 [`Self::take_audio`],但最多移交 `max_frames` 个**源帧**。
    ///
    /// 引擎用影片环剩余空间做背压,避免环满时 `MovieAudio::push` 丢最旧
    /// 样本、导致读头 PTS 前跳。默认实现忽略上限(后端不支持分帧交付)。
    fn take_audio_limited(
        &mut self,
        out: &mut Vec<i16>,
        _max_frames: usize,
    ) -> Option<MovieAudioInfo> {
        self.take_audio(out)
    }

    /// 实际生效的后端标签(诊断/状态用;选择器会返回被选中的那一个)。
    ///
    /// 默认 `"custom"`;内置后端返回 `"builtin"`,Android 外置返回
    /// `"external"`。这不是脚本可见状态,只用于日志与壳的浮层。
    fn backend_label(&self) -> &'static str {
        "custom"
    }

    /// 退出影片模式并释放资源(`MOVIEEND`)。
    fn close(&mut self);
}

/// 声音域同步宿主（SOUND / SOUNDEND 消费 + SOUNDINFO 查询）。
///
/// 与 [`GraphicsHost`] 同契约：
/// - 事件在**产生时**同步进入状态机（调用方不得重复消费）；
/// - `query` 单值返回，由 VM 写回 `LET`；
/// - [`SoundHost::advance`] 由帧循环注入时钟，状态机只依赖该时钟推进
///   （实测：引擎 TIME 来自 DirectSound 播放游标；headless 用注入帧时钟
///   的等价推进，见 `docs/sound-ledger.md` N0-2）。
pub trait SoundHost {
    /// 同步应用一条事件（FrameStart/FrameEnd 与 `Domain::Sound` 的 DomainCall）。
    fn apply_event(&mut self, ev: &VmEvent);

    /// 注入帧时钟（毫秒）。重复同一时刻无副作用。
    fn advance(&mut self, _now_ms: u32) {}

    /// 回答一条 SOUNDINFO 查询；返回写入 `LET` 的值。
    fn query(&mut self, command: &str, args: &[ArgValue]) -> Result<Value, Diag>;
}

/// 一个具名域参数(槽号已按工程 `ysc.ybn` 的 `cmd.param_names` 翻译)。
///
/// E-mote 的协议全部按名消费(`BUST`/`HAIR`/`LABEL`/`PLAY`/...),槽号
/// 不跨版本稳定;宿主不应该再持有命令表。
#[derive(Clone, Debug, PartialEq)]
pub struct NamedArg {
    /// 参数名(工程命令表里的名字;未知槽退化为 `@<slot>`)。
    pub name: String,
    /// 首个求值结果(批量槽 = 首元素)。
    pub value: Value,
    /// 批量槽的完整元素(`EMOTE[VAR/VAR2]`);`None` = 标量。
    pub values: Option<Vec<Value>>,
}

/// E-mote 域同步宿主(`EMOTE` 消费 + `EMOTEINFO` 查询)。
///
/// 与 [`SoundHost`] 同契约:命令在**执行时刻**同步进入宿主;
/// `EMOTEINFO` 的单值查询由 VM 写回 `LET`。参数已经按名翻译,宿主只按
/// 名字消费,不得按槽号硬编码。
pub trait EmoteHost {
    /// 同步应用一条 `EMOTE` 命令(参数已具名)。
    fn apply(&mut self, command: &str, args: &[NamedArg]) -> Result<(), Diag>;

    /// 注入帧时钟(毫秒)。重复同一时刻无副作用。
    fn advance(&mut self, _now_ms: u32) {}

    /// 回答一条 `EMOTEINFO` 查询;返回写入 `LET` 的值。
    fn query(&mut self, command: &str, args: &[NamedArg]) -> Result<Value, Diag>;

    /// E-mote 完整呈现链路是否可用(`SYSTEMINFO[EMOTE]`)。
    ///
    /// 未安装宿主 = false;设备/模型失败 = false;首个带外部画面的帧
    /// 成功合成后才由宿主置 true。
    fn capability(&self) -> bool {
        false
    }
}

/// 一个变量的整组快照(SAVE 预约 / LOAD 写回的传输形态)。
///
/// 形态证据(REA `0x44d5dd` 尺寸式 + 官方产物):块内容 = 变量**当前全部
/// 元素**——标量槽 `dims=[]`(save50001 DNO=421),数组槽整组(seld.sd
/// Int[2001]);语料 `SET=@X`(标量)/`SET=@X()`(整组)两形态同型。
#[derive(Clone, Debug, PartialEq)]
pub struct VarSnapshot {
    /// 元素类型(与声明一致;写容器 `ty u32` 1/2/3)。
    pub ty: ElemType,
    /// 各维边界(标量为空)。
    pub dims: Vec<u32>,
    /// 行主序元素,长度 = 维数积(标量 = 1)。
    pub data: Vec<Value>,
}

/// LOAD 的一条恢复项。
///
/// `var = None` ⇒ 写调用方(VM)的 `LET` 目标(块类型 0);
/// `var = Some` ⇒ 按**块内 var_id** 直接写回(块类型 2 的子块;LOAD 处理体
/// `0x447460..0x4474de` 不读 `LET`/`G_*` 在场位,子块无条件按 id 恢复)。
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedVar {
    pub var: Option<VarRef>,
    pub snap: VarSnapshot,
}

/// `LOAD[FILE DNO]` 解出的一块恢复数据。
#[derive(Clone, Debug, PartialEq, Default)]
pub struct LoadedBlock {
    pub vars: Vec<LoadedVar>,
}

/// `REGINFO` 的宿主能力(Windows 注册表读取;`reg/reginfo.html`)。
///
/// 官方处理体 `0x44bd30` 的行为(REA 2026-11-10):
/// - `KEY` 按 `/`→`\` 归一后匹配 `HKEY_*\` 前缀,未匹配 = 直接返回 0;
/// - `RegOpenKeyExA(KEY_ALL_ACCESS)` + `RegQueryValueExA`(缓冲区 1024);
/// - **失败**:按目标变量类型写 0 / 0.0 / 空串;
/// - **成功**:仅当目标变量是字符串时把值按 C 字符串写入;INT/FLT 目标
///   **保持原值**(官方处理体成功分支只判 `type==3`;手册例 1 的 DWORD→@A
///   与处理体不一致,按处理体对齐并留档)。
///
/// 未安装宿主 = 注册表不可用 ⇒ 走官方失败路径(写 0/0.0/空串)。
pub trait RegistryHost {
    /// 读取 `hive`(如 `HKEY_CURRENT_USER`)+ `subkey` + `name` 的值。
    /// `name = None` = 默认值。键/值不存在或读取失败返回 `None`。
    /// 子键/值名按官方 A 版 API 的原始字节传入(CP932/ANSI,不转 UTF-8)。
    fn read_value(
        &mut self,
        hive: &str,
        subkey: &[u8],
        name: Option<&[u8]>,
    ) -> Option<RegistryValue>;
}

/// [`RegistryHost::read_value`] 观察到的值形态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryValue {
    /// `REG_SZ` / `REG_EXPAND_SZ`:已去掉结尾 NUL 的字节串。
    String(Vec<u8>),
    /// `REG_DWORD`:官方把 4 字节写进同一缓冲区;只有字符串目标会消费
    /// 其原始字节(遇 NUL 截断),INT/FLT 目标按处理体保持原值。
    Dword(u32),
}

/// 存档域同步宿主(与 [`GraphicsHost::query`] 同模式)。
///
/// 为什么同步:`SAVE` 的预约在**命令时刻序列化当前值**(REA `0x44d73d`:
/// 写 btype/strict/var/clen/ulen + `0x44dc1d` 取值 + `0x48c4a4` 压缩,
/// `FILE` 只写文件头与偏移表),`LOAD` 的写回在命令时刻落地——异步事件流
/// 两者都拿不到正确时序。未安装宿主时,SAVE/LOAD/SAVEEND 保持纯域事件
/// (既有行为,600 帧普查逐位不变)。
///
/// `FILEACT`/`FILEINFO`/`SAVEINFO` 也走 [`SaveHost::apply_event`](Self::apply_event),
/// 由 `Vm::emit` 在**命令时刻**同步调用:官方 `FILEACT` 处理体就地删除/复制;
/// 若推迟到帧末 drain,存档脚本「先删旧槽、再 `SAVE[FILE]` 刷盘」会让删除
/// 落在写盘之后,刚写出的存档被删。
pub trait SaveHost {
    /// 同步应用一条事件(仅 `Domain::Save | Domain::File` 的 DomainCall;
    /// `Vm::emit` 在命令时刻调用,调用方不得再把 drain 出的同一事件喂入;
    /// SAVE/LOAD/SAVEEND 的语义走下面的专用方法,宿主不得重复消费)。
    fn apply_event(&mut self, ev: &VmEvent);

    /// `SAVE[DNO=n SET=@x]` 预约一块(块类型 0;**当前值在本次调用内快照**)。
    fn reserve(&mut self, dno: u32, var: VarRef, snap: &VarSnapshot) -> Result<(), Diag>;

    /// `SAVE[DNO=n G_<族><组>=1]` 预约一块(块类型 2):`vars` =
    /// (type, group) 匹配的全局变量逐个 `(var_id, 快照)`,顺序 = 工程变量
    /// 表序(REA `0x44ca8a..0x44cc57` 枚举 `[0x801724]` 记录)。
    fn reserve_group(
        &mut self,
        dno: u32,
        ty: ElemType,
        group: u8,
        vars: &[(u16, VarSnapshot)],
    ) -> Result<(), Diag>;

    /// `SAVE[FILE="x"]` 刷盘(写文件头 + 偏移表 + 全部预约块)。
    fn flush(&mut self, file: &str) -> Result<(), Diag>;

    /// 当前写盘布局允许的 `SAVE/LOAD` DNO 上限。
    ///
    /// 现代块表按 0.495 手册 `1..=1024`;旧式记录容器(0.263)没有偏移表,
    /// 官方存档界面实际使用 1301..1307 / 2010 号元数据块,宿主返回更高
    /// 上限。缺省保持 1024,未知布局不放宽。
    fn dno_limit(&self) -> u32 {
        1024
    }

    /// `SAVEEND[]` 丢弃全部未刷盘预约。
    fn save_end(&mut self);

    /// `LOAD[FILE DNO=n]` 读一块恢复数据(容器解析归宿主;写回归 VM)。
    fn load_block(&mut self, file: &str, dno: u32) -> Result<LoadedBlock, Diag>;

    /// `LOAD[FILE DNO=1024]`:读取官方 500 槽内存打包块
    /// (v555 `0x4447c8` → `FUN_004453f4`)。该分支不写 `LET`。
    fn load_mem_pack(&mut self, file: &str) -> Result<(), Diag> {
        let _ = file;
        Err(crate::diag::cmd_unimplemented(
            "LOAD",
            "宿主未实现 LOAD[FILE DNO=1024] 内存打包槽",
        ))
    }

    /// `SAVE[MEM=n]`:把当前预约表按与 `SAVE[FILE]` 相同的 YSSD 容器
    /// 序列化到内存槽(v555 `0x44b874` MEM 分支;槽号是脚本表达式)。
    fn save_mem(&mut self, slot: u32) -> Result<(), Diag> {
        let _ = slot;
        Err(crate::diag::cmd_unimplemented(
            "SAVE",
            "宿主未实现 SAVE[MEM] 内存存档槽",
        ))
    }

    /// `SAVE[MEM=99999]`:把 0..499 号内存槽打包成官方 `DAT_0086a03c`
    /// 形态(555 `0x44b874` 的独立分支 → `FUN_0044d7a8`)。
    ///
    /// 脚本可见语义只有「成功返回」;打包字节由宿主保留为下一次
    /// `SAVE[FILE]` 的 DNO=1024 块体(官方 `FUN_0044d7a8`),`LOAD[FILE
    /// DNO=1024]` 再按同一形态读回。
    fn pack_mem(&mut self) -> Result<(), Diag> {
        Err(crate::diag::cmd_unimplemented(
            "SAVE",
            "宿主未实现 SAVE[MEM=99999] 内存槽打包",
        ))
    }

    /// `LOAD[MEM=n DNO=k]`:从内存槽读一块(v555 `0x4447c8` MEM 分支)。
    fn load_block_mem(&mut self, slot: u32, dno: u32) -> Result<LoadedBlock, Diag> {
        let _ = (slot, dno);
        Err(crate::diag::cmd_unimplemented(
            "LOAD",
            "宿主未实现 LOAD[MEM] 内存存档槽",
        ))
    }

    /// `LOAD[MEM=n DNO=k ID=图层]`:从内存槽读图像块。
    fn load_image_mem(&mut self, slot: u32, dno: u32) -> Result<CapturedImage, Diag> {
        let _ = (slot, dno);
        Err(crate::diag::cmd_unimplemented(
            "LOAD",
            "宿主未实现 LOAD[MEM][ID] 图像块",
        ))
    }

    /// `SAVE[DNO=n ID=图层]` 预约一块(块类型 1):`image` 是**命令时刻**
    /// 图层表面的像素(VM 已通过 [`GraphicsHost::capture_layer`] 取出)。
    ///
    /// 证据:官方 `SAVE` 的 ID 分支在命令处理器里直接读图层表面
    /// (`0x4477c0` 读取端校验首 u32 = `0x640`),块体 = 段长表 + 两段像素。
    fn reserve_image(&mut self, dno: u32, image: &CapturedImage) -> Result<(), Diag> {
        let _ = (dno, image);
        Err(crate::diag::cmd_unimplemented(
            "SAVE",
            "宿主未实现 SAVE[ID] 图像块",
        ))
    }

    /// `LOAD[FILE DNO=n ID=图层]` 读回一块图层图像(块类型 1)。
    fn load_image(&mut self, file: &str, dno: u32) -> Result<CapturedImage, Diag> {
        let _ = (file, dno);
        Err(crate::diag::cmd_unimplemented(
            "LOAD",
            "宿主未实现 LOAD[ID] 图像块",
        ))
    }
}

/// 图层图像(SAVE[ID] / LOAD[ID] 的传输形态;行优先 RGBA8)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedImage {
    pub width: u32,
    pub height: u32,
    /// 长度 = `width * height * 4`。
    pub rgba: Vec<u8>,
}

impl CapturedImage {
    pub fn len_bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}
