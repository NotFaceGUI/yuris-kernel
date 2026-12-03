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
use crate::vm::{Cmd, ExecState, GosubFrame as SharedFrame, Vm, VmError};

#[derive(Clone, Debug, Default)]
pub(crate) struct GosubFrame {
    pub(crate) args_int: [Option<Value>; 16],
    pub(crate) args_flt: [Option<Value>; 16],
    pub(crate) args_str: [Option<Value>; 16],
    pub(crate) arg_flags: [bool; 16],
    pub(crate) ret_int: [Option<Value>; 16],
    pub(crate) ret_flt: [Option<Value>; 16],
    pub(crate) ret_str: [Option<Value>; 16],
    pub(crate) ret_flags: [bool; 16],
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
            let (n, ty) = self.param_plan(cmd.opcode, w.rec.kind);
            let idx = checked_param_index(n, cmd.opcode, w.rec.kind, self, "GOSUB")?;
            // 整数参数窗口若是字符串数组元素引用,官方传变量槽号;宏链
            // 用 `_STR(_PINT(2), i)` 读取参数数组。
            let ref_slot = matches!(ty, ParamTy::Int | ParamTy::Raw)
                && self.semantics().ref_int_param == RefIntParamMode::SlotId
                && w.lvalue_plan.is_some();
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
            match ty {
                ParamTy::Float => frame.args_flt[idx] = Some(value),
                ParamTy::Str => frame.args_str[idx] = Some(value),
                ParamTy::Int | ParamTy::Raw => frame.args_int[idx] = Some(value),
            }
            frame.arg_flags[idx] = true;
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
                    "[sp] s{} pc{} -> {} int={:?} flt={:?} str={:?}",
                    st.script_id,
                    cmd.pc,
                    name,
                    frame.args_int.iter().filter(|v| v.is_some()).collect::<Vec<_>>(),
                    frame.args_flt.iter().filter(|v| v.is_some()).collect::<Vec<_>>(),
                    frame.args_str.iter().filter(|v| v.is_some()).collect::<Vec<_>>()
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
        // 任务名只借用查表:同名任务在首次 GOSUB 后键已存在,逐调用
        // `to_string()` 是纯堆分配(v555 按钮/逐字宏单帧数万次)。
        // 只有首次插入才 clone 一次。
        let task = &self.cur_task;
        if let Some(state) = self.other.as_mut() {
            let frames = match state.gosub_frames.get_mut(task.as_str()) {
                Some(frames) => frames,
                None => state.gosub_frames.entry(task.clone()).or_default(),
            };
            // 任务起始的第一次 GOSUB:清掉同 id 任务遗留的旧帧,并补一个
            // 任务基帧。共享 `st.frames` 在任务启动时就有根帧;本栈必须与
            // 其同深,否则顶层 `RETURN` 弹出被调帧后没有调用方可承接
            // `_RINT/_RFLT/_RSTR`,调用点读回 0(555 启动链
            // `es._label.info.exist` → `IF $_RINT(1)` 即由此恒假)。
            if st.frames.len() == 2 {
                frames.clear();
                frames.push(GosubFrame::default());
            }
            frames.push(frame);
        }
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
        let mut ret_int: [Option<Value>; 16] = Default::default();
        let mut ret_flt: [Option<Value>; 16] = Default::default();
        let mut ret_str: [Option<Value>; 16] = Default::default();
        let mut flags = [false; 16];
        for w in &cmd.windows {
            if w.rec.length == 0 {
                continue;
            }
            let (n, ty) = self.param_plan(cmd.opcode, w.rec.kind);
            let idx = checked_param_index(n, cmd.opcode, w.rec.kind, self, "RETURN")?;
            let value = ty.coerce(self.eval_window(st, w)?);
            match ty {
                ParamTy::Float => ret_flt[idx] = Some(value),
                ParamTy::Str => ret_str[idx] = Some(value),
                ParamTy::Int | ParamTy::Raw => ret_int[idx] = Some(value),
            }
            flags[idx] = true;
        }
        let shared = st.frames.pop().expect("帧数 > 1");
        st.if_stack.truncate(shared.if_depth);
        st.loops.truncate(shared.loop_depth);
        let task = &self.cur_task;
        if let Some(state) = self.other.as_mut() {
            if let Some(frames) = state.gosub_frames.get_mut(task.as_str()) {
                frames.pop();
                if let Some(caller) = frames.last_mut() {
                    caller.ret_int = ret_int;
                    caller.ret_flt = ret_flt;
                    caller.ret_str = ret_str;
                    caller.ret_flags = flags;
                }
            }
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
