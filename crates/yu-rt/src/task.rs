//! 任务调度器:单一扁平任务链 + 逻辑帧泵 + TASK 续帧标志。
//!
//! # 语义三层出处
//!
//! ①**手册**
//! - `basic/task.html`:「タスク生成の場合は、指定したラベル位置から始まる
//!   タスク(新たな制御の流れ)を生成します。タスクを生成すると、その瞬間から
//!   タスクが動作し始めます。RETURN 命令に到達すると、タスクは自動的に消滅します。
//!   ※(GOSUB でネストしている場合は別です。GOSUB のネストが無い状態で
//!   RETURN に到達すると消滅します)」——本文件的 `Finish` 判据即此。
//! - `control/task.html`:「タスクＩＤを指定しなかった場合、この命令を実行した
//!   自身のタスクが対象になります」;`Z` = 実行優先度(省略 = 1)。
//! - `control/wait.html`:`TIME`=ミリ秒 / `FRAME`=フレーム。
//!
//! ②**真实脚本**:ERIS 137 个 YSTB 中 `TASK` 10 次、`TASKEND` 2 次、
//! `WAIT` 95 次(其中 `FRAME` 81 / `TIME` 14);`GOSUB` 10,215 次 ——
//! 这说明帧调度主要由主循环 + `WAIT[FRAME=1]` 驱动(见 `es_ERIS.yst`)。
//!
//! ③**引擎取证**(REA 直接反编译 0.495 `yu-ris.exe` sha256 `4f5eefa3…`):
//! - `FUN_00404398`:逐任务取 `task+0x20` 的 pc,**取指后先自增**,再调
//!   `task+0x24` 分派表里的处理体;
//! - 处理体返回值 **0 = 继续,非 0 = 本任务本帧让出**
//!   (`0x4044de: MOV [0x801520], AL`,循环条件 `DAT_00801520 == 0`);
//! - 让出标志另有 `task+9`:`0x40442e CMP byte [ESI+9],0; JNZ next_task`;
//!   `RETURNCODE` 处理体 `0x44c451` 置 1 并返回 -1(文本行尾 = 让出点);
//! - 门控字段 `task+0x18`(帧倒计时)、`task+0x1c`(与时钟比较的期限);
//! - 任务链表为**按优先级降序的有序链表**:插入函数 `FUN_004613c0` 以
//!   `+0x28/+0x2c` 组成 64 位键做 `jl` 前插,相等时插在既有节点之后
//!   (创建序 = 同 Z 的次序);启动时 SYSTEM 任务以 `+0x28 = 0x64` 插入
//!   (`FUN_004621d0` @0x4623f4)。
//! - `TASK` 处理器置续帧标志(`DAT_00801944`):一次 vsync 内连跑逻辑帧。
//!
//! # 工程形态
//!
//! 参考 `<repo-old>/crates/yuris-vm/src/task.rs`(用户授权的算法采用):
//! 单一扁平链、链长入口快照、每逻辑帧每任务最多一步、泵到让出无预算、
//! `TASK` upsert(同 ID 重配置)。**语义结论仍以上面三层为准**;旧线里
//! 「逻辑帧与上屏解耦」「命令泵无预算」两条与手册/引擎证据一致,已采纳。

use std::collections::BTreeMap;

use yu_log::Boundary;

use crate::code;
use crate::diag;

/// 任务名上限(引擎任务 ID 是 CP932 字节串;这里保留原始字节转换后的文本)。
pub type TaskId = String;

/// 引擎任务记录的可观测投影。
///
/// 泵执行期间调度器由 `Vm::tick` 以 `mem::take` 借出,处理器**不能**直接读
/// `Scheduler`;所以每步之前把该投影同步给执行器,`TASKINFO` 读它
/// (对应引擎从任务链表取记录:REA `0x4523fc` 的 `TASKINFO`)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskView {
    pub id: TaskId,
    pub script_id: u32,
    pub pc: u32,
    /// 引擎 `task+0x14`(`E`):调度闸门的第一个字节。
    pub enabled: bool,
    /// 引擎 `task+0x15`(`A`):调度闸门的第二个字节;调度器按
    /// `A & E != 0` 步进(REA `0x4043dc..0x4043e6`)。`TASKINFO[A]` 读它。
    pub active: bool,
    pub priority: i64,
    pub finished: bool,
    pub main: bool,
}

/// 一条命令的执行结果(引擎处理体返回值语义,§3.2b)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// 返回 0:继续泵下一条。
    Continue,
    /// 返回非零:本任务本帧让出。
    Yield,
    /// 文本行尾让出(`RETURNCODE`):置 `task+9`,直到推进输入出现才恢复
    /// (REA 0x44c451 / 0x4046fc)。与 [`StepOutcome::Yield`] 的区别是恢复
    /// 条件不同(输入推进 vs `+0x18`/`+0x1c` 计时)。
    TextYield,
    /// 任务体走到基帧 RETURN:任务结束(手册 `basic/task.html`)。
    Finish,
    /// `END`:全程序退出(手册 `control/end.html`;REA 0x441334)。
    ///
    /// 官方处理体只把 `RESTART` 的低 8 位写入全局 restart 字节、把全局退出
    /// 字节置 1(0.495 `[0x80152c]` / `[0x80186c]`);主循环据此停帧泵,
    /// 宿主层再 `WM_CLOSE`。因此它**不是**「结束当前任务」,调度器收到后
    /// 必须停掉整条任务链,而不是只把执行者标 finished。
    ExitProgram {
        /// `RESTART` 低 8 位非 0(官方 `mov [restart], al` + 字节判零)。
        restart: bool,
    },
}

/// 一次全程序退出请求(官方 `END` 的内核投影)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProgramExit {
    /// 官方进程收尾时以 `CreateProcessA` 重启自身(REA 0x403e78)。
    /// 内核只暴露标志;是否重启由宿主决定。
    pub restart: bool,
}

/// 处理器产生的调度副作用(引擎:TASK/TASKEND 处理器直接写全局)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// `TASK` → 置续帧标志(§3.2b `0x450c55`:写 `0x801944`),本 vsync 内再跑一个逻辑帧。
    RequestExtraFrame,
    /// `TASK` 建任务/重配置(同 ID upsert,手册「タスクIDを指定しなかった場合…」)。
    SpawnTask(TaskSeed),
    /// `TASK[E=0/1]`:只改启用位。
    SetEnabled(TaskId, bool),
    /// `TASK[A=0/1]`:只改 A 字节(引擎 `task+0x15`;与 `E` 按位与后决定步进)。
    SetActive(TaskId, bool),
    /// `TASKEND[ID]`:按 ID 结束。目标不是当前任务时由调度器立即摘链
    /// (`0x452364` 链表摘除)并回调执行器丢弃执行位。
    FinishTask(TaskId),
}

