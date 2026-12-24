//! VM Plan IR:纯 owned 数据、原始 pc 双向映射、Slow 回退口。
//!
//! Plan 只描述原始命令边界上的
//! 一条 `FastOp`;不支持的表达式/动态标签/副作用命令一律降级
//! [`FastOp::Slow`],由旧参考解释器执行,语义与事件顺序保持逐条一致。

use crate::vm::ExecState;

pub const SCHEMA_VERSION: u32 = 1;

/// VM 配置开关(宿主经 `BootConfig.plan_ir` 注入)。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmConfig {
    pub plan_ir: bool,
}

/// 脚本编译指纹:任一维变化触发重编译/站点失效。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptFingerprint {
    pub script_id: u32,
    pub script_bytes: u64,
    pub yscm_fingerprint: u64,
    pub ysv_abi_fingerprint: u64,
    pub yslb_fingerprint: u64,
    pub semantic_profile: u64,
    pub codec: u32,
    pub sjis_lead_remap: Option<u16>,
    pub data_loose: bool,
    pub translation_fingerprint: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompileContext {
    pub schema: u32,
    pub fingerprint: ScriptFingerprint,
    pub record_debug: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct IrTarget {
    pub script_id: u32,
    pub pc: u32,
}

/// 变量槽引用(只保留运行时槽号与空间前缀;名字不参与执行/指纹)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VarSlotRef {
    pub slot: u32,
    /// `VarSpace::prefix()`(0x40 `@` / 0x24 `$` / 旧式前缀等)。
    pub space: u8,
}

impl VarSlotRef {
    pub fn var_ref(&self) -> crate::value::VarRef {
        crate::value::VarRef::new(
            crate::value::VarSpace::from_prefix(self.space),
            self.slot as u16,
        )
    }
}

