//! Plan IR 的编译与 FastOp 执行。
//!
//! 只编译语义明确的常见形态:简单表达式/控制流/普通用户变量 LET/标量声明/
//! 常量标签 GOSUB/GO/RETURN。其余命令与动态表达式一律 `FastOp::Slow`,
//! 回退到旧参考解释器 `step_one_reference`。所有跳转/保存仍用原始组 pc。

use super::*;
use crate::event::JumpKind;
use crate::vm::handlers::{GOSUB_MAX_CALLS, NEST_LIMIT};
use crate::plan::{
    ArgsPlan, AssignOp, BlockIf, BlockLoop, CgLintPlan, CompiledScript, CompileContext, DebugSite,
    DeclareScalarPlan, DomainArgPlan, DomainCallPlan, EndArgPlan, ExprOp, ExprProgram, FastOp,
    GoDynamicOpPlan, GosubDynamicOpPlan, GosubOpPlan, IndexPlan, InfoArgPlan, InfoOpPlan, IrTarget,
    LValueRef, LetComplexPlan, PlanArg, RetPlan, ReturnOpPlan, ScriptFingerprint, TightIf,
    TightLoop, TightLoopLimit, TightOp, VarSlotRef, VaractArgPlan, VaractOpPlan, VarinfoArgPlan,
    VarinfoOpPlan, WaitArgPlan, SCHEMA_VERSION,
};

/// Plan 表达式求值栈元素(引用用于 `0x29` 数组取值)。
enum PlanStack {
    Val(Value),
    Ref(VarRef),
}

#[derive(Clone, Copy)]
enum PlanStrPart<'a> {
    Bytes(&'a [u8]),
    Int(i64),
}

struct BlockRun {
    result: Result<StepOutcome, VmError>,
    consumed: usize,
    completed: bool,
}

impl Vm {
    /// 新解释器入口:Plan IR 开启且未要求事件/调试时走 FastOp;
    /// 否则(或编译失败/当前命令不可编译)走旧参考解释器。
    pub(super) fn step_one_plan_or_reference(
        &mut self,
        st: &mut ExecState,
        task: &mut crate::task::TaskNode,
    ) -> Result<StepOutcome, VmError> {
        let use_plan = self.plan_ir
            && !self.record_events
            && !self.debug_mode;
        if use_plan {
            let script_id = st.script_id;
            if let Some(plan) = self.take_plan_for_step(script_id) {
                if let Some(ir) = plan.ir_for_pc(st.pc) {
                    if let Some(op) = plan.ops.get(ir as usize) {
                        let pc = op.pc();
                        self.cur_script = script_id;
                        self.cur_pc = pc;
                        if self.cur_task_seq != task.seq {
                            self.cur_task_seq = task.seq;
                            self.cur_task.clear();
                            self.cur_task.push_str(&task.id);
                        }
                        if let FastOp::Slow { pc, .. } = op {
                            if self.command_counters {
                                self.plan_slow_steps = self.plan_slow_steps.wrapping_add(1);
                            }
                            st.pc = *pc;
                            let out = match plan
                                .commands
                                .get(ir as usize)
                                .and_then(|slot| slot.as_deref())
                            {
                                Some(cmd) => self.step_one_reference_cmd(st, task, cmd),
                                None => self.step_one_reference(st, task),
                            };
                            self.plan_last = Some((script_id, plan));
                            return out;
                        }
                        if self.command_counters {
                            self.plan_fast_steps = self.plan_fast_steps.wrapping_add(1);
                            if let Some(opcode) = plan.opcodes.get(ir as usize).copied() {
                                if let Some(hit) = self.command_hits.get_mut(usize::from(opcode)) {
                                    *hit = hit.saturating_add(1);
                                }
                            }
                        }
                        st.pc = pc.wrapping_add(1);
                        // 采样窗口覆盖 Plan 快路径(Slow 交给参考解释器计数
                        // 并计时,避免重复归属)。采样率默认 1/32。
                        let mut profile_started = None;
                        let mut rate = self.prof_sample;
                        if self.prof_commands {
                            if self.prof_calls % rate == 0 {
                                profile_started = Some(std::time::Instant::now());
                            }
                            self.prof_calls = self.prof_calls.wrapping_add(1);
                            rate = self.prof_sample;
                        }
                        let out = self.exec_plan_op(st, task, op);
                        if let (Some(started), Some(opcode)) =
                            (profile_started, plan.opcodes.get(ir as usize).copied())
                        {
                            let ns = u64::try_from(started.elapsed().as_nanos())
                                .unwrap_or(u64::MAX);
                            if let Some(slot) = self.prof_ns.get_mut(usize::from(opcode)) {
                                *slot = slot.saturating_add(ns.saturating_mul(rate));
                            }
                        }
                        self.plan_last = Some((script_id, plan));
                        return out;
                    }
                }
                self.plan_last = Some((script_id, plan));
            } else {
                self.plan_failed.insert(script_id);
            }
        }
        if self.command_counters {
            self.plan_ref_steps = self.plan_ref_steps.wrapping_add(1);
        }
        self.step_one_reference(st, task)
    }

    /// 连续执行最多 `budget` 条命令:同脚本纯 FastOp 在调用栈内直接连跑,
    /// 免去每条命令回调度器 `pump_node` 的固定成本;遇 Slow(交给参考解释器)
    /// /非 Continue 结果/预算耗尽即返回。调度器用 `batch_stepped` 计账。
    pub(super) fn step_plan_batch(
        &mut self,
        st: &mut ExecState,
        task: &mut crate::task::TaskNode,
        budget: usize,
    ) -> Result<StepOutcome, VmError> {
        if !self.command_counters && !self.prof_commands {
            self.step_plan_batch_impl::<false>(st, task, budget)
        } else {
            self.step_plan_batch_impl::<true>(st, task, budget)
        }
    }