/// 新任务种子。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskSeed {
    /// 任务 ID(脚本 `ID` 槽;缺省 = 执行者自身,见手册)。
    pub id: TaskId,
    /// 入口脚本号。
    pub script_id: u32,
    /// 入口组号。
    pub pc: u32,
    /// `E` 槽:0 = 不参与调度(默认 1;引擎 `task+0x14`)。
    pub enabled: bool,
    /// `A` 槽:0 = 不参与调度(默认 1;引擎 `task+0x15`)。
    ///
    /// 手册 `control/task.html` **无 A 页**;语义来自引擎调度器
    /// (0.495 `0x4043dc..0x4043e6`、v494 `0x4043cc..` 同型):
    /// `movsx E; movsx A; test A, E; je 跳过` —— 两个字节按位与非零才步进。
    /// `TASK` 处理体 `0x450bbf..0x450bd1` 按参数写 `task+0x15`;
    /// 构造器 `0x465630/0x465633` 默认 E=A=1。
    pub active: bool,
    /// 优先级 `Z`(手册:省略 = 1;仅生成时有效)。
    pub priority: i64,
    /// 是否主线(启动链建的系统任务,不是 `TASK` 产物)。
    pub main: bool,
}

impl TaskSeed {
    pub fn main(script_id: u32, pc: u32) -> Self {
        Self {
            id: MAIN_TASK_ID.to_string(),
            script_id,
            pc,
            enabled: true,
            // 引擎任务构造器 `0x465630/0x465633` 对新建任务同时写 E=A=1;
            // `TASK` 处理体只在参数存在时覆盖(`0x450bb1/0x450bbf`)。
            active: true,
            // 手册 `basic/task.html`:「起動時に自動的に生成されるシステムタスクは
            // デフォルトで「100」」;REA `FUN_004621d0` @0x4623f4 以 `+0x28 = 0x64`
            // 插入 SYSTEM 任务,实证同一结论。
            priority: 100,
            main: true,
        }
    }
}

/// 主线(系统)任务的脚本可见 ID。
///
/// 手册 `basic/task.html`:「起動時に生成されるタスクをシステムタスクと呼び、
/// 「SYSTEM」というIDが名づけられています」。引擎启动链 `FUN_00465384`
/// (`0x4652f0: MOV EDX, 0x807b00` = "SYSTEM")按该名字建任务,后续
/// `TASK[ID="SYSTEM" …]`/`TASKINFO[ID="SYSTEM" …]` 都按同一张名字表命中。
/// 因此内核的链内 ID 直接用 `SYSTEM`——脚本可见标识与内部标识必须是同一个,
/// 否则两套行为(任务书 E R1)。
pub const MAIN_TASK_ID: &str = "SYSTEM";

/// 任务节点(引擎任务记录字段:`+0x18` 帧倒计时 / `+0x1c` 时钟期限 /
/// `+0x20` pc / `+0x3c` 脚本号)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskNode {
    pub id: TaskId,
    pub main: bool,
    pub script_id: u32,
    pub pc: u32,
    /// `+0x18`:FRAME 型等待计数,每逻辑帧访问时递减。
    pub wait_frames: u32,
    /// `+0x1c`:TIME 型绝对期限(毫秒,注入时钟;回绕语义同 u32)。
    pub deadline_ms: Option<u32>,
    /// `+0x14`(`E`):调度闸门第一个字节。
    pub enabled: bool,
    /// `+0x15`(`A`):调度闸门第二个字节;调度器按 `A & E != 0` 步进。
    pub active: bool,
    /// `Z`:优先级(手册:省略 = 1)。
    pub priority: i64,
    /// 任务体已走完 / 已被 `TASKEND` 摘链(EXIST 立即为 0)。
    pub finished: bool,
    /// 文本等待标志(引擎 `task+9`):`RETURNCODE` 置位 ⇒ 该任务本 vsync 不再
    /// 被步进,直到推进输入(MOUSE_L/ENTER/CTRL/手柄)出现(REA `0x4046fc`)。
    pub text_rest: bool,
    /// 上次被步进的逻辑帧号(「每逻辑帧每任务最多一步」的载体)。
    pub last_frame: u64,
    /// 创建序号:同 Z 的 tie-break(引擎有序链表在等键时插在既有节点之后)。
    pub seq: u64,
    /// 累计步进次数(诊断)。
    pub steps: u64,
}

impl TaskNode {
    fn from_seed(seed: TaskSeed, seq: u64) -> Self {
        Self {
            id: seed.id,
            main: seed.main,
            script_id: seed.script_id,
            pc: seed.pc,
            wait_frames: 0,
            deadline_ms: None,
            enabled: seed.enabled,
            active: seed.active,
            priority: seed.priority,
            finished: false,
            text_rest: false,
            last_frame: 0,
            seq,
            steps: 0,
        }
    }

    /// 重配置(同 ID `TASK`):换入口、清等待、恢复运行;`steps`/`seq` 保留。
    ///
    /// 引擎 `FUN_0045070x` 对既有任务同样复用任务记录(改 pc/脚本号/重载
    /// 脚本表),再经 `FUN_0042f7bc` 摘链按新 Z 重新插入。
    fn reconfigure(&mut self, seed: TaskSeed) {
        self.script_id = seed.script_id;
        self.pc = seed.pc;
        self.wait_frames = 0;
        self.deadline_ms = None;
        self.enabled = seed.enabled;
        self.active = seed.active;
        self.priority = seed.priority;
        self.finished = false;
        self.text_rest = false;
    }
}

/// 一次 vsync 链的量化报告。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChainReport {
    /// 本链跑掉的逻辑帧数(含 TASK 续帧)。
    pub logical_frames: u32,
    pub tasks_stepped: u64,
    pub commands_pumped: u64,
    /// 执行器报错(官方错误路径未取证 → 让出 + 结束 + 记录;DIV-RT-005)。
    pub errors: Vec<String>,
    pub main_finished: bool,
    /// 本链收到 `END`(全程序退出);`Some` 时 `main_finished` 同时为真。
    pub program_exit: Option<ProgramExit>,
}