/// 编译后的数组下标表达式(保留原始二元 opcode;只含语义确定的简单形态)。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum IndexPlan {
    Const(i64),
    Var(VarSlotRef),
    /// `var <op> const`,op ∈ + - * & | ^。
    VarOpConst {
        var: VarSlotRef,
        op: u8,
        value: i64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct LValueRef {
    pub var: VarSlotRef,
    pub indices: Vec<IndexPlan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignOp {
    Set,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    And,
    Or,
    Xor,
}

impl AssignOp {
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => AssignOp::Set,
            1 => AssignOp::Add,
            2 => AssignOp::Sub,
            3 => AssignOp::Mul,
            4 => AssignOp::Div,
            5 => AssignOp::Mod,
            6 => AssignOp::And,
            7 => AssignOp::Or,
            8 => AssignOp::Xor,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExprOp {
    PushInt(i64),
    PushFloat(f64),
    PushStr(Vec<u8>),
    LoadVar(VarSlotRef),
    /// `0x56/0x76`:压入变量引用(供 `ArrayLoad` 消费)。
    PushRef(VarSlotRef),
    /// `0x29`:取最近引用及其后下标值,按数组读出一个值。
    ArrayLoad,
    Neg,
    Not,
    /// `0x69` 字符串/数值转整数(`Value::cast_to_int`)。
    ToInt,
    /// `0x73` 数值转字符串(`Value::cast_to_str`)。
    ToStr,
    /// `LOOP` 整数参数收口(`Value::to_int_param`;仅 simple 表达式追加)。
    ToIntParam,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    BitAnd,
    BitOr,
    BitXor,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    LogAnd,
    LogOr,
    Fallback { reason: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExprProgram {
    pub ops: Box<[ExprOp]>,
    pub supported: bool,
    /// 官方整数路径(`Vm::eval_window_int`:float 常量向零截断、算术走 i64)。
    pub int_flavor: bool,
}

impl ExprProgram {
    pub fn fallback(reason: impl Into<String>) -> Self {
        Self {
            ops: vec![ExprOp::Fallback {
                reason: reason.into(),
            }]
            .into_boxed_slice(),
            supported: false,
            int_flavor: false,
        }
    }
    pub fn is_fast(&self) -> bool {
        self.supported
    }
    pub fn with_int_flavor(mut self) -> Self {
        self.int_flavor = true;
        self
    }
}

/// `GOSUB`/`RETURN` 的参数项(目标编号、参数类型码 0=Raw/1=Int/2=Float/3=Str)。
#[derive(Clone, Debug, PartialEq)]
pub struct PlanArg {
    pub index: u8,
    pub ty: u8,
    pub expr: ExprProgram,
    /// v555 引用槽实参(`GOSUB #f $array[i]`):按 lvalue 求下标后判
    /// 字符串数组/legacy → 槽号 id;否则回落到 `expr`。
    pub ref_slot: Option<LValueRef>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ArgsPlan {
    pub args: Vec<PlanArg>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RetPlan {
    pub count: u8,
    pub args: Vec<PlanArg>,
}

/// `END[RESTART]` 的一个参数窗口计划(按原顺序求值;kind 0 决定 restart)。
#[derive(Clone, Debug, PartialEq)]
pub struct EndArgPlan {
    pub restart_kind: bool,
    pub expr: ExprProgram,
}

/// `WAIT[FRAME|TIME]` 的一个参数窗口计划。
#[derive(Clone, Debug, PartialEq)]
pub struct WaitArgPlan {
    pub kind: u8,
    pub expr: ExprProgram,
}

/// `*INFO` 查询命令的一个参数窗口计划。
#[derive(Clone, Debug, PartialEq)]
pub enum InfoArgPlan {
    /// `LET` 目标左值(按原顺序求值;结果只写回,不参与提问参数)。
    Let(LValueRef),
    /// 提问参数:窗口求值失败时省略该参数(与 `op_info` 一致)。
    Value { slot: u8, expr: ExprProgram },
}

/// `VARACT` 的一个窗口计划(按原顺序求值:0=SET,1=LET,其它=旗标)。
#[derive(Clone, Debug, PartialEq)]
pub enum VaractArgPlan {
    Set(LValueRef),
    Let(LValueRef),
    Flag { slot: u8, expr: ExprProgram },
}

/// `VARINFO` 的一个窗口计划(按原顺序求值:0=SET,1=LET,其它=旗标)。
#[derive(Clone, Debug, PartialEq)]
pub enum VarinfoArgPlan {
    Set(LValueRef),
    Let(LValueRef),
    Flag { slot: u8, expr: ExprProgram },
}

/// 通用 Graphics/Window 域命令的一个参数窗口计划。
///
/// 对应参考 `dispatch` 的 `eval_arg_windows` 非引用槽形态:按槽号求值 +
/// 复合赋值增量(`comp`)提出;窗口求值失败时省略该参数(与旧路径一致)。
#[derive(Clone, Debug, PartialEq)]
pub struct DomainArgPlan {
    pub slot: u8,
    pub comp: u16,
    pub expr: ExprProgram,
}

/// 常量有限循环的紧致执行体条目(只收 `LET ... = ...` 的 Set 形态)。
#[derive(Clone, Debug, PartialEq)]
pub enum TightOp {
    LetScalarInt {
        dst: VarSlotRef,
        rhs: ExprProgram,
        opcode: u8,
    },
    LetArrayIntValue {
        dst: VarSlotRef,
        indices: Vec<IndexPlan>,
        rhs: ExprProgram,
        opcode: u8,
    },
    LetArrayStrConst {
        dst: VarSlotRef,
        indices: Vec<IndexPlan>,
        bytes: Vec<u8>,
        opcode: u8,
    },
    LetArrayCopy {
        dst: VarSlotRef,
        indices: Vec<IndexPlan>,
        rhs: ExprProgram,
        opcode: u8,
    },
}

impl TightOp {
    pub fn opcode(&self) -> u8 {
        match self {
            TightOp::LetScalarInt { opcode, .. }
            | TightOp::LetArrayIntValue { opcode, .. }
            | TightOp::LetArrayStrConst { opcode, .. }
            | TightOp::LetArrayCopy { opcode, .. } => *opcode,
        }
    }
}

/// 可整体执行的有限循环(循环头位于 `pc`,匹配 `LOOPEND` 位于 `end_pc`)。
///
/// 限额可以是编译期常量(包括大迭代循环,预算允许时走批量/紧致路径),
/// 也可以是纯整数表达式(运行时求值一次后按同一紧致路径执行)。
#[derive(Clone, Debug, PartialEq)]
pub enum TightLoopLimit {
    Const(i64),
    Expr(ExprProgram),
}

#[derive(Clone, Debug, PartialEq)]
pub struct TightLoop {
    pub pc: u32,
    pub end_pc: u32,
    pub limit: TightLoopLimit,
    pub body: Vec<TightOp>,
}

impl TightLoop {
    /// 原逐命令口径下的逻辑命令数:循环头 1 + 每轮(循环体 + LOOPEND)。
    pub fn command_count(&self, iterations: i64) -> usize {
        1usize.saturating_add(
            (iterations.max(0) as usize).saturating_mul(self.body.len().saturating_add(1)),
        )
    }
}

/// 可整体执行的简单 `IF ... [ELSE ...] IFEND`(条件为纯整数值、体仅 LET)。
///
/// `else_pc != 0` 表示带纯 `ELSE` 分支:IF 体末尾必须是 `IFBLEND`,
/// `else_pc` 处是 `ELSE` 命令,后接 else 体直到 `IFEND`。
#[derive(Clone, Debug, PartialEq)]
pub struct TightIf {
    pub pc: u32,
    pub ifend_pc: u32,
    pub else_pc: u32,
    pub cond: ExprProgram,
    pub body: Vec<TightOp>,
    pub else_body: Vec<TightOp>,
}

/// `CG[ID,LINT]` 专用形态参数计划(ID 在前、LINT 在后;失败回落通用域命令)。
#[derive(Clone, Debug, PartialEq)]
pub struct CgLintPlan {
    pub args: [DomainArgPlan; 2],
}

/// 小循环块:循环体只含非控制/非让出 FastOp,按迭代顺序整段执行。
#[derive(Clone, Debug, PartialEq)]
pub struct BlockLoop {
    pub pc: u32,
    pub end_pc: u32,
    pub limit: TightLoopLimit,
    /// `[body_start, body_end)`(原始 pc,连续区间)。
    pub body_start: u32,
    pub body_end: u32,
}

impl BlockLoop {
    pub fn command_count(&self, iterations: i64) -> usize {
        let body_len = self.body_end.saturating_sub(self.body_start) as usize;
        1usize.saturating_add(
            (iterations.max(0) as usize).saturating_mul(body_len.saturating_add(1)),
        )
    }
}

/// 简单 IF 分支块:条件纯整数、分支体只含非控制/非让出 FastOp。
#[derive(Clone, Debug, PartialEq)]
pub struct BlockIf {
    pub pc: u32,
    pub ifend_pc: u32,
    pub else_pc: u32,
    pub cond: ExprProgram,
    pub body_start: u32,
    pub body_end: u32,
    pub else_start: u32,
    pub else_end: u32,
}

/// 通用左值计划(装箱存放,避免撑大 `FastOp` 枚举)。
#[derive(Clone, Debug, PartialEq)]
pub struct LetComplexPlan {
    pub lvalue: Box<[ExprOp]>,
    pub op: AssignOp,
    pub rhs: ExprProgram,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InfoOpPlan {
    pub name: String,
    pub params: std::rc::Rc<[String]>,
    pub args: Vec<InfoArgPlan>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VaractOpPlan {
    pub plan: Box<crate::vm::VaractPlan>,
    pub args: Box<[VaractArgPlan]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VarinfoOpPlan {
    pub names: std::rc::Rc<[String]>,
    pub args: Box<[VarinfoArgPlan]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DomainCallPlan {
    pub domain: crate::event::Domain,
    pub name: String,
    pub args: Box<[DomainArgPlan]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeclareScalarPlan {
    pub dst: VarSlotRef,
    /// 1=INT 2=FLT 3=STR(`ElemType` 线码)。
    pub ty: u8,
    pub init: Option<ExprProgram>,
    /// v555 引用槽初始化(`INT @p = $array[i]`):按 lvalue 求下标后
    /// 判断字符串数组→槽号 id,否则回落到 `init` 表达式。
    pub init_slotref: Option<Box<LValueRef>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GosubOpPlan {
    pub target: IrTarget,
    pub args: ArgsPlan,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GosubDynamicOpPlan {
    pub label: ExprProgram,
    pub args: ArgsPlan,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReturnOpPlan {
    pub values: RetPlan,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GoDynamicOpPlan {
    pub label: ExprProgram,
}

/// FastOp:每条原始命令一个 IR op(除纯控制流跳转外不融合)。
///
/// 热路径常驻的 LET/IF/LOOP 保持内联紧凑布局;冷门/大载荷命令统一装箱,
/// 缩小整张 ops 流的内存占用与取指缓存压力。
#[derive(Clone, Debug, PartialEq)]
pub enum FastOp {
    LetScalar {
        pc: u32,
        dst: VarSlotRef,
        op: AssignOp,
        rhs: ExprProgram,
    },
    LetArray {
        pc: u32,
        dst: Box<LValueRef>,
        op: AssignOp,
        rhs: ExprProgram,
    },
    /// 通用左值窗口(预编译栈程序,执行后取首 Ref 为基址、其余为下标)。
    LetComplex {
        pc: u32,
        plan: Box<LetComplexPlan>,
    },
    If {
        pc: u32,
        cond: ExprProgram,
        else_pc: u32,
        end_pc: u32,
    },
    Else {
        pc: u32,
        /// `None` = 无条件 else 体(0 窗口形态)。
        cond: Option<ExprProgram>,
        next_pc: u32,
        end_pc: u32,
    },
    IfEnd {
        pc: u32,
    },
    /// `IFBLEND`:跳到当前 IF 块出口(`if_stack.last().end_pc`,运行时动态取顶)。
    IfBlend {
        pc: u32,
    },
    /// `WORD`:文本段(载荷已由 `fill_cmd` 完成站点级重写;运行时翻译按
    /// `(script_id, pc)` 查表,语义与参考 `op_word` 共用同一 helper)。
    Word {
        pc: u32,
        payload: Box<[u8]>,
    },
    /// `RETURNCODE`:行尾改行标记(窗口首记录的 line/voice 已编译期解码)。
    ReturnCode {
        pc: u32,
        line_id: u32,
        packed_line: u32,
        next_voice: u32,
    },
    /// `LOOPBREAK` / `LOOPCONTINUE`(LV 缺省 = 1;有表达式时按 int 语义)。
    LoopJump {
        pc: u32,
        level: Option<ExprProgram>,
        cont: bool,
    },
    /// `END[RESTART]`:所有非空窗口先按序求值,kind 0 写 restart,退出程序。
    End {
        pc: u32,
        args: Box<[EndArgPlan]>,
    },
    /// `WAIT[FRAME|TIME]`:参数先按序求值,再设置任务等待并让出。
    Wait {
        pc: u32,
        args: Box<[WaitArgPlan]>,
    },
    /// `CGINFO/FONTINFO/WINDOWINFO/YMVINFO`:参数窗口已预编译,运行时直接
    /// 查询图形宿主并写回 `LET`。
    Info {
        pc: u32,
        plan: Box<InfoOpPlan>,
    },
    /// `VARACT`:窗口预编译为左值/表达式计划,运行时求值后走共享
    /// `varact_apply` 语义体。
    Varact {
        pc: u32,
        plan: Box<VaractOpPlan>,
    },
    /// `VARINFO`:窗口预编译为左值/表达式计划,运行时求值后走共享
    /// `varinfo_apply` 语义体。
    Varinfo {
        pc: u32,
        plan: Box<VarinfoOpPlan>,
    },
    /// 通用 Graphics/Window 域命令(`CG`/`CGACT`/`CGEND`/…):参数窗口已
    /// 预编译为表达式计划,运行时直接求值并同步喂给图形宿主,不再回参考
    /// 解释器的 `dispatch`/`eval_arg_windows` 路径。
    DomainCall {
        pc: u32,
        plan: Box<DomainCallPlan>,
    },
    /// `CG[ID,LINT]` 纯整数/字符串拼接常见形态专用快路径;宿主不支持或
    /// 求值形态不符时回落等价 `DomainCall` 路径。
    CgLint {
        pc: u32,
        plan: Box<CgLintPlan>,
    },
    Loop {
        pc: u32,
        /// `None` = 无限循环(SET 缺省)。
        limit: Option<ExprProgram>,
        end_pc: u32,
    },
    LoopEnd {
        pc: u32,
        body_pc: u32,
    },
    DeclareScalar {
        pc: u32,
        plan: Box<DeclareScalarPlan>,
    },
    Gosub {
        pc: u32,
        plan: Box<GosubOpPlan>,
    },
    /// 动态标签 `GOSUB`:运行时求值标签表达式后再解析标签(顺序同参考)。
    GosubDynamic {
        pc: u32,
        plan: Box<GosubDynamicOpPlan>,
    },
    Return {
        pc: u32,
        plan: Box<ReturnOpPlan>,
    },
    Go {
        pc: u32,
        target: IrTarget,
        base_a: u8,
        base_b: u8,
        /// 空标签(= `GO #` 无操作)时为 true;此时 target 无意义。
        empty_ok: bool,
    },
    /// 动态标签 `GO`:运行时求值标签表达式(空标签 = 无操作)。
    GoDynamic {
        pc: u32,
        plan: Box<GoDynamicOpPlan>,
    },
    Noop {
        pc: u32,
    },
    /// 唯一回退口:同步 canonical state 后调用旧 handler。
    Slow {
        pc: u32,
        reason: String,
    },
}

impl FastOp {
    pub fn pc(&self) -> u32 {
        use FastOp::*;
        match self {
            LetScalar { pc, .. }
            | LetArray { pc, .. }
            | LetComplex { pc, .. }
            | If { pc, .. }
            | Else { pc, .. }
            | IfEnd { pc }
            | IfBlend { pc }
            | Word { pc, .. }
            | ReturnCode { pc, .. }
            | DomainCall { pc, .. }
            | CgLint { pc, .. }
            | LoopJump { pc, .. }
            | End { pc, .. }
            | Wait { pc, .. }
            | Info { pc, .. }
            | Varact { pc, .. }
            | Varinfo { pc, .. }
            | Loop { pc, .. }
            | LoopEnd { pc, .. }
            | DeclareScalar { pc, .. }
            | Gosub { pc, .. }
            | GosubDynamic { pc, .. }
            | Return { pc, .. }
            | Go { pc, .. }
            | GoDynamic { pc, .. }
            | Noop { pc }
            | Slow { pc, .. } => *pc,
        }
    }
    pub fn is_slow(&self) -> bool {
        matches!(self, FastOp::Slow { .. })
    }
}

/// debug/site profile side table(与 ops 分离)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DebugSite {
    pub opcode: u8,
    pub name: String,
    pub pc: u32,
    pub ir: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompiledScript {
    pub schema: u32,
    pub source_fp: ScriptFingerprint,
    pub ops: Vec<FastOp>,
    /// 与 `ops` 平行的 Slow 站点预编译命令视图(`FastOp::Slow` 才有值)。
    ///
    /// `compile_script_plan` 已经为编译每个站点填过 `Cmd`;旧实现丢掉它,
    /// 到 Slow 执行时再从 `cmd_cache` 查一次并克隆 `Rc`。现在直接保留,
    /// Slow 执行借 `&Cmd` 现用(同一 `Rc` 也登记进 `cmd_cache` 供诊断)。
    pub commands: Vec<Option<std::rc::Rc<crate::vm::Cmd>>>,
    /// 与 `ops` 平行的紧凑 opcode 表(热路径计数/采样用;避免逐 op 取大
    /// `DebugSite` 或重查命令表)。
    pub opcodes: Vec<u8>,
    pub ir_to_pc: Vec<u32>,
    pub pc_to_ir: Vec<Option<u32>>,
    pub debug: Vec<DebugSite>,
    /// 与 `ops` 平行的常量循环紧致执行计划(仅循环头槽位有值)。
    pub tight_loops: Vec<Option<Box<TightLoop>>>,
    /// 与 `ops` 平行的简单 IF 紧致执行计划(仅 IF 槽位有值)。
    pub tight_ifs: Vec<Option<Box<TightIf>>>,
    /// 与 `ops` 平行的小循环块(非控制 FastOp 循环体)。
    pub block_loops: Vec<Option<Box<BlockLoop>>>,
    /// 与 `ops` 平行的小 IF 分支块(非控制 FastOp 分支体)。
    pub block_ifs: Vec<Option<Box<BlockIf>>>,
}

impl CompiledScript {
    /// 保守 Plan:所有命令先以 `Slow` 表达(语义与旧解释器一致)。
    pub fn compile_conservative(ctx: &CompileContext, script_id: u32, pcs: &[u32]) -> Self {
        let max_pc = pcs.iter().copied().max().unwrap_or(0) as usize;
        let mut ops = Vec::with_capacity(pcs.len());
        let mut ir_to_pc = Vec::with_capacity(pcs.len());
        let mut pc_to_ir = vec![None; max_pc + 1];
        let mut opcodes = Vec::with_capacity(pcs.len());
        for (ir, &pc) in pcs.iter().enumerate() {
            ops.push(FastOp::Slow {
                pc,
                reason: "not_compiled".to_string(),
            });
            ir_to_pc.push(pc);
            opcodes.push(u8::MAX);
            if let Some(slot) = pc_to_ir.get_mut(pc as usize) {
                *slot = Some(ir as u32);
            }
        }
        Self {
            schema: SCHEMA_VERSION,
            source_fp: ScriptFingerprint {
                script_id,
                ..ctx.fingerprint.clone()
            },
            ops,
            commands: vec![None; pcs.len()],
            opcodes,
            ir_to_pc,
            pc_to_ir,
            debug: Vec::new(),
            tight_loops: vec![None; pcs.len()],
            tight_ifs: vec![None; pcs.len()],
            block_loops: vec![None; pcs.len()],
            block_ifs: vec![None; pcs.len()],
        }
    }

    pub fn ir_for_pc(&self, pc: u32) -> Option<u32> {
        self.pc_to_ir.get(pc as usize).copied().flatten()
    }
    pub fn pc_for_ir(&self, ir: u32) -> Option<u32> {
        self.ir_to_pc.get(ir as usize).copied()
    }
    pub fn matches_context(&self, fp: &ScriptFingerprint) -> bool {
        self.schema == SCHEMA_VERSION && &self.source_fp == fp
    }
}

/// FastOp 解释只在原命令边界停。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanStep {
    Continue,
    Yield,
    Finish,
    Exit,
    Error,
}

/// 最小 Plan 解释循环:进入命令前 `st.pc = P + 1`(同旧 `step_one`);
/// 回调失败恢复 `st.pc = P`(无部分写入)。
pub fn run_plan(
    script: &CompiledScript,
    st: &mut ExecState,
    mut slow: impl FnMut(&mut ExecState, u32) -> Result<PlanStep, String>,
) -> Result<PlanStep, String> {
    let Some(mut ir) = script.ir_for_pc(st.pc) else {
        return Ok(PlanStep::Continue);
    };
    loop {
        let Some(op) = script.ops.get(ir as usize) else {
            return Ok(PlanStep::Finish);
        };
        let pc = op.pc();
        st.pc = pc.saturating_add(1);
        match op {
            FastOp::Noop { .. } => {}
            _ => match slow(st, pc) {
                Ok(PlanStep::Continue) => {}
                Ok(out) => return Ok(out),
                Err(err) => {
                    st.pc = pc;
                    return Err(err);
                }
            },
        }
        ir = match script.ir_for_pc(st.pc) {
            Some(next) => next,
            None => return Ok(PlanStep::Finish),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(id: u32) -> CompileContext {
        CompileContext {
            schema: SCHEMA_VERSION,
            fingerprint: ScriptFingerprint {
                script_id: id,
                ..Default::default()
            },
            record_debug: false,
        }
    }

    #[test]
    fn conservative_plan_roundtrips_pc_and_ir() {
        let fp = ScriptFingerprint {
            script_id: 3,
            script_bytes: 0xabc,
            ..Default::default()
        };
        let c = CompileContext {
            schema: SCHEMA_VERSION,
            fingerprint: fp.clone(),
            record_debug: true,
        };
        let plan = CompiledScript::compile_conservative(&c, 3, &[0, 2, 5, 9]);
        for (ir, &pc) in plan.ir_to_pc.iter().enumerate() {
            assert_eq!(plan.ir_for_pc(pc), Some(ir as u32));
            assert_eq!(plan.pc_for_ir(ir as u32), Some(pc));
        }
        assert_eq!(plan.ir_for_pc(3), None);
        assert!(plan.ops.iter().all(FastOp::is_slow));
        assert!(plan.matches_context(&fp));
        assert!(!plan.matches_context(&ScriptFingerprint {
            script_id: 3,
            script_bytes: 0xdef,
            ..Default::default()
        }));
    }

    #[test]
    fn run_plan_slow_delegates_and_advances_pc() {
        let plan = CompiledScript::compile_conservative(&ctx(1), 1, &[0, 1, 2]);
        let mut st = ExecState::new(1, 0);
        let mut seen = Vec::new();
        let out = run_plan(&plan, &mut st, |st, pc| {
            seen.push((pc, st.pc));
            Ok(PlanStep::Continue)
        })
        .unwrap();
        assert_eq!(out, PlanStep::Finish);
        assert_eq!(seen, vec![(0, 1), (1, 2), (2, 3)]);
    }

    #[test]
    fn run_plan_slow_error_restores_pc() {
        let plan = CompiledScript::compile_conservative(&ctx(1), 1, &[4, 5]);
        let mut st = ExecState::new(1, 4);
        let err = run_plan(&plan, &mut st, |_, pc| Err(format!("boom@{pc}"))).unwrap_err();
        assert!(err.contains("boom@4"));
        assert_eq!(st.pc, 4);
    }

    #[test]
    fn outcomes_preserved_and_expr_fallback_explicit() {
        for outcome in [
            PlanStep::Yield,
            PlanStep::Finish,
            PlanStep::Exit,
            PlanStep::Error,
        ] {
            let plan = CompiledScript::compile_conservative(&ctx(2), 2, &[7]);
            let mut st = ExecState::new(2, 7);
            assert_eq!(
                run_plan(&plan, &mut st, |_, _| Ok(outcome)).unwrap(),
                outcome
            );
        }
        assert!(ExprProgram {
            ops: vec![ExprOp::PushInt(1)].into_boxed_slice(),
            supported: true,
            int_flavor: false,
        }
        .is_fast());
        let fb = ExprProgram::fallback("string expression");
        assert!(!fb.is_fast());
        assert!(matches!(fb.ops[0], ExprOp::Fallback { .. }));
    }

    #[test]
    fn assign_op_codes_match_let_compound_range() {
        for code in 0..=8u8 {
            assert!(AssignOp::from_code(code).is_some());
        }
        assert!(AssignOp::from_code(9).is_none());
    }
}
