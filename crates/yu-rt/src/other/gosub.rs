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
use crate::vm::{Cmd, ExecState, GosubFrame as SharedFrame, V555Frame, Vm, VmError};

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
        let mut frame = V555Frame::default();
        let mut has_args = false;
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
            let kind = match ty {
                ParamTy::Float => 1,
                ParamTy::Str => 2,
                ParamTy::Int | ParamTy::Raw => 0,
            };
            frame.set_arg(idx, kind, value);
            has_args = true;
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
                log::debug!(
                    target: "yu-rt::sp",
                    "[sp] s{} pc{} -> {} args={:?}",
                    st.script_id,
                    cmd.pc,
                    name,
                    frame.args,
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
        if has_args {
            shared.v555 = Some(Box::new(frame));
        }
        st.frames.push(shared);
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
        // 稀疏返回值:只存实际返回槽;无返回值也要清掉调用者上一次返回槽。
        let mut ret = V555Frame::default();
        let mut has_ret = false;
        for w in &cmd.windows {
            if w.rec.length == 0 {
                continue;
            }
            let (n, ty) = self.param_plan(cmd.opcode, w.rec.kind);
            let idx = checked_param_index(n, cmd.opcode, w.rec.kind, self, "RETURN")?;
            let value = ty.coerce(self.eval_window(st, w)?);
            let kind = match ty {
                ParamTy::Float => 1,
                ParamTy::Str => 2,
                ParamTy::Int | ParamTy::Raw => 0,
            };
            ret.set_ret(idx, kind, value);
            has_ret = true;
        }
        let shared = st.frames.pop().expect("帧数 > 1");
        st.if_stack.truncate(shared.if_depth);
        st.loops.truncate(shared.loop_depth);
        if let Some(caller) = st.frames.last_mut() {
            if has_ret || caller.v555.is_some() {
                let frame = caller
                    .v555
                    .get_or_insert_with(|| Box::new(V555Frame::default()));
                frame.ret = ret.ret;
                frame.ret_flags = ret.ret_flags;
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