/// 一次批量泵命令的结果(见 [`TaskExecutor::step_batch`])。
#[derive(Debug)]
pub struct BatchStep {
    /// 本批实际执行并计入 `commands_pumped` 的命令数(含最后停在
    /// Yield/Finish/Err 或产生 effect 的那一条)。
    pub pumped: usize,
    /// 最后一条命令的结果(Continue 表示可继续泵,但可能因 effect/cap 停止)。
    pub outcome: Result<StepOutcome, String>,
    /// 停止时执行器仍有待处理调度副作用;调用方必须 `drain_effects`。
    /// 默认实现恒为 true(保持旧逐条 drain 语义);Vm 快速路径仅在真正
    /// 有 effect/错误/让出时置位,避免每条命令一次 `Vec` 往返。
    pub effects_pending: bool,
}

/// 命令执行器抽象。由 `Vm` 实现(分派 + 求值 + 事件发射)。
pub trait TaskExecutor {
    /// 逻辑帧开始(帧号已推进)。执行器据此重置帧内状态、发帧边界事件。
    fn begin_logical_frame(&mut self, _frame: u64) {}
    /// 逻辑帧结束(所有任务已让出/帧内命令已泵完)。architecture §3/A3:
    /// 一帧事件以 `FrameStart` 开始、`FrameEnd` 结束。
    fn end_logical_frame(&mut self, _frame: u64) {}
    /// 泵一条命令。`task.pc` 由执行器在返回前同步。
    fn step_command(&mut self, task: &mut TaskNode) -> Result<StepOutcome, String>;
    /// 批量泵同一任务的连续 `Continue` 命令,最多 `max` 条。
    ///
    /// 默认实现退回逐条 `step_command`(每批一条,恒要求 drain_effects),
    /// 保证测试/探针执行器语义不变。`Vm` 覆写为真正的紧密循环:省掉
    /// 每条命令的 `&mut dyn TaskExecutor` 派发、`exec_slot` 摘挂与
    /// `drain_effects` 空 `Vec` 往返;遇到任何非 Continue 结果、待处理
    /// effect、可恢复错误或达到 max 立即返回。
    fn step_batch(&mut self, task: &mut TaskNode, max: usize) -> BatchStep {
        let _ = max.max(1);
        let outcome = self.step_command(task);
        BatchStep {
            pumped: 1,
            outcome,
            effects_pending: true,
        }
    }
    /// 同步本步可见的任务链投影(`TASKINFO` 的数据源)。
    /// 调用方把**拥有权**交给执行器(直接接管,不再复制一遍)。
    fn sync_task_view(&mut self, _view: Vec<TaskView>) {}
    /// 取走本条命令产生的调度副作用。
    fn drain_effects(&mut self) -> Vec<Effect> {
        Vec::new()
    }
    /// 某任务被 `TASKEND[ID=…]` 摘链(非自身路径):丢弃它的执行位并落事件。
    /// 引擎 `0x452364` 只摘链;执行位回收由内核侧完成,但可观测点相同
    /// (之后 `TASKINFO EXIST` = 0、同 ID 重建从新标签开始)。
    fn task_removed(&mut self, _id: &str) {}
    /// 本逻辑帧是否出现「推进文本」输入(引擎 `0x4046fc` 的 5 个按钮:
    /// `0x5b48ac..` = MOUSE_L(1) / ENTER(13) / PAD(0x3FF) / PAD(0x3FF) /
    /// CTRL(17),任一计数器为正 ⇒ 清 `task+9` 让该任务恢复)。
    ///
    /// **只在自动模式生效**:见 [`TaskExecutor::text_auto_mode`]——
    /// 引擎 `FUN_004046fc` 先判 `[state+0x1c]`,不等于 1 就直接恢复,
    /// 按钮表只在 `== 1` 的分支里读。
    fn text_advance_requested(&self) -> bool {
        false
    }
    /// 文本输出模式是否为自动(`TEXT[OUTPUTMODE]` = 引擎文本状态 `+0x1c`)。
    ///
    /// 引擎 `FUN_004046fc`(`0x4046fc..0x404835`)对 `task+9` 的恢复判据:
    /// - `0x404711 CMP byte[state+0x1c],1`;
    /// - `0x404715 JNE 0x404828` ⇒ **手动(0)/其它值:无条件恢复**,不经任何
    ///   按钮表(目标 `0x40482d MOV byte[task+9],0`);
    /// - `== 1`(自动)才进 `0x40471b..0x4047ec` 的 SKIPBUTTON/CLICKBUTTON
    ///   计数器判定(`0x5b48ac..0x5b48bc`)。
    ///
    /// 手册 `basic/task.html` 的「一旦休憩します(約0.016秒)」即手动模式的
    /// 一帧休憩。ERIS 框架在 `es_first` 首指令 `TEXT[OUTPUTMODE=0]` 切手动、
    /// 自己用 `INPUT`/`MOUSE` 状态机做点击等待 —— 所以 `RETURNCODE` 之后
    /// 必须自动恢复;否则整条初始化链会永久停在第一条文本行上(实测:
    /// `キャラ名定義` 的 256 组定义每帧只推进一条,不点不动)。
    fn text_auto_mode(&self) -> bool {
        false
    }
    /// 文本让出释放时消费 `+0x36` 清缓冲请求(REA `0x4046fc` 手动路径
    /// `0x404828 call 0x4638e4`:请求在位 ⇒ 清空 `$_TEXT`/`$_TEXT_FLAG`)。
    /// 默认空实现;[`crate::Vm`] 覆写。
    fn consume_text_clear_request(&mut self) {}
    /// 自动模式下当前文本显示段是否已推进到末尾(`FUN_004046fc` 收尾判据
    /// `0x404818`:游标 `+0x6c` >= 标志总数 `+0x64`)。
    ///
    /// 停在 `'C'`(点击等待)时返回 false,调度器继续等推进输入;没有
    /// `'C'` 的行(如 `AUTOCLICK=0`)则无需输入即可恢复。默认 false =
    /// 维持旧行为(等输入)。[`crate::Vm`] 覆写。
    fn text_reveal_complete(&self) -> bool {
        false
    }
    /// 该任务是否在等待一条 DIALOG 回答(内核模态;DIV-RT-044)。
    fn dialog_pending(&self, _task: &str) -> bool {
        false
    }
}

