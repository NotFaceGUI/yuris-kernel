//! Plan IR 差分:同一合成脚本在 `plan_ir=false`(旧参考解释器 oracle)
//! 与 `plan_ir=true`(FastOp + Slow 回退)下必须得到相同的变量/诊断/任务位置。

mod support;

use support::{ex, with_int_var, GroupSpec, Init, ProjectBuilder, VarSpec};

const OP_END: u8 = 14;
const OP_GO: u8 = 43;
const OP_GOSUB: u8 = 44;
const OP_IF: u8 = 45;
const OP_IFEND: u8 = 49;
const OP_IFBLEND: u8 = 46;
const OP_INT: u8 = 51;
const OP_LET: u8 = 54;
const OP_LOOP: u8 = 56;
const OP_LOOPEND: u8 = 59;
const OP_RETURN: u8 = 77;

fn fixture() -> ProjectBuilder {
    let mut b = ProjectBuilder::new();
    let a = with_int_var(&mut b, 0, 0);
    let c = with_int_var(&mut b, 1, 0);
    let d = with_int_var(&mut b, 2, 0);
    b.labels = vec![
        ("SYSTEM_START", 0, 0, 0),
        ("SUB", 9, 0, 0),
        ("DONE", 11, 0, 0),
    ];
    b.entry(0, 0);
    b.scripts = vec![vec![
        // 0: INT @a = 1
        GroupSpec::new(OP_INT)
            .window(0, ex::r#ref(0x40, a.id))
            .window(0, ex::i8_(1)),
        // 1: LET @a = @a + 4  (simple VarOpConst)
        GroupSpec::new(OP_LET)
            .window(0, ex::r#ref(0x40, a.id))
            .window(0, ex::cat(&[ex::get(0x40, a.id), ex::i8_(4), ex::op(0x2b)])),
        // 2: LOOP SET=3 (jump target 5)
        GroupSpec::new(OP_LOOP)
            .window(0, ex::i8_(3))
            .jump(5),
        // 3: LET @c += 1 (compound code 1 in slot high byte)
        GroupSpec::new(OP_LET)
            .window_tagged(0, 0, 0x0100, ex::r#ref(0x40, c.id))
            .window(0, ex::i8_(1)),
        // 4: LOOPEND
        GroupSpec::new(OP_LOOPEND),
        // 5: IF @a == 5 ELSE(t=6) END(t=8)
        GroupSpec::new(OP_IF)
            .window(0, ex::cat(&[ex::get(0x40, a.id), ex::i8_(5), ex::op(0x3d)]))
            .jump(6)
            .jump(8),
        // 6: GOSUB #SUB
        GroupSpec::new(OP_GOSUB).window(0, ex::s("SUB")),
        // 7: LET @d = 9
        GroupSpec::new(OP_LET)
            .window(0, ex::r#ref(0x40, d.id))
            .window(0, ex::i8_(9)),
        // 8: IFEND
        GroupSpec::new(OP_IFEND),
        // 9: LET @d = @c + 2
        GroupSpec::new(OP_LET)
            .window(0, ex::r#ref(0x40, d.id))
            .window(0, ex::cat(&[ex::get(0x40, c.id), ex::i8_(2), ex::op(0x2b)])),
        // 10: RETURN
        GroupSpec::new(OP_RETURN),
        // 11: END
        GroupSpec::new(OP_END),
    ]];
    // label DONE not used; ensure GO command compiles too: insert GO before END?
    // Keep script simple: add GO at pc 11? We'll keep labels unused.
    let _ = d;
    b
}

fn run(plan_ir: bool) -> (i64, i64, i64, Vec<String>, Vec<(String, u32, u32)>, bool) {
    let mut b = fixture();
    // Add GO #DONE at pc 11, END at 12 would shift labels; keep fixture static.
    b.scripts[0].truncate(12);
    b.labels[2] = ("DONE", 11, 0, 0);
    b.scripts[0].push(GroupSpec::new(OP_GO).window(0, ex::s("DONE")));
    b.labels[1] = ("SUB", 9, 0, 0);
    b.labels[2] = ("DONE", 11, 0, 0);
    let src = b.build();
    let cfg = yu_rt::BootConfig {
        plan_ir,
        record_events: false,
        ..yu_rt::BootConfig::default()
    };
    let mut vm = yu_rt::Vm::boot(Box::new(src), cfg).expect("boot");
    if plan_ir {
        let summary = vm.plan_ir_summary(0);
        assert!(
            summary.is_some_and(|(all, fast)| all > 0 && fast >= 8),
            "Plan IR 必须编译出真实 FastOp: {summary:?}"
        );
    }
    let timeline = yu_rt::input::InputTimeline::new();
    let report = vm.tick_at(0, &timeline);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.main_finished);
    let store = vm.store();
    let sys = vm.sysvars().len() as u16;
    let a = store
        .read(yu_rt::value::VarRef::new(yu_rt::value::VarSpace::At, sys), &[])
        .unwrap();
    let c = store
        .read(yu_rt::value::VarRef::new(yu_rt::value::VarSpace::At, sys + 1), &[])
        .unwrap();
    let d = store
        .read(yu_rt::value::VarRef::new(yu_rt::value::VarSpace::At, sys + 2), &[])
        .unwrap();
    let diags = vm
        .diags()
        .iter()
        .map(|d| d.code.to_string())
        .collect::<Vec<_>>();
    let tasks = vm.task_positions();
    let finished = report.main_finished;
    let int = |v: yu_rt::value::Value| match v {
        yu_rt::value::Value::Int(i) => i,
        other => panic!("expected int, got {other:?}"),
    };
    (int(a), int(c), int(d), diags, tasks, finished)
}

#[test]
fn plan_ir_matches_reference_on_if_else_and_loop() {
    let mut b = ProjectBuilder::new();
    let a = with_int_var(&mut b, 0, 0);
    let c = with_int_var(&mut b, 1, 0);
    b.labels = vec![("SYSTEM_START", 0, 0, 0)];
    b.entry(0, 0);
    b.scripts = vec![vec![
        GroupSpec::new(OP_INT)
            .window(0, ex::r#ref(0x40, a.id))
            .window(0, ex::i8_(0)),
        GroupSpec::new(OP_LOOP)
            .window(0, ex::i8_(4))
            .jump(4),
        GroupSpec::new(OP_LET)
            .window_tagged(0, 0, 0x0100, ex::r#ref(0x40, a.id))
            .window(0, ex::i8_(2)),
        GroupSpec::new(OP_LOOPEND),
        GroupSpec::new(OP_IF)
            .window(0, ex::cat(&[ex::get(0x40, a.id), ex::i8_(8), ex::op(0x3d)]))
            .jump(7)
            .jump(9),
        GroupSpec::new(OP_LET)
            .window(0, ex::r#ref(0x40, c.id))
            .window(0, ex::i8_(1)),
        GroupSpec::new(OP_IFBLEND),
        GroupSpec::new(11).window(0, Vec::new()).jump(0).jump(9),
        GroupSpec::new(OP_LET)
            .window(0, ex::r#ref(0x40, c.id))
            .window(0, ex::i8_(2)),
        GroupSpec::new(OP_IFEND),
        GroupSpec::new(OP_END),
    ]];
    let run_once = |plan_ir: bool| {
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        let timeline = yu_rt::input::InputTimeline::new();
        let report = vm.tick_at(0, &timeline);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        if plan_ir {
            let (all, fast) = vm.plan_ir_summary(0).expect("plan");
            assert!(all >= 11 && fast >= 8, "all={all} fast={fast}");
        }
        let store = vm.store();
        let sys = vm.sysvars().len() as u16;
        (
            store.read(yu_rt::value::VarRef::new(yu_rt::value::VarSpace::At, sys), &[]).unwrap(),
            store.read(yu_rt::value::VarRef::new(yu_rt::value::VarSpace::At, sys + 1), &[]).unwrap(),
            vm.task_positions(),
            report.main_finished,
        )
    };
    let reference = run_once(false);
    let planned = run_once(true);
    assert_eq!(planned, reference);
    assert!(matches!(reference.0, yu_rt::value::Value::Int(8)));
    assert!(matches!(reference.1, yu_rt::value::Value::Int(1)));
}

#[test]
fn plan_ir_matches_reference_interpreter_on_fixture() {
    let reference = run(false);
    let planned = run(true);
    assert_eq!(planned, reference, "Plan IR 与旧解释器结果必须一致");
    assert_eq!(reference.0, 5, "@a = 1 + 4");
    assert_eq!(reference.1, 3, "@c loop 3 times");
    assert_eq!(reference.2, 5, "@d = @c + 2 after GOSUB");
}
/// GOSUB 参数索引回归(checked_param_index 已为 0 基;曾发生二次 -1 溢出)。
#[test]
fn plan_ir_matches_reference_on_gosub_arg_and_return() {
    let make = |plan_ir: bool| {
        let mut b = ProjectBuilder::new();
        let sys = b.sysvars.len() as u16;
        b.vars = vec![
            VarSpec {
                kind: 1, group: 0, script_id: 0, var_id: sys,
                value_type: 1, dims: vec![], init: Init::Int(0),
            },
            VarSpec {
                kind: 1, group: 0, script_id: 0, var_id: sys + 1,
                value_type: 1, dims: vec![], init: Init::Int(0),
            },
        ];
        b.labels = vec![("SYSTEM_START", 0, 0, 0), ("SUB", 3, 0, 0)];
        b.entry(0, 0);
        b.scripts = vec![vec![
            GroupSpec::new(OP_GOSUB)
                .window(0, ex::s("SUB"))
                .window(1, ex::i8_(21)),
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(0x40, sys + 1))
                .window(0, ex::get(0x40, 0)),
            GroupSpec::new(OP_END),
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(0x40, sys))
                .window(0, ex::cat(&[ex::get(0x40, 0), ex::i8_(2), ex::op(0x2a)])),
            GroupSpec::new(OP_RETURN).window(0, ex::get(0x40, sys)),
        ]];
        let probe_src = {
            let mut p = ProjectBuilder::new();
            p.sysvars = b.sysvars.clone();
            p.build()
        };
        let tables = yu_rt::TableSet::load(&probe_src, yu_rt::tables::DEFAULT_SCRIPT_KEY).unwrap();
        let pint = tables.boot.sysvars.id("_PINT").unwrap();
        let rint = tables.boot.sysvars.id("_RINT").unwrap();
        b.scripts[0][1].windows[1].4 =
            ex::cat(&[ex::r#ref(0x40, rint), ex::i8_(1), ex::aload()]);
        b.scripts[0][3].windows[1].4 = ex::cat(&[
            ex::r#ref(0x40, pint), ex::i8_(1), ex::aload(), ex::i8_(2), ex::op(0x2a),
        ]);
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        vm.set_command_hit_counters(true);
        let report = vm.tick_at(0, &yu_rt::input::InputTimeline::new());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let a = vm.store().read(yu_rt::value::VarRef::new(yu_rt::value::VarSpace::At, sys), &[]).unwrap();
        let r = vm.store().read(yu_rt::value::VarRef::new(yu_rt::value::VarSpace::At, sys + 1), &[]).unwrap();
        if plan_ir {
            let (all, fast) = vm.plan_ir_summary(0).expect("plan");
            assert!(all > 0 && fast >= 2, "all={all} fast={fast}");
        }
        (a, r)
    };
    assert_eq!(make(true), make(false));
    assert_eq!(make(false), (yu_rt::value::Value::Int(42), yu_rt::value::Value::Int(42)));
}


/// 通用表达式/数组/字符串/浮点/系统变量/批量执行差分:编译期表达式编译器
/// 与批处理循环必须和参考解释器逐值一致。
#[test]
fn plan_ir_general_expressions_arrays_strings_systems_and_batch() {
    use yu_rt::value::{Value, VarRef, VarSpace};

    let make = |plan_ir: bool| {
        let mut b = ProjectBuilder::new();
        let screen_color_id = b
            .sysvars
            .iter()
            .position(|(name, _, _)| *name == "_SCREEN_COLOR")
            .expect("_SCREEN_COLOR sysvar") as u16;
        let sys = b.sysvars.len() as u16;
        let a = VarRef::new(VarSpace::At, sys);
        let arr = VarRef::new(VarSpace::At, sys + 1);
        let c = VarRef::new(VarSpace::At, sys + 2);
        let f = VarRef::new(VarSpace::At, sys + 3);
        let flt = VarRef::new(VarSpace::At, sys + 4);
        let svar = VarRef::new(VarSpace::Dollar, sys + 5);
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 1, value_type: 1, dims: vec![4], init: Init::Int(3) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 2, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 3, value_type: 2, dims: vec![], init: Init::Float(0.0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 4, value_type: 2, dims: vec![], init: Init::Float(1.5) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 5, value_type: 3, dims: vec![], init: Init::Str(b"x") },
        ];
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        let at = |v: VarRef| v.space.prefix();
        b.scripts = vec![vec![
            // 0: LET @a = @arr[1] + 5  (3 + 5 = 8)
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(at(a), a.id))
                .window(0, ex::cat(&[
                    ex::r#ref(at(arr), arr.id),
                    ex::i8_(1),
                    ex::aload(),
                    ex::i8_(5),
                    ex::op(0x2b),
                ])),
            // 1: LET @arr[2] = 7
            GroupSpec::new(OP_LET)
                .window(0, ex::cat(&[
                    ex::r#ref(at(arr), arr.id),
                    ex::i8_(2),
                    ex::aload(),
                ]))
                .window(0, ex::i8_(7)),
            // 2: LET @c = @arr[2]  (7)
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(at(c), c.id))
                .window(0, ex::cat(&[
                    ex::r#ref(at(arr), arr.id),
                    ex::i8_(2),
                    ex::aload(),
                ])),
            // 3: LET $s = "A" + "B"
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(at(svar), svar.id))
                .window(0, ex::cat(&[ex::s("A"), ex::s("B"), ex::op(0x2b)])),
            // 4: IF (@_SCREEN_COLOR == 32) && (@arr[3] == 3) → 体;否则跳 IFEND
            GroupSpec::new(OP_IF)
                .window(0, ex::cat(&[
                    ex::get(0x40, screen_color_id),
                    ex::i8_(32),
                    ex::op(0x3d),
                    ex::r#ref(at(arr), arr.id),
                    ex::i8_(3),
                    ex::aload(),
                    ex::i8_(3),
                    ex::op(0x3d),
                    ex::op(0x26),
                ]))
                .jump(8)
                .jump(8),
            // 5: LET @c = @c + 1  (8)
            GroupSpec::new(OP_LET)
                .window_tagged(0, 0, 0x0100, ex::r#ref(at(c), c.id))
                .window(0, ex::i8_(1)),
            // 6: LET @f = @flt + 1.25  (2.75)
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(at(f), f.id))
                .window(0, ex::cat(&[
                    ex::get(at(flt), flt.id),
                    ex::f64_(1.25),
                    ex::op(0x2b),
                ])),
            // 7: LET @a = @a + 1
            GroupSpec::new(OP_LET)
                .window_tagged(0, 0, 0x0100, ex::r#ref(at(a), a.id))
                .window(0, ex::i8_(1)),
            // 8: IFEND
            GroupSpec::new(OP_IFEND),
            // 9: END
            GroupSpec::new(OP_END),
        ]];
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        vm.set_command_hit_counters(true);
        let report = vm.tick_at(0, &yu_rt::input::InputTimeline::new());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let (fast, slow, reference) = vm.plan_ir_runtime_counts();
        if plan_ir {
            assert!(fast > 0 && reference == 0, "Plan 路径必须实际执行: fast={fast} slow={slow} ref={reference}");
        } else {
            assert_eq!(fast, 0, "关 Plan 时不得走 FastOp");
        }
        let r = |v: VarRef| vm.store().read(v, &[]).unwrap();
        (
            r(a),
            r(arr.clone()),
            vm.store().read(arr, &[2]).unwrap(),
            r(c),
            r(f),
            r(svar),
        )
    };
    let reference = make(false);
    let planned = make(true);
    assert_eq!(planned, reference);
    assert_eq!(reference.0, Value::Int(9));
    assert_eq!(reference.1, Value::Int(3));
    assert_eq!(reference.2, Value::Int(7));
    assert_eq!(reference.3, Value::Int(8));
    assert_eq!(reference.4, Value::Float(2.75));
    assert_eq!(reference.5, Value::Str(b"AB".to_vec()));
}

/// `WORD` / `RETURNCODE` 预编译成 FastOp 后与参考解释器逐值一致:
/// 文本缓冲、控制标志、任务位置与 yield 形态必须同口径。
#[test]
fn plan_ir_matches_reference_on_word_and_returncode() {
    let make = |plan_ir: bool| {
        let mut b = ProjectBuilder::new();
        let word_op = b
            .commands
            .iter()
            .position(|(name, _)| *name == "WORD")
            .expect("WORD opcode") as u8;
        let returncode_op = b
            .commands
            .iter()
            .position(|(name, _)| *name == "RETURNCODE")
            .expect("RETURNCODE opcode") as u8;
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        b.scripts = vec![vec![
            GroupSpec::new(word_op).window(0, b"AB".to_vec()),
            GroupSpec::new(word_op).window(0, b"C".to_vec()),
            GroupSpec::new(returncode_op).window_value(3, 7),
        ]];
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        vm.set_command_hit_counters(true);
        let report = vm.tick_at(0, &yu_rt::input::InputTimeline::new());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!report.main_finished, "RETURNCODE 行尾必须让出");
        if plan_ir {
            let (all, fast) = vm.plan_ir_summary(0).expect("plan");
            assert_eq!((all, fast), (3, 3), "WORD/RETURNCODE 应全部 FastOp");
            let (fast_steps, slow_steps, ref_steps) = vm.plan_ir_runtime_counts();
            assert_eq!((fast_steps, slow_steps, ref_steps), (3, 0, 0));
        }
        (
            vm.current_text(),
            vm.text_flags(),
            vm.task_positions(),
            report.main_finished,
        )
    };
    let reference = make(false);
    let planned = make(true);
    assert_eq!(planned, reference);
    assert_eq!(reference.0, b"ABC".to_vec());
}
