//! `EMOTE` / `EMOTEINFO`:E-mote 域命令的同步宿主入口。
//!
//! 参数在命令时刻按工程 `ysc.ybn` 的 `cmd.param_names` 翻译成具名值,
//! 直接交给 [`crate::event::EmoteHost`];槽号不跨版本稳定,宿主不再需要
//! 命令表。事件仍入队供 trace 记录。
//!
//! `VAR`/`VAR2` 是数组引用时按 `VARNUM` 消费多个元素;批量元素随
//! [`crate::event::ArgValue::array`] 一起保留。

use crate::event::{ArgValue, Domain, NamedArg};
use crate::task::StepOutcome;
use crate::vm::{Cmd, ExecState, Vm, VmError};

impl Vm {
    /// `EMOTE`:把全部参数按名求值后同步投递 E-mote 宿主。
    ///
    /// `VAR`/`VAR2` 的数组整组快照优先于裸引用读取(批量槽不能降级成
    /// 单元素失败);`TIME` 是毫秒,由宿主按协议换算。
    pub(super) fn op_emote(
        &mut self,
        st: &mut ExecState,
        cmd: &Cmd,
    ) -> Result<StepOutcome, VmError> {
        let params: &[String] = &cmd.param_names;
        let mut event_args: Vec<ArgValue> = Vec::with_capacity(cmd.windows.len());
        let mut named: Vec<NamedArg> = Vec::with_capacity(cmd.windows.len());
        for w in &cmd.windows {
            if w.rec.length == 0 {
                continue;
            }
            let name = params
                .get(usize::from(w.rec.kind))
                .map(String::as_str)
                .unwrap_or("");
            if matches!(name, "VAR" | "VAR2") {
                if let Ok(lv) = self.eval_lvalue_window(st, w) {
                    let var = self.canonical_var(lv.var);
                    if lv.indices.is_empty() {
                        if let Some(snapshot) = self.var_snapshot(var) {
                            if let Some(first) = snapshot.data.first().cloned() {
                                let mut arg = ArgValue::with_ref(w.rec.kind, first.clone(), var);
                                let mut values = None;
                                if snapshot.data.len() > 1 {
                                    arg = arg.with_array(snapshot.data.clone());
                                    values = Some(snapshot.data);
                                }
                                event_args.push(arg);
                                named.push(NamedArg {
                                    name: name.to_string(),
                                    value: first,
                                    values,
                                });
                                continue;
                            }
                        }
                    }
                    if let Ok(value) = self.read_var(st, var, &lv.indices) {
                        event_args.push(ArgValue::with_ref(w.rec.kind, value.clone(), var));
                        named.push(NamedArg {
                            name: name.to_string(),
                            value,
                            values: None,
                        });
                        continue;
                    }
                }
            }
            if let Ok(value) = self.eval_window(st, w) {
                let comp = w.rec.slot >> 8;
                let (value, offset) = super::compose_window_arg(comp, value);
                let mut arg = ArgValue::new(w.rec.kind, value.clone());
                arg.offset = offset;
                event_args.push(arg);
                named.push(NamedArg {
                    name: name.to_string(),
                    value,
                    values: None,
                });
            }
        }
        let result = match self.emote_host.as_mut() {
            Some(host) => host.apply("EMOTE", &named),
            None => Ok(()),
        };
        self.emit_domain(Domain::Emote, "EMOTE", event_args);
        if let Err(diag) = result {
            self.report(diag);
        }
        Ok(StepOutcome::Continue)
    }

    /// `EMOTEINFO`:只读查询,结果写入 `LET`。
    ///
    /// 主机按名消费 `ID`/`IDNO`/`ANIMATION`/`LABEL`/`PLAY`/`LOOP`/`DATA`;
    /// `LET` 是写回目标,不进入提问字段。未取证字段由宿主显式报诊断后
    /// 写 0,不在这里伪造。
    pub(super) fn op_emoteinfo(
        &mut self,
        st: &mut ExecState,
        cmd: &Cmd,
    ) -> Result<StepOutcome, VmError> {
        let params: &[String] = &cmd.param_names;
        let mut targets: Vec<crate::expr::LValue> = Vec::new();
        let mut event_args: Vec<ArgValue> = Vec::new();
        let mut query: Vec<NamedArg> = Vec::new();
        for w in &cmd.windows {
            if w.rec.length == 0 {
                continue;
            }
            let name = params
                .get(usize::from(w.rec.kind))
                .map(String::as_str)
                .unwrap_or("");
            if name == "LET" {
                let lv = self.eval_lvalue_window(st, w)?;
                let var = self.canonical_var(lv.var);
                if let Ok(value) = self.read_var(st, var, &lv.indices) {
                    event_args.push(ArgValue::with_ref(w.rec.kind, value, var));
                }
                targets.push(lv);
                continue;
            }
            if let Ok(value) = self.eval_window(st, w) {
                event_args.push(ArgValue::new(w.rec.kind, value.clone()));
                query.push(NamedArg {
                    name: name.to_string(),
                    value,
                    values: None,
                });
            }
        }
        self.emit_domain(Domain::Emote, "EMOTEINFO", event_args);
        if targets.is_empty() {
            self.report(crate::diag::recoverable(
                crate::code::rt::CMD_SLOT,
                yu_log::Boundary::Script,
                "EMOTEINFO 缺 LET 目标".to_string(),
            ));
            return Ok(StepOutcome::Continue);
        }
        let Some(mut host) = self.emote_host.take() else {
            self.report_unimplemented(
                "EMOTEINFO",
                "未安装 EmoteHost:E-mote 查询无法在脚本执行期读取玩家状态",
            );
            return Ok(StepOutcome::Continue);
        };
        let result = host.query("EMOTEINFO", &query);
        self.emote_host = Some(host);
        match result {
            Ok(value) => {
                for target in &targets {
                    self.write_target(st, target, &value)?;
                }
            }
            Err(diag) => self.report(diag),
        }
        Ok(StepOutcome::Continue)
    }
}