/// 逻辑帧驱动器。
pub struct Scheduler {
    /// 按优先级**降序**排列的有序表(引擎 `FUN_004613c0` 的有序链表投影);
    /// 同 Z 按创建序(引擎等键插在既有节点之后)。
    nodes: Vec<TaskNode>,
    frame: u64,
    next_seq: u64,
    /// `DAT_00801944` 等价物:本 vsync 是否还要再跑一个逻辑帧。
    extra_frame: bool,
    /// 工程护栏(非引擎常量;`None` = 与引擎同构的无限泵)。
    pump_cap: Option<usize>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl Scheduler {
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            frame: 0,
            next_seq: 0,
            extra_frame: false,
            pump_cap: None,
        }
    }

    /// 仍在链上、可被调度的任务数(不含已 `finished`/被 `TASKEND` 摘链)。
    ///
    /// 商业 555 作的 `SYSTEM_START` 主任务会在启动定义链结束后自然走完,
    /// 此时 title/scenario 子任务仍在跑;宿主不能用 `main_finished` 单独
    /// 判“游戏结束”,要配合本计数。
    #[must_use]
    pub fn live_tasks(&self) -> usize {
        self.nodes
            .iter()
            .filter(|n| !n.finished && n.active && n.enabled)
            .count()
    }

    /// 工程护栏(诊断/失控对拍);引擎本身无每帧泵上限。
    pub fn with_pump_cap(mut self, cap: Option<usize>) -> Self {
        self.pump_cap = cap;
        self
    }

    /// 运行期调整泵上限(宿主 `--pump-cap`;`None` = 与引擎同构的无限泵)。
    pub fn set_pump_cap(&mut self, cap: Option<usize>) {
        self.pump_cap = cap;
    }

    pub fn spawn(&mut self, seed: TaskSeed) -> usize {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        insert_sorted(&mut self.nodes, TaskNode::from_seed(seed, seq))
    }

    /// 同 ID 重配置;不存在则新建。重配置后按新 Z 重新定位(引擎
    /// `FUN_0042f7bc` = 摘链 + `FUN_004613c0` 有序插入)。
    pub fn upsert(&mut self, seed: TaskSeed) -> usize {
        if let Some(i) = self.nodes.iter().position(|n| n.id == seed.id) {
            let mut node = self.nodes.remove(i);
            node.reconfigure(seed);
            insert_sorted(&mut self.nodes, node)
        } else {
            self.spawn(seed)
        }
    }

    /// 立即摘链(引擎 `0x452364`):节点从链中移除,`EXIST` 立即为 0。
    pub fn finish_by_id(&mut self, id: &str) -> bool {
        match self.nodes.iter().position(|n| n.id == id) {
            Some(i) => {
                self.nodes.remove(i);
                true
            }
            None => false,
        }
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> bool {
        match self.nodes.iter_mut().find(|n| n.id == id) {
            Some(n) => {
                n.enabled = enabled;
                true
            }
            None => false,
        }
    }

    /// 链视图(诊断)。已结束节点在帧尾清除,帧内可见 `finished` 标记。
    pub fn nodes(&self) -> &[TaskNode] {
        &self.nodes
    }

    pub fn node(&self, i: usize) -> Option<&TaskNode> {
        self.nodes.get(i)
    }

    /// 可变节点视图(诊断/测试钩子:注入等待、标记结束)。
    pub fn node_mut(&mut self, id: &str) -> Option<&mut TaskNode> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    /// 按 ID 查任务。已结束(`TASKEND`/`RETURN` 到基帧)的节点视为不存在:
    /// 引擎摘链后名字表已无此任务 ⇒ `TASKINFO EXIST` = 0。
    pub fn find_by_id(&self, id: &str) -> Option<&TaskNode> {
        self.nodes.iter().find(|n| n.id == id && !n.finished)
    }

    pub fn main_node(&self) -> Option<&TaskNode> {
        self.nodes.iter().find(|n| n.main && !n.finished)
    }

    pub fn frame(&self) -> u64 {
        self.frame
    }

    /// 是否有任务停在文本让出(`task+9`)。官方 `FUN_004046fc` 只对这类
    /// 任务推进文本;内核 `advance_reveal` 也只在此时跑,避免任务未让出
    /// 时提前显示。
    pub fn text_waiting(&self) -> bool {
        self.nodes.iter().any(|n| n.text_rest)
    }

    pub fn tick_frame(&mut self, exec: &mut dyn TaskExecutor, now_ms: u32) -> ChainReport {
        let mut report = ChainReport::default();
        loop {
            // 引擎 `0x40413d`:续帧标志在逻辑帧开头清零。
            self.extra_frame = false;
            self.frame = self.frame.wrapping_add(1);
            exec.begin_logical_frame(self.frame);
            self.step_frame(exec, now_ms, &mut report);
            exec.end_logical_frame(self.frame);
            report.logical_frames += 1;
            // `END`:官方主循环在下一轮看到全局退出字节即不再跑帧泵
            // (REA 0x403bfc/0x4040f8);续帧标志也不得再开新逻辑帧。
            if report.program_exit.is_some() {
                break;
            }
            if !self.extra_frame {
                break;
            }
        }
        // 主线正常走到基帧 RETURN 也算结束(节点在 retain 前还带着标记)。
        if let Some(m) = self.nodes.iter().find(|n| n.main) {
            report.main_finished |= m.finished;
        }
        if report.program_exit.is_some() {
            // 全程序退出不是「主任务单独结束」:所有任务一并终止。
            report.main_finished = true;
            for n in &mut self.nodes {
                n.finished = true;
            }
        }
        self.nodes.retain(|n| !n.finished);
        report
    }

    fn step_frame(&mut self, exec: &mut dyn TaskExecutor, now_ms: u32, report: &mut ChainReport) {
        let stamp = self.frame;
        let mut nodes = std::mem::take(&mut self.nodes);
        // 链长在入口快照(`0x40438d`):步进中新建的节点留给下一逻辑帧
        // (帧内新建收集到 `pending`,帧尾按 Z 有序合并)。
        let end = nodes.len();
        let mut ctx = PumpCtx {
            cap: self.pump_cap,
            extra: false,
            pending: Vec::new(),
            next_seq: self.next_seq,
            program_exit: None,
            view_dirty: true,
        };
        let mut visited = 0usize;
        while visited < end {
            // 链表可能因 `TASKEND[ID=…]` 摘链而缩短 ⇒ 每轮重新找"本帧未访问"的
            // 第一个节点(引擎按索引走,摘链后同样按当前链取下一个)。
            let Some(i) = nodes.iter().position(|n| n.last_frame != stamp) else {
                break;
            };
            nodes[i].last_frame = stamp;
            visited += 1;
            if !nodes[i].enabled || !nodes[i].active || nodes[i].finished {
                continue;
            }
            // 文本等待(引擎 `task+9`,`FUN_004046fc` `0x4046fc..0x404835`):
            // 先判文本输出模式 `[state+0x1c]`。
            //   0x404711 CMP byte[state+0x1c],1
            //   0x404715 JNE 0x404828        → 手动:call 0x4638e4 后清标志
            //   自动(==1):才读 CLICKBUTTON/SKIPBUTTON(`0x5b48ac..0x5b48bc`)
            // 手动模式 = 一帧休憩(手册 basic/task.html「一旦休憩します」);
            // 把它当成"等点击"会让没有输入驱动的初始化链永久停住。
            if nodes[i].text_rest {
                // 自动模式:按钮推进已在 `Vm::tick_at` 的 `advance_reveal`
                // 内消费(官方 `FUN_004046fc` 先处理按钮再布局);调度器只按
                // 官方收尾判据(`0x404818`:标志游标 >= 总数)恢复。
                // 停在 `'C'` 时游标未到末尾 ⇒ 继续等输入。
                if exec.text_auto_mode() && !exec.text_reveal_complete() {
                    continue;
                }
                nodes[i].text_rest = false;
                // 释放时消费 `+0x36` 清缓冲请求(REA `0x404828`:
                // `call 0x4638e4` —— 该例程在 `[+0x36]≠0` 时释放并清空
                // `$_TEXT`(+0x38)/`$_TEXT_FLAG`(+0x3c) 与内部读位,置
                // `[+0x37]=1`)。`RETURNCODE` 手动路径(`0x44c437`)置位。
                // 缺这一步时,ERIS 文本泵的行末 `Z` 处理(`es_Text.yst` 的
                // `es.TX.OUTPUT.Z`:读指针 `TX.POS/TASK.POS` 重置回 1)会从
                // **累积缓冲的开头**重放——画面永远叠着第一句且位置逐轮漂移。
                exec.consume_text_clear_request();
            }
            // DIALOG 挂起(模态):宿主回答前不推进该任务。状态由执行器持有
            // (`Vm::dialogs`),调度器只查询。
            if exec.dialog_pending(&nodes[i].id) {
                continue;
            }
            // FRAME 递减(先递减再判到期 ⇒ FRAME=1 当帧即醒)。
            if nodes[i].wait_frames > 0 {
                nodes[i].wait_frames -= 1;
            }
            let time_resting = match nodes[i].deadline_ms {
                Some(d) if now_ms < d => true,
                Some(_) => {
                    nodes[i].deadline_ms = None;
                    false
                }
                None => false,
            };
            if nodes[i].wait_frames > 0 || time_resting {
                continue;
            }
            let seq = nodes[i].seq;
            pump_node(exec, &mut nodes, seq, &mut ctx, report);
            report.tasks_stepped += 1;
            if ctx.program_exit.is_some() {
                break;
            }
        }
        self.next_seq = ctx.next_seq;
        let extra = ctx.extra;
        let mut pending = std::mem::take(&mut ctx.pending);
        if ctx.program_exit.is_some() {
            // 全程序退出:本帧新建但尚未入链的任务也一并终止;不能让它们
            // 在退出后继续出现在 TASKINFO/下一帧。
            for n in pending.iter_mut() {
                n.finished = true;
            }
            pending.clear();
        }
        nodes.append(&mut pending);
        sort_nodes(&mut nodes);
        self.nodes = nodes;
        self.extra_frame |= extra;
        report.program_exit = ctx.program_exit;
    }
}

