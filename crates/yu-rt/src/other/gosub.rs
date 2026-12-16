//! 独立运行面的 GOSUB/RETURN 三组参数帧。
//!
//! 共享 `GosubFrame` 保持 `c1549eb` 的 `args`/`ret` 单组布局;本模块的
//! 三组帧只服务精确 555 商业分支。

use crate::event::JumpKind;
use crate::expr::ParamTy;
use crate::semantics::RefIntParamMode;
use crate::task::StepOutcome;
use crate::value::{ElemType, Value};
use crate::vm::handlers::helpers::{checked_param_index, sp_trace, windows_error};
use crate::vm::handlers::GOSUB_MAX_CALLS;
use crate::vm::{ArgSlots, Cmd, ExecState, GosubFrame as SharedFrame, Vm, VmError};

/// `RETURN` 返回值槽:绝大多数函数只回 1 个值,内联容量 1 避免每帧
/// 搬运 4 槽大内联数组;多返回值时自动溢出到堆,语义不变。
#[derive(Clone, Debug, Default)]
pub(crate) struct RetSlots {
    entries: smallvec::SmallVec<[(u8, Value); 1]>,
}

impl RetSlots {
    #[inline]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub(crate) fn set(&mut self, key: u8, value: Value) {
        if let Some((_, slot)) = self.entries.iter_mut().find(|(k, _)| *k == key) {
            *slot = value;
        } else {
            self.entries.push((key, value));
        }
    }

    #[inline]
    pub(crate) fn get(&self, key: u8) -> Option<&Value> {
        self.entries
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, value)| value)
    }
}

/// v555 三组参数/返回值帧。三组共用 `ArgSlots`,键 = `group*16 + idx`
/// (0=INT/Raw,1=FLT,2=STR),避免每对 GOSUB/RETURN 清零 6×16 个
/// `Option<Value>`(旧实现单次调用约 2KB 内存搬运)。
#[derive(Clone, Debug, Default)]
pub(crate) struct GosubFrame {
    pub(crate) args: ArgSlots,
    pub(crate) ret: RetSlots,
    pub(crate) arg_flags: u16,
    pub(crate) ret_flags: u16,
}

#[inline]
fn slot_key(group: u8, idx: usize) -> u8 {
    debug_assert!(idx < 16);
    group * 16 + idx as u8
}

impl GosubFrame {
    #[inline]
    pub(crate) fn arg(&self, group: u8, idx: usize) -> Option<&Value> {
        self.args.get(slot_key(group, idx))
    }

    #[inline]
    pub(crate) fn set_arg(&mut self, group: u8, idx: usize, value: Value) {
        self.args.set(slot_key(group, idx), value);
        self.arg_flags |= 1u16 << idx;
    }

    #[inline]
    pub(crate) fn ret(&self, group: u8, idx: usize) -> Option<&Value> {
        self.ret.get(slot_key(group, idx))
    }
}