    /// 批量执行主体。`INSTRUMENTED=false` 时编译期剔除命令计数/耗时采样分支,
    /// 热循环只剩取指、执行与顺序判定(计数/采样路径用同一个函数保证语义一致)。
    fn step_plan_batch_impl<const INSTRUMENTED: bool>(
        &mut self,
        st: &mut ExecState,
        task: &mut crate::task::TaskNode,
        budget: usize,
    ) -> Result<StepOutcome, VmError> {
        let mut executed = 0usize;
        let mut fast_steps = 0u64;
        let mut slow_steps = 0u64;
        let mut result: Result<StepOutcome, VmError> = Ok(StepOutcome::Continue);
        let mut plan_opt: Option<std::rc::Rc<CompiledScript>> = None;
        let mut plan_script = u32::MAX;
        if self.cur_task_seq != task.seq {
            self.cur_task_seq = task.seq;
            self.cur_task.clear();
            self.cur_task.push_str(&task.id);
        }
        while executed < budget {
            let script_id = st.script_id;
            if plan_opt.is_none() || script_id != plan_script {
                if let Some(old) = plan_opt.take() {
                    if plan_script != u32::MAX {
                        self.plan_last = Some((plan_script, old));
                    }
                }
                plan_script = script_id;
                plan_opt = self.take_plan_for_step(script_id);
                if plan_opt.is_none() {
                    self.plan_failed.insert(script_id);
                    if INSTRUMENTED && self.command_counters {
                        self.plan_ref_steps = self.plan_ref_steps.wrapping_add(1);
                    }
                    result = self.step_one_reference(st, task);
                    executed += 1;
                    break;
                }
                self.cur_script = script_id;
            }
            let plan = match plan_opt.as_ref() {
                Some(plan) => plan,
                None => unreachable!("plan_opt just populated"),
            };
            // `compile_script_plan` 按 `0..group_count` 顺序压入 `ops`,生产
            // Plan 的 IR 下标恒等于 pc;直接以 `st.pc` 作游标,省掉逐条
            // pc→ir 查表与 `FastOp::pc()` 的大枚举匹配。
            let ir = st.pc as usize;
            let Some(op) = plan.ops.get(ir) else {
                if INSTRUMENTED && self.command_counters {
                    self.plan_ref_steps = self.plan_ref_steps.wrapping_add(1);
                }
                result = self.step_one_reference(st, task);
                executed += 1;
                break;
            };
            let pc = st.pc;
            self.cur_pc = pc;
            if matches!(op, FastOp::Slow { .. }) {
                if INSTRUMENTED && self.command_counters {
                    slow_steps += 1;
                }
                st.pc = pc;
                let out = match plan
                    .commands
                    .get(ir)
                    .and_then(|slot| slot.as_deref())
                {
                    Some(cmd) => self.step_one_reference_cmd(st, task, cmd),
                    None => self.step_one_reference(st, task),
                };
                result = out;
                executed += 1;
                // Slow 若只是 Continue 且没有任务副作用,留在批内继续跑后续
                // op;让出/任务效果/结束仍立即返回。
                if matches!(result, Ok(StepOutcome::Continue))
                    && self.pending_effects.is_empty()
                {
                    continue;
                }
                break;
            }
            if let FastOp::Loop { .. } = op {
                if !self.prof_commands {
                    if let Some(Some(tight)) = plan.tight_loops.get(ir) {
                        let iterations = match &tight.limit {
                            TightLoopLimit::Const(v) => Some(*v),
                            TightLoopLimit::Expr(expr) => self.eval_plan_int_pure(st, expr),
                        };
                        if let Some(iterations) = iterations.filter(|v| *v > 0) {
                            let total = tight.command_count(iterations);
                            if total <= budget.saturating_sub(executed)
                                && self.try_exec_tight_loop(st, tight, iterations)
                            {
                                if INSTRUMENTED && self.command_counters {
                                    self.record_tight_loop_hits(plan, ir, tight, iterations);
                                    fast_steps += total as u64;
                                }
                                executed += total;
                                st.pc = tight.end_pc.wrapping_add(1);
                                self.cur_pc = tight.end_pc;
                                continue;
                            }
                        }
                    }
                    if let Some(Some(block)) = plan.block_loops.get(ir) {
                        let iterations = match &block.limit {
                            TightLoopLimit::Const(v) => Some(*v),
                            TightLoopLimit::Expr(expr) => self.eval_plan_int_pure(st, expr),
                        };
                        if let Some(iterations) = iterations.filter(|v| *v > 0) {
                            let total = block.command_count(iterations);
                            if st.loops.len() < NEST_LIMIT
                                && total <= budget.saturating_sub(executed)
                            {
                                if let Some(run) = self.exec_block_loop::<INSTRUMENTED>(
                                    st, task, plan, block, iterations,
                                ) {
                                    executed += run.consumed;
                                    if INSTRUMENTED && self.command_counters {
                                        fast_steps += run.consumed as u64;
                                    }
                                    if run.completed {
                                        continue;
                                    }
                                    result = run.result;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if let FastOp::If { .. } = op {
                if !self.prof_commands {
                    if let Some(Some(tight)) = plan.tight_ifs.get(ir) {
                        let has_else = tight.else_pc != 0;
                        let max_total = if has_else {
                            3 + tight.body.len().max(tight.else_body.len())
                        } else {
                            2 + tight.body.len()
                        };
                        if max_total <= budget.saturating_sub(executed) {
                            if let Some(truthy) = self.try_exec_tight_if(st, tight) {
                                let actual = if has_else {
                                    3 + if truthy {
                                        tight.body.len()
                                    } else {
                                        tight.else_body.len()
                                    }
                                } else if truthy {
                                    2 + tight.body.len()
                                } else {
                                    2
                                };
                                if INSTRUMENTED && self.command_counters {
                                    self.record_tight_if_hits(plan, ir, tight, truthy);
                                    fast_steps += actual as u64;
                                }
                                executed += actual;
                                st.pc = tight.ifend_pc.wrapping_add(1);
                                self.cur_pc = tight.ifend_pc;
                                continue;
                            }
                        }
                    }
                    if let Some(Some(block)) = plan.block_ifs.get(ir) {
                        let has_else = block.else_pc != 0;
                        let body_len =
                            block.body_end.saturating_sub(block.body_start) as usize;
                        let else_len =
                            block.else_end.saturating_sub(block.else_start) as usize;
                        let max_total = if has_else {
                            3 + body_len.max(else_len)
                        } else {
                            2 + body_len
                        };
                        if max_total <= budget.saturating_sub(executed)
                            && st.if_stack.len() < NEST_LIMIT
                        {
                            if let Some(run) = self.exec_block_if::<INSTRUMENTED>(
                                st, task, plan, block,
                            ) {
                                executed += run.consumed;
                                if INSTRUMENTED && self.command_counters {
                                    fast_steps += run.consumed as u64;
                                }
                                if run.completed {
                                    continue;
                                }
                                result = run.result;
                                break;
                            }
                        }
                    }
                }
            }
            if !INSTRUMENTED {
                // 常规热路径:无计数/无采样,循环体只剩取指、执行与顺序判定。
                // LET/控制流直接在此分派,避免经通用 `exec_plan_op` 大 match。
                st.pc = pc.wrapping_add(1);
                let out = match op {
                    FastOp::LetScalar { dst, op, rhs, .. } => self
                        .plan_exec_let_scalar(st, dst, *op, rhs)
                        .map(|()| StepOutcome::Continue),
                    FastOp::LetArray { dst, op, rhs, .. } => {
                        if *op == AssignOp::Set
                            && self.try_let_array_set_fast(st, dst, rhs)
                        {
                            Ok(StepOutcome::Continue)
                        } else {
                            self.plan_exec_let(st, &dst.var, &dst.indices, *op, rhs)
                                .map(|()| StepOutcome::Continue)
                        }
                    }
                    FastOp::If {
                        pc,
                        cond,
                        else_pc,
                        end_pc,
                    } => self.plan_exec_if(st, *pc, cond, *else_pc, *end_pc),
                    FastOp::IfEnd { pc } => self.plan_exec_ifend(st, *pc),
                    FastOp::Loop {
                        pc,
                        limit,
                        end_pc,
                    } => self.plan_exec_loop(st, *pc, limit.as_ref(), *end_pc),
                    FastOp::LoopEnd { pc, .. } => self.plan_exec_loopend(st, *pc),
                    FastOp::CgLint { plan, .. } => self.plan_exec_cg_lint(st, plan),
                    _ => self.exec_plan_op(st, task, op),
                };
                executed += 1;
                match out {
                    Ok(StepOutcome::Continue) => {}
                    other => {
                        result = other;
                        break;
                    }
                }
                continue;
            }
            let opcode = plan.opcodes.get(ir).copied();
            if self.command_counters {
                fast_steps += 1;
                if let Some(opcode) = opcode {
                    if let Some(hit) = self.command_hits.get_mut(usize::from(opcode)) {
                        *hit = hit.saturating_add(1);
                    }
                }
            }
            st.pc = pc.wrapping_add(1);
            let mut profile_started = None;
            let mut rate = self.prof_sample;
            if self.prof_commands {
                if self.prof_calls % rate == 0 {
                    profile_started = Some(std::time::Instant::now());
                }
                self.prof_calls = self.prof_calls.wrapping_add(1);
                rate = self.prof_sample;
            }
            let out = self.exec_plan_op(st, task, op);
            if let (Some(started), Some(opcode)) = (profile_started, opcode) {
                let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                if let Some(slot) = self.prof_ns.get_mut(usize::from(opcode)) {
                    *slot = slot.saturating_add(ns.saturating_mul(rate));
                }
            }
            executed += 1;
            match out {
                Ok(StepOutcome::Continue) => {
                    result = out;
                }
                other => {
                    result = other;
                    break;
                }
            }
        }
        if let Some(plan) = plan_opt.take() {
            self.plan_last = Some((plan_script, plan));
        }
        if INSTRUMENTED && self.command_counters {
            if fast_steps != 0 {
                self.plan_fast_steps = self.plan_fast_steps.wrapping_add(fast_steps);
            }
            if slow_steps != 0 {
                self.plan_slow_steps = self.plan_slow_steps.wrapping_add(slow_steps);
            }
        }
        self.batch_stepped = executed.max(1) as u64;
        result
    }

    #[inline]
    fn exec_plan_op(
        &mut self,
        st: &mut ExecState,
        task: &mut crate::task::TaskNode,
        op: &FastOp,
    ) -> Result<StepOutcome, VmError> {
        // 热循环逐 op 派发;内联到批量执行器以省去函数调用与结果枚举拷贝。
        match op {
            FastOp::Noop { .. } => Ok(StepOutcome::Continue),
            FastOp::Slow { .. } => unreachable!("Slow 在入口先分流到参考解释器"),
            FastOp::LetScalar {
                dst, op, rhs, ..
            } => {
                self.plan_exec_let_scalar(st, dst, *op, rhs)?;
                Ok(StepOutcome::Continue)
            }
            FastOp::LetArray {
                dst, op, rhs, ..
            } => {
                if *op == AssignOp::Set && self.try_let_array_set_fast(st, dst, rhs) {
                    return Ok(StepOutcome::Continue);
                }
                self.plan_exec_let(st, &dst.var, &dst.indices, *op, rhs)?;
                Ok(StepOutcome::Continue)
            }
            FastOp::LetComplex { plan, .. } => {
                let (var, indices) = self.eval_plan_lvalue_ops(st, &plan.lvalue)?;
                self.plan_exec_let_values(st, var, &indices, plan.op, &plan.rhs)?;
                Ok(StepOutcome::Continue)
            }
            FastOp::If {
                pc,
                cond,
                else_pc,
                end_pc,
            } => self.plan_exec_if(st, *pc, cond, *else_pc, *end_pc),
            FastOp::Else {
                cond,
                next_pc,
                end_pc,
                ..
            } => self.plan_exec_else(st, cond.as_ref(), *next_pc, *end_pc),
            FastOp::IfEnd { pc } => self.plan_exec_ifend(st, *pc),
            FastOp::IfBlend { .. } => self.plan_exec_ifblend(st),
            FastOp::LoopJump { pc, level, cont } => {
                let lv = match level {
                    Some(expr) => {
                        let v = self.eval_plan_expr(st, expr)?;
                        v.as_int().unwrap_or(1).max(0) as usize
                    }
                    None => 1,
                };
                self.loop_jump_at(st, *pc, lv, *cont)
            }
            FastOp::End { args, .. } => {
                let mut restart = false;
                for arg in args {
                    let v = self.eval_plan_expr(st, &arg.expr)?;
                    if arg.restart_kind {
                        // 官方 `mov [0x80152c], al` ⇒ 只保留低 8 位。
                        restart = (v.as_int().unwrap_or(0) as u8) != 0;
                    }
                }
                self.emit(VmEvent::End {
                    frame: self.frame(),
                    restart,
                });
                Ok(StepOutcome::ExitProgram { restart })
            }
            FastOp::Wait { args, .. } => {
                let mut frames = None;
                let mut time = None;
                for arg in args {
                    let v = self.eval_plan_expr(st, &arg.expr)?;
                    self.parse_wait_arg(arg.kind, v, &mut frames, &mut time)?;
                }
                self.finish_wait(task, frames, time)
            }
            FastOp::Info { plan, .. } => {
                self.plan_exec_info(st, &plan.name, &plan.params, &plan.args)
            }
            FastOp::Varact { plan, .. } => {
                self.plan_exec_varact(st, &plan.plan, &plan.args)
            }
            FastOp::Varinfo { plan, .. } => {
                self.plan_exec_varinfo(st, &plan.names, &plan.args)
            }
            FastOp::Word { pc, payload } => self.run_word(st, *pc, payload),
            FastOp::ReturnCode {
                line_id,
                packed_line,
                next_voice,
                ..
            } => self.run_returncode(st, *line_id, *packed_line, *next_voice),
            FastOp::DomainCall { plan, .. } => {
                self.plan_exec_domain_call(st, plan.domain, &plan.name, &plan.args)
            }
            FastOp::CgLint { plan, .. } => self.plan_exec_cg_lint(st, plan),
            FastOp::Loop {
                pc,
                limit,
                end_pc,
            } => self.plan_exec_loop(st, *pc, limit.as_ref(), *end_pc),
            FastOp::LoopEnd { pc, .. } => self.plan_exec_loopend(st, *pc),
            FastOp::DeclareScalar { plan, .. } => {
                self.plan_exec_declare_scalar(
                    st,
                    &plan.dst,
                    plan.ty,
                    plan.init.as_ref(),
                    plan.init_slotref.as_deref(),
                )?;
                Ok(StepOutcome::Continue)
            }
            FastOp::Gosub { pc, plan } => self.plan_exec_gosub(st, *pc, plan.target, &plan.args),
            FastOp::GosubDynamic { pc, plan } => {
                self.plan_exec_gosub_dynamic(st, *pc, &plan.label, &plan.args)
            }
            FastOp::Return { pc, plan } => self.plan_exec_return(st, *pc, &plan.values),
            FastOp::Go {
                pc,
                target,
                base_a,
                base_b,
                empty_ok,
            } => self.plan_exec_go(st, *pc, *target, *base_a, *base_b, *empty_ok),
            FastOp::GoDynamic { pc, plan } => {
                self.plan_exec_go_dynamic(st, *pc, &plan.label)
            }
        }
    }

    /// `CG[ID,LINT]` 专用快路径:纯字符串拼接写复用缓冲 + 纯整数 LINT,直通
    /// 宿主快路径;形态不符或宿主不接管时回落通用 [`Self::plan_exec_domain_call`]。
    #[inline]
    fn plan_exec_cg_lint(
        &mut self,
        st: &ExecState,
        plan: &CgLintPlan,
    ) -> Result<StepOutcome, VmError> {
        if self.prof_commands || self.graphics_host.is_none() {
            return self.plan_exec_domain_call(
                st,
                crate::event::Domain::Graphics,
                "CG",
                &plan.args,
            );
        }
        let mut scratch = std::mem::take(&mut self.cg_id_scratch);
        let id_ok = self.eval_plan_str_concat_into(
            st,
            plan.args[0].expr.ops.as_ref(),
            &mut scratch,
        );
        let lint = if id_ok {
            self.eval_plan_int_pure(st, &plan.args[1].expr)
        } else {
            None
        };
        let fast_ok = match (id_ok, lint) {
            (true, Some(lint)) => {
                let frame = self.frame();
                let script = Some(self.cur_script);
                let pc = Some(self.cur_pc);
                self.graphics_host
                    .as_mut()
                    .is_some_and(|host| {
                        host.apply_cg_lint_fast(&scratch, lint, frame, script, pc)
                    })
            }
            _ => false,
        };
        self.cg_id_scratch = scratch;
        if fast_ok {
            return Ok(StepOutcome::Continue);
        }
        // 快路径未接管:回落通用域路径(纯表达式无副作用,重新求值结果一致)。
        self.plan_exec_domain_call(
            st,
            crate::event::Domain::Graphics,
            "CG",
            &plan.args,
        )
    }

    /// 通用 Graphics/Window 域命令执行:预编译窗口求值 → 复用参数缓冲 →
    /// 同步图形宿主(无宿主时按 `emit_domain_borrowed` 同口径入队事件)。
    fn plan_exec_domain_call(
        &mut self,
        st: &ExecState,
        domain: crate::event::Domain,
        name: &str,
        plans: &[DomainArgPlan],
    ) -> Result<StepOutcome, VmError> {
        let dbg_start = self.prof_commands.then(Instant::now);
        let mut args = std::mem::take(&mut self.domain_args_scratch);
        args.clear();
        for plan in plans {
            // 与参考 `eval_arg_windows` 一致:窗口求值失败只省略该参数。
            let Ok(value) = self.eval_plan_expr(st, &plan.expr) else {
                continue;
            };
            let (value, offset) =
                crate::vm::handlers::helpers::compose_window_arg(plan.comp, value);
            let mut arg = crate::event::ArgValue::new(plan.slot, value);
            arg.offset = offset;
            args.push(arg);
        }
        let dbg_args = dbg_start.map(|_| Instant::now());
        let frame = self.frame();
        let script = Some(self.cur_script);
        let pc = Some(self.cur_pc);
        if let Some(host) = self.graphics_host.as_mut() {
            host.apply_domain(domain, name, &args, frame, script, pc);
            if let (Some(start), Some(t_args)) = (dbg_start, dbg_args) {
                let done = Instant::now();
                let total_us = done.duration_since(start).as_micros();
                if total_us > 100 {
                    static PRINTS: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    let n = PRINTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if n < 40 {
                        log::debug!(
                            target: "yu-rt::domain",
                            "[vmdomdbg] name={} args={} total={}us args_us={}us apply_us={}us",
                            name,
                            args.len(),
                            total_us,
                            t_args.duration_since(start).as_micros(),
                            done.duration_since(t_args).as_micros()
                        );
                    }
                }
            }
            args.clear();
            self.domain_args_scratch = args;
            return Ok(StepOutcome::Continue);
        }
        self.emit_domain(domain, name.to_string(), args);
        self.domain_args_scratch = Vec::new();
        Ok(StepOutcome::Continue)
    }

    /// 取出脚本的共享 Plan(把 `plan_last` 移出,避免每条命令 Rc clone)。
    /// 调用方执行完需放回 `plan_last`;脚本切换时旧句柄仍由 `plan_cache` 持有。
    fn take_plan_for_step(
        &mut self,
        script_id: u32,
    ) -> Option<std::rc::Rc<CompiledScript>> {
        if let Some((id, plan)) = self.plan_last.take() {
            if id == script_id {
                return Some(plan);
            }
            self.plan_last = Some((id, plan));
        }
        if self.plan_failed.contains(&script_id) {
            return None;
        }
        if let Some(plan) = self.plan_cache.get(&script_id).cloned() {
            return Some(plan);
        }
        if self.ensure_script(script_id).is_err() {
            return None;
        }
        let fp = self.plan_fingerprint(script_id);
        let ctx = CompileContext {
            schema: SCHEMA_VERSION,
            fingerprint: fp,
            record_debug: false,
        };
        match self.compile_script_plan(script_id, &ctx) {
            Ok(plan) => {
                let plan = std::rc::Rc::new(plan);
                self.plan_cache.insert(script_id, std::rc::Rc::clone(&plan));
                Some(plan)
            }
            Err(_) => {
                self.plan_failed.insert(script_id);
                None
            }
        }
    }

    /// 诊断用:返回脚本已编译出的常量循环紧致执行计划数量。
    pub fn plan_tight_loop_count(&mut self, script_id: u32) -> Option<usize> {
        if self.plan_failed.contains(&script_id) {
            return None;
        }
        let plan = self.plan_for_script(script_id)?;
        Some(plan.tight_loops.iter().filter(|slot| slot.is_some()).count())
    }

    /// 诊断用:返回脚本已编译出的简单 IF 紧致执行计划数量。
    pub fn plan_tight_if_count(&mut self, script_id: u32) -> Option<usize> {
        if self.plan_failed.contains(&script_id) {
            return None;
        }
        let plan = self.plan_for_script(script_id)?;
        Some(plan.tight_ifs.iter().filter(|slot| slot.is_some()).count())
    }

    /// 诊断用:返回脚本已编译出的小循环块数量。
    pub fn plan_block_loop_count(&mut self, script_id: u32) -> Option<usize> {
        if self.plan_failed.contains(&script_id) {
            return None;
        }
        let plan = self.plan_for_script(script_id)?;
        Some(plan.block_loops.iter().filter(|slot| slot.is_some()).count())
    }

    /// 诊断用:返回脚本已编译出的小 IF 分支块数量。
    pub fn plan_block_if_count(&mut self, script_id: u32) -> Option<usize> {
        if self.plan_failed.contains(&script_id) {
            return None;
        }
        let plan = self.plan_for_script(script_id)?;
        Some(plan.block_ifs.iter().filter(|slot| slot.is_some()).count())
    }

    /// 诊断/差分测试用:惰性编译脚本并返回 `(全部 op 数, 非 Slow op 数)`。
    pub fn plan_ir_summary(&mut self, script_id: u32) -> Option<(usize, usize)> {
        if self.plan_failed.contains(&script_id) {
            return None;
        }
        let plan = self.plan_for_script(script_id)?;
        Some((
            plan.ops.len(),
            plan.ops.iter().filter(|op| !op.is_slow()).count(),
        ))
    }

    /// 计算/取脚本无关的指纹模板(只在表/语义/翻译变化后重算一次)。
    fn plan_fp_base(&mut self) -> ScriptFingerprint {
        if let Some(base) = &self.plan_fp_base {
            return base.clone();
        }
        let mut hash = 0xcbf29ce484222325u64;
        fn mix_str(h: &mut u64, s: &str) {
            for b in s.as_bytes() {
                *h ^= u64::from(*b);
                *h = h.wrapping_mul(0x100000001b3);
            }
        }
        mix_str(&mut hash, &format!("{:?}", self.semantics()));
        // 内容/长度摘要(表启动后不变;避免把 len 当成完整失效证据)。
        let yscm_fingerprint = {
            let mut h = 0xcbf29ce484222325u64;
            for cmd in &self.tables.boot.yscm.commands {
                mix_str(&mut h, &cmd.name);
                for p in &cmd.params {
                    mix_str(&mut h, &p.name);
                    mix_str(&mut h, &format!("{:?}", p.kind));
                    h ^= u64::from(p.checker);
                    h = h.wrapping_mul(0x100000001b3);
                }
            }
            h ^ self.tables.boot.yscm.commands.len() as u64
        };
        let ysv_abi_fingerprint = {
            let mut h = 0xcbf29ce484222325u64;
            for v in &self.tables.boot.sysvars.decls {
                mix_str(&mut h, &v.name);
                h ^= u64::from(v.value_type);
                h = h.wrapping_mul(0x100000001b3);
                for d in &v.dims {
                    h ^= u64::from(*d);
                    h = h.wrapping_mul(0x100000001b3);
                }
            }
            h ^ self.tables.boot.sysvars.decls.len() as u64
        };
        let yslb_fingerprint = {
            let mut h = 0xcbf29ce484222325u64;
            for l in self.tables.boot.labels.iter() {
                for b in &l.name_bytes {
                    h ^= u64::from(*b);
                    h = h.wrapping_mul(0x100000001b3);
                }
                h ^= u64::from(l.script_id);
                h = h.wrapping_mul(0x100000001b3);
                h ^= u64::from(l.pc);
                h = h.wrapping_mul(0x100000001b3);
            }
            h ^ self.tables.boot.labels.len() as u64
        };
        let base = ScriptFingerprint {
            script_id: 0,
            script_bytes: 0,
            yscm_fingerprint,
            ysv_abi_fingerprint,
            yslb_fingerprint,
            semantic_profile: hash,
            codec: self.script_codec as u32,
            sjis_lead_remap: self.sjis_lead_remap,
            data_loose: self.data_loose,
            translation_fingerprint: self.translation_rev,
        };
        self.plan_fp_base = Some(base.clone());
        base
    }

    fn plan_fingerprint(&mut self, script_id: u32) -> ScriptFingerprint {
        let mut fp = self.plan_fp_base();
        fp.script_id = script_id;
        fp.script_bytes = self
            .tables
            .script(script_id)
            .map(|s| s.pool().len() as u64)
            .unwrap_or(0);
        fp
    }

    /// 取/惰性编译一个脚本的 Plan(诊断/摘要入口;执行路径直接用
    /// `take_plan_for_step` 避免逐命令 Rc clone)。
    fn plan_for_script(&mut self, script_id: u32) -> Option<std::rc::Rc<CompiledScript>> {
        let plan = self.take_plan_for_step(script_id)?;
        self.plan_last = Some((script_id, std::rc::Rc::clone(&plan)));
        Some(plan)
    }

    fn compile_script_plan(
        &mut self,
        script_id: u32,
        ctx: &CompileContext,
    ) -> Result<CompiledScript, Diag> {
        self.ensure_script(script_id)?;
        let group_count = self
            .tables
            .script(script_id)
            .map(|s| s.group_count())
            .unwrap_or(0);
        let mut ops = Vec::with_capacity(group_count);
        let mut commands: Vec<Option<std::rc::Rc<Cmd>>> = Vec::with_capacity(group_count);
        let mut ir_to_pc = Vec::with_capacity(group_count);
        let mut pc_to_ir = vec![None; group_count];
        let mut opcodes = Vec::with_capacity(group_count);
        let mut debug = Vec::new();
        let mut cmd = Cmd::default();
        for pc in 0..group_count {
            // 复用命令缓冲(窗口 Vec 容量);Slow 站点才 `take` 成独立 Rc,
            // 快速站点下轮 `fill_cmd` 直接覆盖全部字段。
            self.fill_cmd(script_id, pc as u32, &mut cmd)?;
            let kind = self
                .handler_of
                .get(usize::from(cmd.opcode))
                .copied()
                .unwrap_or(crate::vm::handlers::HandlerKind::Unknown);
            let ir_index = ops.len() as u32;
            let opcode = cmd.opcode;
            let debug_name = ctx.record_debug.then(|| cmd.name.clone());
            let op = self.compile_cmd_plan(pc as u32, &cmd, kind);
            let cmd_slot = if op.is_slow() {
                let rc = std::rc::Rc::new(std::mem::take(&mut cmd));
                self.insert_cmd_cache(script_id as usize, pc, &rc);
                Some(rc)
            } else {
                None
            };
            ir_to_pc.push(pc as u32);
            pc_to_ir[pc] = Some(ir_index);
            opcodes.push(opcode);
            if ctx.record_debug {
                debug.push(DebugSite {
                    opcode,
                    name: debug_name.unwrap_or_default(),
                    pc: pc as u32,
                    ir: ir_index,
                });
            }
            ops.push(op);
            commands.push(cmd_slot);
        }
        let tight_loops = self.build_tight_loops(&ops, &opcodes);
        let tight_ifs = self.build_tight_ifs(&ops, &opcodes);
        let block_loops = self.build_block_loops(&ops);
        let block_ifs = self.build_block_ifs(&ops, &tight_ifs);
        Ok(CompiledScript {
            schema: SCHEMA_VERSION,
            source_fp: ctx.fingerprint.clone(),
            ops,
            commands,
            opcodes,
            ir_to_pc,
            pc_to_ir,
            debug,
            tight_loops,
            tight_ifs,
            block_loops,
            block_ifs,
        })
    }

    /// 收集可整体执行的无 ELSE 简单 `IF ... IFEND`(体仅 LET 赋值)。
    fn build_tight_ifs(
        &self,
        ops: &[FastOp],
        opcodes: &[u8],
    ) -> Vec<Option<Box<TightIf>>> {
        const MAX_BODY_OPS: usize = 16;
        let mut out: Vec<Option<Box<TightIf>>> = vec![None; ops.len()];
        for (pc, op) in ops.iter().enumerate() {
            let FastOp::If {
                pc: _,
                cond,
                else_pc,
                end_pc,
            } = op
            else {
                continue;
            };
            if !cond.supported {
                continue;
            }
            let ifend_pc = *end_pc as usize;
            if ifend_pc <= pc + 1
                || !matches!(
                    ops.get(ifend_pc),
                    Some(FastOp::IfEnd { pc: p }) if *p as usize == ifend_pc
                )
            {
                continue;
            }
            let has_else = !(*else_pc == 0 || *else_pc == *end_pc);
            let build_body = |start: usize, end: usize| -> Option<Vec<TightOp>> {
                if end < start || end - start > MAX_BODY_OPS {
                    return None;
                }
                let mut body = Vec::with_capacity(end - start);
                for idx in start..end {
                    let opcode = opcodes.get(idx).copied().unwrap_or(u8::MAX);
                    body.push(tight_op_from_fast(&ops[idx], opcode)?);
                }
                Some(body)
            };
            let (body, else_body, else_pc_v) = if has_else {
                let ep = *else_pc as usize;
                if ep <= pc + 1
                    || ep >= ifend_pc
                    || !matches!(ops.get(ep - 1), Some(FastOp::IfBlend { .. }))
                    || !matches!(
                        ops.get(ep),
                        Some(FastOp::Else { cond: None, .. })
                    )
                {
                    continue;
                }
                let Some(body) = build_body(pc + 1, ep - 1) else {
                    continue;
                };
                let Some(else_body) = build_body(ep + 1, ifend_pc) else {
                    continue;
                };
                (body, else_body, ep as u32)
            } else {
                let Some(body) = build_body(pc + 1, ifend_pc) else {
                    continue;
                };
                (body, Vec::new(), 0)
            };
            out[pc] = Some(Box::new(TightIf {
                pc: pc as u32,
                ifend_pc: ifend_pc as u32,
                else_pc: else_pc_v,
                cond: cond.clone(),
                body,
                else_body,
            }));
        }
        out
    }

    /// 收集可整体执行的纯 LET `LOOP ... LOOPEND`(限额为常量或纯整数表达式)。
    fn build_tight_loops(
        &self,
        ops: &[FastOp],
        opcodes: &[u8],
    ) -> Vec<Option<Box<TightLoop>>> {
        const MAX_BODY_OPS: usize = 16;
        let mut out: Vec<Option<Box<TightLoop>>> = vec![None; ops.len()];
        for (pc, op) in ops.iter().enumerate() {
            let FastOp::Loop {
                limit: Some(limit),
                end_pc,
                ..
            } = op
            else {
                continue;
            };
            let Some(loop_limit) = tight_loop_limit_from_expr(limit) else {
                continue;
            };
            let end_pc = *end_pc as usize;
            if end_pc <= pc || !matches!(ops.get(end_pc), Some(FastOp::LoopEnd { .. })) {
                continue;
            }
            let body_len = end_pc - pc - 1;
            if body_len == 0 || body_len > MAX_BODY_OPS {
                continue;
            }
            let mut body = Vec::with_capacity(body_len);
            let mut scalar_writes = 0usize;
            let mut eligible = true;
            for offset in 1..=body_len {
                let idx = pc + offset;
                let opcode = opcodes.get(idx).copied().unwrap_or(u8::MAX);
                let item = match &ops[idx] {
                    FastOp::LetScalar {
                        dst,
                        op: AssignOp::Set,
                        rhs,
                        ..
                    } if tight_scalar_rhs(rhs) => {
                        scalar_writes += 1;
                        Some(TightOp::LetScalarInt {
                            dst: *dst,
                            rhs: rhs.clone(),
                            opcode,
                        })
                    }
                    FastOp::LetArray {
                        dst,
                        op: AssignOp::Set,
                        rhs,
                        ..
                    } if dst.indices.len() <= 8 => {
                        if let [ExprOp::PushStr(bytes)] = rhs.ops.as_ref() {
                            Some(TightOp::LetArrayStrConst {
                                dst: dst.var,
                                indices: dst.indices.clone(),
                                bytes: bytes.clone(),
                                opcode,
                            })
                        } else if tight_array_access_shape(rhs) {
                            Some(TightOp::LetArrayCopy {
                                dst: dst.var,
                                indices: dst.indices.clone(),
                                rhs: rhs.clone(),
                                opcode,
                            })
                        } else if tight_scalar_rhs(rhs) {
                            Some(TightOp::LetArrayIntValue {
                                dst: dst.var,
                                indices: dst.indices.clone(),
                                rhs: rhs.clone(),
                                opcode,
                            })
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                match item {
                    Some(item) => body.push(item),
                    None => {
                        eligible = false;
                        break;
                    }
                }
            }
            if !eligible || scalar_writes > 12 {
                continue;
            }
            out[pc] = Some(Box::new(TightLoop {
                pc: pc as u32,
                end_pc: end_pc as u32,
                limit: loop_limit,
                body,
            }));
        }
        out
    }

    /// 收集小循环块:循环体只含非控制/非让出 FastOp(与纯 LET 紧致循环并行,
    /// 批处理优先尝试 `tight_loops`,失败/不适用时再走本块)。
    fn build_block_loops(&self, ops: &[FastOp]) -> Vec<Option<Box<BlockLoop>>> {
        const MAX_BODY_OPS: usize = 16;
        let mut out: Vec<Option<Box<BlockLoop>>> = vec![None; ops.len()];
        for (pc, op) in ops.iter().enumerate() {
            let FastOp::Loop {
                limit: Some(limit),
                end_pc,
                ..
            } = op
            else {
                continue;
            };
            let Some(limit) = tight_loop_limit_from_expr(limit) else {
                continue;
            };
            let end_pc = *end_pc as usize;
            if end_pc <= pc || !matches!(ops.get(end_pc), Some(FastOp::LoopEnd { .. })) {
                continue;
            }
            let body_len = end_pc - pc - 1;
            if body_len == 0 || body_len > MAX_BODY_OPS {
                continue;
            }
            if !(pc + 1..end_pc).all(|idx| block_op_supported(&ops[idx])) {
                continue;
            }
            out[pc] = Some(Box::new(BlockLoop {
                pc: pc as u32,
                end_pc: end_pc as u32,
                limit,
                body_start: (pc + 1) as u32,
                body_end: end_pc as u32,
            }));
        }
        out
    }

    /// 收集简单 IF 分支块:条件纯整数可快求值,分支体只含非控制/非让出
    /// FastOp;已有纯 LET `tight_ifs` 的站点不重复生成。
    fn build_block_ifs(
        &self,
        ops: &[FastOp],
        tight_ifs: &[Option<Box<TightIf>>],
    ) -> Vec<Option<Box<BlockIf>>> {
        const MAX_BODY_OPS: usize = 16;
        let mut out: Vec<Option<Box<BlockIf>>> = vec![None; ops.len()];
        for (pc, op) in ops.iter().enumerate() {
            if tight_ifs.get(pc).is_some_and(|slot| slot.is_some()) {
                continue;
            }
            let FastOp::If {
                cond,
                else_pc,
                end_pc,
                ..
            } = op
            else {
                continue;
            };
            if !cond.supported || !tight_expr_ops_are_pure_int(&cond.ops) {
                continue;
            }
            let ifend_pc = *end_pc as usize;
            if ifend_pc <= pc + 1
                || !matches!(
                    ops.get(ifend_pc),
                    Some(FastOp::IfEnd { pc: p }) if *p as usize == ifend_pc
                )
            {
                continue;
            }
            let has_else = !(*else_pc == 0 || *else_pc == *end_pc);
            let (body_start, body_end, else_start, else_end, else_pc_v) = if has_else {
                let ep = *else_pc as usize;
                if ep <= pc + 1
                    || ep >= ifend_pc
                    || !matches!(ops.get(ep - 1), Some(FastOp::IfBlend { .. }))
                    || !matches!(ops.get(ep), Some(FastOp::Else { cond: None, .. }))
                {
                    continue;
                }
                let bstart = pc + 1;
                let bend = ep - 1;
                let estart = ep + 1;
                let eend = ifend_pc;
                if bend < bstart
                    || eend < estart
                    || bend - bstart > MAX_BODY_OPS
                    || eend - estart > MAX_BODY_OPS
                    || !(bstart..bend).all(|idx| block_op_supported(&ops[idx]))
                    || !(estart..eend).all(|idx| block_op_supported(&ops[idx]))
                {
                    continue;
                }
                (bstart, bend, estart, eend, ep as u32)
            } else {
                let bstart = pc + 1;
                let bend = ifend_pc;
                if bend < bstart
                    || bend - bstart > MAX_BODY_OPS
                    || !(bstart..bend).all(|idx| block_op_supported(&ops[idx]))
                {
                    continue;
                }
                (bstart, bend, 0, 0, 0)
            };
            out[pc] = Some(Box::new(BlockIf {
                pc: pc as u32,
                ifend_pc: ifend_pc as u32,
                else_pc: else_pc_v,
                cond: cond.clone(),
                body_start: body_start as u32,
                body_end: body_end as u32,
                else_start: else_start as u32,
                else_end: else_end as u32,
            }));
        }
        out
    }

    /// 变量引用 → Plan 槽(目标/左值路径:拒绝系统变量与 legacy/未知空间,
    /// 由参考解释器处理这些需要版本门控的分支)。
    fn plan_var_ref(&self, var: VarRef) -> Option<VarSlotRef> {
        if var.id < self.sys_count {
            return None;
        }
        self.plan_expr_var_ref(var)
    }

    /// 表达式读取用变量引用(允许系统变量;legacy/未知前缀仍回退参考路径
    /// 以保证 `$@`/声明类型归一化语义逐位一致)。
    fn plan_expr_var_ref(&self, var: VarRef) -> Option<VarSlotRef> {
        if var.space.is_legacy() || matches!(var.space, VarSpace::Other(_)) {
            return None;
        }
        Some(VarSlotRef {
            slot: u32::from(var.id),
            space: var.space.prefix(),
        })
    }

    /// lvalue 槽引用(允许 legacy/`#`/`` ` `` 前缀:引用槽判定需要原始
    /// space 与 id;`store.slot` 对 legacy 与 `@`/`$` 使用同一稠密表)。
    fn plan_lvalue_var_ref(&self, var: VarRef) -> Option<VarSlotRef> {
        if matches!(var.space, VarSpace::Other(_)) {
            return None;
        }
        Some(VarSlotRef {
            slot: u32::from(var.id),
            space: var.space.prefix(),
        })
    }

    fn compile_simple_ops(&self, simple: crate::expr::SimpleExpr) -> Option<Vec<ExprOp>> {
        let var = |v: VarRef| -> Option<ExprOp> {
            self.plan_expr_var_ref(v).map(ExprOp::LoadVar)
        };
        let mut ops = Vec::new();
        match simple {
            crate::expr::SimpleExpr::Const(v) => ops.push(ExprOp::PushInt(v)),
            crate::expr::SimpleExpr::Var(v) => ops.push(var(v)?),
            crate::expr::SimpleExpr::VarOpConst {
                var: v,
                op,
                value,
            } => {
                ops.push(var(v)?);
                ops.push(ExprOp::PushInt(value));
                ops.push(expr_op_for_byte(op)?);
            }
            crate::expr::SimpleExpr::ConstOpVar {
                value,
                op,
                var: v,
            } => {
                ops.push(ExprOp::PushInt(value));
                ops.push(var(v)?);
                ops.push(expr_op_for_byte(op)?);
            }
            crate::expr::SimpleExpr::VarOpVar { lhs, op, rhs } => {
                ops.push(var(lhs)?);
                ops.push(var(rhs)?);
                ops.push(expr_op_for_byte(op)?);
            }
        }
        Some(ops)
    }

    /// 把完整解码表达式流编译成 ExprProgram。只接受语义确定的子集:
    /// 常量/字符串、用户与系统变量取值、数组引用/取值、二元运算、
    /// 一元负号与 `cast_to_int/cast_to_str`;遇到其它操作码返回 `None`
    /// (整条命令回退参考解释器,保持逐条等价)。
    ///
    /// 编译期静态验证栈形状(拒绝实参缺席/落错深度的畸形窗口,让参考
    /// 解释器处理它们并保留原始诊断)。
    fn compile_expr_ops(
        &self,
        instrs: &[crate::expr::RawInstr],
        int_flavor: bool,
    ) -> Option<Vec<ExprOp>> {
        let (ops, kinds) = self.compile_raw_ops(instrs, int_flavor)?;
        if kinds.len() != 1 || kinds[0] {
            return None;
        }
        Some(ops)
    }

    /// 通用左值窗口:首条是基址引用,其余指令构成下标计算栈程序;末条
    /// `0x29` 是左值标记(剥离)。与参考 `eval_lvalue_instrs_with` 同形。
    fn compile_lvalue_ops(&self, instrs: &[crate::expr::RawInstr]) -> Option<Vec<ExprOp>> {
        let first = instrs.first()?;
        if !matches!(first.op, 0x56 | 0x76) || first.payload.len() != 3 {
            return None;
        }
        let base = VarRef::new(
            VarSpace::from_prefix(first.payload[0]),
            u16::from_le_bytes([first.payload[1], first.payload[2]]),
        );
        let _ = self.plan_var_ref(base)?;
        let body = match instrs.last() {
            Some(last) if last.op == 0x29 => &instrs[..instrs.len() - 1],
            _ => instrs,
        };
        let (ops, kinds) = self.compile_raw_ops(body, false)?;
        if kinds.first() != Some(&true)
            || kinds.len() < 1
            || kinds.iter().skip(1).any(|is_ref| *is_ref)
        {
            return None;
        }
        Some(ops)
    }

    fn compile_raw_ops(
        &self,
        instrs: &[crate::expr::RawInstr],
        int_flavor: bool,
    ) -> Option<(Vec<ExprOp>, Vec<bool>)> {
        let raw_var = |ins: &crate::expr::RawInstr| -> Option<VarRef> {
            if ins.payload.len() != 3 {
                return None;
            }
            Some(VarRef::new(
                VarSpace::from_prefix(ins.payload[0]),
                u16::from_le_bytes([ins.payload[1], ins.payload[2]]),
            ))
        };
        let mut ops = Vec::with_capacity(instrs.len());
        // true = 栈上是变量引用(PushRef);false = 值。
        let mut kinds: Vec<bool> = Vec::new();
        for ins in instrs {
            match ins.op {
                0x42 if ins.payload.len() == 1 => {
                    ops.push(ExprOp::PushInt(i64::from(ins.payload[0] as i8)));
                    kinds.push(false);
                }
                0x57 if ins.payload.len() == 2 => {
                    ops.push(ExprOp::PushInt(i64::from(i16::from_le_bytes([
                        ins.payload[0],
                        ins.payload[1],
                    ]))));
                    kinds.push(false);
                }
                0x49 if ins.payload.len() == 4 => {
                    ops.push(ExprOp::PushInt(i64::from(i32::from_le_bytes([
                        ins.payload[0],
                        ins.payload[1],
                        ins.payload[2],
                        ins.payload[3],
                    ]))));
                    kinds.push(false);
                }
                0x4c if ins.payload.len() == 8 => {
                    let mut b = [0u8; 8];
                    b.copy_from_slice(&ins.payload);
                    ops.push(ExprOp::PushInt(i64::from_le_bytes(b)));
                    kinds.push(false);
                }
                0x46 if ins.payload.len() == 8 => {
                    let mut b = [0u8; 8];
                    b.copy_from_slice(&ins.payload);
                    let v = f64::from_bits(u64::from_le_bytes(b));
                    if int_flavor {
                        ops.push(ExprOp::PushInt(v as i64));
                    } else {
                        ops.push(ExprOp::PushFloat(v));
                    }
                    kinds.push(false);
                }
                0x4d => {
                    let bytes = crate::expr::decode_string_literal_with(
                        &ins.payload,
                        self.script_codec,
                    )
                    .ok()?;
                    ops.push(ExprOp::PushStr(bytes));
                    kinds.push(false);
                }
                0x48 => {
                    let slot = self.plan_expr_var_ref(raw_var(ins)?)?;
                    ops.push(ExprOp::LoadVar(slot));
                    kinds.push(false);
                }
                0x56 | 0x76 => {
                    let slot = self.plan_expr_var_ref(raw_var(ins)?)?;
                    ops.push(ExprOp::PushRef(slot));
                    kinds.push(true);
                }
                0x29 => {
                    let at = kinds.iter().rposition(|is_ref| *is_ref)?;
                    if kinds[at + 1..].iter().any(|is_ref| *is_ref) {
                        return None;
                    }
                    kinds.truncate(at);
                    kinds.push(false);
                    ops.push(ExprOp::ArrayLoad);
                }
                0x2c => {}
                op @ (0x21 | 0x25 | 0x26 | 0x2a | 0x2b | 0x2d | 0x2f | 0x3c | 0x3d | 0x3e
                | 0x41 | 0x4f | 0x53 | 0x5a | 0x5e | 0x7c) => {
                    if kinds.len() < 2 {
                        return None;
                    }
                    kinds.pop();
                    kinds.pop();
                    kinds.push(false);
                    ops.push(expr_op_for_byte(op)?);
                }
                0x52 => {
                    if kinds.is_empty() {
                        return None;
                    }
                    ops.push(ExprOp::Neg);
                }
                0x69 => {
                    if kinds.is_empty() {
                        return None;
                    }
                    ops.push(ExprOp::ToInt);
                }
                0x73 => {
                    if kinds.is_empty() {
                        return None;
                    }
                    ops.push(ExprOp::ToStr);
                }
                _ => return None,
            }
        }
        Some((ops, kinds))
    }

    fn compile_expr_window(
        &self,
        w: &CmdWindow,
        int_flavor: bool,
    ) -> Option<ExprProgram> {
        if let Some(value) = &w.const_value {
            if int_flavor {
                return value.to_int_param().ok().map(|v| ExprProgram {
                    ops: vec![ExprOp::PushInt(v)].into_boxed_slice(),
                    supported: true,
                    int_flavor: true,
                });
            }
            let op = match value {
                Value::Int(v) => ExprOp::PushInt(*v),
                Value::Float(v) => ExprOp::PushFloat(*v),
                Value::Str(b) => ExprOp::PushStr(b.clone()),
            };
            return Some(ExprProgram {
                ops: vec![op].into_boxed_slice(),
                supported: true,
                int_flavor: false,
            });
        }
        if let Some(simple) = w.simple {
            let mut ops = self.compile_simple_ops(simple)?;
            let int_flavor = if int_flavor {
                // 官方 `eval_window_int` 对 simple 走 `eval_simple(...).to_int_param()`。
                ops.push(ExprOp::ToIntParam);
                false
            } else {
                false
            };
            return Some(ExprProgram {
                ops: ops.into_boxed_slice(),
                supported: true,
                int_flavor,
            });
        }
        let instrs = w.instrs.as_deref()?;
        let ops = self.compile_expr_ops(instrs, int_flavor)?;
        Some(ExprProgram {
            ops: ops.into_boxed_slice(),
            supported: true,
            int_flavor,
        })
    }

    fn compile_index_plan(&self, expr: &crate::expr::IndexExpr) -> Option<IndexPlan> {
        Some(match *expr {
            crate::expr::IndexExpr::Const(v) => IndexPlan::Const(v),
            crate::expr::IndexExpr::Var(v) => IndexPlan::Var(self.plan_expr_var_ref(v)?),
            crate::expr::IndexExpr::VarOpConst { var, op, value } => {
                if expr_op_for_byte(op).is_none() {
                    return None;
                }
                IndexPlan::VarOpConst {
                    var: self.plan_expr_var_ref(var)?,
                    op,
                    value,
                }
            }
        })
    }

    /// 编译 `CmdWindow` 的预编译左值计划(`lvalue_plan` → `LValueRef`)。
    fn plan_exec_varinfo(
        &mut self,
        st: &mut ExecState,
        names: &[String],
        args: &[VarinfoArgPlan],
    ) -> Result<StepOutcome, VmError> {
        let mut set: Option<crate::expr::LValue> = None;
        let mut target: Option<crate::expr::LValue> = None;
        let mut op: Option<(u8, i64)> = None;
        let mut inert_stub: Option<&'static str> = None;
        let mut flags: smallvec::SmallVec<[(u8, i64); 8]> = smallvec::SmallVec::new();
        for arg in args {
            match arg {
                VarinfoArgPlan::Set(lv) => {
                    set = Some(self.plan_eval_lvalue(st, lv)?);
                }
                VarinfoArgPlan::Let(lv) => {
                    target = Some(self.plan_eval_lvalue(st, lv)?);
                }
                VarinfoArgPlan::Flag { slot, expr } => {
                    let v = self.eval_plan_expr(st, expr)?;
                    if let Some(n) = v.as_int() {
                        self.varinfo_record_flag(
                            names,
                            *slot,
                            n,
                            &mut flags,
                            &mut op,
                            &mut inert_stub,
                        );
                    }
                }
            }
        }
        self.varinfo_apply(
            st,
            names,
            set,
            target,
            &flags,
            op,
            inert_stub,
            crate::vm::handlers::VarinfoNeedle::Plan(args),
        )
    }

    fn plan_exec_varact(
        &mut self,
        st: &mut ExecState,
        plan: &crate::vm::VaractPlan,
        args: &[VaractArgPlan],
    ) -> Result<StepOutcome, VmError> {
        self.note_varact_call();
        if self.prof_commands {
            *self
                .prof_varact_sites
                .entry((self.cur_script, self.cur_pc))
                .or_insert(0) += 1;
        }
        let mut set: Option<crate::expr::LValue> = None;
        let mut letv: Option<crate::expr::LValue> = None;
        let mut flags: smallvec::SmallVec<[(u8, i64); 8]> = smallvec::SmallVec::new();
        for arg in args {
            match arg {
                VaractArgPlan::Set(target) => {
                    set = Some(self.plan_eval_lvalue(st, target)?);
                }
                VaractArgPlan::Let(target) => {
                    letv = Some(self.plan_eval_lvalue(st, target)?);
                }
                VaractArgPlan::Flag { slot, expr } => {
                    let v = self.eval_plan_expr(st, expr)?;
                    if let Some(n) = v.as_int() {
                        flags.push((*slot, n));
                    }
                }
            }
        }
        self.varact_apply(st, plan, set, letv, &flags)
    }

    fn compile_lvalue_ref(&self, w: &CmdWindow) -> Option<LValueRef> {
        let plan = w.lvalue_plan.as_ref()?;
        let var = self.plan_lvalue_var_ref(plan.var)?;
        let mut indices = Vec::with_capacity(plan.indices.len());
        for index in &plan.indices {
            indices.push(self.compile_index_plan(index)?);
        }
        Some(LValueRef { var, indices })
    }

    /// `CG[ID,LINT]` 双窗口专用形态:参数槽必须依次是 ID/LINT、无复合偏移、
    /// 窗口可编译;任一条件不满足返回 `None` 走通用 `DomainCall`。
    fn compile_cg_lint_plan(&self, cmd: &Cmd) -> Option<CgLintPlan> {
        if cmd.windows.len() != 2 {
            return None;
        }
        let mut args = Vec::with_capacity(2);
        for (index, w) in cmd.windows.iter().enumerate() {
            if w.rec.length == 0 || w.eval_fails {
                return None;
            }
            let comp = w.rec.slot >> 8;
            if comp != 0 {
                return None;
            }
            let name = cmd
                .param_names
                .get(usize::from(w.rec.kind))
                .map(String::as_str)?;
            if name != if index == 0 { "ID" } else { "LINT" } {
                return None;
            }
            let expr = self.compile_expr_window(w, false)?;
            args.push(DomainArgPlan {
                slot: w.rec.kind,
                comp,
                expr,
            });
        }
        let args: [DomainArgPlan; 2] = args.try_into().ok()?;
        Some(CgLintPlan { args })
    }

    /// 求值 Plan 预编译左值(与参考 `Evaluator::eval_lvalue_plan` 同口径)。
    fn plan_eval_lvalue(
        &mut self,
        st: &ExecState,
        lvalue: &LValueRef,
    ) -> Result<crate::expr::LValue, Diag> {
        let indices = self.eval_lvalue_indices(st, &lvalue.indices)?;
        Ok(crate::expr::LValue {
            var: lvalue.var.var_ref(),
            indices,
        })
    }

    fn plan_exec_info(
        &mut self,
        st: &mut ExecState,
        name: &str,
        params: &[String],
        args: &[InfoArgPlan],
    ) -> Result<StepOutcome, VmError> {
        let mut targets: smallvec::SmallVec<[crate::expr::LValue; 1]> =
            smallvec::SmallVec::new();
        let mut query_args: smallvec::SmallVec<[crate::event::ArgValue; 8]> =
            smallvec::SmallVec::new();
        for arg in args {
            match arg {
                InfoArgPlan::Let(target) => {
                    let lv = self.plan_eval_lvalue(st, target)?;
                    // 保持参考路径的无条件读取(诊断/惰性初始化副作用)。
                    let var = self.canonical_var(lv.var);
                    let _ = self.read_var(st, var, &lv.indices);
                    targets.push(lv);
                }
                InfoArgPlan::Value { slot, expr } => {
                    // 与参考 `op_info` 一致:窗口求值失败只省略该参数。
                    if let Ok(v) = self.eval_plan_expr(st, expr) {
                        query_args.push(crate::event::ArgValue::new(*slot, v));
                    }
                }
            }
        }
        self.info_apply(st, name, params, &targets, &query_args)
    }

    fn compile_cmd_plan(
        &mut self,
        pc: u32,
        cmd: &Cmd,
        kind: crate::vm::handlers::HandlerKind,
    ) -> FastOp {
        use crate::vm::handlers::HandlerKind as K;
        let slow = |reason: &str| FastOp::Slow {
            pc,
            reason: reason.to_string(),
        };
        match kind {
            K::Noop => FastOp::Noop { pc },
            K::If => {
                if cmd.windows.len() < 3 {
                    return slow("if.windows");
                }
                let Some(cond) = self.compile_expr_window(&cmd.windows[0], false) else {
                    return slow("if.cond");
                };
                FastOp::If {
                    pc,
                    cond,
                    else_pc: cmd.windows[1].rec.length,
                    end_pc: cmd.windows[2].rec.length,
                }
            }
            K::Else => {
                if cmd.windows.is_empty() {
                    return FastOp::Else {
                        pc,
                        cond: None,
                        next_pc: 0,
                        end_pc: 0,
                    };
                }
                if cmd.windows.len() < 3 {
                    return slow("else.windows");
                }
                let cond = if cmd.windows[0].payload.is_empty() {
                    None
                } else {
                    match self.compile_expr_window(&cmd.windows[0], false) {
                        Some(c) => Some(c),
                        None => return slow("else.cond"),
                    }
                };
                FastOp::Else {
                    pc,
                    cond,
                    next_pc: cmd.windows[1].rec.length,
                    end_pc: 0,
                }
            }
            K::Ifend => FastOp::IfEnd { pc },
            K::Ifblend => FastOp::IfBlend { pc },
            K::Loopbreak | K::Loopcontinue => {
                let level = match cmd.windows.first() {
                    Some(w) if !w.payload.is_empty() => {
                        match self.compile_expr_window(w, false) {
                            Some(expr) => Some(expr),
                            None => return slow("loopjump.level"),
                        }
                    }
                    _ => None,
                };
                FastOp::LoopJump {
                    pc,
                    level,
                    cont: matches!(kind, K::Loopcontinue),
                }
            }
            K::End => {
                let mut args = Vec::with_capacity(cmd.windows.len());
                for w in &cmd.windows {
                    if w.rec.length == 0 {
                        continue;
                    }
                    let Some(expr) = self.compile_expr_window(w, false) else {
                        return slow("end.arg");
                    };
                    args.push(EndArgPlan {
                        restart_kind: w.rec.kind == 0,
                        expr,
                    });
                }
                FastOp::End {
                    pc,
                    args: args.into_boxed_slice(),
                }
            }
            K::Wait => {
                let mut args = Vec::with_capacity(cmd.windows.len());
                for w in &cmd.windows {
                    if w.rec.length == 0 {
                        continue;
                    }
                    let Some(expr) = self.compile_expr_window(w, false) else {
                        return slow("wait.arg");
                    };
                    args.push(WaitArgPlan {
                        kind: w.rec.kind,
                        expr,
                    });
                }
                FastOp::Wait {
                    pc,
                    args: args.into_boxed_slice(),
                }
            }
            K::Varact => {
                let plan = match &cmd.varact_plan {
                    Some(plan) => plan.clone(),
                    None => {
                        crate::vm::handlers::build_varact_plan(&cmd.param_names, &cmd.windows)
                    }
                };
                let mut args = Vec::with_capacity(cmd.windows.len());
                for w in &cmd.windows {
                    if w.rec.length == 0 {
                        continue;
                    }
                    match w.rec.kind {
                        0 => {
                            let Some(target) = self.compile_lvalue_ref(w) else {
                                return slow("varact.set");
                            };
                            args.push(VaractArgPlan::Set(target));
                        }
                        1 => {
                            let Some(target) = self.compile_lvalue_ref(w) else {
                                return slow("varact.let");
                            };
                            args.push(VaractArgPlan::Let(target));
                        }
                        slot => {
                            let Some(expr) = self.compile_expr_window(w, false) else {
                                return slow("varact.flag");
                            };
                            args.push(VaractArgPlan::Flag { slot, expr });
                        }
                    }
                }
                FastOp::Varact {
                    pc,
                    plan: Box::new(VaractOpPlan {
                        plan: Box::new(plan),
                        args: args.into_boxed_slice(),
                    }),
                }
            }
            K::Varinfo => {
                let names = std::rc::Rc::clone(&cmd.param_names);
                let mut args = Vec::with_capacity(cmd.windows.len());
                for w in &cmd.windows {
                    if w.rec.length == 0 {
                        continue;
                    }
                    match w.rec.kind {
                        0 => {
                            let Some(target) = self.compile_lvalue_ref(w) else {
                                return slow("varinfo.set");
                            };
                            args.push(VarinfoArgPlan::Set(target));
                        }
                        1 => {
                            let Some(target) = self.compile_lvalue_ref(w) else {
                                return slow("varinfo.let");
                            };
                            args.push(VarinfoArgPlan::Let(target));
                        }
                        slot => {
                            let Some(expr) = self.compile_expr_window(w, false) else {
                                return slow("varinfo.flag");
                            };
                            args.push(VarinfoArgPlan::Flag { slot, expr });
                        }
                    }
                }
                FastOp::Varinfo {
                    pc,
                    plan: Box::new(VarinfoOpPlan {
                        names,
                        args: args.into_boxed_slice(),
                    }),
                }
            }
            K::Cginfo | K::Fontinfo | K::Windowinfo | K::Ymvinfo => {
                let params = std::rc::Rc::clone(&cmd.param_names);
                let mut args = Vec::with_capacity(cmd.windows.len());
                for w in &cmd.windows {
                    if w.rec.length == 0 {
                        continue;
                    }
                    let pname = params
                        .get(usize::from(w.rec.kind))
                        .map(String::as_str)
                        .unwrap_or("");
                    if pname == "LET" {
                        let Some(target) = self.compile_lvalue_ref(w) else {
                            return slow("info.let");
                        };
                        args.push(InfoArgPlan::Let(target));
                    } else {
                        let Some(expr) = self.compile_expr_window(w, false) else {
                            return slow("info.expr");
                        };
                        args.push(InfoArgPlan::Value {
                            slot: w.rec.kind,
                            expr,
                        });
                    }
                }
                FastOp::Info {
                    pc,
                    plan: Box::new(InfoOpPlan {
                        name: cmd.name.clone(),
                        params,
                        args,
                    }),
                }
            }
            K::Word => {
                let Some(w) = cmd.windows.first() else {
                    return slow("word.window");
                };
                FastOp::Word {
                    pc,
                    payload: w.payload.clone().into_boxed_slice(),
                }
            }
            K::ReturnCode => {
                let (line_id, packed_line, next_voice) = match cmd.windows.first() {
                    Some(w) => {
                        let id = u32::from(w.rec.kind) | (u32::from(w.rec.flag) << 8);
                        (id, id | (u32::from(w.rec.slot) << 16), w.rec.length)
                    }
                    None => (0, 0, 0),
                };
                FastOp::ReturnCode {
                    pc,
                    line_id,
                    packed_line,
                    next_voice,
                }
            }
            K::Domain(domain)
                if matches!(
                    domain,
                    crate::event::Domain::Graphics | crate::event::Domain::Window
                ) && cmd.name != "FONT"
                    && self.graphics_host.is_some() =>
            {
                if domain == crate::event::Domain::Graphics && cmd.name == "CG" {
                    if let Some(plan) = self.compile_cg_lint_plan(cmd) {
                        return FastOp::CgLint {
                            pc,
                            plan: Box::new(plan),
                        };
                    }
                }
                // 仅编译图形/窗口域的通用参数路径;FONT 还做文本状态同步,
                // 无宿主/测试路径也不走快路径(保持事件/诊断完全一致)。
                let mut args = Vec::with_capacity(cmd.windows.len());
                for w in &cmd.windows {
                    if w.rec.length == 0 || w.eval_fails {
                        continue;
                    }
                    let Some(expr) = self.compile_expr_window(w, false) else {
                        return slow("domain.expr");
                    };
                    args.push(DomainArgPlan {
                        slot: w.rec.kind,
                        comp: w.rec.slot >> 8,
                        expr,
                    });
                }
                FastOp::DomainCall {
                    pc,
                    plan: Box::new(DomainCallPlan {
                        domain,
                        name: cmd.name.clone(),
                        args: args.into_boxed_slice(),
                    }),
                }
            }
            K::Loop => {
                if cmd.windows.len() < 2 {
                    return slow("loop.windows");
                }
                let limit = if cmd.windows[0].payload.is_empty() {
                    None
                } else {
                    match self.compile_expr_window(&cmd.windows[0], true) {
                        Some(e) => Some(e),
                        None => return slow("loop.limit"),
                    }
                };
                FastOp::Loop {
                    pc,
                    limit,
                    end_pc: cmd.windows[1].rec.length,
                }
            }
            K::Loopend => FastOp::LoopEnd {
                pc,
                body_pc: pc.wrapping_add(1),
            },
            K::Let => {
                if cmd.windows.len() != 2 {
                    return slow("let.windows");
                }
                let code = (cmd.windows[0].rec.slot >> 8) as u8;
                let Some(op) = AssignOp::from_code(code) else {
                    return slow("let.op");
                };
                let Some(rhs) = self.compile_expr_window(&cmd.windows[1], false) else {
                    return slow("let.rhs");
                };
                let Some(plan) = &cmd.windows[0].lvalue_plan else {
                    // 复杂左值(嵌套数组/多下标/复合索引):用通用栈程序,
                    // 与参考 `eval_lvalue_instrs_with` 同形。
                    let Some(instrs) = cmd.windows[0].instrs.as_deref() else {
                        return slow("let.lvalue");
                    };
                    let Some(lvalue) = self.compile_lvalue_ops(instrs) else {
                        return slow("let.lvalue");
                    };
                    return FastOp::LetComplex {
                        pc,
                        plan: Box::new(LetComplexPlan {
                            lvalue: lvalue.into_boxed_slice(),
                            op,
                            rhs,
                        }),
                    };
                };
                let Some(var) = self.plan_var_ref(plan.var) else {
                    return slow("let.var");
                };
                if plan.indices.is_empty() {
                    FastOp::LetScalar {
                        pc,
                        dst: var,
                        op,
                        rhs,
                    }
                } else {
                    let mut indices = Vec::with_capacity(plan.indices.len());
                    for index in &plan.indices {
                        match self.compile_index_plan(index) {
                            Some(e) => indices.push(e),
                            None => return slow("let.index"),
                        }
                    }
                    FastOp::LetArray {
                        pc,
                        dst: Box::new(LValueRef { var, indices }),
                        op,
                        rhs,
                    }
                }
            }
            K::Declare => {
                if cmd.windows.is_empty() || cmd.windows.len() > 2 {
                    return slow("declare.windows");
                }
                let ty = match cmd.name.as_str() {
                    "INT" | "S_INT" => 1u8,
                    "FLT" | "S_FLT" => 2u8,
                    "STR" | "S_STR" => 3u8,
                    _ => return slow("declare.name"),
                };
                let Some(plan) = &cmd.windows[0].lvalue_plan else {
                    return slow("declare.target");
                };
                if !plan.indices.is_empty() {
                    return slow("declare.array");
                }
                let Some(dst) = self.plan_var_ref(plan.var) else {
                    return slow("declare.var");
                };
                let mut init_slotref = None;
                if ty == 1
                    && self.semantics().ref_int_param
                        == crate::semantics::RefIntParamMode::SlotId
                    && cmd
                        .windows
                        .get(1)
                        .is_some_and(|w| w.lvalue_plan.is_some())
                {
                    let w = cmd.windows.get(1).expect("checked");
                    let Some(plan_lv) = &w.lvalue_plan else {
                        return slow("declare.slotref");
                    };
                    let Some(var) = self.plan_lvalue_var_ref(plan_lv.var) else {
                        return slow("declare.slotref.var");
                    };
                    let mut indices = Vec::with_capacity(plan_lv.indices.len());
                    for index in &plan_lv.indices {
                        match self.compile_index_plan(index) {
                            Some(e) => indices.push(e),
                            None => return slow("declare.slotref.index"),
                        }
                    }
                    init_slotref = Some(Box::new(LValueRef { var, indices }));
                }
                let init = match cmd.windows.get(1) {
                    Some(w) if !w.payload.is_empty() => {
                        match self.compile_expr_window(w, false) {
                            Some(e) => Some(e),
                            None => return slow("declare.init"),
                        }
                    }
                    _ => None,
                };
                FastOp::DeclareScalar {
                    pc,
                    plan: Box::new(DeclareScalarPlan {
                        dst,
                        ty,
                        init,
                        init_slotref,
                    }),
                }
            }
            K::Gosub => {
                if cmd.windows.is_empty() {
                    return slow("gosub.windows");
                }
                let Some(args) = self.compile_args(cmd, 1, "GOSUB", true) else {
                    return slow("gosub.args");
                };
                if let Some(target) = self.compile_gosub_label(&cmd.windows[0]) {
                    FastOp::Gosub {
                        pc,
                        plan: Box::new(GosubOpPlan { target, args }),
                    }
                } else {
                    // 动态标签:运行时求值标签表达式再解析(常量缺失标签
                    // 仍回退参考路径保持原诊断顺序)。
                    if matches!(cmd.windows[0].const_value, Some(Value::Str(_))) {
                        return slow("gosub.label");
                    }
                    let Some(label) = self.compile_expr_window(&cmd.windows[0], false) else {
                        return slow("gosub.label");
                    };
                    FastOp::GosubDynamic {
                        pc,
                        plan: Box::new(GosubDynamicOpPlan { label, args }),
                    }
                }
            }
            K::Return => {
                let Some(values) = self.compile_args(cmd, 0, "RETURN", false) else {
                    return slow("return.args");
                };
                let count = values.args.len() as u8;
                FastOp::Return {
                    pc,
                    plan: Box::new(ReturnOpPlan {
                        values: RetPlan {
                            count,
                            args: values.args,
                        },
                    }),
                }
            }
            K::Go => {
                if cmd.windows.is_empty() {
                    return slow("go.windows");
                }
                let Some(Value::Str(name)) = &cmd.windows[0].const_value else {
                    let Some(label) = self.compile_expr_window(&cmd.windows[0], false) else {
                        return slow("go.dynamic");
                    };
                    return FastOp::GoDynamic {
                        pc,
                        plan: Box::new(GoDynamicOpPlan { label }),
                    };
                };
                if name.is_empty() {
                    return FastOp::Go {
                        pc,
                        target: IrTarget::default(),
                        base_a: 0,
                        base_b: 0,
                        empty_ok: true,
                    };
                }
                let Some(label) = self.find_label_target(name) else {
                    return slow("go.label");
                };
                FastOp::Go {
                    pc,
                    target: IrTarget {
                        script_id: label.script_id,
                        pc: label.pc,
                    },
                    base_a: label.base_a,
                    base_b: label.base_b,
                    empty_ok: false,
                }
            }
            _ => slow("handler"),
        }
    }

    fn compile_gosub_label(&self, w: &CmdWindow) -> Option<IrTarget> {
        let Value::Str(name) = w.const_value.as_ref()? else {
            return None;
        };
        if name.is_empty() {
            return None;
        }
        let label = self.find_label_target(name)?;
        Some(IrTarget {
            script_id: label.script_id,
            pc: label.pc,
        })
    }

    fn compile_args(
        &self,
        cmd: &Cmd,
        start: usize,
        label: &str,
        allow_ref_slot: bool,
    ) -> Option<ArgsPlan> {
        let mut args = Vec::new();
        for (offset, w) in cmd.windows.iter().enumerate().skip(start) {
            if w.rec.length == 0 {
                continue;
            }
            let (n, ty) = self.param_plan(cmd.opcode, w.rec.kind);
            let idx = crate::vm::handlers::helpers::checked_param_index(
                n,
                cmd.opcode,
                w.rec.kind,
                self,
                label,
            )
            .ok()?;
            let mut ref_slot = None;
            if allow_ref_slot
                && self.other.is_some()
                && matches!(
                    ty,
                    crate::expr::ParamTy::Int | crate::expr::ParamTy::Raw
                )
                && self.semantics().ref_int_param
                    == crate::semantics::RefIntParamMode::SlotId
                && w.lvalue_plan.is_some()
            {
                let plan_lv = w.lvalue_plan.as_ref()?;
                let var = self.plan_lvalue_var_ref(plan_lv.var)?;
                let mut indices = Vec::with_capacity(plan_lv.indices.len());
                for index in &plan_lv.indices {
                    indices.push(self.compile_index_plan(index)?);
                }
                ref_slot = Some(LValueRef { var, indices });
            }
            let expr = self.compile_expr_window(w, false)?;
            let ty_code = match ty {
                crate::expr::ParamTy::Raw => 0,
                crate::expr::ParamTy::Int => 1,
                crate::expr::ParamTy::Float => 2,
                crate::expr::ParamTy::Str => 3,
            };
            let _ = offset;
            // `checked_param_index` 已返回 0 基参数序号(1..=16 → 0..=15)。
            let index = u8::try_from(idx).ok()?;
            args.push(PlanArg {
                index,
                ty: ty_code,
                expr,
                ref_slot,
            });
        }
        Some(ArgsPlan { args })
    }

    #[inline]
    fn plan_read_operand(
        &mut self,
        st: &ExecState,
        slot: &VarSlotRef,
    ) -> Result<Value, Diag> {
        let var = slot.var_ref();
        if var.id < self.sys_count {
            let value = self.read_var(st, var, &[]);
            // 读系统变量可能触发 v555 `_STR/_INT` 读侧静默回退诊断；
            // 参考解释器逐命令 drain，Plan 快路径只在系统变量读点补一次。
            self.drain_other_read_diags();
            return value;
        }
        if let Some(v) = self.store.scalar_int(var) {
            return Ok(Value::Int(v));
        }
        // Plan 变量槽在编译期已限定非 legacy;无需 canonical 分支。
        self.store.read(var, &[])
    }

    /// 简单下标表达式的纯整数快求值:只读取普通用户 INT 标量或 `_LC`,
    /// 任何可能触发诊断/副作用/非 INT 的情形返回 `None`,调用方回落完整路径。
    #[inline]
    fn eval_index_plan_pure(&self, st: &ExecState, index: &IndexPlan) -> Option<i64> {
        self.eval_index_plan_pure_mode(st, index, None)
    }

    fn eval_index_plan_pure_mode(
        &self,
        st: &ExecState,
        index: &IndexPlan,
        overlay: Option<&TightScalarOverlay>,
    ) -> Option<i64> {
        match index {
            IndexPlan::Const(v) => Some(*v),
            IndexPlan::Var(slot) => self.plan_read_scalar_int_mode(st, slot, overlay),
            IndexPlan::VarOpConst { var, op, value } => {
                if !matches!(*op, 0x2b | 0x2d | 0x2a | 0x41 | 0x4f | 0x5e) {
                    return None;
                }
                let v = self.plan_read_scalar_int_mode(st, var, overlay)?;
                crate::expr::binary_int_i64(*op, v, *value).as_int()
            }
        }
    }

    /// 简单下标表达式的完整求值(与旧 `eval_plan_expr` 对这三种形态逐分支一致)。
    fn eval_index_plan_value(
        &mut self,
        st: &ExecState,
        index: &IndexPlan,
    ) -> Result<Value, Diag> {
        match index {
            IndexPlan::Const(v) => Ok(Value::Int(*v)),
            IndexPlan::Var(slot) => self.plan_read_operand(st, slot),
            IndexPlan::VarOpConst { var, op, value } => {
                if !matches!(*op, 0x2b | 0x2d | 0x2a | 0x41 | 0x4f | 0x5e) {
                    return Err(diag::fatal(
                        code::rt::EXPR_UNSUPPORTED,
                        Boundary::Script,
                        "Plan ExprOp 非二元运算",
                    ));
                }
                let var_ref = var.var_ref();
                if var_ref.id >= self.sys_count {
                    if let Some(v) = self.store.scalar_int(var_ref) {
                        return Ok(crate::expr::binary_int_i64(*op, v, *value));
                    }
                }
                let v = self.plan_read_operand(st, var)?;
                crate::expr::binary(*op, &v, &Value::Int(*value))
            }
        }
    }

    fn eval_lvalue_indices(
        &mut self,
        st: &ExecState,
        indices: &[IndexPlan],
    ) -> Result<smallvec::SmallVec<[i64; 4]>, Diag> {
        let mut out: smallvec::SmallVec<[i64; 4]> = smallvec::SmallVec::new();
        for index in indices {
            let value = if let Some(v) = self.eval_index_plan_pure(st, index) {
                v
            } else {
                match self.eval_index_plan_value(st, index)? {
                    Value::Int(v) => v,
                    other => {
                        return Err(diag::fatal(
                            code::rt::VAR_TYPE,
                            Boundary::Script,
                            format!("下标必须是整数,得到 {}", other.type_name()),
                        ))
                    }
                }
            };
            out.push(value);
        }
        Ok(out)
    }

    /// 纯整数表达式快求值(不含诊断/副作用/浮点/字符串):支持常量、用户 INT
    /// 标量/`_LC`、整数二元/一元运算与合法用户 INT 数组读取;任一不满足返回
    /// `None` 并回落通用路径。
    #[inline]
    fn eval_plan_int_pure(&self, st: &ExecState, expr: &ExprProgram) -> Option<i64> {
        self.eval_plan_int_pure_mode(st, expr, None)
    }

    fn eval_plan_int_pure_mode(
        &self,
        st: &ExecState,
        expr: &ExprProgram,
        overlay: Option<&TightScalarOverlay>,
    ) -> Option<i64> {
        if !expr.supported {
            return None;
        }
        match expr.ops.as_ref() {
            [ExprOp::PushInt(v)] => return Some(*v),
            [ExprOp::PushInt(v), ExprOp::ToIntParam | ExprOp::ToInt] => return Some(*v),
            [ExprOp::LoadVar(slot)] => {
                return self.plan_read_scalar_int_mode(st, slot, overlay)
            }
            [ExprOp::LoadVar(slot), ExprOp::ToIntParam | ExprOp::ToInt] => {
                return self.plan_read_scalar_int_mode(st, slot, overlay)
            }
            [ExprOp::LoadVar(slot), ExprOp::PushInt(k), op] => {
                let v = self.plan_read_scalar_int_mode(st, slot, overlay)?;
                return pure_int_binop(op, v, *k);
            }
            [ExprOp::PushInt(k), ExprOp::LoadVar(slot), op] => {
                let v = self.plan_read_scalar_int_mode(st, slot, overlay)?;
                return pure_int_binop(op, *k, v);
            }
            [ExprOp::LoadVar(a), ExprOp::LoadVar(b), op] => {
                let x = self.plan_read_scalar_int_mode(st, a, overlay)?;
                let y = self.plan_read_scalar_int_mode(st, b, overlay)?;
                return pure_int_binop(op, x, y);
            }
            [ExprOp::PushRef(slot), ExprOp::PushInt(i), ExprOp::ArrayLoad] => {
                let var = slot.var_ref();
                if var.id < self.sys_count {
                    return None;
                }
                return self.store.read_indexed_int(var, &[*i]);
            }
            [ExprOp::PushRef(slot), ExprOp::LoadVar(idx), ExprOp::ArrayLoad] => {
                let var = slot.var_ref();
                if var.id < self.sys_count {
                    return None;
                }
                let i = self.plan_read_scalar_int_mode(st, idx, overlay)?;
                return self.store.read_indexed_int(var, &[i]);
            }
            _ => {}
        }
        let mut stack = [PureIntSlot::Int(0); 16];
        let mut len = 0usize;
        for op in &expr.ops {
            match op {
                ExprOp::PushInt(v) => {
                    if len >= stack.len() {
                        return None;
                    }
                    stack[len] = PureIntSlot::Int(*v);
                    len += 1;
                }
                ExprOp::LoadVar(slot) => {
                    let v = self.plan_read_scalar_int_mode(st, slot, overlay)?;
                    if len >= stack.len() {
                        return None;
                    }
                    stack[len] = PureIntSlot::Int(v);
                    len += 1;
                }
                ExprOp::PushRef(slot) => {
                    let var = slot.var_ref();
                    if var.id < self.sys_count || len >= stack.len() {
                        return None;
                    }
                    stack[len] = PureIntSlot::Ref(var);
                    len += 1;
                }
                ExprOp::ArrayLoad => {
                    let at = (0..len)
                        .rev()
                        .find(|&i| matches!(stack[i], PureIntSlot::Ref(_)))?;
                    let var = match stack[at] {
                        PureIntSlot::Ref(r) => r,
                        PureIntSlot::Int(_) => return None,
                    };
                    let count = len - at - 1;
                    if count == 0 || count > 8 {
                        return None;
                    }
                    let mut indices = [0i64; 8];
                    for (j, slot) in stack[at + 1..len].iter().enumerate() {
                        match slot {
                            PureIntSlot::Int(v) => indices[j] = *v,
                            PureIntSlot::Ref(_) => return None,
                        }
                    }
                    let v = self.store.read_indexed_int(var, &indices[..count])?;
                    len = at;
                    stack[len] = PureIntSlot::Int(v);
                    len += 1;
                }
                ExprOp::Neg => {
                    let top = len.checked_sub(1)?;
                    let PureIntSlot::Int(v) = stack[top] else {
                        return None;
                    };
                    stack[top] = PureIntSlot::Int(v.wrapping_neg());
                }
                ExprOp::ToInt | ExprOp::ToIntParam => {
                    if len == 0 || !matches!(stack[len - 1], PureIntSlot::Int(_)) {
                        return None;
                    }
                }
                other => {
                    let byte = expr_op_to_byte(other)?;
                    if len < 2 {
                        return None;
                    }
                    let PureIntSlot::Int(rhs) = stack[len - 1] else {
                        return None;
                    };
                    let PureIntSlot::Int(lhs) = stack[len - 2] else {
                        return None;
                    };
                    len -= 1;
                    stack[len - 1] = PureIntSlot::Int(
                        crate::expr::binary_int_i64(byte, lhs, rhs).as_int()?,
                    );
                }
            }
        }
        if len == 1 {
            if let PureIntSlot::Int(v) = stack[0] {
                return Some(v);
            }
        }
        None
    }

    fn collect_plan_str_parts<'a>(
        &'a self,
        st: &ExecState,
        ops: &'a [ExprOp],
    ) -> Option<smallvec::SmallVec<[PlanStrPart<'a>; 8]>> {
        struct StrVal<'a> {
            parts: smallvec::SmallVec<[PlanStrPart<'a>; 8]>,
        }
        enum Piece<'a> {
            Str(StrVal<'a>),
            Int(i64),
            Ref(VarRef),
        }
        let str_piece = |bytes: &'a [u8]| {
            Piece::Str(StrVal {
                parts: smallvec::smallvec![PlanStrPart::Bytes(bytes)],
            })
        };
        let mut stack: smallvec::SmallVec<[Piece<'a>; 8]> = smallvec::SmallVec::new();
        for op in ops {
            match op {
                ExprOp::PushStr(bytes) => stack.push(str_piece(bytes.as_slice())),
                ExprOp::PushInt(v) => stack.push(Piece::Int(*v)),
                ExprOp::PushRef(slot) => {
                    let var = slot.var_ref();
                    if var.id < self.sys_count {
                        return None;
                    }
                    stack.push(Piece::Ref(var));
                }
                ExprOp::LoadVar(slot) => {
                    let var = slot.var_ref();
                    if var.id < self.sys_count {
                        match self.sysvar_kind(var.id) {
                            crate::sysvar::SysvarKind::Lc => {
                                stack.push(Piece::Int(
                                    st.loops.last().map_or(0, |f| f.counter),
                                ));
                                continue;
                            }
                            _ => return None,
                        }
                    }
                    if let Some(v) = self.store.scalar_int(var) {
                        stack.push(Piece::Int(v));
                    } else if let Some(bytes) = self.store.scalar_str(var) {
                        stack.push(str_piece(bytes));
                    } else {
                        return None;
                    }
                }
                ExprOp::ArrayLoad => {
                    let at = stack
                        .iter()
                        .rposition(|p| matches!(p, Piece::Ref(_)))?;
                    let var = match stack[at] {
                        Piece::Ref(r) => r,
                        _ => return None,
                    };
                    let mut indices = [0i64; 8];
                    let mut n = 0usize;
                    for p in &stack[at + 1..] {
                        match p {
                            Piece::Int(v) => {
                                if n >= indices.len() {
                                    return None;
                                }
                                indices[n] = *v;
                                n += 1;
                            }
                            _ => return None,
                        }
                    }
                    if n == 0 {
                        return None;
                    }
                    let piece = if let Some(bytes) =
                        self.store.read_indexed_str_ref(var, &indices[..n])
                    {
                        str_piece(bytes)
                    } else if let Some(v) = self.store.read_indexed_int(var, &indices[..n]) {
                        Piece::Int(v)
                    } else {
                        return None;
                    };
                    stack.truncate(at);
                    stack.push(piece);
                }
                ExprOp::ToStr => {
                    let top = stack.pop()?;
                    match top {
                        Piece::Int(v) => stack.push(Piece::Str(StrVal {
                            parts: smallvec::smallvec![PlanStrPart::Int(v)],
                        })),
                        Piece::Str(s) => stack.push(Piece::Str(s)),
                        Piece::Ref(_) => return None,
                    }
                }
                ExprOp::Neg => {
                    let top = stack.pop()?;
                    match top {
                        Piece::Int(v) => stack.push(Piece::Int(v.wrapping_neg())),
                        _ => return None,
                    }
                }
                ExprOp::ToInt | ExprOp::ToIntParam => {
                    let top = stack.pop()?;
                    match top {
                        Piece::Int(v) => stack.push(Piece::Int(v)),
                        _ => return None,
                    }
                }
                ExprOp::Add => {
                    let rhs = stack.pop()?;
                    let lhs = stack.pop()?;
                    match (lhs, rhs) {
                        (Piece::Str(mut a), Piece::Str(b)) => {
                            a.parts.extend(b.parts);
                            stack.push(Piece::Str(a));
                        }
                        (Piece::Int(a), Piece::Int(b)) => {
                            stack.push(Piece::Int(a.wrapping_add(b)));
                        }
                        _ => return None,
                    }
                }
                other => {
                    let rhs = stack.pop()?;
                    let lhs = stack.pop()?;
                    match (lhs, rhs) {
                        (Piece::Int(a), Piece::Int(b)) => {
                            stack.push(Piece::Int(pure_int_binop(other, a, b)?));
                        }
                        _ => return None,
                    }
                }
            }
        }
        if stack.len() != 1 {
            return None;
        }
        let Piece::Str(value) = stack.pop()? else {
            return None;
        };
        Some(value.parts)
    }

    fn str_parts_total(parts: &[PlanStrPart<'_>]) -> usize {
        let mut total = 0usize;
        for part in parts {
            total += match *part {
                PlanStrPart::Bytes(b) => b.len(),
                PlanStrPart::Int(v) => i64_decimal_len(v),
            };
        }
        total
    }

    fn append_plan_str_parts(out: &mut Vec<u8>, parts: &[PlanStrPart<'_>]) {
        for part in parts {
            match *part {
                PlanStrPart::Bytes(b) => out.extend_from_slice(b),
                PlanStrPart::Int(v) => push_i64_decimal(out, v),
            }
        }
    }

    /// 纯字符串拼接快求值(`"前缀" + $数组[@_LC] + $(n)` 等):直接累积片段,
    /// 最终只分配一次结果缓冲。只接受不产生诊断/副作用的纯字符串/整数片元;
    /// 任一不满足返回 `None` 回落通用栈机保持错误与求值顺序。
    fn eval_plan_str_concat<'a>(
        &'a self,
        st: &ExecState,
        ops: &'a [ExprOp],
    ) -> Option<Value> {
        let parts = self.collect_plan_str_parts(st, ops)?;
        let total = Self::str_parts_total(&parts);
        let mut out = Vec::with_capacity(total);
        Self::append_plan_str_parts(&mut out, &parts);
        Some(Value::Str(out))
    }

    /// 与 [`Self::eval_plan_str_concat`] 同语义,但直接写入调用方复用缓冲;
    /// 成功时不产生 `Value::Str` 堆分配。
    fn eval_plan_str_concat_into(
        &self,
        st: &ExecState,
        ops: &[ExprOp],
        out: &mut Vec<u8>,
    ) -> bool {
        let Some(parts) = self.collect_plan_str_parts(st, ops) else {
            return false;
        };
        out.clear();
        let total = Self::str_parts_total(&parts);
        if out.capacity() < total {
            out.reserve(total);
        }
        Self::append_plan_str_parts(out, &parts);
        true
    }

    /// 纯表达式快求值(用于 Plan LET 右值):整数表达式复用纯整数路径;
    /// 另支持字符串/浮点常量与单条合法用户数组读取(可产出 STR/FLT)。
    fn eval_plan_pure_value(&self, st: &ExecState, expr: &ExprProgram) -> Option<Value> {
        if let Some(v) = self.eval_plan_int_pure_mode(st, expr, None) {
            return Some(Value::Int(v));
        }
        if !expr.supported {
            return None;
        }
        match expr.ops.as_ref() {
            [ExprOp::PushStr(bytes)] => return Some(Value::Str(bytes.clone())),
            [ExprOp::PushFloat(v)] => return Some(Value::Float(*v)),
            _ => {}
        }
        let (var, indices, count) =
            self.parse_pure_array_access_ops(st, &expr.ops, None)?;
        self.store.read(var, &indices[..count]).ok()
    }

    /// 解析并求值「单条合法用户数组读取」:`PushRef + 纯整数下标表达式... + ArrayLoad`。
    fn parse_pure_array_access_ops(
        &self,
        st: &ExecState,
        ops: &[ExprOp],
        overlay: Option<&TightScalarOverlay>,
    ) -> Option<(VarRef, [i64; 8], usize)> {
        if ops.len() < 3 {
            return None;
        }
        let ExprOp::PushRef(slot) = &ops[0] else {
            return None;
        };
        if !matches!(ops[ops.len() - 1], ExprOp::ArrayLoad) {
            return None;
        }
        let var = slot.var_ref();
        if var.id < self.sys_count {
            return None;
        }
        let (indices, count) =
            self.eval_pure_int_sequence_mode(st, &ops[1..ops.len() - 1], overlay)?;
        Some((var, indices, count))
    }

    /// 只含纯整数操作的表达式序列求值(用于数组读的连续下标表达式);
    /// 返回栈内全部整数(按压栈顺序)与个数。超出固定容量或含引用/副作用回落。
    fn eval_pure_int_sequence_mode(
        &self,
        st: &ExecState,
        ops: &[ExprOp],
        overlay: Option<&TightScalarOverlay>,
    ) -> Option<([i64; 8], usize)> {
        let mut stack = [0i64; 8];
        let mut len = 0usize;
        for op in ops {
            match op {
                ExprOp::PushInt(v) => {
                    if len >= stack.len() {
                        return None;
                    }
                    stack[len] = *v;
                    len += 1;
                }
                ExprOp::LoadVar(slot) => {
                    let v = self.plan_read_scalar_int_mode(st, slot, overlay)?;
                    if len >= stack.len() {
                        return None;
                    }
                    stack[len] = v;
                    len += 1;
                }
                ExprOp::Neg => {
                    let top = len.checked_sub(1)?;
                    stack[top] = stack[top].wrapping_neg();
                }
                ExprOp::ToInt | ExprOp::ToIntParam => {
                    if len == 0 {
                        return None;
                    }
                }
                other => {
                    let byte = expr_op_to_byte(other)?;
                    if len < 2 {
                        return None;
                    }
                    let rhs = stack[len - 1];
                    let lhs = stack[len - 2];
                    len -= 1;
                    stack[len - 1] = crate::expr::binary_int_i64(byte, lhs, rhs).as_int()?;
                }
            }
        }
        if len == 0 {
            return None;
        }
        Some((stack, len))
    }

    #[inline]
    fn plan_binary_values(&self, op: u8, lhs: Value, rhs: Value) -> Result<Value, Diag> {
        match (lhs, rhs) {
            (Value::Int(a), Value::Int(b)) => Ok(crate::expr::binary_int_i64(op, a, b)),
            (Value::Str(mut a), Value::Str(b)) if op == 0x2b => {
                a.extend_from_slice(&b);
                Ok(Value::Str(a))
            }
            (lhs, rhs) => crate::expr::binary(op, &lhs, &rhs),
        }
    }

    #[inline]
    fn plan_eval_var_op_const(
        &mut self,
        st: &ExecState,
        slot: &VarSlotRef,
        cop: &ExprOp,
        k: i64,
        const_on_left: bool,
    ) -> Result<Value, Diag> {
        let op = expr_op_to_byte(cop).ok_or_else(|| {
            diag::fatal(
                code::rt::EXPR_UNSUPPORTED,
                Boundary::Script,
                "Plan ExprOp 非二元运算",
            )
        })?;
        let var = slot.var_ref();
        if var.id >= self.sys_count {
            if let Some(v) = self.store.scalar_int(var) {
                let (a, b) = if const_on_left { (k, v) } else { (v, k) };
                return Ok(crate::expr::binary_int_i64(op, a, b));
            }
        }
        let v = self.plan_read_operand(st, slot)?;
        let k = Value::Int(k);
        if const_on_left {
            crate::expr::binary(op, &k, &v)
        } else {
            crate::expr::binary(op, &v, &k)
        }
    }

    /// Plan 表达式栈机(表达式与通用左值共用同一 op 语义)。
    fn eval_plan_ops_stack(
        &mut self,
        st: &ExecState,
        ops: &[ExprOp],
        int_flavor: bool,
    ) -> Result<smallvec::SmallVec<[PlanStack; 8]>, Diag> {
        let read_ref = |vm: &mut Self, var: VarRef| -> Result<Value, Diag> {
            let value = vm.read_var(st, var, &[]);
            if var.id < vm.sys_count {
                vm.drain_other_read_diags();
            }
            value
        };
        let mut stack: smallvec::SmallVec<[PlanStack; 8]> = smallvec::SmallVec::new();
        for op in ops {
            match op {
                ExprOp::PushInt(v) => stack.push(PlanStack::Val(Value::Int(*v))),
                ExprOp::PushFloat(v) => stack.push(PlanStack::Val(Value::Float(*v))),
                ExprOp::PushStr(b) => stack.push(PlanStack::Val(Value::Str(b.clone()))),
                ExprOp::LoadVar(slot) => {
                    let mut v = self.plan_read_operand(st, slot)?;
                    if int_flavor {
                        if let Value::Float(f) = v {
                            v = Value::Int(f as i64);
                        }
                    }
                    stack.push(PlanStack::Val(v));
                }
                ExprOp::PushRef(slot) => stack.push(PlanStack::Ref(slot.var_ref())),
                ExprOp::ArrayLoad => {
                    let at = stack
                        .iter()
                        .rposition(|s| matches!(s, PlanStack::Ref(_)))
                        .ok_or_else(|| {
                            diag::fatal(
                                code::rt::EXPR_MALFORMED,
                                Boundary::Script,
                                "数组取值没有变量引用(引擎 0x1a5ea 同族)",
                            )
                        })?;
                    let var = match &stack[at] {
                        PlanStack::Ref(r) => *r,
                        PlanStack::Val(_) => unreachable!(),
                    };
                    let mut indices: smallvec::SmallVec<[i64; 4]> =
                        smallvec::SmallVec::new();
                    for slot in stack.iter().skip(at + 1) {
                        match slot {
                            PlanStack::Val(Value::Int(v)) => indices.push(*v),
                            PlanStack::Val(Value::Float(v)) if int_flavor => {
                                indices.push(*v as i64)
                            }
                            PlanStack::Val(other) => {
                                return Err(diag::fatal(
                                    code::rt::VAR_TYPE,
                                    Boundary::Script,
                                    format!(
                                        "数组下标必须是整数,得到 {}",
                                        other.type_name()
                                    ),
                                ))
                            }
                            PlanStack::Ref(r) => {
                                return Err(diag::fatal(
                                    code::rt::EXPR_MALFORMED,
                                    Boundary::Script,
                                    format!("数组下标混入引用 {}", r.display()),
                                ))
                            }
                        }
                    }
                    let v = self.read_var(st, var, &indices)?;
                    if var.id < self.sys_count {
                        self.drain_other_read_diags();
                    }
                    stack.truncate(at);
                    stack.push(PlanStack::Val(v));
                }
                ExprOp::Neg => {
                    let v = match stack.pop().ok_or_else(|| plan_expr_underflow())? {
                        PlanStack::Val(v) => v,
                        PlanStack::Ref(r) => read_ref(self, r)?,
                    };
                    let out = if int_flavor {
                        let n = match &v {
                            Value::Int(i) => *i,
                            Value::Float(f) => *f as i64,
                            Value::Str(_) => {
                                return Err(diag::fatal(
                                    code::rt::VAR_TYPE,
                                    Boundary::Script,
                                    format!("一元 - 需要数值,得到 {}", v.type_name()),
                                ))
                            }
                        };
                        Value::Int(n.wrapping_neg())
                    } else {
                        v.neg()?
                    };
                    stack.push(PlanStack::Val(out));
                }
                ExprOp::Not => {
                    let v = match stack.pop().ok_or_else(|| plan_expr_underflow())? {
                        PlanStack::Val(v) => v,
                        PlanStack::Ref(r) => read_ref(self, r)?,
                    };
                    stack.push(PlanStack::Val(Value::Int(i64::from(!v.truthy()?))));
                }
                ExprOp::ToInt => {
                    let v = match stack.pop().ok_or_else(|| plan_expr_underflow())? {
                        PlanStack::Val(v) => v,
                        PlanStack::Ref(r) => read_ref(self, r)?,
                    };
                    stack.push(PlanStack::Val(v.cast_to_int()?));
                }
                ExprOp::ToStr => {
                    let v = match stack.pop().ok_or_else(|| plan_expr_underflow())? {
                        PlanStack::Val(v) => v,
                        PlanStack::Ref(r) => read_ref(self, r)?,
                    };
                    stack.push(PlanStack::Val(v.cast_to_str()?));
                }
                ExprOp::ToIntParam => {
                    let v = match stack.pop().ok_or_else(|| plan_expr_underflow())? {
                        PlanStack::Val(v) => v,
                        PlanStack::Ref(r) => read_ref(self, r)?,
                    };
                    stack.push(PlanStack::Val(Value::Int(v.to_int_param()?)));
                }
                other => {
                    let rhs = match stack.pop().ok_or_else(|| plan_expr_underflow())? {
                        PlanStack::Val(v) => v,
                        PlanStack::Ref(r) => read_ref(self, r)?,
                    };
                    let lhs = match stack.pop().ok_or_else(|| plan_expr_underflow())? {
                        PlanStack::Val(v) => v,
                        PlanStack::Ref(r) => read_ref(self, r)?,
                    };
                    let byte = expr_op_to_byte(other).ok_or_else(|| {
                        diag::fatal(
                            code::rt::EXPR_UNSUPPORTED,
                            Boundary::Script,
                            "Plan ExprOp 非二元运算",
                        )
                    })?;
                    let out = if int_flavor {
                        crate::expr::binary_int(byte, &lhs, &rhs)?
                    } else {
                        self.plan_binary_values(byte, lhs, rhs)?
                    };
                    stack.push(PlanStack::Val(out));
                }
            }
        }
        Ok(stack)
    }

    pub(crate) fn eval_plan_expr(
        &mut self,
        st: &ExecState,
        expr: &ExprProgram,
    ) -> Result<Value, Diag> {
        if !expr.supported {
            return Err(diag::fatal(
                code::rt::EXPR_UNSUPPORTED,
                Boundary::Script,
                "Plan ExprProgram 不支持(应回退 Slow)",
            ));
        }
        if let Some(v) = self.eval_plan_int_pure(st, expr) {
            return Ok(Value::Int(v));
        }
        // 常见形态:简单表达式直接分派,避免 SmallVec 栈与逐 op 循环。
        // `int_flavor` 的通用表达式走下面的整数路径栈机。
        if let [ExprOp::PushRef(slot), ExprOp::PushInt(i), ExprOp::ArrayLoad] =
            expr.ops.as_ref()
        {
            let var = slot.var_ref();
            let v = self.read_var(st, var, &[*i])?;
            if var.id < self.sys_count {
                self.drain_other_read_diags();
            }
            return Ok(v);
        }
        // 变量下标数组读取(555 热循环常见):仅普通用户 INT 标量/`_LC`
        // 下标且数组为普通用户变量时直读;失败回落通用栈求值保持诊断。
        if let [ExprOp::PushRef(slot), ExprOp::LoadVar(idx), ExprOp::ArrayLoad] =
            expr.ops.as_ref()
        {
            let var = slot.var_ref();
            if var.id >= self.sys_count {
                if let Some(index) = self.plan_read_scalar_int_opt(st, idx) {
                    if let Ok(value) = self.store.read(var, &[index]) {
                        return Ok(value);
                    }
                }
            }
        }
        if !expr.int_flavor {
            match expr.ops.as_ref() {
                [ExprOp::PushInt(v)] => return Ok(Value::Int(*v)),
                [ExprOp::PushFloat(v)] => return Ok(Value::Float(*v)),
                [ExprOp::PushStr(b)] => return Ok(Value::Str(b.clone())),
                [ExprOp::LoadVar(slot)] => return self.plan_read_operand(st, slot),
                [ExprOp::LoadVar(slot), ExprOp::PushInt(k), cop] => {
                    return self.plan_eval_var_op_const(st, slot, cop, *k, false);
                }
                [ExprOp::PushInt(k), ExprOp::LoadVar(slot), cop] => {
                    return self.plan_eval_var_op_const(st, slot, cop, *k, true);
                }
                [ExprOp::LoadVar(a), ExprOp::LoadVar(b), cop] => {
                    let op = expr_op_to_byte(cop).ok_or_else(|| {
                        diag::fatal(
                            code::rt::EXPR_UNSUPPORTED,
                            Boundary::Script,
                            "Plan ExprOp 非二元运算",
                        )
                    })?;
                    let av = self.plan_read_operand(st, a)?;
                    let bv = self.plan_read_operand(st, b)?;
                    return self.plan_binary_values(op, av, bv);
                }
                [ExprOp::PushRef(slot), ExprOp::PushInt(i), ExprOp::ArrayLoad, ExprOp::PushInt(k), cop] => {
                    if let Some(op) = expr_op_to_byte(cop) {
                        let var = slot.var_ref();
                        let v = self.read_var(st, var, &[*i])?;
                        if var.id < self.sys_count {
                            self.drain_other_read_diags();
                        }
                        let out = if let Value::Int(a) = &v {
                            crate::expr::binary_int_i64(op, *a, *k)
                        } else {
                            crate::expr::binary(op, &v, &Value::Int(*k))?
                        };
                        return Ok(out);
                    }
                }
                [ExprOp::PushRef(slot), ExprOp::LoadVar(idx), ExprOp::ArrayLoad, ExprOp::PushInt(k), cop] => {
                    if let Some(op) = expr_op_to_byte(cop) {
                        let var = slot.var_ref();
                        if var.id >= self.sys_count {
                            if let Some(index) = self.plan_read_scalar_int_opt(st, idx) {
                                if let Ok(v) = self.store.read(var, &[index]) {
                                    let out = if let Value::Int(a) = &v {
                                        crate::expr::binary_int_i64(op, *a, *k)
                                    } else {
                                        crate::expr::binary(op, &v, &Value::Int(*k))?
                                    };
                                    return Ok(out);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(v) = self.eval_plan_pure_value(st, expr) {
            return Ok(v);
        }
        if !expr.int_flavor
            && expr
                .ops
                .iter()
                .any(|op| matches!(op, ExprOp::PushStr(_)))
        {
            if let Some(v) = self.eval_plan_str_concat(st, &expr.ops) {
                return Ok(v);
            }
        }
        let mut stack = self.eval_plan_ops_stack(st, &expr.ops, expr.int_flavor)?;
        if stack.len() != 1 {
            return Err(diag::fatal(
                code::rt::EXPR_MALFORMED,
                Boundary::Script,
                format!("Plan 表达式栈深 {} != 1", stack.len()),
            ));
        }
        match stack.pop().expect("len == 1") {
            PlanStack::Val(v) => Ok(v),
            PlanStack::Ref(r) => Err(diag::fatal(
                code::rt::EXPR_MALFORMED,
                Boundary::Script,
                format!("求值结果是被引用的变量槽({}),不是值", r.display()),
            )),
        }
    }

    /// 仅求值「纯读取 INT 标量或 `_LC`」的安全读值;任何会产诊断/副作用的
    /// 变量返回 `None`,调用方回落通用求值路径保持语义与诊断顺序。
    #[inline]
    fn plan_read_scalar_int_opt(
        &self,
        st: &ExecState,
        slot: &VarSlotRef,
    ) -> Option<i64> {
        self.plan_read_scalar_int_mode(st, slot, None)
    }

    #[inline]
    fn plan_read_scalar_int_mode(
        &self,
        st: &ExecState,
        slot: &VarSlotRef,
        overlay: Option<&TightScalarOverlay>,
    ) -> Option<i64> {
        let var = slot.var_ref();
        if var.id < self.sys_count {
            match self.sysvar_kind(var.id) {
                // `_LC` 是纯读取(无诊断/副作用),与 sysvar::read 同表达式。
                crate::sysvar::SysvarKind::Lc => {
                    Some(st.loops.last().map_or(0, |frame| frame.counter))
                }
                _ => None,
            }
        } else {
            if let Some(overlay) = overlay {
                if let Some(v) = overlay.get(var) {
                    return Some(v);
                }
            }
            self.store.scalar_int(var)
        }
    }

    #[inline]
    fn eval_affine_var(
        &self,
        slot: &VarSlotRef,
        overlay: &TightAffineOverlay,
    ) -> Option<TightAffine> {
        let var = slot.var_ref();
        if var.id < self.sys_count {
            match self.sysvar_kind(var.id) {
                crate::sysvar::SysvarKind::Lc => Some(TightAffine {
                    slope: 1,
                    offset: 0,
                }),
                _ => None,
            }
        } else if let Some(v) = overlay.get(var) {
            Some(v)
        } else if overlay.is_written(var) {
            // 循环携带标量(本轮读上轮写):符号单遍无法精确表达,回落通用紧致路径。
            None
        } else {
            Some(TightAffine::constant(self.store.scalar_int(var)?))
        }
    }

    fn eval_affine_ops(
        &self,
        ops: &[ExprOp],
        overlay: &TightAffineOverlay,
    ) -> Option<TightAffine> {
        let mut stack = [TightAffine::constant(0); 16];
        let mut len = 0usize;
        for op in ops {
            match op {
                ExprOp::PushInt(v) => {
                    if len >= stack.len() {
                        return None;
                    }
                    stack[len] = TightAffine::constant(*v);
                    len += 1;
                }
                ExprOp::LoadVar(slot) => {
                    let v = self.eval_affine_var(slot, overlay)?;
                    if len >= stack.len() {
                        return None;
                    }
                    stack[len] = v;
                    len += 1;
                }
                ExprOp::Neg => {
                    let top = len.checked_sub(1)?;
                    let a = stack[top];
                    stack[top] = TightAffine {
                        slope: a.slope.wrapping_neg(),
                        offset: a.offset.wrapping_neg(),
                    };
                }
                ExprOp::ToInt | ExprOp::ToIntParam => {
                    if len == 0 {
                        return None;
                    }
                }
                other => {
                    let byte = expr_op_to_byte(other)?;
                    if len < 2 {
                        return None;
                    }
                    let rhs = stack[len - 1];
                    let lhs = stack[len - 2];
                    len -= 1;
                    let res = if lhs.slope == 0 && rhs.slope == 0 {
                        TightAffine::constant(
                            crate::expr::binary_int_i64(byte, lhs.offset, rhs.offset).as_int()?,
                        )
                    } else {
                        match byte {
                            0x2b => TightAffine {
                                slope: lhs.slope.wrapping_add(rhs.slope),
                                offset: lhs.offset.wrapping_add(rhs.offset),
                            },
                            0x2d => TightAffine {
                                slope: lhs.slope.wrapping_sub(rhs.slope),
                                offset: lhs.offset.wrapping_sub(rhs.offset),
                            },
                            0x2a => {
                                if lhs.slope == 0 {
                                    TightAffine {
                                        slope: rhs.slope.wrapping_mul(lhs.offset),
                                        offset: rhs.offset.wrapping_mul(lhs.offset),
                                    }
                                } else if rhs.slope == 0 {
                                    TightAffine {
                                        slope: lhs.slope.wrapping_mul(rhs.offset),
                                        offset: lhs.offset.wrapping_mul(rhs.offset),
                                    }
                                } else {
                                    return None;
                                }
                            }
                            _ => return None,
                        }
                    };
                    stack[len - 1] = res;
                }
            }
        }
        if len == 1 {
            Some(stack[0])
        } else {
            None
        }
    }

    fn eval_affine_sequence(
        &self,
        ops: &[ExprOp],
        overlay: &TightAffineOverlay,
    ) -> Option<([TightAffine; 8], usize)> {
        let mut stack = [TightAffine::constant(0); 8];
        let mut len = 0usize;
        for op in ops {
            match op {
                ExprOp::PushInt(v) => {
                    if len >= stack.len() {
                        return None;
                    }
                    stack[len] = TightAffine::constant(*v);
                    len += 1;
                }
                ExprOp::LoadVar(slot) => {
                    let v = self.eval_affine_var(slot, overlay)?;
                    if len >= stack.len() {
                        return None;
                    }
                    stack[len] = v;
                    len += 1;
                }
                ExprOp::Neg => {
                    let top = len.checked_sub(1)?;
                    let a = stack[top];
                    stack[top] = TightAffine {
                        slope: a.slope.wrapping_neg(),
                        offset: a.offset.wrapping_neg(),
                    };
                }
                ExprOp::ToInt | ExprOp::ToIntParam => {
                    if len == 0 {
                        return None;
                    }
                }
                other => {
                    let byte = expr_op_to_byte(other)?;
                    if len < 2 {
                        return None;
                    }
                    let rhs = stack[len - 1];
                    let lhs = stack[len - 2];
                    len -= 1;
                    let res = if lhs.slope == 0 && rhs.slope == 0 {
                        TightAffine::constant(
                            crate::expr::binary_int_i64(byte, lhs.offset, rhs.offset).as_int()?,
                        )
                    } else {
                        match byte {
                            0x2b => TightAffine {
                                slope: lhs.slope.wrapping_add(rhs.slope),
                                offset: lhs.offset.wrapping_add(rhs.offset),
                            },
                            0x2d => TightAffine {
                                slope: lhs.slope.wrapping_sub(rhs.slope),
                                offset: lhs.offset.wrapping_sub(rhs.offset),
                            },
                            0x2a => {
                                if lhs.slope == 0 {
                                    TightAffine {
                                        slope: rhs.slope.wrapping_mul(lhs.offset),
                                        offset: rhs.offset.wrapping_mul(lhs.offset),
                                    }
                                } else if rhs.slope == 0 {
                                    TightAffine {
                                        slope: lhs.slope.wrapping_mul(rhs.offset),
                                        offset: lhs.offset.wrapping_mul(rhs.offset),
                                    }
                                } else {
                                    return None;
                                }
                            }
                            _ => return None,
                        }
                    };
                    stack[len - 1] = res;
                }
            }
        }
        if len == 0 {
            return None;
        }
        Some((stack, len))
    }

    fn eval_index_affine(
        &self,
        index: &IndexPlan,
        overlay: &TightAffineOverlay,
    ) -> Option<TightAffine> {
        match index {
            IndexPlan::Const(v) => Some(TightAffine::constant(*v)),
            IndexPlan::Var(slot) => self.eval_affine_var(slot, overlay),
            IndexPlan::VarOpConst { var, op, value } => {
                let a = self.eval_affine_var(var, overlay)?;
                if a.slope == 0 {
                    let byte = match *op {
                        0x2b | 0x2d | 0x2a | 0x41 | 0x4f | 0x5e => *op,
                        _ => return None,
                    };
                    return Some(TightAffine::constant(
                        crate::expr::binary_int_i64(byte, a.offset, *value).as_int()?,
                    ));
                }
                match *op {
                    0x2b => Some(TightAffine {
                        slope: a.slope,
                        offset: a.offset.wrapping_add(*value),
                    }),
                    0x2d => Some(TightAffine {
                        slope: a.slope,
                        offset: a.offset.wrapping_sub(*value),
                    }),
                    0x2a => Some(TightAffine {
                        slope: a.slope.wrapping_mul(*value),
                        offset: a.offset.wrapping_mul(*value),
                    }),
                    _ => None,
                }
            }
        }
    }

    fn eval_index_affines(
        &self,
        indices: &[IndexPlan],
        overlay: &TightAffineOverlay,
    ) -> Option<([TightAffine; 8], usize)> {
        let n = indices.len();
        if n > 8 {
            return None;
        }
        let mut out = [TightAffine::constant(0); 8];
        for (i, index) in indices.iter().enumerate() {
            out[i] = self.eval_index_affine(index, overlay)?;
        }
        Some((out, n))
    }

    fn affine_flat_range(
        &self,
        var: VarRef,
        affs: &[TightAffine],
        iterations: i64,
        ty: crate::value::ElemType,
    ) -> Option<(usize, isize)> {
        let slot = self.store.slot(var)?;
        if slot.ty != ty || iterations <= 0 {
            return None;
        }
        let m = affs.len();
        let partial = self.store.partial_index && m < slot.dims.len();
        if m == 0 || (!partial && m != slot.dims.len()) || m > slot.dims.len() || m > 8 {
            return None;
        }
        let n = iterations as i128;
        let mut coeff: i128 = 1;
        let mut flat_start: i128 = 0;
        let mut flat_step: i128 = 0;
        // 按前缀/完整下标同一递推式求 flat 关于 `_LC` 的仿射系数;同时校验
        // 每个下标分量在 1..=n 内不溢出 i64 且始终落在维度内(起点/终点即可
        // 覆盖整个线性区间),避免大步数下只检查端点漏掉中途回绕/越界。
        for k in (0..m).rev() {
            let a = affs[k];
            let dim = slot.dims[k] as i128;
            let v1 = a.slope as i128 + a.offset as i128;
            let vn = (a.slope as i128).checked_mul(n)?.checked_add(a.offset as i128)?;
            if v1 < i64::MIN as i128
                || v1 > i64::MAX as i128
                || vn < i64::MIN as i128
                || vn > i64::MAX as i128
            {
                return None;
            }
            let (lo, hi) = if v1 <= vn { (v1, vn) } else { (vn, v1) };
            if lo < 0 || hi >= dim {
                return None;
            }
            flat_start = flat_start.checked_add(coeff.checked_mul(v1)?)?;
            flat_step = flat_step
                .checked_add(coeff.checked_mul(a.slope as i128)?)?;
            if k > 0 {
                coeff = coeff.checked_mul(dim)?;
            }
        }
        let len = slot.data.len() as i128;
        let flat_end = flat_start
            .checked_add(flat_step.checked_mul(n - 1)?)?;
        let (lo, hi) = if flat_start <= flat_end {
            (flat_start, flat_end)
        } else {
            (flat_end, flat_start)
        };
        if lo < 0 || hi >= len {
            return None;
        }
        if flat_step < isize::MIN as i128 || flat_step > isize::MAX as i128 {
            return None;
        }
        Some((flat_start as usize, flat_step as isize))
    }

    /// 循环体若全部可表示成关于 `_LC` 的仿射下标/值,直接按迭代序执行
    /// (跳过逐元素下标表达式求值与偏移检查);任一条不满足返回 `None`,
    /// 不写 store/不改 generation,由调用方回落通用紧致或普通循环路径。
    fn prepare_bulk_tight_loop(
        &self,
        _tight: &TightLoop,
        body: &[TightOp],
        n: i64,
    ) -> Option<smallvec::SmallVec<[BulkTightOp; 16]>> {
        if n <= 0 {
            return None;
        }
        let mut overlay = TightAffineOverlay::new();
        for op in body {
            if let TightOp::LetScalarInt { dst, .. } = op {
                overlay.mark_written(dst.var_ref());
            }
        }
        let mut out: smallvec::SmallVec<[BulkTightOp; 16]> = smallvec::SmallVec::new();
        for (op_index, op) in body.iter().enumerate() {
            match op {
                TightOp::LetScalarInt { dst, rhs, .. } => {
                    let var = dst.var_ref();
                    if var.id < self.sys_count {
                        return None;
                    }
                    let slot = self.store.slot(var)?;
                    if slot.ty != crate::value::ElemType::Int || !slot.is_scalar() {
                        return None;
                    }
                    let value = self.eval_affine_ops(&rhs.ops, &overlay)?;
                    if !overlay.set(var, value) {
                        return None;
                    }
                    out.push(BulkTightOp::ScalarInt { var, value });
                }
                TightOp::LetArrayIntValue {
                    dst, indices, rhs, ..
                } => {
                    let var = dst.var_ref();
                    if var.id < self.sys_count {
                        return None;
                    }
                    let (affs, count) = self.eval_index_affines(indices, &overlay)?;
                    let (start_flat, step) = self.affine_flat_range(
                        var,
                        &affs[..count],
                        n,
                        crate::value::ElemType::Int,
                    )?;
                    let value = self.eval_affine_ops(&rhs.ops, &overlay)?;
                    out.push(BulkTightOp::ArrayInt {
                        var,
                        start_flat,
                        step,
                        value,
                    });
                }
                TightOp::LetArrayStrConst { dst, indices, .. } => {
                    let var = dst.var_ref();
                    if var.id < self.sys_count {
                        return None;
                    }
                    let (affs, count) = self.eval_index_affines(indices, &overlay)?;
                    let (start_flat, step) = self.affine_flat_range(
                        var,
                        &affs[..count],
                        n,
                        crate::value::ElemType::Str,
                    )?;
                    out.push(BulkTightOp::StrConst {
                        var,
                        start_flat,
                        step,
                        op_index: op_index as u16,
                    });
                }
                TightOp::LetArrayCopy {
                    dst, indices, rhs, ..
                } => {
                    let dvar = dst.var_ref();
                    if dvar.id < self.sys_count {
                        return None;
                    }
                    let (daffs, dcount) = self.eval_index_affines(indices, &overlay)?;
                    let ops = rhs.ops.as_ref();
                    if ops.len() < 3 {
                        return None;
                    }
                    let ExprOp::PushRef(slot) = &ops[0] else {
                        return None;
                    };
                    if !matches!(ops[ops.len() - 1], ExprOp::ArrayLoad) {
                        return None;
                    }
                    let svar = slot.var_ref();
                    if svar.id < self.sys_count {
                        return None;
                    }
                    let (saffs, scount) =
                        self.eval_affine_sequence(&ops[1..ops.len() - 1], &overlay)?;
                    let ty = self.store.slot(svar)?.ty;
                    match ty {
                        crate::value::ElemType::Int => {
                            let (src_start, src_step) = self.affine_flat_range(
                                svar,
                                &saffs[..scount],
                                n,
                                ty,
                            )?;
                            let (dst_start, dst_step) =
                                self.affine_flat_range(dvar, &daffs[..dcount], n, ty)?;
                            out.push(BulkTightOp::CopyInt {
                                src: svar,
                                src_start,
                                src_step,
                                dst: dvar,
                                dst_start,
                                dst_step,
                            });
                        }
                        crate::value::ElemType::Str => {
                            let (src_start, src_step) = self.affine_flat_range(
                                svar,
                                &saffs[..scount],
                                n,
                                ty,
                            )?;
                            let (dst_start, dst_step) =
                                self.affine_flat_range(dvar, &daffs[..dcount], n, ty)?;
                            out.push(BulkTightOp::CopyStr {
                                src: svar,
                                src_start,
                                src_step,
                                dst: dvar,
                                dst_start,
                                dst_step,
                            });
                        }
                        _ => return None,
                    }
                }
            }
        }
        Some(out)
    }

    fn execute_bulk_tight_loop(
        &mut self,
        _tight: &TightLoop,
        body: &[TightOp],
        bulk: &[BulkTightOp],
        n: i64,
    ) {
        if bulk_op_major_ok(bulk) {
            let count = n as usize;
            for item in bulk {
                match *item {
                    BulkTightOp::ScalarInt { var, value } => {
                        self.store.write_scalar_int_n(var, value.at(n), count);
                    }
                    BulkTightOp::ArrayInt {
                        var,
                        start_flat,
                        step,
                        value,
                    } => {
                        self.store.fill_flat_int_step_with(
                            var,
                            start_flat,
                            step,
                            count,
                            |iter| value.at(iter),
                        );
                    }
                    BulkTightOp::StrConst {
                        var,
                        start_flat,
                        step,
                        op_index,
                    } => {
                        let TightOp::LetArrayStrConst { bytes, .. } = &body[op_index as usize]
                        else {
                            unreachable!("bulk str const index");
                        };
                        self.store
                            .fill_flat_str_step(var, start_flat, step, count, bytes);
                    }
                    BulkTightOp::CopyInt {
                        src,
                        src_start,
                        src_step,
                        dst,
                        dst_start,
                        dst_step,
                    } => {
                        self.store.copy_flat_int_step(
                            src, src_start, src_step, dst, dst_start, dst_step, count,
                        );
                    }
                    BulkTightOp::CopyStr {
                        src,
                        src_start,
                        src_step,
                        dst,
                        dst_start,
                        dst_step,
                    } => {
                        self.store.copy_flat_str_step(
                            src, src_start, src_step, dst, dst_start, dst_step, count,
                        );
                    }
                }
            }
            return;
        }
        for iter in 1..=n {
            let pos = iter as isize - 1;
            for item in bulk {
                match *item {
                    BulkTightOp::ScalarInt { var, value } => {
                        let v = value.at(iter);
                        let ok = self.store.write_scalar_int(var, v);
                        debug_assert!(ok, "bulk scalar write prevalidated");
                        let _ = ok;
                    }
                    BulkTightOp::ArrayInt {
                        var,
                        start_flat,
                        step,
                        value,
                    } => {
                        let flat = (start_flat as isize + step * pos) as usize;
                        self.store.write_flat_int(var, flat, value.at(iter));
                    }
                    BulkTightOp::StrConst {
                        var,
                        start_flat,
                        step,
                        op_index,
                    } => {
                        let TightOp::LetArrayStrConst { bytes, .. } = &body[op_index as usize]
                        else {
                            unreachable!("bulk str const index");
                        };
                        let flat = (start_flat as isize + step * pos) as usize;
                        self.store.write_flat_str_copy(var, flat, bytes);
                    }
                    BulkTightOp::CopyInt {
                        src,
                        src_start,
                        src_step,
                        dst,
                        dst_start,
                        dst_step,
                    } => {
                        let sflat = (src_start as isize + src_step * pos) as usize;
                        let dflat = (dst_start as isize + dst_step * pos) as usize;
                        let v = self
                            .store
                            .read_flat_int(src, sflat)
                            .expect("bulk int copy source prevalidated");
                        self.store.write_flat_int(dst, dflat, v);
                    }
                    BulkTightOp::CopyStr {
                        src,
                        src_start,
                        src_step,
                        dst,
                        dst_start,
                        dst_step,
                    } => {
                        let sflat = (src_start as isize + src_step * pos) as usize;
                        let dflat = (dst_start as isize + dst_step * pos) as usize;
                        let bytes = self
                            .store
                            .read_flat_str_owned(src, sflat)
                            .expect("bulk str copy source prevalidated");
                        self.store.write_flat_str_owned(dst, dflat, bytes);
                    }
                }
            }
        }
    }

    /// 常量循环:前置校验目标/源槽形状与下标,全部通过后直接执行 `n` 轮循环体;
    /// 任一条不满足即返回 `false` 且不写 store/不改 generation,调用方回落普通
    /// `LOOP` 路径保持诊断与错误顺序。
    fn try_exec_tight_loop(&mut self, st: &mut ExecState, tight: &TightLoop, n: i64) -> bool {
        if n <= 0 || st.loops.len() >= NEST_LIMIT {
            return false;
        }
        st.loops.push(LoopFrame {
            body_pc: tight.pc.wrapping_add(1),
            end_pc: tight.end_pc,
            limit: n,
            counter: 1,
            if_depth: st.if_stack.len(),
            base_a: st.base_a,
        });
        if let Some(bulk) = self.prepare_bulk_tight_loop(tight, &tight.body, n) {
            self.execute_bulk_tight_loop(tight, &tight.body, &bulk, n);
            st.loops.pop();
            return true;
        }
        // 通用紧致路径展开成逐条 prevalidated 操作;超大循环只走批量仿射
        // 路径(常数空间),避免为逐轮预校验分配巨量临时表,交给普通循环执行。
        let prepared_count = (n as usize).checked_mul(tight.body.len());
        if !matches!(prepared_count, Some(count) if count <= 4096) {
            st.loops.pop();
            return false;
        }
        let Some(prepared) = self.prepare_tight_loop(st, tight, n) else {
            st.loops.pop();
            return false;
        };
        self.execute_prepared_tight(&tight.body, &prepared);
        st.loops.pop();
        true
    }

    /// 无 ELSE 简单 `IF ... IFEND` 紧致执行:条件为纯整数时直接判真/假,
    /// 假跳过体与 IFEND,真则预校验并直接执行体;任一不满足返回 `None`
    /// 回落普通 `IF` 路径(条件纯读无副作用,回退安全)。
    fn try_exec_tight_if(&mut self, st: &mut ExecState, tight: &TightIf) -> Option<bool> {
        if st.if_stack.len() >= NEST_LIMIT {
            return None;
        }
        let value = self.eval_plan_int_pure(st, &tight.cond)?;
        let truthy = value != 0;
        let selected = if truthy {
            Some(&tight.body)
        } else if tight.else_pc != 0 {
            Some(&tight.else_body)
        } else {
            None
        };
        if let Some(branch) = selected {
            let mut overlay = TightScalarOverlay::new();
            let mut prepared: smallvec::SmallVec<[PreparedTightOp; 64]> =
                smallvec::SmallVec::new();
            self.prepare_tight_ops(st, branch, &mut overlay, &mut prepared, None)?;
            self.execute_prepared_tight(branch, &prepared);
        }
        st.base_a = st.if_stack.len() as u8;
        Some(truthy)
    }

    #[inline]
    fn record_block_pc_hit(&mut self, plan: &CompiledScript, pc: u32) {
        if let Some(&opcode) = plan.opcodes.get(pc as usize) {
            if let Some(hit) = self.command_hits.get_mut(usize::from(opcode)) {
                *hit = hit.saturating_add(1);
            }
        }
    }

    /// 小循环块执行:白名单 FastOp 循环体按迭代紧凑执行,跳过逐轮 LOOPEND
    /// 派发;保持循环帧/counter/base_a、错误恢复点、命令命中计数与预算计账。
    fn exec_block_loop<const INSTRUMENTED: bool>(
        &mut self,
        st: &mut ExecState,
        task: &mut crate::task::TaskNode,
        plan: &CompiledScript,
        block: &BlockLoop,
        iterations: i64,
    ) -> Option<BlockRun> {
        if st.loops.len() >= NEST_LIMIT || iterations <= 0 {
            return None;
        }
        let frame_base_a = st.base_a;
        st.loops.push(LoopFrame {
            body_pc: block.pc.wrapping_add(1),
            end_pc: block.end_pc,
            limit: iterations,
            counter: 1,
            if_depth: st.if_stack.len(),
            base_a: frame_base_a,
        });
        if INSTRUMENTED && self.command_counters {
            self.record_block_pc_hit(plan, block.pc);
        }
        let mut consumed = 1usize;
        for iter in 1..=iterations {
            if let Some(frame) = st.loops.last_mut() {
                frame.counter = iter;
            }
            st.base_a = frame_base_a;
            for pc in block.body_start..block.body_end {
                self.cur_pc = pc;
                st.pc = pc;
                if INSTRUMENTED && self.command_counters {
                    self.record_block_pc_hit(plan, pc);
                }
                st.pc = pc.wrapping_add(1);
                let out = self.exec_plan_op(st, task, &plan.ops[pc as usize]);
                consumed += 1;
                match out {
                    Ok(StepOutcome::Continue) => {}
                    other => {
                        return Some(BlockRun {
                            result: other,
                            consumed,
                            completed: false,
                        })
                    }
                }
            }
            self.cur_pc = block.end_pc;
            if INSTRUMENTED && self.command_counters {
                self.record_block_pc_hit(plan, block.end_pc);
            }
            consumed += 1;
            if iter < iterations {
                if let Some(frame) = st.loops.last_mut() {
                    frame.counter = iter + 1;
                }
                st.base_a = frame_base_a;
                st.pc = block.body_start;
            }
        }
        st.loops.pop();
        st.pc = block.end_pc.wrapping_add(1);
        self.cur_pc = block.end_pc;
        Some(BlockRun {
            result: Ok(StepOutcome::Continue),
            consumed,
            completed: true,
        })
    }

    /// 小 IF 分支块执行:条件纯整数快求值,执行选中分支并跳过 IF/ELSE/IFBLEND/
    /// IFEND 派发;保持 IfFrame/base_a、错误恢复点、命中计数与预算计账。
    fn exec_block_if<const INSTRUMENTED: bool>(
        &mut self,
        st: &mut ExecState,
        task: &mut crate::task::TaskNode,
        plan: &CompiledScript,
        block: &BlockIf,
    ) -> Option<BlockRun> {
        if st.if_stack.len() >= NEST_LIMIT {
            return None;
        }
        let truthy = self.eval_plan_int_pure(st, &block.cond)? != 0;
        let base_a = st.base_a;
        let loop_depth = st.loops.len();
        st.if_stack.push(IfFrame {
            entry_pc: block.pc,
            end_pc: block.ifend_pc,
            base_a,
            loop_depth,
        });
        st.base_a = st.if_stack.len() as u8;
        if INSTRUMENTED && self.command_counters {
            self.record_block_pc_hit(plan, block.pc);
        }
        let mut consumed = 1usize;
        let (start, end) = if truthy {
            (block.body_start, block.body_end)
        } else if block.else_pc != 0 {
            self.cur_pc = block.else_pc;
            if INSTRUMENTED && self.command_counters {
                self.record_block_pc_hit(plan, block.else_pc);
            }
            st.pc = block.else_pc.wrapping_add(1);
            consumed += 1;
            (block.else_start, block.else_end)
        } else {
            (0, 0)
        };
        for pc in start..end {
            self.cur_pc = pc;
            st.pc = pc;
            if INSTRUMENTED && self.command_counters {
                self.record_block_pc_hit(plan, pc);
            }
            st.pc = pc.wrapping_add(1);
            let out = self.exec_plan_op(st, task, &plan.ops[pc as usize]);
            consumed += 1;
            match out {
                Ok(StepOutcome::Continue) => {}
                other => {
                    return Some(BlockRun {
                        result: other,
                        consumed,
                        completed: false,
                    })
                }
            }
        }
        if truthy && block.else_pc != 0 {
            let blend_pc = block.else_pc - 1;
            self.cur_pc = blend_pc;
            if INSTRUMENTED && self.command_counters {
                self.record_block_pc_hit(plan, blend_pc);
            }
            st.pc = block.ifend_pc;
            consumed += 1;
        }
        self.cur_pc = block.ifend_pc;
        if INSTRUMENTED && self.command_counters {
            self.record_block_pc_hit(plan, block.ifend_pc);
        }
        consumed += 1;
        st.if_stack.pop();
        st.base_a = st.if_stack.len() as u8;
        st.pc = block.ifend_pc.wrapping_add(1);
        Some(BlockRun {
            result: Ok(StepOutcome::Continue),
            consumed,
            completed: true,
        })
    }

    fn prepare_tight_loop(
        &self,
        st: &mut ExecState,
        tight: &TightLoop,
        iterations: i64,
    ) -> Option<smallvec::SmallVec<[PreparedTightOp; 64]>> {
        let caches = self.build_tight_op_caches(&*st, &tight.body)?;
        let mut overlay = TightScalarOverlay::new();
        let mut prepared: smallvec::SmallVec<[PreparedTightOp; 64]> =
            smallvec::SmallVec::new();
        for iter in 1..=iterations {
            st.loops.last_mut()?.counter = iter;
            self.prepare_tight_ops(
                st,
                &tight.body,
                &mut overlay,
                &mut prepared,
                Some(&caches),
            )?;
        }
        Some(prepared)
    }

    /// 循环体里与 `_LC`/循环内写入标量无关的下标(常量/不变标量)只求值并
    /// 校验一次 flat 偏移,后续轮次直接复用;任一下标不是不变形态则留待
    /// 逐轮求值(仍走同一预校验流程)。
    fn build_tight_op_caches(
        &self,
        st: &ExecState,
        body: &[TightOp],
    ) -> Option<smallvec::SmallVec<[TightOpCache; 16]>> {
        let mut written: smallvec::SmallVec<[VarRef; 16]> = smallvec::SmallVec::new();
        for op in body {
            if let TightOp::LetScalarInt { dst, .. } = op {
                let var = dst.var_ref();
                if var.id < self.sys_count {
                    return None;
                }
                written.push(var);
            }
        }
        let slot_invariant = |slot: &VarSlotRef| {
            let var = slot.var_ref();
            var.id >= self.sys_count && !written.contains(&var)
        };
        let index_invariant = |index: &IndexPlan| match index {
            IndexPlan::Const(_) => true,
            IndexPlan::Var(slot) | IndexPlan::VarOpConst { var: slot, .. } => {
                slot_invariant(slot)
            }
        };
        let mut out: smallvec::SmallVec<[TightOpCache; 16]> =
            smallvec::SmallVec::with_capacity(body.len());
        for op in body {
            let (dst, src) = match op {
                TightOp::LetScalarInt { .. } => {
                    (TightIndexCache::Varying, TightCopySourceCache::NotCopy)
                }
                TightOp::LetArrayIntValue {
                    dst: var, indices, ..
                } => {
                    let dst = if indices.iter().all(&index_invariant) {
                        let (idx, n) = self.eval_tight_indices(st, indices, None)?;
                        let flat = self.checked_indexed_offset(
                            var.var_ref(),
                            &idx[..n],
                            crate::value::ElemType::Int,
                        )?;
                        TightIndexCache::Flat(flat)
                    } else {
                        TightIndexCache::Varying
                    };
                    (dst, TightCopySourceCache::NotCopy)
                }
                TightOp::LetArrayStrConst {
                    dst: var, indices, ..
                } => {
                    let dst = if indices.iter().all(&index_invariant) {
                        let (idx, n) = self.eval_tight_indices(st, indices, None)?;
                        let flat = self.checked_indexed_offset(
                            var.var_ref(),
                            &idx[..n],
                            crate::value::ElemType::Str,
                        )?;
                        TightIndexCache::Flat(flat)
                    } else {
                        TightIndexCache::Varying
                    };
                    (dst, TightCopySourceCache::NotCopy)
                }
                TightOp::LetArrayCopy {
                    dst: dvar,
                    indices,
                    rhs,
                    ..
                } => {
                    let ops = rhs.ops.as_ref();
                    if ops.len() < 3 {
                        return None;
                    }
                    let ExprOp::PushRef(slot) = &ops[0] else {
                        return None;
                    };
                    if !matches!(ops[ops.len() - 1], ExprOp::ArrayLoad) {
                        return None;
                    }
                    let svar = slot.var_ref();
                    if svar.id < self.sys_count {
                        return None;
                    }
                    let ty = self.store.slot(svar)?.ty;
                    if !matches!(
                        ty,
                        crate::value::ElemType::Int | crate::value::ElemType::Str
                    ) {
                        return None;
                    }
                    let src_ops = &ops[1..ops.len() - 1];
                    let src = if tight_expr_ops_are_pure_int(src_ops)
                        && src_ops.iter().all(|op| match op {
                            ExprOp::LoadVar(slot) => slot_invariant(slot),
                            _ => true,
                        })
                    {
                        let (_, sidx, sn) =
                            self.parse_pure_array_access_ops(st, ops, None)?;
                        let flat =
                            self.checked_indexed_offset(svar, &sidx[..sn], ty)?;
                        TightCopySourceCache::Flat {
                            var: svar,
                            ty,
                            flat,
                        }
                    } else {
                        TightCopySourceCache::Varying { var: svar, ty }
                    };
                    let dst = if indices.iter().all(&index_invariant) {
                        let (idx, n) = self.eval_tight_indices(st, indices, None)?;
                        let flat =
                            self.checked_indexed_offset(dvar.var_ref(), &idx[..n], ty)?;
                        TightIndexCache::Flat(flat)
                    } else {
                        TightIndexCache::Varying
                    };
                    (dst, src)
                }
            };
            out.push(TightOpCache { dst, src });
        }
        Some(out)
    }

    fn prepare_tight_ops(
        &self,
        st: &ExecState,
        body: &[TightOp],
        overlay: &mut TightScalarOverlay,
        prepared: &mut smallvec::SmallVec<[PreparedTightOp; 64]>,
        caches: Option<&[TightOpCache]>,
    ) -> Option<()> {
        for (op_index, op) in body.iter().enumerate() {
            let cache = caches.and_then(|list| list.get(op_index)).copied();
            match op {
                    TightOp::LetScalarInt { dst, rhs, .. } => {
                        let var = dst.var_ref();
                        if var.id < self.sys_count {
                            return None;
                        }
                        let slot = self.store.slot(var)?;
                        if slot.ty != crate::value::ElemType::Int || !slot.is_scalar() {
                            return None;
                        }
                        let value = self.eval_plan_int_pure_mode(st, rhs, Some(&*overlay))?;
                        if !overlay.set(var, value) {
                            return None;
                        }
                        prepared.push(PreparedTightOp::ScalarInt { var, value });
                    }
                    TightOp::LetArrayIntValue {
                        dst, indices, rhs, ..
                    } => {
                        let var = dst.var_ref();
                        if var.id < self.sys_count {
                            return None;
                        }
                        let flat = match cache.map(|c| c.dst) {
                            Some(TightIndexCache::Flat(flat)) => flat,
                            _ => {
                                let (idx, n) = self.eval_tight_indices(
                                    st,
                                    indices,
                                    Some(&*overlay),
                                )?;
                                self.checked_indexed_offset(
                                    var,
                                    &idx[..n],
                                    crate::value::ElemType::Int,
                                )?
                            }
                        };
                        let value = self.eval_plan_int_pure_mode(st, rhs, Some(&*overlay))?;
                        prepared.push(PreparedTightOp::ArrayInt { var, flat, value });
                    }
                    TightOp::LetArrayStrConst { dst, indices, .. } => {
                        let var = dst.var_ref();
                        if var.id < self.sys_count {
                            return None;
                        }
                        let flat = match cache.map(|c| c.dst) {
                            Some(TightIndexCache::Flat(flat)) => flat,
                            _ => {
                                let (idx, n) = self.eval_tight_indices(
                                    st,
                                    indices,
                                    Some(&*overlay),
                                )?;
                                self.checked_indexed_offset(
                                    var,
                                    &idx[..n],
                                    crate::value::ElemType::Str,
                                )?
                            }
                        };
                        prepared.push(PreparedTightOp::StrConst {
                            var,
                            flat,
                            op_index: op_index as u16,
                        });
                    }
                    TightOp::LetArrayCopy {
                        dst, indices, rhs, ..
                    } => {
                        let dvar = dst.var_ref();
                        if dvar.id < self.sys_count {
                            return None;
                        }
                        let (svar, ty, src_flat) = match cache.map(|c| c.src) {
                            Some(TightCopySourceCache::Flat { var, ty, flat }) => {
                                (var, ty, flat)
                            }
                            Some(TightCopySourceCache::Varying { var, ty }) => {
                                let (_, sidx, sn) = self.parse_pure_array_access_ops(
                                    st,
                                    &rhs.ops,
                                    Some(&*overlay),
                                )?;
                                let flat =
                                    self.checked_indexed_offset(var, &sidx[..sn], ty)?;
                                (var, ty, flat)
                            }
                            Some(TightCopySourceCache::NotCopy) => return None,
                            None => {
                                let (svar, sidx, sn) = self.parse_pure_array_access_ops(
                                    st,
                                    &rhs.ops,
                                    Some(&*overlay),
                                )?;
                                let ty = self.store.slot(svar)?.ty;
                                if !matches!(
                                    ty,
                                    crate::value::ElemType::Int | crate::value::ElemType::Str
                                ) {
                                    return None;
                                }
                                let flat =
                                    self.checked_indexed_offset(svar, &sidx[..sn], ty)?;
                                (svar, ty, flat)
                            }
                        };
                        let dst_flat = match cache.map(|c| c.dst) {
                            Some(TightIndexCache::Flat(flat)) => flat,
                            _ => {
                                let (didx, dn) = self.eval_tight_indices(
                                    st,
                                    indices,
                                    Some(&*overlay),
                                )?;
                                self.checked_indexed_offset(dvar, &didx[..dn], ty)?
                            }
                        };
                        match ty {
                            crate::value::ElemType::Int => {
                                prepared.push(PreparedTightOp::CopyInt {
                                    src: svar,
                                    src_flat,
                                    dst: dvar,
                                    dst_flat,
                                });
                            }
                            crate::value::ElemType::Str => {
                                prepared.push(PreparedTightOp::CopyStr {
                                    src: svar,
                                    src_flat,
                                    dst: dvar,
                                    dst_flat,
                                });
                            }
                            _ => return None,
                        }
                    }
                }
            }
        Some(())
    }

    fn execute_prepared_tight(&mut self, body: &[TightOp], prepared: &[PreparedTightOp]) {
        for item in prepared {
            match *item {
                PreparedTightOp::ScalarInt { var, value } => {
                    let ok = self.store.write_scalar_int(var, value);
                    debug_assert!(ok, "tight scalar write prevalidated");
                    let _ = ok;
                }
                PreparedTightOp::ArrayInt { var, flat, value } => {
                    self.store.write_flat_int(var, flat, value);
                }
                PreparedTightOp::StrConst {
                    var,
                    flat,
                    op_index,
                } => {
                    let TightOp::LetArrayStrConst { bytes, .. } = &body[op_index as usize] else {
                        unreachable!("prepared str const index");
                    };
                    self.store.write_flat_str_copy(var, flat, bytes);
                }
                PreparedTightOp::CopyInt {
                    src,
                    src_flat,
                    dst,
                    dst_flat,
                } => {
                    let value = self
                        .store
                        .read_flat_int(src, src_flat)
                        .expect("tight int copy source prevalidated");
                    self.store.write_flat_int(dst, dst_flat, value);
                }
                PreparedTightOp::CopyStr {
                    src,
                    src_flat,
                    dst,
                    dst_flat,
                } => {
                    let bytes = self
                        .store
                        .read_flat_str_owned(src, src_flat)
                        .expect("tight str copy source prevalidated");
                    self.store.write_flat_str_owned(dst, dst_flat, bytes);
                }
            }
        }
    }

    #[inline]
    fn eval_tight_indices(
        &self,
        st: &ExecState,
        indices: &[IndexPlan],
        overlay: Option<&TightScalarOverlay>,
    ) -> Option<([i64; 8], usize)> {
        let n = indices.len();
        if n > 8 {
            return None;
        }
        let mut out = [0i64; 8];
        for (j, index) in indices.iter().enumerate() {
            out[j] = self.eval_index_plan_pure_mode(st, index, overlay)?;
        }
        Some((out, n))
    }

    /// 校验用户数组槽类型与下标并返回 flat 偏移;与读写快路径同口径。
    #[inline]
    fn checked_indexed_offset(
        &self,
        var: VarRef,
        indices: &[i64],
        want_ty: crate::value::ElemType,
    ) -> Option<usize> {
        let slot = self.store.slot(var)?;
        if slot.ty != want_ty {
            return None;
        }
        let flat = if indices.is_empty() {
            if slot.is_scalar() {
                0
            } else {
                return None;
            }
        } else if self.store.partial_index && indices.len() < slot.dims.len() {
            crate::value::linear_offset_prefix_for(Some(var), &slot.dims, indices).ok()?
        } else {
            crate::value::linear_offset_for(Some(var), &slot.dims, indices).ok()?
        };
        (flat < slot.data.len()).then_some(flat)
    }

    fn record_tight_if_hits(
        &mut self,
        plan: &CompiledScript,
        ir: usize,
        tight: &TightIf,
        truthy: bool,
    ) {
        if let Some(&opcode) = plan.opcodes.get(ir) {
            if let Some(hit) = self.command_hits.get_mut(usize::from(opcode)) {
                *hit = hit.saturating_add(1);
            }
        }
        if let Some(&opcode) = plan.opcodes.get(tight.ifend_pc as usize) {
            if let Some(hit) = self.command_hits.get_mut(usize::from(opcode)) {
                *hit = hit.saturating_add(1);
            }
        }
        if truthy {
            for op in &tight.body {
                if let Some(hit) = self.command_hits.get_mut(usize::from(op.opcode())) {
                    *hit = hit.saturating_add(1);
                }
            }
            if tight.else_pc != 0 {
                if let Some(&opcode) = plan.opcodes.get(tight.else_pc as usize - 1) {
                    if let Some(hit) = self.command_hits.get_mut(usize::from(opcode)) {
                        *hit = hit.saturating_add(1);
                    }
                }
            }
        } else if tight.else_pc != 0 {
            if let Some(&opcode) = plan.opcodes.get(tight.else_pc as usize) {
                if let Some(hit) = self.command_hits.get_mut(usize::from(opcode)) {
                    *hit = hit.saturating_add(1);
                }
            }
            for op in &tight.else_body {
                if let Some(hit) = self.command_hits.get_mut(usize::from(op.opcode())) {
                    *hit = hit.saturating_add(1);
                }
            }
        }
    }

    fn record_tight_loop_hits(
        &mut self,
        plan: &CompiledScript,
        ir: usize,
        tight: &TightLoop,
        iterations: i64,
    ) {
        if let Some(&opcode) = plan.opcodes.get(ir) {
            if let Some(hit) = self.command_hits.get_mut(usize::from(opcode)) {
                *hit = hit.saturating_add(1);
            }
        }
        let iters = iterations.max(0) as u64;
        for op in &tight.body {
            if let Some(hit) = self.command_hits.get_mut(usize::from(op.opcode())) {
                *hit = hit.saturating_add(iters);
            }
        }
        if let Some(&opcode) = plan.opcodes.get(tight.end_pc as usize) {
            if let Some(hit) = self.command_hits.get_mut(usize::from(opcode)) {
                *hit = hit.saturating_add(iters);
            }
        }
    }

    /// `LET array[纯下标] = 常量/纯表达式` 的直写快路径(文本快进与热循环)。
    /// 仅在目标为普通用户数组且类型/下标匹配时成功;任何不满足/越界/非匹配
    /// 类型都返回 false 回落 [`Self::plan_exec_let`],诊断与求值顺序不变。
    #[inline]
    fn try_let_array_set_fast(
        &mut self,
        st: &ExecState,
        dst: &LValueRef,
        rhs: &ExprProgram,
    ) -> bool {
        if !rhs.supported {
            return false;
        }
        let var = self.canonical_var(dst.var.var_ref());
        if var.id < self.sys_count {
            return false;
        }
        let mut indices: smallvec::SmallVec<[i64; 4]> = smallvec::SmallVec::new();
        for index in &dst.indices {
            let Some(v) = self.eval_index_plan_pure(st, index) else {
                return false;
            };
            indices.push(v);
        }
        if let Some(v) = self.eval_plan_int_pure(st, rhs) {
            return self.store.write_indexed_int(var, &indices, v);
        }
        if let [ExprOp::PushStr(bytes)] = rhs.ops.as_ref() {
            return self.store.write_indexed_str(var, &indices, bytes);
        }
        let Some(value) = self.eval_plan_pure_value(st, rhs) else {
            return false;
        };
        match value {
            Value::Int(v) => self.store.write_indexed_int(var, &indices, v),
            Value::Str(bytes) => self.store.write_indexed_str_owned(var, &indices, bytes),
            _ => false,
        }
    }

    /// 标量 `LET`:不构造下标容器,直接求值/写槽(热路径大头);常量或纯 INT
    /// 标量 RHS 直写,其余回落通用求值以保持诊断/类型转换语义。
    #[inline]
    fn plan_exec_let_scalar(
        &mut self,
        st: &ExecState,
        dst: &VarSlotRef,
        op: AssignOp,
        rhs: &ExprProgram,
    ) -> Result<(), VmError> {
        let var = self.canonical_var(dst.var_ref());
        if op == AssignOp::Set && rhs.supported {
            let direct = match rhs.ops.as_ref() {
                [ExprOp::PushInt(v)] => Some(*v),
                [ExprOp::LoadVar(src)] => self.plan_read_scalar_int_opt(st, src),
                _ => None,
            };
            if let Some(v) = direct {
                if var.id >= self.sys_count && self.store.write_scalar_int(var, v) {
                    return Ok(());
                }
            }
        }
        let rhs_value = self.eval_plan_expr(st, rhs)?;
        self.plan_assign_scalar(var, op, rhs_value)
    }

    fn plan_assign_scalar(
        &mut self,
        var: crate::value::VarRef,
        op: AssignOp,
        rhs_value: Value,
    ) -> Result<(), VmError> {
        match op {
            AssignOp::Set => {
                if let Value::Int(v) = rhs_value {
                    if self.store.write_scalar_int(var, v) {
                        return Ok(());
                    }
                    self.store.write_owned(var, &[], Value::Int(v))?;
                } else {
                    self.store.write_owned(var, &[], rhs_value)?;
                }
            }
            _ => {
                // 常见形态:`@int += 常量`。直接在 i64 上算并写回，免掉
                // `Value::Int` 包装 + `compound` 的 Result/Diagnostic 对象；
                // 语法/溢出/除零口径与 `Value::{add,sub,...}` 完全一致
                // (wrapping_* + 除零写 0),类型不符再走通用回退。
                if let Value::Int(rv) = rhs_value {
                    if let Some(cur) = self.store.scalar_int(var) {
                        let result = match op {
                            AssignOp::Add => cur.wrapping_add(rv),
                            AssignOp::Sub => cur.wrapping_sub(rv),
                            AssignOp::Mul => cur.wrapping_mul(rv),
                            AssignOp::Div => {
                                if rv == 0 {
                                    0
                                } else {
                                    cur.wrapping_div(rv)
                                }
                            }
                            AssignOp::Mod => {
                                if rv == 0 {
                                    0
                                } else {
                                    cur.wrapping_rem(rv)
                                }
                            }
                            AssignOp::And => cur & rv,
                            AssignOp::Or => cur | rv,
                            AssignOp::Xor => cur ^ rv,
                            AssignOp::Set => unreachable!("Set 在上面单独分支"),
                        };
                        if self.store.write_scalar_int(var, result) {
                            return Ok(());
                        }
                    }
                } else {
                    let code = assign_op_code(op);
                    if let (Some(cur), Value::Int(rv)) =
                        (self.store.scalar_int(var), &rhs_value)
                    {
                        if let Ok(value) = crate::vm::handlers::helpers::compound(
                            code,
                            &Value::Int(cur),
                            &Value::Int(*rv),
                        ) {
                            if let Value::Int(v) = value {
                                if self.store.write_scalar_int(var, v) {
                                    return Ok(());
                                }
                                self.store.write(var, &[], &Value::Int(v))?;
                            } else {
                                self.store.write(var, &[], &value)?;
                            }
                            return Ok(());
                        }
                    }
                    let cur = self.store.read(var, &[])?;
                    let value =
                        crate::vm::handlers::helpers::compound(code, &cur, &rhs_value)?;
                    self.store.write(var, &[], &value)?;
                    return Ok(());
                }
                let code = assign_op_code(op);
                let cur = self.store.read(var, &[])?;
                let value = crate::vm::handlers::helpers::compound(code, &cur, &rhs_value)?;
                self.store.write(var, &[], &value)?;
            }
        }
        Ok(())
    }

    /// 求值通用左值栈程序:首 Ref 为基址,其后值均为整数下标(错误顺序
    /// 与参考 `eval_lvalue_instrs_with` 一致)。
    fn eval_plan_lvalue_ops(
        &mut self,
        st: &ExecState,
        ops: &[ExprOp],
    ) -> Result<(VarRef, smallvec::SmallVec<[i64; 4]>), VmError> {
        let mut stack = self.eval_plan_ops_stack(st, ops, false)?;
        let at = stack
            .iter()
            .position(|s| matches!(s, PlanStack::Ref(_)))
            .ok_or_else(|| {
                diag::fatal(
                    code::rt::EXPR_MALFORMED,
                    Boundary::Script,
                    "左值窗口不含变量引用",
                )
            })?;
        let mut indices = smallvec::SmallVec::<[i64; 4]>::new();
        for slot in stack.iter().skip(at + 1) {
            match slot {
                PlanStack::Val(Value::Int(v)) => indices.push(*v),
                PlanStack::Val(other) => {
                    return Err(diag::fatal(
                        code::rt::VAR_TYPE,
                        Boundary::Script,
                        format!("下标必须是整数,得到 {}", other.type_name()),
                    )
                    .into())
                }
                PlanStack::Ref(r) => {
                    return Err(diag::fatal(
                        code::rt::EXPR_MALFORMED,
                        Boundary::Script,
                        format!("下标表混入变量引用 {}", r.display()),
                    )
                    .into())
                }
            }
        }
        let var = match stack.remove(at) {
            PlanStack::Ref(r) => r,
            PlanStack::Val(_) => unreachable!("at 由 Ref 位置确定"),
        };
        Ok((var, indices))
    }

    fn plan_exec_let_values(
        &mut self,
        st: &mut ExecState,
        var: VarRef,
        indices: &[i64],
        op: AssignOp,
        rhs: &ExprProgram,
    ) -> Result<(), VmError> {
        let rhs_value = self.eval_plan_expr(st, rhs)?;
        let var = self.canonical_var(var);
        if indices.is_empty() {
            return self.plan_assign_scalar(var, op, rhs_value);
        }
        match op {
            AssignOp::Set => {
                if let Value::Int(v) = rhs_value {
                    if !indices.is_empty() && self.store.write_indexed_int(var, indices, v) {
                        return Ok(());
                    }
                    self.store.write_owned(var, indices, Value::Int(v))?;
                } else {
                    self.store.write_owned(var, indices, rhs_value)?;
                }
            }
            _ => {
                let code = assign_op_code(op);
                let cur = self.store.read(var, indices)?;
                let value =
                    crate::vm::handlers::helpers::compound(code, &cur, &rhs_value)?;
                self.store.write(var, indices, &value)?;
            }
        }
        Ok(())
    }

    fn plan_exec_let(
        &mut self,
        st: &mut ExecState,
        var: &VarSlotRef,
        index_exprs: &[IndexPlan],
        op: AssignOp,
        rhs: &ExprProgram,
    ) -> Result<(), VmError> {
        let mut indices: smallvec::SmallVec<[i64; 4]> = smallvec::SmallVec::new();
        for expr in index_exprs {
            let value = if let Some(v) = self.eval_index_plan_pure(st, expr) {
                v
            } else {
                match self.eval_index_plan_value(st, expr)? {
                    Value::Int(v) => v,
                    other => {
                        return Err(diag::fatal(
                            code::rt::VAR_TYPE,
                            Boundary::Script,
                            format!("下标必须是整数,得到 {}", other.type_name()),
                        )
                        .into())
                    }
                }
            };
            indices.push(value);
        }
        self.plan_exec_let_values(st, var.var_ref(), &indices, op, rhs)
    }

    fn plan_exec_declare_scalar(
        &mut self,
        st: &mut ExecState,
        dst: &VarSlotRef,
        ty: u8,
        init: Option<&ExprProgram>,
        init_slotref: Option<&LValueRef>,
    ) -> Result<(), VmError> {
        let ty = crate::value::ElemType::from_code(ty).ok_or_else(|| {
            diag::fatal(
                code::rt::CMD_SLOT,
                Boundary::Script,
                format!("Plan 声明类型码 {ty} 非法"),
            )
        })?;
        let init = if let Some(slotref) = init_slotref {
            let indices = self.eval_lvalue_indices(st, &slotref.indices)?;
            let var = slotref.var.var_ref();
            let is_str_array = self
                .store
                .slot(var)
                .is_some_and(|s| matches!(s.ty, crate::value::ElemType::Str));
            if !indices.is_empty() && is_str_array {
                self.report(diag::verbose(
                    code::rt::PARAM_SLOT_TRACE,
                    Boundary::Script,
                    format!(
                        "INT 声明引用→槽号:{} 下标{:?} → id {}",
                        var.display(),
                        indices,
                        var.id
                    ),
                ));
                Value::Int(i64::from(var.id))
            } else {
                match init {
                    Some(expr) => self.eval_plan_expr(st, expr)?,
                    None => ty.default_value(),
                }
            }
        } else {
            match init {
                Some(expr) => self.eval_plan_expr(st, expr)?,
                None => ty.default_value(),
            }
        };
        let var = dst.var_ref();
        self.store.reset_declared(var, ty, &[], &init)?;
        Ok(())
    }

    #[inline]
    fn plan_condition(&mut self, st: &ExecState, cond: &ExprProgram) -> Result<bool, VmError> {
        if let Some(v) = self.eval_plan_int_pure(st, cond) {
            return Ok(v != 0);
        }
        if !cond.int_flavor {
            match cond.ops.as_ref() {
                [ExprOp::PushInt(k)] => return Ok(*k != 0),
                [ExprOp::PushFloat(f)] => return Ok(*f != 0.0),
                [ExprOp::LoadVar(slot)] => {
                    let var = slot.var_ref();
                    if var.id >= self.sys_count {
                        if let Some(v) = self.store.scalar_int(var) {
                            return Ok(v != 0);
                        }
                    }
                }
                [ExprOp::LoadVar(slot), ExprOp::PushInt(k), cop] => {
                    let var = slot.var_ref();
                    if var.id >= self.sys_count {
                        if let Some(v) = self.store.scalar_int(var) {
                            if let Some(op) = expr_op_to_byte(cop) {
                                if let Value::Int(r) = crate::expr::binary_int_i64(op, v, *k) {
                                    return Ok(r != 0);
                                }
                            }
                        }
                    }
                }
                [ExprOp::PushInt(k), ExprOp::LoadVar(slot), cop] => {
                    let var = slot.var_ref();
                    if var.id >= self.sys_count {
                        if let Some(v) = self.store.scalar_int(var) {
                            if let Some(op) = expr_op_to_byte(cop) {
                                if let Value::Int(r) = crate::expr::binary_int_i64(op, *k, v) {
                                    return Ok(r != 0);
                                }
                            }
                        }
                    }
                }
                [ExprOp::LoadVar(a), ExprOp::LoadVar(b), cop] => {
                    let va = a.var_ref();
                    let vb = b.var_ref();
                    if va.id >= self.sys_count && vb.id >= self.sys_count {
                        if let (Some(x), Some(y)) =
                            (self.store.scalar_int(va), self.store.scalar_int(vb))
                        {
                            if let Some(op) = expr_op_to_byte(cop) {
                                if let Value::Int(r) = crate::expr::binary_int_i64(op, x, y) {
                                    return Ok(r != 0);
                                }
                            }
                        }
                    }
                }
                [ExprOp::PushRef(slot), ExprOp::PushInt(i), ExprOp::ArrayLoad] => {
                    let var = slot.var_ref();
                    if var.id >= self.sys_count {
                        if let Ok(Value::Int(v)) = self.store.read(var, &[*i]) {
                            return Ok(v != 0);
                        }
                    }
                }
                [ExprOp::PushRef(slot), ExprOp::PushInt(i), ExprOp::ArrayLoad, ExprOp::PushInt(k), cop] => {
                    let var = slot.var_ref();
                    if var.id >= self.sys_count {
                        if let Ok(Value::Int(v)) = self.store.read(var, &[*i]) {
                            if let Some(op) = expr_op_to_byte(cop) {
                                if let Value::Int(r) = crate::expr::binary_int_i64(op, v, *k) {
                                    return Ok(r != 0);
                                }
                            }
                        }
                    }
                }
                [ExprOp::PushRef(slot), ExprOp::LoadVar(idx), ExprOp::ArrayLoad] => {
                    let var = slot.var_ref();
                    if var.id >= self.sys_count {
                        if let Some(index) = self.plan_read_scalar_int_opt(st, idx) {
                            if let Ok(Value::Int(v)) = self.store.read(var, &[index]) {
                                return Ok(v != 0);
                            }
                        }
                    }
                }
                [ExprOp::PushRef(slot), ExprOp::LoadVar(idx), ExprOp::ArrayLoad, ExprOp::PushInt(k), cop] => {
                    let var = slot.var_ref();
                    if var.id >= self.sys_count {
                        if let Some(index) = self.plan_read_scalar_int_opt(st, idx) {
                            if let Ok(Value::Int(v)) = self.store.read(var, &[index]) {
                                if let Some(op) = expr_op_to_byte(cop) {
                                    if let Value::Int(r) = crate::expr::binary_int_i64(op, v, *k) {
                                        return Ok(r != 0);
                                    }
                                }
                            }
                        }
                    }
                }
                [ExprOp::PushRef(slot), ExprOp::LoadVar(idx), ExprOp::ArrayLoad, ExprOp::LoadVar(rhs), cop] => {
                    let var = slot.var_ref();
                    let rvar = rhs.var_ref();
                    if var.id >= self.sys_count && rvar.id >= self.sys_count {
                        if let (Some(index), Some(rv)) = (
                            self.plan_read_scalar_int_opt(st, idx),
                            self.store.scalar_int(rvar),
                        ) {
                            if let Ok(Value::Int(v)) = self.store.read(var, &[index]) {
                                if let Some(op) = expr_op_to_byte(cop) {
                                    if let Value::Int(r) = crate::expr::binary_int_i64(op, v, rv) {
                                        return Ok(r != 0);
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        match self.eval_plan_expr(st, cond) {
            Ok(Value::Int(v)) => Ok(v != 0),
            Ok(Value::Float(v)) => Ok(v != 0.0),
            Ok(v) => Ok(v.truthy()?),
            Err(d) => {
                let recoverable = matches!(
                    d.severity,
                    yu_log::Severity::Unimplemented | yu_log::Severity::Recoverable
                );
                if !recoverable {
                    return Err(d.into());
                }
                self.report(d);
                Ok(false)
            }
        }
    }

    #[inline]
    fn plan_exec_if(
        &mut self,
        st: &mut ExecState,
        pc: u32,
        cond: &ExprProgram,
        else_pc: u32,
        end_pc: u32,
    ) -> Result<StepOutcome, VmError> {
        if st.if_stack.len() >= NEST_LIMIT {
            return Err(crate::task::nesting_error("IF", st.if_stack.len(), NEST_LIMIT).into());
        }
        st.if_stack.push(IfFrame {
            entry_pc: pc,
            end_pc,
            base_a: st.base_a,
            loop_depth: st.loops.len(),
        });
        st.base_a = st.if_stack.len() as u8;
        let truthy = self.plan_condition(st, cond)?;
        if truthy {
            return Ok(StepOutcome::Continue);
        }
        let to = if else_pc != 0 { else_pc } else { end_pc };
        if to == 0 {
            return Err(diag::fatal(
                code::rt::CMD_WINDOWS,
                Boundary::Script,
                "IF 假分支目标为 0(ELSE 目标与出口都未给)",
            )
            .into());
        }
        // Plan 快路径只在 `record_events=false` 执行,不产生 Jump 事件。
        st.pc = to;
        Ok(StepOutcome::Continue)
    }

    fn plan_exec_else(
        &mut self,
        st: &mut ExecState,
        cond: Option<&ExprProgram>,
        next_pc: u32,
        _end_pc: u32,
    ) -> Result<StepOutcome, VmError> {
        let Some(cond) = cond else {
            return Ok(StepOutcome::Continue);
        };
        let top = *st.if_stack.last().ok_or_else(|| {
            diag::fatal(
                code::rt::CMD_WINDOWS,
                Boundary::Script,
                "ELSE 无配对 IF(引擎同族报错)",
            )
        })?;
        let truthy = self.plan_condition(st, cond)?;
        if truthy {
            return Ok(StepOutcome::Continue);
        }
        let to = if next_pc != 0 { next_pc } else { top.end_pc };
        // Plan 快路径只在 `record_events=false` 执行,不产生 Jump 事件。
        st.pc = to;
        Ok(StepOutcome::Continue)
    }

    #[inline]
    /// `IFBLEND`:与参考 `op_ifblend` 同语义,只把 pc 跳到当前 IF 块出口。
    /// Plan 快路径仅在 `record_events=false` 使用,控制流 `Jump` 事件不入队,
    /// 因而无需走事件路径。
    fn plan_exec_ifblend(&mut self, st: &mut ExecState) -> Result<StepOutcome, VmError> {
        let Some(top) = st.if_stack.last() else {
            return Err(diag::fatal(
                code::rt::CMD_WINDOWS,
                Boundary::Script,
                "IFBLEND 无配对 IF",
            )
            .into());
        };
        st.pc = top.end_pc;
        Ok(StepOutcome::Continue)
    }

    fn plan_exec_ifend(&mut self, st: &mut ExecState, pc: u32) -> Result<StepOutcome, VmError> {
        if st.if_stack.pop().is_none() {
            return Err(diag::fatal(
                code::rt::CMD_WINDOWS,
                Boundary::Script,
                format!("IFEND 无配对 IF(s{} pc={})", st.script_id, pc),
            )
            .into());
        }
        st.base_a = st.if_stack.len() as u8;
        Ok(StepOutcome::Continue)
    }

    fn plan_exec_loop(
        &mut self,
        st: &mut ExecState,
        pc: u32,
        limit: Option<&ExprProgram>,
        end_pc: u32,
    ) -> Result<StepOutcome, VmError> {
        if st.loops.len() >= NEST_LIMIT {
            return Err(crate::task::nesting_error("LOOP", st.loops.len(), NEST_LIMIT).into());
        }
        let limit = match limit {
            Some(expr) => match self.eval_plan_int_pure(st, expr) {
                Some(v) => v,
                None => {
                    let v = self.eval_plan_expr(st, expr)?;
                    v.to_int_param()?
                }
            },
            None => -1,
        };
        st.loops.push(LoopFrame {
            body_pc: pc.wrapping_add(1),
            end_pc,
            limit,
            counter: 1,
            if_depth: st.if_stack.len(),
            base_a: st.base_a,
        });
        if limit == 0 {
            st.pc = end_pc;
        }
        Ok(StepOutcome::Continue)
    }

    #[inline]
    fn plan_exec_loopend(&mut self, st: &mut ExecState, pc: u32) -> Result<StepOutcome, VmError> {
        let Some(top) = st.loops.last_mut() else {
            return Err(diag::fatal(
                code::rt::CMD_WINDOWS,
                Boundary::Script,
                format!("LOOPEND 无配对 LOOP(s{} pc={})", st.script_id, pc),
            )
            .into());
        };
        let counter = top.counter + 1;
        let continue_loop = if top.limit < 0 {
            true
        } else {
            counter <= top.limit
        };
        if continue_loop {
            top.counter = counter;
            let body_pc = top.body_pc;
            let base_a = top.base_a;
            st.base_a = base_a;
            st.pc = body_pc;
        } else {
            st.loops.pop();
        }
        Ok(StepOutcome::Continue)
    }

    fn plan_exec_gosub(
        &mut self,
        st: &mut ExecState,
        pc: u32,
        target: IrTarget,
        args: &ArgsPlan,
    ) -> Result<StepOutcome, VmError> {
        if self.other.is_some() {
            // v555 商业运行面:实参按类型存 V555Frame(稀疏);无参调用
            // 不分配 `Box<V555Frame>`(读取 `_PINT/_PFLG` 默认 0);
            // 有参调用从帧池复用 Box,避免热循环 5000+ 次/帧的堆分配。
            let mut frame: Option<Box<crate::vm::V555Frame>> = None;
            let mut arg_ord = 0u32;
            for arg in &args.args {
                let value = if let Some(slotref) = &arg.ref_slot {
                    let indices = self.eval_lvalue_indices(st, &slotref.indices)?;
                    let var = slotref.var.var_ref();
                    let is_str_array = self
                        .store
                        .slot(var)
                        .is_some_and(|s| matches!(s.ty, crate::value::ElemType::Str));
                    if !indices.is_empty() && (is_str_array || var.space.is_legacy()) {
                        Value::Int(i64::from(var.id))
                    } else {
                        self.eval_plan_expr(st, &arg.expr)?
                    }
                } else {
                    self.eval_plan_expr(st, &arg.expr)?
                };
                let value = match self.translation.as_mut() {
                    Some(table) => table.translate_call_arg(st.script_id, pc, arg_ord, value),
                    None => value,
                };
                arg_ord += 1;
                let (ty, kind) = match arg.ty {
                    1 => (crate::expr::ParamTy::Int, 0),
                    2 => (crate::expr::ParamTy::Float, 1),
                    3 => (crate::expr::ParamTy::Str, 2),
                    _ => (crate::expr::ParamTy::Raw, 0),
                };
                let idx = usize::from(arg.index);
                if idx >= 16 {
                    return Err(diag::fatal(
                        code::rt::CMD_SLOT,
                        Boundary::Script,
                        format!("Plan GOSUB 参数序号 {} 越界", arg.index),
                    )
                    .into());
                }
                if frame.is_none() {
                    frame = Some(self.take_v555_frame());
                }
                frame
                    .as_mut()
                    .expect("just populated")
                    .set_arg(idx, kind, ty.coerce(value));
            }
            if st.frames.len() > GOSUB_MAX_CALLS {
                return Err(
                    crate::task::nesting_error("GOSUB", st.frames.len() - 1, GOSUB_MAX_CALLS)
                        .into(),
                );
            }
            let mut shared = GosubFrame::new(st.script_id, st.pc, st.base_a);
            shared.if_depth = st.if_stack.len();
            shared.loop_depth = st.loops.len();
            shared.v555 = frame;
            st.frames.push(shared);
            let base_a = st.base_a;
            self.jump_to(
                st,
                target.script_id,
                target.pc,
                base_a,
                JumpKind::Gosub,
                pc,
            )?;
            return Ok(StepOutcome::Continue);
        }
        let mut frame = GosubFrame::new(st.script_id, st.pc, st.base_a);
        let mut arg_ord = 0u32;
        for arg in &args.args {
            let value = self.eval_plan_expr(st, &arg.expr)?;
            let value = match self.translation.as_mut() {
                Some(table) => table.translate_call_arg(st.script_id, pc, arg_ord, value),
                None => value,
            };
            arg_ord += 1;
            let ty = match arg.ty {
                1 => crate::expr::ParamTy::Int,
                2 => crate::expr::ParamTy::Float,
                3 => crate::expr::ParamTy::Str,
                _ => crate::expr::ParamTy::Raw,
            };
            let idx = usize::from(arg.index);
            if idx >= 16 {
                return Err(diag::fatal(
                    code::rt::CMD_SLOT,
                    Boundary::Script,
                    format!("Plan GOSUB 参数序号 {} 越界", arg.index),
                )
                .into());
            }
            frame.set_arg(idx, ty.coerce(value));
        }
        if st.frames.len() > GOSUB_MAX_CALLS {
            return Err(
                crate::task::nesting_error("GOSUB", st.frames.len() - 1, GOSUB_MAX_CALLS).into(),
            );
        }
        frame.if_depth = st.if_stack.len();
        frame.loop_depth = st.loops.len();
        st.frames.push(frame);
        let base_a = st.base_a;
        self.jump_to(
            st,
            target.script_id,
            target.pc,
            base_a,
            JumpKind::Gosub,
            pc,
        )?;
        Ok(StepOutcome::Continue)
    }

    fn plan_exec_return(
        &mut self,
        st: &mut ExecState,
        pc: u32,
        values: &RetPlan,
    ) -> Result<StepOutcome, VmError> {
        if st.frames.len() <= 1 {
            return Ok(StepOutcome::Finish);
        }
        if self.other.is_some() {
            let mut ret = if values.args.is_empty() {
                None
            } else {
                let mut ret = crate::vm::V555Frame::default();
                for arg in &values.args {
                    let value = self.eval_plan_expr(st, &arg.expr)?;
                    let (ty, kind) = match arg.ty {
                        1 => (crate::expr::ParamTy::Int, 0),
                        2 => (crate::expr::ParamTy::Float, 1),
                        3 => (crate::expr::ParamTy::Str, 2),
                        _ => (crate::expr::ParamTy::Raw, 0),
                    };
                    let idx = usize::from(arg.index);
                    if idx >= 16 {
                        return Err(diag::fatal(
                            code::rt::CMD_SLOT,
                            Boundary::Script,
                            format!("Plan RETURN 参数序号 {} 越界", arg.index),
                        )
                        .into());
                    }
                    ret.set_ret(idx, kind, ty.coerce(value));
                }
                Some(ret)
            };
            let frame = st.frames.pop().expect("帧数 > 1");
            let return_script = frame.return_script;
            let return_pc = frame.return_pc;
            let base_a = frame.base_a;
            st.if_stack.truncate(frame.if_depth);
            st.loops.truncate(frame.loop_depth);
            if let Some(ret) = ret.as_mut() {
                if let Some(caller) = st.frames.last_mut() {
                    if caller.v555.is_none() {
                        caller.v555 = Some(self.take_v555_frame());
                    }
                    let f = caller.v555.as_mut().expect("just populated");
                    f.ret = std::mem::take(&mut ret.ret);
                    f.ret_flags = ret.ret_flags;
                }
            } else if let Some(caller) = st.frames.last_mut() {
                if let Some(f) = caller.v555.as_mut() {
                    f.ret.clear();
                    f.ret_flags = 0;
                }
            }
            if let Some(old) = frame.v555 {
                self.recycle_v555_frame(old);
            }
            self.jump_to(
                st,
                return_script,
                return_pc,
                base_a,
                JumpKind::Return,
                pc,
            )?;
            return Ok(StepOutcome::Continue);
        }
        let mut ret: crate::vm::FrameValues = Default::default();
        let mut ret_flags = 0u16;
        for arg in &values.args {
            let value = self.eval_plan_expr(st, &arg.expr)?;
            let ty = match arg.ty {
                1 => crate::expr::ParamTy::Int,
                2 => crate::expr::ParamTy::Float,
                3 => crate::expr::ParamTy::Str,
                _ => crate::expr::ParamTy::Raw,
            };
            let idx = usize::from(arg.index);
            if idx >= 16 {
                return Err(diag::fatal(
                    code::rt::CMD_SLOT,
                    Boundary::Script,
                    format!("Plan RETURN 参数序号 {} 越界", arg.index),
                )
                .into());
            }
            let idx8 = idx as u8;
            let coerced = ty.coerce(value);
            if let Some((_, slot)) = ret.iter_mut().find(|(i, _)| *i == idx8) {
                *slot = coerced;
            } else {
                ret.push((idx8, coerced));
            }
            ret_flags |= 1u16 << idx;
        }
        let frame = st.frames.pop().expect("帧数 > 1");
        st.if_stack.truncate(frame.if_depth);
        st.loops.truncate(frame.loop_depth);
        if let Some(caller) = st.frames.last_mut() {
            caller.ret = ret;
            caller.ret_flags = ret_flags;
        }
        self.jump_to(
            st,
            frame.return_script,
            frame.return_pc,
            frame.base_a,
            JumpKind::Return,
            pc,
        )?;
        Ok(StepOutcome::Continue)
    }

    /// 动态标签解析(与参考 `label_from_window_opt` 同错误文案/顺序)。
    fn resolve_dynamic_label(
        &mut self,
        st: &ExecState,
        expr: &ExprProgram,
        empty_ok: bool,
    ) -> Result<Option<crate::vm::LabelTarget>, VmError> {
        let value = self.eval_plan_expr(st, expr)?;
        let Value::Str(name) = value else {
            return Err(diag::fatal(
                code::rt::VAR_TYPE,
                Boundary::Script,
                format!("标签参数必须是字符串,得到 {}", value.type_name()),
            )
            .into());
        };
        if name.is_empty() {
            return if empty_ok {
                Ok(None)
            } else {
                Err(diag::fatal(
                    code::rt::LABEL,
                    Boundary::Script,
                    "标签不存在:(空标签)".to_string(),
                )
                .into())
            };
        }
        self.find_label_target(&name).map(Some).ok_or_else(|| {
            let detail = format!(
                "标签不存在:{}",
                crate::vm::handlers::helpers::cp932_lossy(&name)
            );
            VmError::Fatal(diag::fatal(code::rt::LABEL, Boundary::Script, detail))
        })
    }

    fn plan_exec_gosub_dynamic(
        &mut self,
        st: &mut ExecState,
        pc: u32,
        label: &ExprProgram,
        args: &ArgsPlan,
    ) -> Result<StepOutcome, VmError> {
        let Some(label) = self.resolve_dynamic_label(st, label, false)? else {
            unreachable!("empty_ok=false 返回错误");
        };
        let target = IrTarget {
            script_id: label.script_id,
            pc: label.pc,
        };
        self.plan_exec_gosub(st, pc, target, args)
    }

    fn plan_exec_go_dynamic(
        &mut self,
        st: &mut ExecState,
        pc: u32,
        label: &ExprProgram,
    ) -> Result<StepOutcome, VmError> {
        let Some(label) = self.resolve_dynamic_label(st, label, true)? else {
            return Ok(StepOutcome::Continue);
        };
        let target = IrTarget {
            script_id: label.script_id,
            pc: label.pc,
        };
        self.plan_exec_go(st, pc, target, label.base_a, label.base_b, false)
    }

    fn plan_exec_go(
        &mut self,
        st: &mut ExecState,
        pc: u32,
        target: IrTarget,
        base_a: u8,
        base_b: u8,
        empty_ok: bool,
    ) -> Result<StepOutcome, VmError> {
        if empty_ok {
            return Ok(StepOutcome::Continue);
        }
        let (frame_if_depth, frame_loop_depth) = st
            .frames
            .last()
            .map(|f| (f.if_depth, f.loop_depth))
            .unwrap_or((0, 0));
        let if_depth = usize::from(base_a) + frame_if_depth;
        let loop_depth = usize::from(base_b) + frame_loop_depth;
        if if_depth >= NEST_LIMIT {
            return Err(crate::task::nesting_error("GO", if_depth, NEST_LIMIT).into());
        }
        if loop_depth >= NEST_LIMIT {
            return Err(crate::task::nesting_error("GO", loop_depth, NEST_LIMIT).into());
        }
        if if_depth < st.if_stack.len() {
            st.if_stack.truncate(if_depth);
        }
        if loop_depth < st.loops.len() {
            st.loops.truncate(loop_depth);
        }
        self.jump_to(
            st,
            target.script_id,
            target.pc,
            if_depth as u8,
            JumpKind::Go,
            pc,
        )?;
        Ok(StepOutcome::Continue)
    }
}

fn i64_decimal_len(v: i64) -> usize {
    let mut n = v.unsigned_abs();
    let mut len = usize::from(v < 0);
    if n == 0 {
        return 1;
    }
    while n > 0 {
        len += 1;
        n /= 10;
    }
    len
}

fn push_i64_decimal(out: &mut Vec<u8>, v: i64) {
    if v == 0 {
        out.push(b'0');
        return;
    }
    if v < 0 {
        out.push(b'-');
    }
    let mut n = v.unsigned_abs();
    let mut digits = [0u8; 20];
    let mut pos = digits.len();
    while n > 0 {
        pos -= 1;
        digits[pos] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out.extend_from_slice(&digits[pos..]);
}

fn tight_loop_limit_from_expr(limit: &ExprProgram) -> Option<TightLoopLimit> {
    if !limit.supported || !tight_expr_ops_are_pure_int(&limit.ops) {
        return None;
    }
    match limit.ops.as_ref() {
        [ExprOp::PushInt(v)] | [ExprOp::PushInt(v), ExprOp::ToIntParam | ExprOp::ToInt] => {
            if *v <= 0 {
                None
            } else {
                Some(TightLoopLimit::Const(*v))
            }
        }
        _ => Some(TightLoopLimit::Expr(limit.clone())),
    }
}

/// 小循环/分支块可容纳命令:全部为不改变控制流、不让出、不产生任务效果
/// 的 FastOp。其余命令站点不融合,走普通逐条路径。
fn block_op_supported(op: &FastOp) -> bool {
    matches!(
        op,
        FastOp::Noop { .. }
            | FastOp::LetScalar { .. }
            | FastOp::LetArray { .. }
            | FastOp::LetComplex { .. }
            | FastOp::Info { .. }
            | FastOp::Varact { .. }
            | FastOp::DomainCall { .. }
            | FastOp::CgLint { .. }
    )
}

fn tight_expr_ops_are_pure_int(ops: &[ExprOp]) -> bool {
    ops.iter().all(|op| {
        matches!(
            op,
            ExprOp::PushInt(_)
                | ExprOp::LoadVar(_)
                | ExprOp::Neg
                | ExprOp::ToInt
                | ExprOp::ToIntParam
                | ExprOp::Add
                | ExprOp::Sub
                | ExprOp::Mul
                | ExprOp::Div
                | ExprOp::Mod
                | ExprOp::BitAnd
                | ExprOp::BitOr
                | ExprOp::BitXor
                | ExprOp::Eq
                | ExprOp::Ne
                | ExprOp::Lt
                | ExprOp::Le
                | ExprOp::Gt
                | ExprOp::Ge
                | ExprOp::LogAnd
                | ExprOp::LogOr
        )
    })
}

fn tight_scalar_rhs(rhs: &ExprProgram) -> bool {
    rhs.supported && tight_expr_ops_are_pure_int(&rhs.ops)
}

fn tight_array_access_shape(rhs: &ExprProgram) -> bool {
    rhs.supported
        && rhs.ops.len() >= 3
        && matches!(rhs.ops.first(), Some(ExprOp::PushRef(_)))
        && matches!(rhs.ops.last(), Some(ExprOp::ArrayLoad))
        && tight_expr_ops_are_pure_int(&rhs.ops[1..rhs.ops.len() - 1])
}

fn tight_op_from_fast(op: &FastOp, opcode: u8) -> Option<TightOp> {
    match op {
        FastOp::LetScalar {
            dst,
            op: AssignOp::Set,
            rhs,
            ..
        } if tight_scalar_rhs(rhs) => Some(TightOp::LetScalarInt {
            dst: *dst,
            rhs: rhs.clone(),
            opcode,
        }),
        FastOp::LetArray {
            dst,
            op: AssignOp::Set,
            rhs,
            ..
        } if dst.indices.len() <= 8 => {
            if let [ExprOp::PushStr(bytes)] = rhs.ops.as_ref() {
                Some(TightOp::LetArrayStrConst {
                    dst: dst.var,
                    indices: dst.indices.clone(),
                    bytes: bytes.clone(),
                    opcode,
                })
            } else if tight_array_access_shape(rhs) {
                Some(TightOp::LetArrayCopy {
                    dst: dst.var,
                    indices: dst.indices.clone(),
                    rhs: rhs.clone(),
                    opcode,
                })
            } else if tight_scalar_rhs(rhs) {
                Some(TightOp::LetArrayIntValue {
                    dst: dst.var,
                    indices: dst.indices.clone(),
                    rhs: rhs.clone(),
                    opcode,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct TightAffine {
    slope: i64,
    offset: i64,
}

impl TightAffine {
    #[inline]
    fn constant(v: i64) -> Self {
        Self { slope: 0, offset: v }
    }
    #[inline]
    fn at(&self, iter: i64) -> i64 {
        self.slope
            .wrapping_mul(iter)
            .wrapping_add(self.offset)
    }
}

struct TightAffineOverlay {
    vars: [VarRef; 16],
    vals: [TightAffine; 16],
    len: usize,
    written: [VarRef; 16],
    written_len: usize,
}

impl TightAffineOverlay {
    fn new() -> Self {
        Self {
            vars: [VarRef::new(VarSpace::At, 0); 16],
            vals: [TightAffine::constant(0); 16],
            len: 0,
            written: [VarRef::new(VarSpace::At, 0); 16],
            written_len: 0,
        }
    }
    fn mark_written(&mut self, var: VarRef) {
        if self.written_len < self.written.len() {
            self.written[self.written_len] = var;
            self.written_len += 1;
        }
    }
    fn is_written(&self, var: VarRef) -> bool {
        for i in 0..self.written_len {
            if self.written[i] == var {
                return true;
            }
        }
        false
    }
    #[inline]
    fn get(&self, var: VarRef) -> Option<TightAffine> {
        for i in 0..self.len {
            if self.vars[i] == var {
                return Some(self.vals[i]);
            }
        }
        None
    }
    #[inline]
    fn set(&mut self, var: VarRef, val: TightAffine) -> bool {
        for i in 0..self.len {
            if self.vars[i] == var {
                self.vals[i] = val;
                return true;
            }
        }
        if self.len >= self.vars.len() {
            return false;
        }
        self.vars[self.len] = var;
        self.vals[self.len] = val;
        self.len += 1;
        true
    }
}

#[derive(Clone, Copy)]
enum BulkTightOp {
    ScalarInt {
        var: VarRef,
        value: TightAffine,
    },
    ArrayInt {
        var: VarRef,
        start_flat: usize,
        step: isize,
        value: TightAffine,
    },
    StrConst {
        var: VarRef,
        start_flat: usize,
        step: isize,
        op_index: u16,
    },
    CopyInt {
        src: VarRef,
        src_start: usize,
        src_step: isize,
        dst: VarRef,
        dst_start: usize,
        dst_step: isize,
    },
    CopyStr {
        src: VarRef,
        src_start: usize,
        src_step: isize,
        dst: VarRef,
        dst_start: usize,
        dst_step: isize,
    },
}

fn bulk_op_vars(op: &BulkTightOp) -> ([Option<VarRef>; 2], [Option<VarRef>; 2]) {
    match *op {
        BulkTightOp::ScalarInt { var, .. }
        | BulkTightOp::ArrayInt { var, .. }
        | BulkTightOp::StrConst { var, .. } => ([Some(var), None], [None, None]),
        BulkTightOp::CopyInt { src, dst, .. } | BulkTightOp::CopyStr { src, dst, .. } => {
            ([Some(dst), None], [Some(src), None])
        }
    }
}

fn bulk_vars_overlap(a: &[Option<VarRef>; 2], b: &[Option<VarRef>; 2]) -> bool {
    a.iter().flatten().any(|x| b.iter().flatten().any(|y| x == y))
}

fn bulk_op_major_ok(bulk: &[BulkTightOp]) -> bool {
    for i in 0..bulk.len() {
        let (wi, ri) = bulk_op_vars(&bulk[i]);
        for j in i + 1..bulk.len() {
            let (wj, rj) = bulk_op_vars(&bulk[j]);
            if bulk_vars_overlap(&wi, &wj)
                || bulk_vars_overlap(&wi, &rj)
                || bulk_vars_overlap(&wj, &ri)
            {
                return false;
            }
        }
    }
    true
}

enum PreparedTightOp {
    ScalarInt {
        var: VarRef,
        value: i64,
    },
    ArrayInt {
        var: VarRef,
        flat: usize,
        value: i64,
    },
    StrConst {
        var: VarRef,
        flat: usize,
        op_index: u16,
    },
    CopyInt {
        src: VarRef,
        src_flat: usize,
        dst: VarRef,
        dst_flat: usize,
    },
    CopyStr {
        src: VarRef,
        src_flat: usize,
        dst: VarRef,
        dst_flat: usize,
    },
}

#[derive(Clone, Copy)]
enum TightIndexCache {
    Varying,
    Flat(usize),
}

#[derive(Clone, Copy)]
enum TightCopySourceCache {
    NotCopy,
    Varying {
        var: VarRef,
        ty: crate::value::ElemType,
    },
    Flat {
        var: VarRef,
        ty: crate::value::ElemType,
        flat: usize,
    },
}

#[derive(Clone, Copy)]
struct TightOpCache {
    dst: TightIndexCache,
    src: TightCopySourceCache,
}

struct TightScalarOverlay {
    vars: [VarRef; 16],
    vals: [i64; 16],
    len: usize,
}

impl TightScalarOverlay {
    fn new() -> Self {
        Self {
            vars: [VarRef::new(VarSpace::At, 0); 16],
            vals: [0; 16],
            len: 0,
        }
    }

    #[inline]
    fn get(&self, var: VarRef) -> Option<i64> {
        for i in 0..self.len {
            if self.vars[i] == var {
                return Some(self.vals[i]);
            }
        }
        None
    }

    #[inline]
    fn set(&mut self, var: VarRef, value: i64) -> bool {
        for i in 0..self.len {
            if self.vars[i] == var {
                self.vals[i] = value;
                return true;
            }
        }
        if self.len >= self.vars.len() {
            return false;
        }
        self.vars[self.len] = var;
        self.vals[self.len] = value;
        self.len += 1;
        true
    }
}

#[derive(Clone, Copy)]
enum PureIntSlot {
    Int(i64),
    Ref(VarRef),
}

#[inline]
fn pure_int_binop(op: &ExprOp, lhs: i64, rhs: i64) -> Option<i64> {
    let byte = expr_op_to_byte(op)?;
    crate::expr::binary_int_i64(byte, lhs, rhs).as_int()
}

fn assign_op_code(op: AssignOp) -> u8 {
    match op {
        AssignOp::Set => 0,
        AssignOp::Add => 1,
        AssignOp::Sub => 2,
        AssignOp::Mul => 3,
        AssignOp::Div => 4,
        AssignOp::Mod => 5,
        AssignOp::And => 6,
        AssignOp::Or => 7,
        AssignOp::Xor => 8,
    }
}

fn expr_op_for_byte(op: u8) -> Option<ExprOp> {
    Some(match op {
        0x21 => ExprOp::Ne,
        0x25 => ExprOp::Mod,
        0x26 => ExprOp::LogAnd,
        0x2a => ExprOp::Mul,
        0x2b => ExprOp::Add,
        0x2d => ExprOp::Sub,
        0x2f => ExprOp::Div,
        0x3c => ExprOp::Lt,
        0x3d => ExprOp::Eq,
        0x3e => ExprOp::Gt,
        0x41 => ExprOp::BitAnd,
        0x4f => ExprOp::BitOr,
        0x53 => ExprOp::Le,
        0x5a => ExprOp::Ge,
        0x5e => ExprOp::BitXor,
        0x7c => ExprOp::LogOr,
        _ => return None,
    })
}

fn expr_op_to_byte(op: &ExprOp) -> Option<u8> {
    Some(match op {
        ExprOp::Ne => 0x21,
        ExprOp::Mod => 0x25,
        ExprOp::LogAnd => 0x26,
        ExprOp::Mul => 0x2a,
        ExprOp::Add => 0x2b,
        ExprOp::Sub => 0x2d,
        ExprOp::Div => 0x2f,
        ExprOp::Lt => 0x3c,
        ExprOp::Eq => 0x3d,
        ExprOp::Gt => 0x3e,
        ExprOp::BitAnd => 0x41,
        ExprOp::BitOr => 0x4f,
        ExprOp::Le => 0x53,
        ExprOp::Ge => 0x5a,
        ExprOp::BitXor => 0x5e,
        ExprOp::LogOr => 0x7c,
        _ => return None,
    })
}

fn plan_expr_underflow() -> Diag {
    diag::fatal(
        code::rt::EXPR_MALFORMED,
        Boundary::Script,
        "Plan 表达式栈下溢",
    )
}