/// 降序按 Z 插入;等键时插在既有节点之后(创建序)。
fn insert_sorted(nodes: &mut Vec<TaskNode>, node: TaskNode) -> usize {
    let pos = nodes
        .iter()
        .position(|n| n.priority < node.priority)
        .unwrap_or(nodes.len());
    nodes.insert(pos, node);
    pos
}

fn sort_nodes(nodes: &mut [TaskNode]) {
    nodes.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.seq.cmp(&b.seq)));
}

/// 任务链 → 处理器可见投影(帧内新建节点已在链上,引擎语义如此)。
fn view_of(nodes: &[TaskNode], pending: &[TaskNode]) -> Vec<TaskView> {
    nodes
        .iter()
        .chain(pending.iter())
        .map(|n| TaskView {
            id: n.id.clone(),
            script_id: n.script_id,
            pc: n.pc,
            enabled: n.enabled,
            active: n.active,
            priority: n.priority,
            finished: n.finished,
            main: n.main,
        })
        .collect()
}

/// 一帧泵的共享上下文(避免 `pump_node` 参数爆炸)。
struct PumpCtx {
    cap: Option<usize>,
    extra: bool,
    pending: Vec<TaskNode>,
    next_seq: u64,
    /// 本帧收到 `END` 后置位;所有泵循环据此立即收束。
    program_exit: Option<ProgramExit>,
    /// 任务链投影是否需要重新同步(帧首/链变化时置位;同一帧内无链变化的
    /// 后续任务泵入口直接复用上一份投影)。
    view_dirty: bool,
}