impl Vm {
    /// 独立运行面 `GOSUB`:三组参数各自落位;控制流仍用共享帧栈。
    pub(crate) fn other_op_gosub(
        &mut self,
        st: &mut ExecState,
        cmd: &Cmd,
    ) -> Result<StepOutcome, VmError> {
        if cmd.windows.is_empty() {
            return Err(windows_error(cmd, "至少需要 # 标签窗口").into());
        }
        let label = self.label_from_window(st, cmd, 0)?;
        let mut frame = GosubFrame::default();
        let mut arg_ord = 0u32;
        for w in cmd.windows.iter().skip(1) {
            if w.rec.length == 0 {
                continue;
            }
            let (idx, ty) = match w.param {
                Some(p) => (usize::from(p.index), p.ty),
                None => {
                    let (n, ty) = self.param_plan(cmd.opcode, w.rec.kind);
                    (checked_param_index(n, cmd.opcode, w.rec.kind, self, "GOSUB")?, ty)
                }
            };
            // 整数参数窗口若是字符串数组元素引用,官方传变量槽号;宏链
            // 用 `_STR(_PINT(2), i)` 读取参数数组。
            let ref_slot = matches!(ty, ParamTy::Int | ParamTy::Raw)
                && self.semantics().ref_int_param == RefIntParamMode::SlotId
                && w.lvalue_plan
                    .as_ref()
                    .is_some_and(|plan| !plan.indices.is_empty());
            let value = if ref_slot {
                let lv = self.eval_lvalue_window(st, w)?;
                let is_str_array = self
                    .store()
                    .slot(lv.var)
                    .is_some_and(|s| matches!(s.ty, ElemType::Str));
                // ERIS 旧式数组空间(`#`/`` ` ``)的整数参数是**槽号引用**:
                // `es_scenario_parser.yst` 以 PINT2=`#0x0b5f[0]`(STR)、
                // PINT3=`` `0x0b60[0] ``(INT) 调 `es.ScenarioMacroExec`,
                // 被调方 `_STR(_PINT(2), i)` / `_INT(_PINT(3), i)` 再用槽号
                // 读参数。只认字符串数组会把 PINT3 变成元素值 1,
                // SetParam 的 `_INT(1+i)` 全 0,DrawBG 把 logo_a/bg_black
                // 当缺参清空。`@` 普通数值数组仍按值(`com_no.pos.SET`)。
                if !lv.indices.is_empty() && (is_str_array || lv.var.space.is_legacy()) {
                    Value::Int(i64::from(lv.var.id))
                } else {
                    ty.coerce(self.eval_window(st, w)?)
                }
            } else {
                ty.coerce(self.eval_window(st, w)?)
            };
            // 运行时翻译:555 分支同样按调用点 + 求值顺序替换字符串。
            let value = match self.translation.as_mut() {
                Some(table) => {
                    table.translate_call_arg(st.script_id, cmd.pc, arg_ord, value)
                }
                None => value,
            };
            arg_ord += 1;
            let group = match ty {
                ParamTy::Float => 1,
                ParamTy::Str => 2,
                ParamTy::Int | ParamTy::Raw => 0,
            };
            frame.set_arg(group, idx, value);
        }
        if sp_trace() {
            let name = cmd
                .windows
                .first()
                .and_then(|w| {
                    let start = w.payload.iter().position(|b| *b == b'"')?;
                    let rest = &w.payload[start + 1..];
                    let len = rest.iter().position(|b| *b == b'"')?;
                    Some(String::from_utf8_lossy(&rest[..len]).into_owned())
                })
                .unwrap_or_else(|| "<dynamic>".to_string());
            static SP_TRACE_N: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            let n = SP_TRACE_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 30 {
                eprintln!(
                    "[sp] s{} pc{} -> {} args={:?}",
                    st.script_id, cmd.pc, name, frame.args
                );
            }
        }
        if st.frames.len() > GOSUB_MAX_CALLS {
            return Err(
                crate::task::nesting_error("GOSUB", st.frames.len() - 1, GOSUB_MAX_CALLS).into(),
            );
        }
        let mut shared = SharedFrame::new(st.script_id, st.pc, st.base_a);
        shared.if_depth = st.if_stack.len();
        shared.loop_depth = st.loops.len();
        st.frames.push(shared);
        // 任务起始的第一次 GOSUB:补一个任务基帧。共享 `st.frames` 在任务
        // 启动时就有根帧;本栈必须与其同深,否则顶层 `RETURN` 弹出被调帧后
        // 没有调用方可承接 `_RINT/_RFLT/_RSTR`,调用点读回 0(555 启动链
        // `es._label.info.exist` → `IF $_RINT(1)` 即由此恒假)。
        if st.frames.len() == 2 {
            st.other_gosub_frames.clear();
            st.other_gosub_frames.push(GosubFrame::default());
        }
        st.other_gosub_frames.push(frame);
        // 与共享 GOSUB 同口径:帧里保存当前块深度,跳转本身不改深度
        // (引擎 0.495 0x445c10..0x445c2a)。
        let base_a = st.base_a;
        self.jump_to(
            st,
            label.script_id as u32,
            label.pc,
            base_a,
            JumpKind::Gosub,
            cmd.pc,
        )?;
        Ok(StepOutcome::Continue)
    }

    /// 独立运行面 `RETURN`:写回调用方的三组返回值,再弹共享帧栈。
    pub(crate) fn other_op_return(
        &mut self,
        st: &mut ExecState,
        cmd: &Cmd,
    ) -> Result<StepOutcome, VmError> {
        if st.frames.len() <= 1 {
            return Ok(StepOutcome::Finish);
        }
        // 只建返回值三组数组:旧实现建整帧 `GosubFrame`(含 3×16 个
        // 未使用的参数槽,≈2KB 清零)。v555 单帧数万次 RETURN 时这是
        // 主要的固定开销之一。
        let mut ret = RetSlots::new();
        let mut flags = 0u16;
        for w in &cmd.windows {
            if w.rec.length == 0 {
                continue;
            }
            let (idx, ty) = match w.param {
                Some(p) => (usize::from(p.index), p.ty),
                None => {
                    let (n, ty) = self.param_plan(cmd.opcode, w.rec.kind);
                    (checked_param_index(n, cmd.opcode, w.rec.kind, self, "RETURN")?, ty)
                }
            };
            let value = ty.coerce(self.eval_window(st, w)?);
            ret.set(slot_key(ty.group(), idx), value);
            flags |= 1u16 << idx;
        }
        let shared = st.frames.pop().expect("帧数 > 1");
        st.if_stack.truncate(shared.if_depth);
        st.loops.truncate(shared.loop_depth);
        st.other_gosub_frames.pop();
        if let Some(caller) = st.other_gosub_frames.last_mut() {
            caller.ret = ret;
            caller.ret_flags = flags;
        }
        self.jump_to(
            st,
            shared.return_script,
            shared.return_pc,
            shared.base_a,
            JumpKind::Return,
            cmd.pc,
        )?;
        Ok(StepOutcome::Continue)
    }
}
