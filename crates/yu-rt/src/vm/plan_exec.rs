//! Plan IR 的编译与 FastOp 执行。
//!
//! 只编译语义明确的常见形态:简单表达式/控制流/普通用户变量 LET/标量声明/
//! 常量标签 GOSUB/GO/RETURN。其余命令与动态表达式一律 `FastOp::Slow`,
//! 回退到旧参考解释器 `step_one_reference`。所有跳转/保存仍用原始组 pc。

use super::*;
use crate::event::JumpKind;
use crate::vm::handlers::{GOSUB_MAX_CALLS, NEST_LIMIT};
use crate::plan::{
    ArgsPlan, AssignOp, CompiledScript, CompileContext, DebugSite, DomainArgPlan, EndArgPlan,
    ExprOp, ExprProgram, FastOp, InfoArgPlan, IrTarget, LValueRef, PlanArg, RetPlan,
    ScriptFingerprint, VaractArgPlan, VarinfoArgPlan, VarSlotRef, WaitArgPlan, SCHEMA_VERSION,
};

/// Plan 表达式求值栈元素(引用用于 `0x29` 数组取值)。
enum PlanStack {
    Val(Value),
    Ref(VarRef),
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
            if !INSTRUMENTED {
                // 常规热路径:无计数/无采样,循环体只剩取指、执行与顺序判定。
                st.pc = pc.wrapping_add(1);
                let out = self.exec_plan_op(st, task, op);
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
                if *op == AssignOp::Set
                    && self.try_let_array_const_int(st, dst, rhs)
                {
                    return Ok(StepOutcome::Continue);
                }
                self.plan_exec_let(st, &dst.var, &dst.indices, *op, rhs)?;
                Ok(StepOutcome::Continue)
            }
            FastOp::LetComplex {
                lvalue, op, rhs, ..
            } => {
                let (var, indices) = self.eval_plan_lvalue_ops(st, lvalue)?;
                self.plan_exec_let_values(st, var, &indices, *op, rhs)?;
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
            FastOp::Info {
                name, params, args, ..
            } => self.plan_exec_info(st, name, params, args),
            FastOp::Varact { plan, args, .. } => self.plan_exec_varact(st, plan, args),
            FastOp::Varinfo { names, args, .. } => self.plan_exec_varinfo(st, names, args),
            FastOp::Word { pc, payload } => self.run_word(st, *pc, payload),
            FastOp::ReturnCode {
                line_id,
                packed_line,
                next_voice,
                ..
            } => self.run_returncode(st, *line_id, *packed_line, *next_voice),
            FastOp::DomainCall {
                domain,
                name,
                args,
                ..
            } => self.plan_exec_domain_call(st, *domain, name, args),
            FastOp::Loop {
                pc,
                limit,
                end_pc,
            } => self.plan_exec_loop(st, *pc, limit.as_ref(), *end_pc),
            FastOp::LoopEnd { pc, .. } => self.plan_exec_loopend(st, *pc),
            FastOp::DeclareScalar {
                dst,
                ty,
                init,
                init_slotref,
                ..
            } => {
                self.plan_exec_declare_scalar(
                    st,
                    dst,
                    *ty,
                    init.as_ref(),
                    init_slotref.as_deref(),
                )?;
                Ok(StepOutcome::Continue)
            }
            FastOp::Gosub { pc, target, args } => {
                self.plan_exec_gosub(st, *pc, *target, args)
            }
            FastOp::GosubDynamic { pc, label, args } => {
                self.plan_exec_gosub_dynamic(st, *pc, label, args)
            }
            FastOp::Return { pc, values } => self.plan_exec_return(st, *pc, values),
            FastOp::Go {
                pc,
                target,
                base_a,
                base_b,
                empty_ok,
            } => self.plan_exec_go(st, *pc, *target, *base_a, *base_b, *empty_ok),
            FastOp::GoDynamic { pc, label } => self.plan_exec_go_dynamic(st, *pc, label),
        }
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
                        eprintln!(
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
        Ok(CompiledScript {
            schema: SCHEMA_VERSION,
            source_fp: ctx.fingerprint.clone(),
            ops,
            commands,
            opcodes,
            ir_to_pc,
            pc_to_ir,
            debug,
        })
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
                    ops: vec![ExprOp::PushInt(v)],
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
                ops: vec![op],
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
                ops,
                supported: true,
                int_flavor,
            });
        }
        let instrs = w.instrs.as_deref()?;
        let ops = self.compile_expr_ops(instrs, int_flavor)?;
        Some(ExprProgram {
            ops,
            supported: true,
            int_flavor,
        })
    }

    fn compile_index_expr(&self, expr: &crate::expr::IndexExpr) -> Option<ExprProgram> {
        let var = |v: VarRef| -> Option<ExprOp> {
            self.plan_expr_var_ref(v).map(ExprOp::LoadVar)
        };
        let ops = match *expr {
            crate::expr::IndexExpr::Const(v) => vec![ExprOp::PushInt(v)],
            crate::expr::IndexExpr::Var(v) => vec![var(v)?],
            crate::expr::IndexExpr::VarOpConst { var: v, op, value } => {
                vec![var(v)?, ExprOp::PushInt(value), expr_op_for_byte(op)?]
            }
        };
        Some(ExprProgram {
            ops,
            supported: true,
            int_flavor: false,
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
            indices.push(self.compile_index_expr(index)?);
        }
        Some(LValueRef { var, indices })
    }

    /// 求值 Plan 预编译左值(与参考 `Evaluator::eval_lvalue_plan` 同口径)。
    fn plan_eval_lvalue(
        &mut self,
        st: &ExecState,
        lvalue: &LValueRef,
    ) -> Result<crate::expr::LValue, Diag> {
        let mut indices: smallvec::SmallVec<[i64; 4]> = smallvec::SmallVec::new();
        for expr in &lvalue.indices {
            let value = self.eval_plan_expr(st, expr)?;
            match value {
                Value::Int(v) => indices.push(v),
                other => {
                    return Err(diag::fatal(
                        code::rt::VAR_TYPE,
                        Boundary::Script,
                        format!("下标必须是整数,得到 {}", other.type_name()),
                    ))
                }
            }
        }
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
                FastOp::End { pc, args }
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
                FastOp::Wait { pc, args }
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
                    plan: Box::new(plan),
                    args,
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
                FastOp::Varinfo { pc, names, args }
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
                    name: cmd.name.clone(),
                    params,
                    args,
                }
            }
            K::Word => {
                let Some(w) = cmd.windows.first() else {
                    return slow("word.window");
                };
                FastOp::Word {
                    pc,
                    payload: w.payload.clone(),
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
                    domain,
                    name: cmd.name.clone(),
                    args,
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
                        lvalue,
                        op,
                        rhs,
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
                        match self.compile_index_expr(index) {
                            Some(e) => indices.push(e),
                            None => return slow("let.index"),
                        }
                    }
                    FastOp::LetArray {
                        pc,
                        dst: LValueRef { var, indices },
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
                        match self.compile_index_expr(index) {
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
                    dst,
                    ty,
                    init,
                    init_slotref,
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
                    FastOp::Gosub { pc, target, args }
                } else {
                    // 动态标签:运行时求值标签表达式再解析(常量缺失标签
                    // 仍回退参考路径保持原诊断顺序)。
                    if matches!(cmd.windows[0].const_value, Some(Value::Str(_))) {
                        return slow("gosub.label");
                    }
                    let Some(label) = self.compile_expr_window(&cmd.windows[0], false) else {
                        return slow("gosub.label");
                    };
                    FastOp::GosubDynamic { pc, label, args }
                }
            }
            K::Return => {
                let Some(values) = self.compile_args(cmd, 0, "RETURN", false) else {
                    return slow("return.args");
                };
                let count = values.args.len() as u8;
                FastOp::Return {
                    pc,
                    values: RetPlan {
                        count,
                        args: values.args,
                    },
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
                    return FastOp::GoDynamic { pc, label };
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
                    indices.push(self.compile_index_expr(index)?);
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

    #[inline]
    fn plan_binary_values(&self, op: u8, lhs: Value, rhs: Value) -> Result<Value, Diag> {
        if let (Value::Int(a), Value::Int(b)) = (&lhs, &rhs) {
            return Ok(crate::expr::binary_int_i64(op, *a, *b));
        }
        crate::expr::binary(op, &lhs, &rhs)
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
        // 常见形态:简单表达式直接分派,避免 SmallVec 栈与逐 op 循环。
        // `int_flavor` 的通用表达式走下面的整数路径栈机。
        if let [ExprOp::PushRef(slot), ExprOp::PushInt(i), ExprOp::ArrayLoad] =
            expr.ops.as_slice()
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
            expr.ops.as_slice()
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
            match expr.ops.as_slice() {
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
            self.store.scalar_int(var)
        }
    }

    /// `LET array[常量/纯标量下标] = 常量/纯标量 INT` 的直写快路径(文本快进
    /// 与 555 热循环)。仅在目标为普通用户 INT 数组且下标合法时成功;任何
    /// 不满足/越界/非 INT 都返回 false 回落 [`Self::plan_exec_let`],诊断与
    /// 求值顺序不变。
    #[inline]
    fn try_let_array_const_int(
        &mut self,
        st: &ExecState,
        dst: &LValueRef,
        rhs: &ExprProgram,
    ) -> bool {
        if !rhs.supported || dst.indices.len() != 1 || !dst.indices[0].supported {
            return false;
        }
        let value = match rhs.ops.as_slice() {
            [ExprOp::PushInt(value)] => *value,
            [ExprOp::LoadVar(src)] => {
                let Some(value) = self.plan_read_scalar_int_opt(st, src) else {
                    return false;
                };
                value
            }
            _ => return false,
        };
        let index = match dst.indices[0].ops.as_slice() {
            [ExprOp::PushInt(k)] => *k,
            [ExprOp::LoadVar(src)] => {
                let Some(base) = self.plan_read_scalar_int_opt(st, src) else {
                    return false;
                };
                base
            }
            [ExprOp::LoadVar(src), ExprOp::PushInt(k), ExprOp::Sub] => {
                let Some(base) = self.plan_read_scalar_int_opt(st, src) else {
                    return false;
                };
                base.wrapping_sub(*k)
            }
            [ExprOp::LoadVar(src), ExprOp::PushInt(k), ExprOp::Add] => {
                let Some(base) = self.plan_read_scalar_int_opt(st, src) else {
                    return false;
                };
                base.wrapping_add(*k)
            }
            _ => return false,
        };
        let var = self.canonical_var(dst.var.var_ref());
        if var.id < self.sys_count {
            return false;
        }
        self.store.write_indexed_int(var, &[index], value)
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
            let direct = match rhs.ops.as_slice() {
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
        index_exprs: &[ExprProgram],
        op: AssignOp,
        rhs: &ExprProgram,
    ) -> Result<(), VmError> {
        let mut indices: smallvec::SmallVec<[i64; 4]> = smallvec::SmallVec::new();
        for expr in index_exprs {
            let value = self.eval_plan_expr(st, expr)?;
            match value {
                Value::Int(v) => indices.push(v),
                other => {
                    return Err(diag::fatal(
                        code::rt::VAR_TYPE,
                        Boundary::Script,
                        format!("下标必须是整数,得到 {}", other.type_name()),
                    )
                    .into())
                }
            }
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
            let mut indices: smallvec::SmallVec<[i64; 4]> = smallvec::SmallVec::new();
            for expr in &slotref.indices {
                let value = self.eval_plan_expr(st, expr)?;
                match value {
                    Value::Int(v) => indices.push(v),
                    other => {
                        return Err(diag::fatal(
                            code::rt::VAR_TYPE,
                            Boundary::Script,
                            format!("下标必须是整数,得到 {}", other.type_name()),
                        )
                        .into())
                    }
                }
            }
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
        self.store.reset_declared(var, ty, &[], &init);
        Ok(())
    }

    #[inline]
    fn plan_condition(&mut self, st: &ExecState, cond: &ExprProgram) -> Result<bool, VmError> {
        if !cond.int_flavor {
            match cond.ops.as_slice() {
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
            Some(expr) => {
                let v = self.eval_plan_expr(st, expr)?;
                v.to_int_param()?
            }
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
                    let mut indices: smallvec::SmallVec<[i64; 4]> = smallvec::SmallVec::new();
                    for expr in &slotref.indices {
                        let value = self.eval_plan_expr(st, expr)?;
                        match value {
                            Value::Int(v) => indices.push(v),
                            other => {
                                return Err(diag::fatal(
                                    code::rt::VAR_TYPE,
                                    Boundary::Script,
                                    format!("下标必须是整数,得到 {}", other.type_name()),
                                )
                                .into())
                            }
                        }
                    }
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