fn pump_node(
    exec: &mut dyn TaskExecutor,
    nodes: &mut Vec<TaskNode>,
    seq: u64,
    ctx: &mut PumpCtx,
    report: &mut ChainReport,
) {
    let cap = ctx.cap;
    let mut pumped = 0usize;
    let mut finished = false;
    // 当前节点索引缓存:一次泵里绝大多数命令不改变任务链,逐条线性扫描
    // 整个任务表是纯浪费(场景构建帧 81 万条命令 × 上百个任务)。
    let mut cur_index: Option<usize> = None;
    // 任务链投影只在链变化时同步(每条命令同步会克隆整条链,热路径不可接受);
    // 视图整份 `Vec` 交给执行器接管,同一帧无链变化的后续泵入口直接复用。
    if ctx.view_dirty {
        exec.sync_task_view(view_of(nodes, &ctx.pending));
        ctx.view_dirty = false;
    }
    loop {
        if let Some(cap) = cap {
            if pumped >= cap {
                break;
            }
        }
        // 链只在 `drain_effects` 里变化;缓存索引命中时不必重扫。
        let cur = match cur_index {
            Some(index) if nodes.get(index).is_some_and(|node| node.seq == seq) => index,
            _ => {
                let Some(index) = nodes.iter().position(|n| n.seq == seq) else {
                    break;
                };
                cur_index = Some(index);
                index
            }
        };
        let remaining = match cap {
            Some(cap) => cap.saturating_sub(pumped),
            None => usize::MAX,
        };
        let batch = exec.step_batch(&mut nodes[cur], remaining);
        let mut chain_changed = false;
        if batch.effects_pending {
            for effect in exec.drain_effects() {
                match effect {
                    Effect::RequestExtraFrame => ctx.extra = true,
                    Effect::SpawnTask(seed) => {
                        if let Some(n) = nodes.iter_mut().find(|n| n.id == seed.id) {
                            n.reconfigure(seed);
                        } else if let Some(n) = ctx.pending.iter_mut().find(|n| n.id == seed.id) {
                            n.reconfigure(seed);
                        } else {
                            let s = ctx.next_seq;
                            ctx.next_seq = ctx.next_seq.wrapping_add(1);
                            ctx.pending.push(TaskNode::from_seed(seed, s));
                        }
                        chain_changed = true;
                    }
                    Effect::SetEnabled(id, on) => {
                        // 同一次泵里刚 `TASK` 生成的任务还在 `pending`;引擎的任务
                        // 链表已包含它,所以 E 变更必须同时作用于 pending。
                        if let Some(n) = nodes.iter_mut().find(|n| n.id == id) {
                            n.enabled = on;
                        } else if let Some(n) = ctx.pending.iter_mut().find(|n| n.id == id) {
                            n.enabled = on;
                        }
                        // `TASKINFO[E]` 读的是 task_view 投影;E 变化后必须同步,
                        // 否则同一次泵里后续 TASKINFO 看到旧值。
                        chain_changed = true;
                    }
                    Effect::SetActive(id, on) => {
                        if let Some(n) = nodes.iter_mut().find(|n| n.id == id) {
                            n.active = on;
                        } else if let Some(n) = ctx.pending.iter_mut().find(|n| n.id == id) {
                            n.active = on;
                        }
                        chain_changed = true;
                    }
                    Effect::FinishTask(id) => {
                        // 引擎 `TASKEND` 处理体对非自身目标:查找 → `0x452364` 摘链
                        // → 返回 0(自身目标返回 -1,由处理器直接 Finish)。这里立即
                        // 摘链,使 `TASKINFO EXIST` 与后续 `TASK[#=…]` 都看到"不存在"。
                        if let Some(pos) = nodes.iter().position(|n| n.id == id && !n.finished) {
                            let removed = nodes.remove(pos);
                            exec.task_removed(&id);
                            if removed.seq == seq {
                                finished = true;
                            }
                        } else if let Some(pos) = ctx.pending.iter().position(|n| n.id == id) {
                            ctx.pending.remove(pos);
                            exec.task_removed(&id);
                        }
                        chain_changed = true;
                    }
                }
            }
        }
        if chain_changed {
            cur_index = None;
            // 立即同步(同一泵内后续命令可能读 `TASKINFO`),并让同帧后续
            // 任务泵入口复用这份投影。
            exec.sync_task_view(view_of(nodes, &ctx.pending));
            ctx.view_dirty = false;
        }
        if finished {
            // 与旧逐条实现一致:被副作用摘掉的那一条不计入 pumped,
            // 但同一批里它之前的 Continue 命令仍要计入。
            pumped += batch.pumped.saturating_sub(1);
            break;
        }
        // `Continue` 不写节点计数,下一轮用缓存索引继续;只有
        // Yield/Finish/Err 才需要当前节点,链变过时再按 `seq` 重定位。
        let node_now = |nodes: &[TaskNode]| {
            if chain_changed {
                nodes.iter().position(|n| n.seq == seq)
            } else {
                Some(cur)
            }
        };
        if chain_changed && nodes.iter().position(|n| n.seq == seq).is_none() {
            pumped += batch.pumped.saturating_sub(1);
            break;
        }
        match batch.outcome {
            Ok(StepOutcome::Continue) => {
                pumped += batch.pumped;
            }
            Ok(StepOutcome::Yield | StepOutcome::TextYield) => {
                let Some(cur) = node_now(nodes) else {
                    break;
                };
                pumped += batch.pumped;
                nodes[cur].steps += 1;
                if matches!(batch.outcome, Ok(StepOutcome::TextYield)) {
                    nodes[cur].text_rest = true;
                }
                break;
            }
            Ok(StepOutcome::Finish) => {
                let Some(cur) = node_now(nodes) else {
                    break;
                };
                pumped += batch.pumped;
                nodes[cur].finished = true;
                nodes[cur].steps += 1;
                // 自然结束也是链变化:同逻辑帧内后续任务的泵入口必须看到
                // `finished=true`(旧实现每泵入口同步一次)。
                ctx.view_dirty = true;
                break;
            }
            Ok(StepOutcome::ExitProgram { restart }) => {
                let Some(cur) = node_now(nodes) else {
                    break;
                };
                // 官方 END 不结束单个任务,而是置全程序退出字节并让主循环
                // 停泵(REA 0x441334 / 0x403bfc)。执行者这一步的 TaskFinish
                // 事件已由 Vm::step_command 落;这里立即收束整条链。
                pumped += batch.pumped;
                nodes[cur].finished = true;
                nodes[cur].steps += 1;
                ctx.program_exit = Some(ProgramExit { restart });
                ctx.view_dirty = true;
                break;
            }
            Err(e) => {
                let Some(cur) = node_now(nodes) else {
                    break;
                };
                // 官方错误路径未取证 → 让出 + 结束 + 记录(DIV-RT-005)。
                let (id, script_id, pc, main) = (
                    nodes[cur].id.clone(),
                    nodes[cur].script_id,
                    nodes[cur].pc,
                    nodes[cur].main,
                );
                report
                    .errors
                    .push(format!("task {id} s{script_id} pc{pc}: {e}"));
                if main {
                    report.main_finished = true;
                }
                pumped += batch.pumped;
                nodes[cur].finished = true;
                nodes[cur].steps += 1;
                ctx.view_dirty = true;
                break;
            }
        }
    }
    if finished {
        if let Some(cur) = nodes.iter().position(|n| n.seq == seq) {
            nodes[cur].finished = true;
        }
    }
    report.commands_pumped += pumped as u64;
}

/// 便捷:构造任务 ID 的固定顺序表(诊断用)。
pub fn task_ids(nodes: &[TaskNode]) -> BTreeMap<&str, (u32, u32)> {
    nodes
        .iter()
        .map(|n| (n.id.as_str(), (n.script_id, n.pc)))
        .collect()
}

/// 任务相关诊断(嵌套上限等)。手册:`IF` 64 层、`LOOP` 64 层、`GOSUB` 64 层。
pub fn nesting_error(what: &str, depth: usize, limit: usize) -> yu_log::Diag {
    diag::fatal(
        code::rt::NESTING,
        Boundary::Script,
        format!("{what} 嵌套超过上限:当前 {depth},引擎上限 {limit}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};

    struct MockExec {
        scripts: HashMap<String, VecDeque<StepOutcome>>,
        effects_on_first: HashMap<String, Vec<Effect>>,
        first_seen: HashMap<String, usize>,
        calls: Vec<String>,
        /// 当前同步过来的任务链投影(`TASKINFO` 的数据源)。
        view: Vec<TaskView>,
        /// 每次 `step_command` 时看到的“未结束任务 ID”清单(C-01 回归用)。
        unfinished_at_call: Vec<(String, Vec<String>)>,
        /// 首次执行该任务时返回错误(Err 路径回归用)。
        fail_once: HashMap<String, String>,
    }

    impl MockExec {
        fn new() -> Self {
            Self {
                scripts: HashMap::new(),
                effects_on_first: HashMap::new(),
                first_seen: HashMap::new(),
                calls: Vec::new(),
                view: Vec::new(),
                unfinished_at_call: Vec::new(),
                fail_once: HashMap::new(),
            }
        }
        fn script(mut self, id: &str, outs: Vec<StepOutcome>) -> Self {
            self.scripts.insert(id.to_string(), outs.into());
            self
        }
        fn effects(mut self, id: &str, e: Vec<Effect>) -> Self {
            self.effects_on_first.insert(id.to_string(), e);
            self
        }
        fn fail_once(mut self, id: &str, msg: &str) -> Self {
            self.fail_once.insert(id.to_string(), msg.to_string());
            self
        }
        fn count(&self, id: &str) -> usize {
            self.calls.iter().filter(|c| c.as_str() == id).count()
        }
    }

    impl TaskExecutor for MockExec {
        fn step_command(&mut self, task: &mut TaskNode) -> Result<StepOutcome, String> {
            self.calls.push(task.id.clone());
            let unfinished = self
                .view
                .iter()
                .filter(|v| !v.finished)
                .map(|v| v.id.clone())
                .collect();
            self.unfinished_at_call
                .push((task.id.clone(), unfinished));
            task.pc += 1;
            if let Some(msg) = self.fail_once.remove(&task.id) {
                return Err(msg);
            }
            Ok(self
                .scripts
                .get_mut(&task.id)
                .and_then(|q| q.pop_front())
                .unwrap_or(StepOutcome::Yield))
        }
        fn sync_task_view(&mut self, view: Vec<TaskView>) {
            self.view = view;
        }
        fn drain_effects(&mut self) -> Vec<Effect> {
            let Some(id) = self.calls.last().cloned() else {
                return Vec::new();
            };
            let n = self.first_seen.entry(id.clone()).or_insert(0);
            *n += 1;
            if *n == 1 {
                self.effects_on_first.remove(&id).unwrap_or_default()
            } else {
                Vec::new()
            }
        }
        fn task_removed(&mut self, _id: &str) {}
    }

    fn seed(id: &str) -> TaskSeed {
        TaskSeed {
            id: id.to_string(),
            script_id: 0,
            pc: 0,
            enabled: true,
            active: true,
            priority: 1,
            main: false,
        }
    }

    fn seed_z(id: &str, priority: i64) -> TaskSeed {
        TaskSeed {
            priority,
            ..seed(id)
        }
    }

    #[test]
    fn frame_wait_decrements_then_wakes() {
        let mut s = Scheduler::new();
        s.spawn(seed("a"));
        s.node_mut("a").unwrap().wait_frames = 2;
        let mut exec = MockExec::new().script("a", vec![StepOutcome::Yield]);
        s.tick_frame(&mut exec, 0);
        assert_eq!(exec.count("a"), 0, "FRAME=2 第一帧休眠");
        s.tick_frame(&mut exec, 0);
        assert_eq!(exec.count("a"), 1, "第二帧醒");
    }

    #[test]
    fn time_deadline_gates_until_due() {
        let mut s = Scheduler::new();
        s.spawn(seed("a"));
        s.node_mut("a").unwrap().deadline_ms = Some(100);
        let mut exec = MockExec::new().script("a", vec![StepOutcome::Yield]);
        s.tick_frame(&mut exec, 99);
        assert_eq!(exec.count("a"), 0);
        s.tick_frame(&mut exec, 100);
        assert_eq!(exec.count("a"), 1);
    }

    #[test]
    fn task_extends_chain_and_new_task_runs_next_logical_frame() {
        let mut s = Scheduler::new();
        s.spawn(seed("a"));
        let mut exec = MockExec::new()
            .script("a", vec![StepOutcome::Yield])
            .effects(
                "a",
                vec![Effect::RequestExtraFrame, Effect::SpawnTask(seed("b"))],
            );
        let r = s.tick_frame(&mut exec, 0);
        assert_eq!(r.logical_frames, 2);
        assert_eq!(exec.count("b"), 1);
    }

    #[test]
    fn one_step_per_logical_frame() {
        let mut s = Scheduler::new();
        s.spawn(seed("a"));
        let mut exec = MockExec::new().script("a", vec![StepOutcome::Yield]);
        s.tick_frame(&mut exec, 0);
        s.tick_frame(&mut exec, 0);
        assert_eq!(exec.count("a"), 2);
    }

    #[test]
    fn finished_and_disabled_are_skipped() {
        let mut s = Scheduler::new();
        s.spawn(seed("fin"));
        s.node_mut("fin").unwrap().finished = true;
        s.spawn(seed("dis"));
        s.node_mut("dis").unwrap().enabled = false;
        let mut exec = MockExec::new();
        s.tick_frame(&mut exec, 0);
        assert_eq!(exec.count("fin"), 0);
        assert_eq!(exec.count("dis"), 0);
    }

    #[test]
    fn taskend_effect_unlinks_by_id_immediately() {
        let mut s = Scheduler::new();
        s.spawn(seed("a"));
        s.spawn(seed("b"));
        let mut exec = MockExec::new()
            .script("a", vec![StepOutcome::Yield])
            .effects("a", vec![Effect::FinishTask("b".to_string())]);
        s.tick_frame(&mut exec, 0);
        assert!(
            s.find_by_id("b").is_none(),
            "TASKEND 后任务从链中移除(EXIST 立即为 0)"
        );
        assert_eq!(exec.count("b"), 0);
    }

    #[test]
    fn taskend_of_self_stops_the_current_pump() {
        // 回归(R2):`TASKEND[]` 之后同一帧的下一条命令不得执行。
        let mut s = Scheduler::new();
        s.spawn(seed("a"));
        let mut exec = MockExec::new()
            .script("a", vec![StepOutcome::Continue, StepOutcome::Continue])
            .effects("a", vec![Effect::FinishTask("a".to_string())]);
        s.tick_frame(&mut exec, 0);
        assert_eq!(exec.count("a"), 1, "TASKEND 后立即停止泵,不再执行下一条");
    }

    #[test]
    fn same_id_rebuild_starts_at_new_entry_after_taskend() {
        let mut s = Scheduler::new();
        s.spawn(seed("a"));
        s.node_mut("a").unwrap().pc = 99;
        let mut exec = MockExec::new()
            .script("a", vec![StepOutcome::Yield])
            .effects("a", vec![Effect::FinishTask("a".to_string())]);
        s.tick_frame(&mut exec, 0);
        assert!(s.find_by_id("a").is_none());
        let mut again = seed("a");
        again.pc = 7;
        s.spawn(again);
        assert_eq!(s.find_by_id("a").unwrap().pc, 7, "重建不复用旧 pc");
    }

    #[test]
    fn upsert_reconfigures_in_place() {
        let mut s = Scheduler::new();
        s.spawn(seed("a"));
        {
            let n = s.node_mut("a").unwrap();
            n.wait_frames = 5;
            n.finished = true;
        }
        let mut again = seed("a");
        again.pc = 42;
        s.upsert(again);
        let n = s.find_by_id("a").unwrap();
        assert_eq!(n.pc, 42);
        assert_eq!(n.wait_frames, 0);
        assert!(!n.finished);
    }

    #[test]
    fn higher_priority_runs_first_and_equal_priority_keeps_creation_order() {
        // 手册 `basic/task.html`:「優先度の高い順から実行されます」;
        // 引擎 `FUN_004613c0` 以 +0x28 降序有序插入,等键插在既有节点之后。
        let mut s = Scheduler::new();
        s.spawn(seed_z("low", 1));
        s.spawn(seed_z("high", 300));
        s.spawn(seed_z("mid_a", 100));
        s.spawn(seed_z("mid_b", 100));
        let order: Vec<&str> = s.nodes().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(order, vec!["high", "mid_a", "mid_b", "low"]);
        let mut exec = MockExec::new();
        s.tick_frame(&mut exec, 0);
        assert_eq!(
            exec.calls,
            vec!["high", "mid_a", "mid_b", "low"],
            "泵顺序 = 优先级降序"
        );
    }

    #[test]
    fn main_task_defaults_to_priority_100_and_id_system() {
        // 手册 `basic/task.html`:系统任务 ID = "SYSTEM",默认 Z = 100。
        let seed = TaskSeed::main(0, 0);
        assert_eq!(seed.id, "SYSTEM");
        assert_eq!(seed.priority, 100);
    }

    #[test]
    fn pump_without_budget() {
        let mut s = Scheduler::new();
        s.spawn(seed("a"));
        let mut v = vec![StepOutcome::Continue; 5000];
        v.push(StepOutcome::Yield);
        let mut exec = MockExec::new().script("a", v);
        let r = s.tick_frame(&mut exec, 0);
        assert_eq!(r.commands_pumped, 5001);
    }

    /// C-01 回归:同一逻辑帧内 A 自然 RETURN 后,后续任务泵入口必须看到
    /// `A.finished=true`(否则 `TASKINFO[EXIST ID=A]` 读到 1 而非 0)。
    #[test]
    fn natural_finish_is_visible_to_next_task_in_same_frame() {
        let mut s = Scheduler::new();
        s.spawn(seed_z("a", 2));
        s.spawn(seed_z("b", 1));
        let mut exec = MockExec::new()
            .script("a", vec![StepOutcome::Finish])
            .script("b", vec![StepOutcome::Yield]);
        s.tick_frame(&mut exec, 0);
        let (_, b_view) = exec
            .unfinished_at_call
            .iter()
            .find(|(id, _)| id == "b")
            .expect("b 必须在同一逻辑帧内被泵");
        assert!(
            !b_view.iter().any(|id| id == "a"),
            "A 自然 RETURN 后同帧 B 必须看到 A 已结束(TASKINFO EXIST=0),实际视图 {b_view:?}"
        );
    }

    /// C-01 回归:任务执行报错(Err 路径)同样立刻对同帧后续任务可见。
    #[test]
    fn error_finish_is_visible_to_next_task_in_same_frame() {
        let mut s = Scheduler::new();
        s.spawn(seed_z("a", 2));
        s.spawn(seed_z("b", 1));
        let mut exec = MockExec::new()
            .fail_once("a", "boom")
            .script("b", vec![StepOutcome::Yield]);
        let r = s.tick_frame(&mut exec, 0);
        assert_eq!(r.errors.len(), 1, "错误必须记录");
        let (_, b_view) = exec
            .unfinished_at_call
            .iter()
            .find(|(id, _)| id == "b")
            .expect("b 必须在同一逻辑帧内被泵");
        assert!(
            !b_view.iter().any(|id| id == "a"),
            "A 报错结束后同帧 B 必须看到 A 已结束,实际视图 {b_view:?}"
        );
    }
}
