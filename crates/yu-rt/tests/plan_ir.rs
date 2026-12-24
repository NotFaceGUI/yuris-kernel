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

/// 二维数组下标/纯整数求值/字符串数组直写快路径:Plan 与参考逐值、逐诊断一致。
#[test]
fn plan_ir_matches_reference_on_2d_arrays_and_pure_exprs() {
    use yu_rt::value::{Value, VarRef, VarSpace};
    let make = |plan_ir: bool| {
        let mut b = ProjectBuilder::new();
        let sys = b.sysvars.len() as u16;
        let idx = VarRef::new(VarSpace::At, sys);
        let arr = VarRef::new(VarSpace::At, sys + 1);
        let dst = VarRef::new(VarSpace::At, sys + 2);
        let sarr = VarRef::new(VarSpace::Dollar, sys + 3);
        let sdst = VarRef::new(VarSpace::Dollar, sys + 4);
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![], init: Init::Int(2) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 1, value_type: 1, dims: vec![3, 4], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 2, value_type: 1, dims: vec![3, 4], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 3, value_type: 3, dims: vec![2, 3], init: Init::Str(b"x") },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 4, value_type: 3, dims: vec![2, 3], init: Init::Str(b"") },
        ];
        let lv = |var: VarRef, idxs: &[Vec<u8>]| {
            let mut v = ex::r#ref(var.space.prefix(), var.id);
            for i in idxs {
                v.extend_from_slice(i);
            }
            v.extend_from_slice(&ex::aload());
            v
        };
        let let_cmd = |a: Vec<u8>, b: Vec<u8>| GroupSpec::new(OP_LET).window(0, a).window(0, b);
        b.scripts = vec![vec![
            // 0: LET @arr[1,2] = 7
            let_cmd(lv(arr, &[ex::i8_(1), ex::i8_(2)]), ex::i8_(7)),
            // 1: LET @dst[2,1] = @arr[1,2] + 5  (12)
            let_cmd(
                lv(dst, &[ex::i8_(2), ex::i8_(1)]),
                ex::cat(&[lv(arr, &[ex::i8_(1), ex::i8_(2)]), ex::i8_(5), ex::op(0x2b)]),
            ),
            // 2: LET $sdst[1,0] = "hello"
            let_cmd(lv(sdst, &[ex::i8_(1), ex::i8_(0)]), ex::s("hello")),
            // 3: LET $sdst[0,2] = $sarr[1,1]
            let_cmd(lv(sdst, &[ex::i8_(0), ex::i8_(2)]), lv(sarr, &[ex::i8_(1), ex::i8_(1)])),
            // 4: LET @dst[@idx-1, @idx+1] = @arr[1,2]  (@dst[1,3] = 7)
            let_cmd(
                lv(dst, &[
                    ex::cat(&[ex::get(0x40, idx.id), ex::i8_(1), ex::op(0x2d)]),
                    ex::cat(&[ex::get(0x40, idx.id), ex::i8_(1), ex::op(0x2b)]),
                ]),
                lv(arr, &[ex::i8_(1), ex::i8_(2)]),
            ),
            // 5: OOB 写 @dst[0,9]: recoverable 诊断,访问作废
            let_cmd(lv(dst, &[ex::i8_(0), ex::i8_(9)]), ex::i8_(3)),
            // 6: $sdst[1,1] = "N" + $(12) + $sarr[1,1]
            let_cmd(
                lv(sdst, &[ex::i8_(1), ex::i8_(1)]),
                ex::cat(&[
                    ex::s("N"),
                    ex::i8_(12),
                    ex::op(0x73),
                    ex::op(0x2b),
                    lv(sarr, &[ex::i8_(1), ex::i8_(1)]),
                    ex::op(0x2b),
                ]),
            ),
            GroupSpec::new(OP_END),
        ]];
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        vm.set_command_hit_counters(true);
        let timeline = yu_rt::input::InputTimeline::new();
        let report = vm.tick_at(0, &timeline);
        let read = |v: VarRef, i: &[i64]| vm.store().read(v, i).unwrap();
        let diags = vm
            .diags()
            .iter()
            .map(|d| (d.code.to_string(), d.detail.clone()))
            .collect::<Vec<_>>();
        (
            vec![
                read(arr, &[1, 2]),
                read(dst, &[2, 1]),
                read(dst, &[1, 3]),
                read(dst, &[0, 0]),
                read(sdst, &[1, 0]),
                read(sdst, &[0, 2]),
                read(sdst, &[1, 1]),
            ],
            diags,
            report.errors,
            report.main_finished,
            vm.command_hits().to_vec(),
        )
    };
    let reference = make(false);
    let planned = make(true);
    assert_eq!(planned, reference);
    assert_eq!(
        reference.0,
        vec![
            Value::Int(7),
            Value::Int(12),
            Value::Int(7),
            Value::Int(0),
            Value::Str(b"hello".to_vec()),
            Value::Str(b"x".to_vec()),
            Value::Str(b"N12x".to_vec()),
        ]
    );
    assert_eq!(reference.1.len(), 1);
    assert_eq!(reference.1[0].0, "rt.var.shape");
    assert!(reference.3);
}

/// 常量循环紧致执行:前置校验/整段执行与逐命令 `LOOP` 逐值/逐诊断/命中计数
/// 一致(标量覆盖、`_LC`、二维 INT/STR 常量写与拷贝、嵌套、越界回退、pump_cap)。
#[test]
fn plan_ir_tight_loop_matches_reference() {
    use yu_rt::value::{Value, VarRef, VarSpace};
    #[derive(Debug, PartialEq)]
    struct Snap {
        m: Value,
        mlc: Value,
        sum: Value,
        dst_row2: Vec<Value>,
        dst_row3: Vec<Value>,
        arr14: Value,
        sdst00: Value,
        sdst10: Value,
        sdst11: Value,
        sdst21: Value,
        diags: Vec<(String, String)>,
        logical_frames: u32,
        commands_pumped: u64,
        errors: Vec<String>,
        main_finished: bool,
        hits: Vec<u64>,
        tight_loops: usize,
    }
    let make = |plan_ir: bool, pump_cap: Option<usize>, counters: bool| {
        let mut b = ProjectBuilder::new();
        let lc = b
            .sysvars
            .iter()
            .position(|(name, _, _)| *name == "_LC")
            .expect("_LC sysvar") as u16;
        let sys = b.sysvars.len() as u16;
        let m = VarRef::new(VarSpace::At, sys);
        let mlc = VarRef::new(VarSpace::At, sys + 1);
        let sum = VarRef::new(VarSpace::At, sys + 2);
        let arr = VarRef::new(VarSpace::At, sys + 3);
        let dst = VarRef::new(VarSpace::At, sys + 4);
        let sarr = VarRef::new(VarSpace::Dollar, sys + 5);
        let sdst = VarRef::new(VarSpace::Dollar, sys + 6);
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![], init: Init::Int(1) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 1, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 2, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 3, value_type: 1, dims: vec![4, 8], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 4, value_type: 1, dims: vec![4, 8], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 5, value_type: 3, dims: vec![3, 4], init: Init::Str(b"s") },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 6, value_type: 3, dims: vec![3, 4], init: Init::Str(b"") },
        ];
        let get_lc = || ex::get(0x40, lc);
        let arr_lv = |var: VarRef, idxs: &[Vec<u8>]| {
            let mut v = ex::r#ref(var.space.prefix(), var.id);
            for idx in idxs {
                v.extend_from_slice(idx);
            }
            v.extend_from_slice(&ex::aload());
            v
        };
        let let_cmd = |lv: Vec<u8>, rhs: Vec<u8>| {
            GroupSpec::new(OP_LET).window(0, lv).window(0, rhs)
        };
        let push_loop = |script: &mut Vec<GroupSpec>, limit: Vec<u8>, body: Vec<GroupSpec>| {
            let header = script.len();
            script.push(GroupSpec::new(OP_LOOP).window(0, limit).jump(0));
            script.extend(body);
            let end = script.len() as u32;
            script.push(GroupSpec::new(OP_LOOPEND));
            script[header].windows[1].3 = Some(end);
        };
        let mut script: Vec<GroupSpec> = Vec::new();
        script.push(let_cmd(ex::r#ref(0x40, m.id), ex::i8_(1)));
        let mut body = Vec::new();
        body.push(let_cmd(
            arr_lv(arr, &[ex::i8_(1), ex::cat(&[get_lc(), ex::i8_(1), ex::op(0x2d)])]),
            ex::cat(&[get_lc(), ex::i8_(2), ex::op(0x2a)]),
        ));
        push_loop(&mut script, ex::i8_(5), body);
        let mut body = Vec::new();
        body.push(let_cmd(
            ex::r#ref(0x40, mlc.id),
            ex::cat(&[get_lc(), ex::i8_(1), ex::op(0x2d)]),
        ));
        body.push(let_cmd(
            arr_lv(dst, &[ex::i8_(2), ex::get(0x40, mlc.id)]),
            arr_lv(arr, &[ex::i8_(1), ex::get(0x40, mlc.id)]),
        ));
        push_loop(&mut script, ex::i8_(3), body);
        let mut body = Vec::new();
        body.push(let_cmd(
            ex::r#ref(0x40, mlc.id),
            ex::cat(&[get_lc(), ex::i8_(1), ex::op(0x2d)]),
        ));
        body.push(let_cmd(
            arr_lv(dst, &[ex::i8_(3), ex::get(0x40, mlc.id)]),
            ex::cat(&[
                ex::get(0x40, mlc.id),
                get_lc(),
                ex::i8_(10),
                ex::op(0x2a),
                ex::op(0x2b),
            ]),
        ));
        push_loop(&mut script, ex::i8_(3), body);
        let mut body = Vec::new();
        body.push(let_cmd(
            arr_lv(sdst, &[ex::i8_(0), ex::cat(&[get_lc(), ex::i8_(1), ex::op(0x2d)])]),
            ex::s(""),
        ));
        push_loop(&mut script, ex::i8_(4), body);
        let mut body = Vec::new();
        body.push(let_cmd(
            ex::r#ref(0x40, mlc.id),
            ex::cat(&[get_lc(), ex::i8_(1), ex::op(0x2d)]),
        ));
        body.push(let_cmd(
            arr_lv(sdst, &[ex::i8_(1), ex::get(0x40, mlc.id)]),
            arr_lv(sarr, &[ex::i8_(2), ex::get(0x40, mlc.id)]),
        ));
        push_loop(&mut script, ex::i8_(2), body);
        let outer_header = script.len();
        script.push(GroupSpec::new(OP_LOOP).window(0, ex::i8_(2)).jump(0));
        script.push(let_cmd(ex::r#ref(0x40, mlc.id), get_lc()));
        let inner_header = script.len();
        script.push(GroupSpec::new(OP_LOOP).window(0, ex::i8_(3)).jump(0));
        script.push(let_cmd(
            ex::r#ref(0x40, sum.id),
            ex::cat(&[
                ex::get(0x40, sum.id),
                get_lc(),
                ex::i8_(10),
                ex::op(0x2a),
                ex::op(0x2b),
                ex::get(0x40, mlc.id),
                ex::op(0x2b),
            ]),
        ));
        let inner_end = script.len() as u32;
        script.push(GroupSpec::new(OP_LOOPEND));
        script[inner_header].windows[1].3 = Some(inner_end);
        let outer_end = script.len() as u32;
        script.push(GroupSpec::new(OP_LOOPEND));
        script[outer_header].windows[1].3 = Some(outer_end);
        let mut body = Vec::new();
        body.push(let_cmd(
            arr_lv(dst, &[ex::i8_(0), ex::cat(&[get_lc(), ex::i8_(7), ex::op(0x2b)])]),
            ex::i8_(5),
        ));
        push_loop(&mut script, ex::i8_(4), body);
        script.push(GroupSpec::new(OP_END));
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        b.scripts = vec![script];
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        if counters {
            vm.set_command_hit_counters(true);
        }
        if let Some(cap) = pump_cap {
            vm.set_pump_cap(Some(cap));
        }
        let timeline = yu_rt::input::InputTimeline::new();
        let mut report = vm.tick_at(0, &timeline);
        let mut frames = 1u32;
        while !report.main_finished && frames < 5000 {
            report = vm.tick_at(frames * 16, &timeline);
            frames += 1;
        }
        let tight_loops = if plan_ir {
            vm.plan_tight_loop_count(0).unwrap_or(0)
        } else {
            0
        };
        let r = |v: VarRef| vm.store().read(v, &[]).unwrap();
        let rd = |v: VarRef, idx: &[i64]| vm.store().read(v, idx).unwrap();
        let mut dst_row2 = Vec::new();
        let mut dst_row3 = Vec::new();
        for i in 0..5 {
            dst_row2.push(rd(dst, &[2, i]));
            dst_row3.push(rd(dst, &[3, i]));
        }
        let diags = vm
            .diags()
            .iter()
            .map(|d| (d.code.to_string(), d.detail.clone()))
            .collect::<Vec<_>>();
        let hits = vm.command_hits().to_vec();
        Snap {
            m: r(m),
            mlc: r(mlc),
            sum: r(sum),
            dst_row2,
            dst_row3,
            arr14: rd(arr, &[1, 4]),
            sdst00: rd(sdst, &[0, 0]),
            sdst10: rd(sdst, &[1, 0]),
            sdst11: rd(sdst, &[1, 1]),
            sdst21: rd(sdst, &[2, 1]),
            diags,
            logical_frames: report.logical_frames,
            commands_pumped: report.commands_pumped,
            errors: report.errors,
            main_finished: report.main_finished,
            hits,
            tight_loops,
        }
    };
    let mut base = make(false, None, false);
    let planned = make(true, None, false);
    assert!(
        planned.tight_loops >= 6,
        "应编译出紧致循环: {}",
        planned.tight_loops
    );
    // 差异对拍时忽略仅 Plan 编译期存在的 tight_loops 计数。
    base.tight_loops = planned.tight_loops;
    assert_eq!(planned, base, "紧致循环必须与参考解释器逐字节一致");
    assert_eq!(planned.m, Value::Int(1));
    assert_eq!(planned.mlc, Value::Int(2));
    assert_eq!(planned.sum, Value::Int(129));
    assert_eq!(planned.dst_row2[0], Value::Int(2));
    assert_eq!(planned.dst_row2[1], Value::Int(4));
    assert_eq!(planned.dst_row2[2], Value::Int(6));
    assert_eq!(planned.dst_row2[4], Value::Int(0));
    assert_eq!(planned.dst_row3[0], Value::Int(10));
    assert_eq!(planned.dst_row3[2], Value::Int(32));
    assert_eq!(planned.arr14, Value::Int(10));
    assert_eq!(planned.sdst00, Value::Str(Vec::new()));
    assert_eq!(planned.sdst10, Value::Str(b"s".to_vec()));
    assert_eq!(planned.sdst11, Value::Str(b"s".to_vec()));
    assert_eq!(planned.sdst21, Value::Str(Vec::new()));
    assert_eq!(planned.diags.len(), 4, "越界每次写一条可恢复诊断");
    assert!(planned.diags.iter().all(|(code, _)| code == "rt.var.shape"));

    let with_counts = make(true, None, true);
    let mut ref_counts = make(false, None, true);
    ref_counts.tight_loops = with_counts.tight_loops;
    assert_eq!(with_counts, ref_counts, "命令命中计数须一致");
    let capped = make(true, Some(2), true);
    let mut ref_capped = make(false, Some(2), true);
    ref_capped.tight_loops = capped.tight_loops;
    assert_eq!(capped, ref_capped, "pump_cap 预算切分须一致");
}

/// 动态/大迭代紧致循环与不变下标 hoist:预算充足走批量/紧致路径,
/// 有限预算回落逐命令切分,结果/诊断/命中计数/帧数与参考解释器一致。
#[test]
fn plan_ir_tight_loop_dynamic_large_and_hoist_matches_reference() {
    use yu_rt::value::{Value, VarRef, VarSpace};
    const BIG: i64 = 2000;
    let make = |plan_ir: bool, pump_cap: Option<usize>| {
        let mut b = ProjectBuilder::new();
        let lc = b
            .sysvars
            .iter()
            .position(|(name, _, _)| *name == "_LC")
            .expect("_LC sysvar") as u16;
        let sys = b.sysvars.len() as u16;
        let n = VarRef::new(VarSpace::At, sys);
        let acc = VarRef::new(VarSpace::At, sys + 1);
        let big = VarRef::new(VarSpace::At, sys + 2);
        let dynarr = VarRef::new(VarSpace::At, sys + 3);
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![], init: Init::Int(7) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 1, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 2, value_type: 1, dims: vec![BIG as u32], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 3, value_type: 1, dims: vec![12], init: Init::Int(0) },
        ];
        let lv = |var: VarRef, idx: Vec<u8>| {
            let mut v = ex::r#ref(0x40, var.id);
            v.extend_from_slice(&idx);
            v.extend_from_slice(&ex::aload());
            v
        };
        let let_cmd = |l: Vec<u8>, r: Vec<u8>| GroupSpec::new(OP_LET).window(0, l).window(0, r);
        let push_loop = |script: &mut Vec<GroupSpec>, limit: Vec<u8>, body: Vec<GroupSpec>| {
            let header = script.len();
            script.push(GroupSpec::new(OP_LOOP).window(0, limit).jump(0));
            script.extend(body);
            let end = script.len() as u32;
            script.push(GroupSpec::new(OP_LOOPEND));
            script[header].windows[1].3 = Some(end);
        };
        let lc_minus1 = ex::cat(&[ex::get(0x40, lc), ex::i8_(1), ex::op(0x2d)]);
        let mut script = Vec::new();
        push_loop(
            &mut script,
            ex::get(0x40, n.id),
            vec![let_cmd(
                lv(dynarr, lc_minus1.clone()),
                ex::cat(&[ex::get(0x40, lc), ex::i8_(2), ex::op(0x2a)]),
            )],
        );
        push_loop(
            &mut script,
            ex::i16_(BIG as i16),
            vec![let_cmd(lv(big, lc_minus1), ex::get(0x40, lc))],
        );
        push_loop(
            &mut script,
            ex::i8_(5),
            vec![
                let_cmd(
                    ex::r#ref(0x40, acc.id),
                    ex::cat(&[ex::get(0x40, acc.id), ex::get(0x40, lc), ex::op(0x2b)]),
                ),
                let_cmd(lv(big, ex::i8_(1)), ex::get(0x40, acc.id)),
                let_cmd(lv(big, ex::i8_(2)), lv(big, ex::i8_(0))),
            ],
        );
        script.push(GroupSpec::new(OP_END));
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        b.scripts = vec![script];
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        vm.set_command_hit_counters(true);
        if let Some(cap) = pump_cap {
            vm.set_pump_cap(Some(cap));
        }
        let timeline = yu_rt::input::InputTimeline::new();
        let mut report = vm.tick_at(0, &timeline);
        let mut frames = 1u32;
        while !report.main_finished && frames < 5000 {
            report = vm.tick_at(frames * 16, &timeline);
            frames += 1;
        }
        let tight_loops = if plan_ir {
            vm.plan_tight_loop_count(0).unwrap_or(0)
        } else {
            0
        };
        let rd = |v: VarRef, idx: &[i64]| vm.store().read(v, idx).unwrap();
        let r = |v: VarRef| vm.store().read(v, &[]).unwrap();
        let mut big_tail = Vec::new();
        for i in [0i64, 1, 2, BIG - 1] {
            big_tail.push(rd(big, &[i]));
        }
        let diags = vm
            .diags()
            .iter()
            .map(|d| (d.code.to_string(), d.detail.clone()))
            .collect::<Vec<_>>();
        (
            vec![
                r(n),
                r(acc),
                rd(dynarr, &[0]),
                rd(dynarr, &[6]),
                rd(dynarr, &[7]),
                big_tail[0].clone(),
                big_tail[1].clone(),
                big_tail[2].clone(),
                big_tail[3].clone(),
            ],
            diags,
            report.logical_frames,
            report.errors,
            report.main_finished,
            vm.command_hits().to_vec(),
            tight_loops,
        )
    };
    let mut base = make(false, None);
    let planned = make(true, None);
    assert!(planned.6 >= 3, "动态/大迭代/hoist 循环应被紧致编译: {}", planned.6);
    base.6 = planned.6;
    assert_eq!(planned, base, "动态/大迭代紧致循环须与参考解释器一致");
    assert_eq!(planned.0[0], Value::Int(7));
    assert_eq!(planned.0[1], Value::Int(15));
    assert_eq!(planned.0[2], Value::Int(2));
    assert_eq!(planned.0[3], Value::Int(14));
    assert_eq!(planned.0[4], Value::Int(0));
    assert_eq!(planned.0[5], Value::Int(1));
    assert_eq!(planned.0[6], Value::Int(15));
    assert_eq!(planned.0[7], Value::Int(1));
    assert_eq!(planned.0[8], Value::Int(BIG));
    let capped = make(true, Some(11));
    let mut ref_capped = make(false, Some(11));
    ref_capped.6 = capped.6;
    assert_eq!(capped, ref_capped, "有限预算下动态/大迭代循环切分须一致");
}

/// 无 ELSE 简单 IF 紧致执行:条件/真假分支/体 LET/诊断回退/命中计数/pump_cap
/// 与逐命令参考解释器一致。
#[test]
fn plan_ir_tight_if_matches_reference() {
    use yu_rt::value::{Value, VarRef, VarSpace};
    let make = |plan_ir: bool, pump_cap: Option<usize>, counters: bool, cond_val: i64| {
        let mut b = ProjectBuilder::new();
        let sys = b.sysvars.len() as u16;
        let cond = VarRef::new(VarSpace::At, sys);
        let x = VarRef::new(VarSpace::At, sys + 1);
        let arr = VarRef::new(VarSpace::At, sys + 2);
        let sdst = VarRef::new(VarSpace::Dollar, sys + 3);
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![], init: Init::Int(cond_val) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 1, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 2, value_type: 1, dims: vec![3, 5], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 3, value_type: 3, dims: vec![2, 2], init: Init::Str(b"") },
        ];
        let lv = |var: VarRef, idxs: &[Vec<u8>]| {
            let mut v = ex::r#ref(var.space.prefix(), var.id);
            for i in idxs {
                v.extend_from_slice(i);
            }
            v.extend_from_slice(&ex::aload());
            v
        };
        let let_cmd = |a: Vec<u8>, b: Vec<u8>| GroupSpec::new(OP_LET).window(0, a).window(0, b);
        let push_if = |script: &mut Vec<GroupSpec>, cond: Vec<u8>, body: Vec<GroupSpec>| {
            let header = script.len();
            script.push(
                GroupSpec::new(OP_IF)
                    .window(0, cond)
                    .jump(0)
                    .jump(0),
            );
            script.extend(body);
            let ifend = script.len() as u32;
            script.push(GroupSpec::new(OP_IFEND));
            script[header].windows[1].3 = Some(ifend);
            script[header].windows[2].3 = Some(ifend);
        };
        let mut script = Vec::new();
        // IF @cond == 1 { @arr[1,2] = 5 } IFEND
        push_if(
            &mut script,
            ex::cat(&[ex::get(0x40, cond.id), ex::i8_(1), ex::op(0x3d)]),
            vec![let_cmd(lv(arr, &[ex::i8_(1), ex::i8_(2)]), ex::i8_(5))],
        );
        // IF @cond == 2 { @arr[1,3] = 7 } IFEND
        push_if(
            &mut script,
            ex::cat(&[ex::get(0x40, cond.id), ex::i8_(2), ex::op(0x3d)]),
            vec![let_cmd(lv(arr, &[ex::i8_(1), ex::i8_(3)]), ex::i8_(7))],
        );
        // IF @arr[1,2] > 4 { @arr[1,4] = @arr[1,2] } IFEND  (数组读条件+数组拷贝体)
        push_if(
            &mut script,
            ex::cat(&[
                lv(arr, &[ex::i8_(1), ex::i8_(2)]),
                ex::i8_(4),
                ex::op(0x3e),
            ]),
            vec![let_cmd(
                lv(arr, &[ex::i8_(1), ex::i8_(4)]),
                lv(arr, &[ex::i8_(1), ex::i8_(2)]),
            )],
        );
        // IF @cond >= 1 { $sdst[0,1] = "" } IFEND (STR 常量)
        push_if(
            &mut script,
            ex::cat(&[ex::get(0x40, cond.id), ex::i8_(1), ex::op(0x5a)]),
            vec![let_cmd(lv(sdst, &[ex::i8_(0), ex::i8_(1)]), ex::s(""))],
        );
        // IF @cond != 0 { @x = @cond * 2 + 1 } IFEND (标量整数)
        push_if(
            &mut script,
            ex::cat(&[ex::get(0x40, cond.id), ex::i8_(0), ex::op(0x21)]),
            vec![let_cmd(
                ex::r#ref(0x40, x.id),
                ex::cat(&[
                    ex::get(0x40, cond.id),
                    ex::i8_(2),
                    ex::op(0x2a),
                    ex::i8_(1),
                    ex::op(0x2b),
                ]),
            )],
        );
        // 越界条件:条件求值 recoverable → 回退普通 IF,报告诊断并按假处理
        push_if(
            &mut script,
            ex::cat(&[
                lv(arr, &[ex::i8_(0), ex::i8_(9)]),
                ex::i8_(1),
                ex::op(0x3d),
            ]),
            vec![let_cmd(ex::r#ref(0x40, x.id), ex::i8_(77))],
        );
        // 纯 IF / ELSE 分支(体各自为紧致 LET)
        let else_op = b
            .commands
            .iter()
            .position(|(name, _)| *name == "ELSE")
            .expect("ELSE opcode") as u8;
        let header = script.len();
        script.push(
            GroupSpec::new(OP_IF)
                .window(0, ex::cat(&[ex::get(0x40, cond.id), ex::i8_(0), ex::op(0x3d)]))
                .jump(0)
                .jump(0),
        );
        script.push(let_cmd(
            ex::r#ref(0x40, x.id),
            ex::cat(&[ex::get(0x40, cond.id), ex::i8_(50), ex::op(0x2b)]),
        ));
        script.push(GroupSpec::new(OP_IFBLEND));
        let ep = script.len() as u32;
        script.push(
            GroupSpec::new(else_op)
                .window(0, Vec::new())
                .jump(0)
                .jump(0),
        );
        script.push(let_cmd(
            ex::r#ref(0x40, x.id),
            ex::cat(&[ex::get(0x40, x.id), ex::i16_(1000), ex::op(0x2b)]),
        ));
        let ifend = script.len() as u32;
        script.push(GroupSpec::new(OP_IFEND));
        script[header].windows[1].3 = Some(ep);
        script[header].windows[2].3 = Some(ifend);
        script[header + 3].windows[2].3 = Some(ifend);
        script.push(GroupSpec::new(OP_END));
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        b.scripts = vec![script];
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        if counters {
            vm.set_command_hit_counters(true);
        }
        if let Some(cap) = pump_cap {
            vm.set_pump_cap(Some(cap));
        }
        let timeline = yu_rt::input::InputTimeline::new();
        let mut report = vm.tick_at(0, &timeline);
        let mut frames = 1u32;
        while !report.main_finished && frames < 5000 {
            report = vm.tick_at(frames * 16, &timeline);
            frames += 1;
        }
        let tight_ifs = if plan_ir {
            vm.plan_tight_if_count(0).unwrap_or(0)
        } else {
            0
        };
        let read = |v: VarRef, i: &[i64]| vm.store().read(v, i).unwrap();
        let diags = vm
            .diags()
            .iter()
            .map(|d| (d.code.to_string(), d.detail.clone()))
            .collect::<Vec<_>>();
        (
            read(x, &[]),
            read(arr, &[1, 2]),
            read(arr, &[1, 3]),
            read(arr, &[1, 4]),
            read(sdst, &[0, 1]),
            diags,
            report.errors,
            report.logical_frames,
            report.commands_pumped,
            report.main_finished,
            vm.command_hits().to_vec(),
            tight_ifs,
        )
    };
    for cond_val in [1, 2, 0] {
        let mut reference = make(false, None, false, cond_val);
        let planned = make(true, None, false, cond_val);
        assert!(
            planned.11 >= 5,
            "应编译出简单 IF 紧致计划: {}",
            planned.11
        );
        reference.11 = planned.11;
        assert_eq!(planned, reference, "cond={cond_val} 紧致 IF 结果须一致");
        assert_eq!(reference.5.len(), 1, "越界条件保留一条可恢复诊断");
    }
    let truthy = make(true, None, false, 1).0;
    assert_eq!(truthy, Value::Int(1003));
    let falsy = make(true, None, false, 0).0;
    assert_eq!(falsy, Value::Int(50));
    let truthy_else = make(true, None, false, 2).0;
    assert_eq!(truthy_else, Value::Int(1005));
    let mut p = make(true, None, true, 1);
    let mut r = make(false, None, true, 1);
    p.11 = 0;
    r.11 = 0;
    assert_eq!(p, r, "IF 紧致路径命中计数须一致");
    let mut p = make(true, Some(2), true, 1);
    let mut r = make(false, Some(2), true, 1);
    p.11 = 0;
    r.11 = 0;
    assert_eq!(p, r, "IF 紧致路径 pump_cap 预算切分须一致");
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

/// 555 热路径直写/直读快路径:标量直写、常量/变量下标数组读写、常量左值比较。
#[test]
fn plan_ir_matches_reference_on_let_direct_and_variable_index_paths() {
    use yu_rt::value::{Value, VarRef, VarSpace};

    let make = |plan_ir: bool| {
        let mut b = ProjectBuilder::new();
        let sys = b.sysvars.len() as u16;
        let idx = VarRef::new(VarSpace::At, sys);
        let arr = VarRef::new(VarSpace::At, sys + 1);
        let x = VarRef::new(VarSpace::At, sys + 2);
        let y = VarRef::new(VarSpace::At, sys + 3);
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 1, value_type: 1, dims: vec![4], init: Init::Int(3) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 2, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 3, value_type: 1, dims: vec![], init: Init::Int(0) },
        ];
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        b.scripts = vec![vec![
            // 0: LET @idx = 2
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(0x40, idx.id))
                .window(0, ex::i8_(2)),
            // 1: LET @arr[2] = 7
            GroupSpec::new(OP_LET)
                .window(0, ex::cat(&[ex::r#ref(0x40, arr.id), ex::i8_(2), ex::aload()]))
                .window(0, ex::i8_(7)),
            // 2: LET @x = @arr[2]
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(0x40, x.id))
                .window(0, ex::cat(&[ex::r#ref(0x40, arr.id), ex::i8_(2), ex::aload()])),
            // 3: LET @y = @arr[@idx]
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(0x40, y.id))
                .window(0, ex::cat(&[
                    ex::r#ref(0x40, arr.id),
                    ex::get(0x40, idx.id),
                    ex::aload(),
                ])),
            // 4: IF 9 > @x (true) -> 5, else/end -> 6
            GroupSpec::new(OP_IF)
                .window(0, ex::cat(&[ex::i8_(9), ex::get(0x40, x.id), ex::op(0x3e)]))
                .jump(6)
                .jump(6),
            // 5: LET @y = @arr[@idx] + 1  (8)
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(0x40, y.id))
                .window(0, ex::cat(&[
                    ex::r#ref(0x40, arr.id),
                    ex::get(0x40, idx.id),
                    ex::aload(),
                    ex::i8_(1),
                    ex::op(0x2b),
                ])),
            // 6: IFEND
            GroupSpec::new(OP_IFEND),
            // 7: END
            GroupSpec::new(OP_END),
        ]];
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        let report = vm.tick_at(0, &yu_rt::input::InputTimeline::new());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let r = |v: VarRef| vm.store().read(v, &[]).unwrap();
        (r(idx), r(x), r(y), vm.store().read(arr, &[2]).unwrap())
    };
    let reference = make(false);
    let planned = make(true);
    assert_eq!(planned, reference);
    assert_eq!(
        reference,
        (Value::Int(2), Value::Int(7), Value::Int(8), Value::Int(7))
    );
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

/// 复杂左值 `FastOp::LetComplex`:嵌套数组下标 / 多下标 / 复合赋值
/// 必须与参考 `eval_lvalue_instrs_with` 逐值、逐诊断一致。
#[test]
fn plan_ir_matches_reference_on_let_complex_lvalue() {
    use yu_rt::value::{Value, VarRef, VarSpace};

    let make = |plan_ir: bool| {
        let mut b = ProjectBuilder::new();
        let sys = b.sysvars.len() as u16;
        let arr = VarRef::new(VarSpace::At, sys);
        let idx = VarRef::new(VarSpace::At, sys + 1);
        let scalar = VarRef::new(VarSpace::At, sys + 2);
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![2, 2], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 1, value_type: 1, dims: vec![1], init: Init::Int(1) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 2, value_type: 1, dims: vec![], init: Init::Int(0) },
        ];
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        // @arr[@idx[0], 0] 载荷:基址引用 + 内层数组取值 + 第二下标 + 左值标记。
        let nested_lvalue = ex::cat(&[
            ex::r#ref(0x40, arr.id),
            ex::r#ref(0x40, idx.id),
            ex::i8_(0),
            ex::aload(),
            ex::i8_(0),
            ex::aload(),
        ]);
        // RHS 表达式同一形态(末条 aload 是取值,不剥）。
        let nested_value = nested_lvalue.clone();
        b.scripts = vec![vec![
            // 0: LET @arr[@idx[0],0] = 5
            GroupSpec::new(OP_LET)
                .window(0, nested_lvalue.clone())
                .window(0, ex::i8_(5)),
            // 1: LET @arr[@idx[0],0] += 3  (slot 高字节 = 1)
            GroupSpec::new(OP_LET)
                .window_tagged(0, 0, 0x0100, nested_lvalue.clone())
                .window(0, ex::i8_(3)),
            // 2: LET @scalar = @arr[@idx[0],0]
            GroupSpec::new(OP_LET)
                .window(0, ex::r#ref(0x40, scalar.id))
                .window(0, nested_value),
            // 3: END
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
            assert!(fast > 0 && reference == 0, "LetComplex 应走 FastOp: fast={fast} slow={slow} ref={reference}");
        } else {
            assert_eq!(fast, 0, "关 Plan 时不得走 FastOp");
        }
        (
            vm.store().read(arr, &[1, 0]).unwrap(),
            vm.store().read(arr, &[0, 0]).unwrap(),
            vm.store().read(scalar, &[]).unwrap(),
            report.main_finished,
            vm.diags().len(),
        )
    };
    let reference = make(false);
    let planned = make(true);
    assert_eq!(planned, reference);
    assert_eq!(reference.0, Value::Int(8));
    assert_eq!(reference.1, Value::Int(0));
    assert_eq!(reference.2, Value::Int(8));
    assert!(reference.3);

    // 错误顺序:左值下标类型错误先于 RHS 求值;Plan 与参考诊断逐字段一致。
    let make_err = |plan_ir: bool| {
        let mut b = ProjectBuilder::new();
        let sys = b.sysvars.len() as u16;
        let arr = VarRef::new(VarSpace::At, sys);
        let str_sys = b
            .sysvars
            .iter()
            .position(|(name, _, _)| *name == "_STR")
            .expect("_STR sysvar") as u16;
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![2], init: Init::Int(0) },
        ];
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        let bad_lvalue = ex::cat(&[
            ex::r#ref(0x40, arr.id),
            ex::s("x"),
            ex::aload(),
        ]);
        let side_effect_rhs = ex::cat(&[
            ex::r#ref(0x40, str_sys),
            ex::i32_(9999),
            ex::aload(),
        ]);
        b.scripts = vec![vec![
            GroupSpec::new(OP_LET)
                .window(0, bad_lvalue)
                .window(0, side_effect_rhs),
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
        let diags = vm
            .diags()
            .iter()
            .map(|d| (d.code.to_string(), d.detail.clone()))
            .collect::<Vec<_>>();
        (report.errors, diags, vm.plan_ir_runtime_counts())
    };
    let reference_err = make_err(false);
    let planned_err = make_err(true);
    assert_eq!(planned_err.0, reference_err.0, "错误文案必须与参考一致");
    assert_eq!(planned_err.1, reference_err.1, "诊断列表/顺序必须与参考一致");
    assert_eq!(planned_err.1.len(), 1, "左值错误先于 RHS,不得出现 _STR 读侧诊断");
    assert!(planned_err.0[0].contains("rt.var.type"), "{:?}", planned_err.0);
    assert!(reference_err.0[0].contains("下标必须是整数"), "{:?}", reference_err.0);
    assert_eq!(reference_err.2 .0, 0);
}

/// 动态 GOSUB/GO 标签:标签表达式只求值一次、标签先于参数求值、
/// 空/缺失/非字符串错误文案与参考 `label_from_window_opt` 逐字一致。
#[test]
fn plan_ir_matches_reference_on_dynamic_labels() {
    use yu_rt::value::{Value, VarRef, VarSpace};

    let run = |plan_ir: bool, mode: &str| {
        let mut b = ProjectBuilder::new();
        // 精确 555 + 独立运行面:v555 `_STR` 读侧静默回退可作“表达式求值次数”观测点。
        b.ysc_version = 555;
        let sys = b.sysvars.len() as u16;
        let a = VarRef::new(VarSpace::At, sys);
        let lbl = VarRef::new(VarSpace::Dollar, sys + 1);
        let str_sys = b
            .sysvars
            .iter()
            .position(|(name, _, _)| *name == "_STR")
            .expect("_STR sysvar") as u16;
        let init_lbl: &'static [u8] = match mode {
            "gosub_empty" | "go_empty" => b"",
            "gosub_missing" | "go_missing" | "gosub_label_before_args" => b"NO.SUCH.LABEL",
            "gosub_ok" => b"SUB",
            "go_ok" => b"DONE",
            _ => b"",
        };
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![], init: Init::Int(5) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 1, value_type: 3, dims: vec![], init: Init::Str(init_lbl) },
        ];
        let side_effect = ex::cat(&[
            ex::r#ref(0x40, str_sys),
            ex::i32_(9999),
            ex::aload(),
        ]);
        let dynamic_str_label = ex::get(0x24, lbl.id);
        let dynamic_int_label = ex::get(0x40, a.id);
        let (labels, script): (Vec<(&'static str, u32, u16, u8)>, Vec<GroupSpec>) = match mode {
            "gosub_empty" => (
                vec![("SYSTEM_START", 0, 0, 0)],
                vec![
                    GroupSpec::new(OP_GOSUB).window(0, dynamic_str_label),
                    GroupSpec::new(OP_END),
                ],
            ),
            "gosub_missing" => (
                vec![("SYSTEM_START", 0, 0, 0)],
                vec![
                    GroupSpec::new(OP_GOSUB).window(0, dynamic_str_label),
                    GroupSpec::new(OP_END),
                ],
            ),
            "gosub_non_str" => (
                vec![("SYSTEM_START", 0, 0, 0)],
                vec![
                    GroupSpec::new(OP_GOSUB).window(0, dynamic_int_label),
                    GroupSpec::new(OP_END),
                ],
            ),
            "go_empty" => (
                vec![("SYSTEM_START", 0, 0, 0)],
                vec![
                    GroupSpec::new(OP_GO).window(0, dynamic_str_label),
                    GroupSpec::new(OP_END),
                ],
            ),
            "go_missing" => (
                vec![("SYSTEM_START", 0, 0, 0)],
                vec![
                    GroupSpec::new(OP_GO).window(0, dynamic_str_label),
                    GroupSpec::new(OP_END),
                ],
            ),
            "go_non_str" => (
                vec![("SYSTEM_START", 0, 0, 0)],
                vec![
                    GroupSpec::new(OP_GO).window(0, dynamic_int_label),
                    GroupSpec::new(OP_END),
                ],
            ),
            "gosub_eval_once" => (
                vec![("SYSTEM_START", 0, 0, 0)],
                vec![
                    GroupSpec::new(OP_GOSUB).window(0, side_effect),
                    GroupSpec::new(OP_END),
                ],
            ),
            "gosub_label_before_args" => (
                vec![("SYSTEM_START", 0, 0, 0)],
                vec![
                    GroupSpec::new(OP_GOSUB)
                        .window(0, dynamic_str_label)
                        .window(1, side_effect),
                    GroupSpec::new(OP_END),
                ],
            ),
            "gosub_ok" => (
                vec![("SYSTEM_START", 0, 0, 0), ("SUB", 3, 0, 0)],
                vec![
                    GroupSpec::new(OP_GOSUB)
                        .window(0, dynamic_str_label)
                        .window(1, ex::i8_(7)),
                    GroupSpec::new(OP_LET)
                        .window(0, ex::r#ref(0x40, a.id))
                        .window(0, ex::cat(&[
                            ex::get(0x40, a.id),
                            ex::i8_(1),
                            ex::op(0x2b),
                        ])),
                    GroupSpec::new(OP_END),
                    GroupSpec::new(OP_LET)
                        .window(0, ex::r#ref(0x40, a.id))
                        .window(0, ex::i8_(42)),
                    GroupSpec::new(OP_RETURN),
                ],
            ),
            "go_ok" => (
                vec![("SYSTEM_START", 0, 0, 0), ("DONE", 2, 0, 0)],
                vec![
                    GroupSpec::new(OP_GO).window(0, dynamic_str_label),
                    GroupSpec::new(OP_LET)
                        .window(0, ex::r#ref(0x40, a.id))
                        .window(0, ex::i8_(99)),
                    GroupSpec::new(OP_LET)
                        .window(0, ex::r#ref(0x40, a.id))
                        .window(0, ex::i8_(6)),
                    GroupSpec::new(OP_END),
                ],
            ),
            other => panic!("unknown mode {other}"),
        };
        b.labels = labels;
        b.entry(0, 0);
        b.scripts = vec![script];
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        vm.install_other_runtime();
        vm.set_command_hit_counters(true);
        let report = vm.tick_at(0, &yu_rt::input::InputTimeline::new());
        let diags = vm
            .diags()
            .iter()
            .map(|d| (d.code.to_string(), d.detail.clone()))
            .collect::<Vec<_>>();
        let a_val = vm.store().read(a, &[]).unwrap();
        let (fast, slow, reference) = vm.plan_ir_runtime_counts();
        if plan_ir {
            assert!(fast > 0 && reference == 0, "{mode}: fast={fast} slow={slow} ref={reference}");
        } else {
            assert_eq!(fast, 0, "{mode}: 关 Plan 时不得走 FastOp");
        }
        (report.errors, diags, a_val, report.main_finished)
    };

    // 成功路径:动态 GOSUB 带参数 + 动态 GO;全 FastOp。
    for mode in ["gosub_ok", "go_ok"] {
        let r = run(false, mode);
        let p = run(true, mode);
        assert_eq!(p, r, "{mode}");
        assert!(p.0.is_empty(), "{mode}: {:?}", p.0);
        assert_eq!(p.2, Value::Int(if mode == "gosub_ok" { 43 } else { 6 }));
    }
    // 错误路径:错误文案/诊断顺序/状态逐字段一致,并锁定空标签冒号文案。
    for mode in [
        "gosub_empty",
        "gosub_missing",
        "gosub_non_str",
        "go_empty",
        "go_missing",
        "go_non_str",
        "gosub_eval_once",
        "gosub_label_before_args",
    ] {
        let r = run(false, mode);
        let p = run(true, mode);
        assert_eq!(p, r, "{mode}");
        match mode {
            "gosub_empty" => {
                assert_eq!(p.0.len(), 1, "{:?}", p.0);
                assert!(p.0[0].contains("标签不存在:(空标签)"), "{:?}", p.0);
            }
            "gosub_missing" => {
                assert_eq!(p.0.len(), 1, "{:?}", p.0);
                assert!(p.0[0].contains("标签不存在:NO.SUCH.LABEL"), "{:?}", p.0);
            }
            "gosub_non_str" | "go_non_str" => {
                assert_eq!(p.0.len(), 1, "{:?}", p.0);
                assert!(p.0[0].contains("标签参数必须是字符串"), "{:?}", p.0);
            }
            "go_empty" => {
                assert!(p.0.is_empty(), "{:?}", p.0);
                assert_eq!(p.2, Value::Int(5), "空 GO 标签必须 no-op");
            }
            "go_missing" => {
                assert_eq!(p.0.len(), 1, "{:?}", p.0);
                assert!(p.0[0].contains("标签不存在:NO.SUCH.LABEL"), "{:?}", p.0);
            }
            "gosub_eval_once" => {
                let read_diags = p.1.iter().filter(|(code, _)| code == "rt.var.undeclared").count();
                assert_eq!(read_diags, 1, "标签表达式只能求值一次: {:?}", p.1);
                assert!(p.0[0].contains("标签不存在:(空标签)"), "{:?}", p.0);
            }
            "gosub_label_before_args" => {
                assert_eq!(p.1.iter().filter(|(code, _)| code == "rt.var.undeclared").count(), 0, "标签失败不得先求值参数: {:?}", p.1);
                assert!(p.0[0].contains("标签不存在:NO.SUCH.LABEL"), "{:?}", p.0);
            }
            _ => {}
        }
    }
}

/// 小循环块 / 小 IF 分支块:复合赋值(非纯 LET Set)循环体与 IF 分支体走
/// block 快路径,含 recoverable 越界恢复、命中计数与 pump_cap 预算切分对拍。
#[test]
fn plan_ir_block_loop_and_if_match_reference() {
    use yu_rt::value::{VarRef, VarSpace};
    let make = |plan_ir: bool, pump_cap: Option<usize>| {
        let mut b = ProjectBuilder::new();
        let sys = b.sysvars.len() as u16;
        let a = VarRef::new(VarSpace::At, sys);
        let bvar = VarRef::new(VarSpace::At, sys + 1);
        let arr = VarRef::new(VarSpace::At, sys + 2);
        b.vars = vec![
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 1, value_type: 1, dims: vec![], init: Init::Int(0) },
            VarSpec { kind: 1, group: 0, script_id: 0, var_id: sys + 2, value_type: 1, dims: vec![4], init: Init::Int(0) },
        ];
        let else_op = b
            .commands
            .iter()
            .position(|(n, _)| *n == "ELSE")
            .expect("ELSE opcode") as u8;
        let compound = |var: VarRef, rhs: Vec<u8>| {
            GroupSpec::new(OP_LET)
                .window_tagged(0, 0, 0x0100, ex::r#ref(0x40, var.id))
                .window(0, rhs)
        };
        let arr_compound = |var: VarRef, idx: i8, rhs: Vec<u8>| {
            GroupSpec::new(OP_LET)
                .window_tagged(
                    0,
                    0,
                    0x0100,
                    ex::cat(&[
                        ex::r#ref(0x40, var.id),
                        ex::i8_(idx),
                        ex::aload(),
                    ]),
                )
                .window(0, rhs)
        };
        let push_if = |script: &mut Vec<GroupSpec>, cond: Vec<u8>, body: Vec<GroupSpec>| {
            let h = script.len();
            script.push(GroupSpec::new(OP_IF).window(0, cond).jump(0).jump(0));
            script.extend(body);
            let end = script.len() as u32;
            script.push(GroupSpec::new(OP_IFEND));
            script[h].windows[1].3 = Some(end);
            script[h].windows[2].3 = Some(end);
        };
        let push_if_else = |script: &mut Vec<GroupSpec>,
                            cond: Vec<u8>,
                            body: Vec<GroupSpec>,
                            else_body: Vec<GroupSpec>| {
            let h = script.len();
            script.push(GroupSpec::new(OP_IF).window(0, cond).jump(0).jump(0));
            script.extend(body);
            script.push(GroupSpec::new(OP_IFBLEND));
            let ep = script.len() as u32;
            script.push(GroupSpec::new(else_op).window(0, Vec::new()).jump(0).jump(0));
            script.extend(else_body);
            let end = script.len() as u32;
            script.push(GroupSpec::new(OP_IFEND));
            script[h].windows[1].3 = Some(ep);
            script[h].windows[2].3 = Some(end);
            script[h + 3].windows[2].3 = Some(end);
        };
        let mut script = Vec::new();
        // LOOP 5 { @a += 2 }
        let h = script.len();
        script.push(GroupSpec::new(OP_LOOP).window(0, ex::i8_(5)).jump(0));
        script.push(compound(a, ex::i8_(2)));
        let end = script.len() as u32;
        script.push(GroupSpec::new(OP_LOOPEND));
        script[h].windows[1].3 = Some(end);
        // IF @a == 10 { @a += 7 } IFEND
        push_if(
            &mut script,
            ex::cat(&[ex::get(0x40, a.id), ex::i8_(10), ex::op(0x3d)]),
            vec![compound(a, ex::i8_(7))],
        );
        // IF @a == 17 { @b += 3 } ELSE { @b += 100 } IFEND(true)
        push_if_else(
            &mut script,
            ex::cat(&[ex::get(0x40, a.id), ex::i8_(17), ex::op(0x3d)]),
            vec![compound(bvar, ex::i8_(3))],
            vec![compound(bvar, ex::i8_(100))],
        );
        // IF @a == 18 { @b += 99 } ELSE { @b += 5 } IFEND(false)
        push_if_else(
            &mut script,
            ex::cat(&[ex::get(0x40, a.id), ex::i8_(18), ex::op(0x3d)]),
            vec![compound(bvar, ex::i8_(99))],
            vec![compound(bvar, ex::i8_(5))],
        );
        // LOOP 2 { @arr[2] += 1 ; @arr[4] += 1(OOB recoverable) }
        let h = script.len();
        script.push(GroupSpec::new(OP_LOOP).window(0, ex::i8_(2)).jump(0));
        script.push(arr_compound(arr, 2, ex::i8_(1)));
        script.push(arr_compound(arr, 4, ex::i8_(1)));
        let end = script.len() as u32;
        script.push(GroupSpec::new(OP_LOOPEND));
        script[h].windows[1].3 = Some(end);
        // IF @b == 8 { @arr[5] += 1(OOB recoverable inside block IF) } IFEND
        push_if(
            &mut script,
            ex::cat(&[ex::get(0x40, bvar.id), ex::i8_(8), ex::op(0x3d)]),
            vec![arr_compound(arr, 5, ex::i8_(1))],
        );
        script.push(GroupSpec::new(OP_END));
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        b.scripts = vec![script];
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        vm.set_command_hit_counters(true);
        if let Some(cap) = pump_cap {
            vm.set_pump_cap(Some(cap));
        }
        let timeline = yu_rt::input::InputTimeline::new();
        let mut report = vm.tick_at(0, &timeline);
        let mut frames = 1u32;
        while !report.main_finished && frames < 5000 {
            report = vm.tick_at(frames * 16, &timeline);
            frames += 1;
        }
        let block_loops = if plan_ir {
            vm.plan_block_loop_count(0).unwrap_or(0)
        } else {
            0
        };
        let block_ifs = if plan_ir {
            vm.plan_block_if_count(0).unwrap_or(0)
        } else {
            0
        };
        let rd = |v: VarRef, idx: &[i64]| vm.store().read(v, idx).unwrap();
        let r = |v: VarRef| vm.store().read(v, &[]).unwrap();
        let diags = vm
            .diags()
            .iter()
            .map(|d| (d.code.to_string(), d.detail.clone()))
            .collect::<Vec<_>>();
        (
            r(a),
            r(bvar),
            rd(arr, &[2]),
            rd(arr, &[3]),
            diags,
            report.logical_frames,
            report.errors,
            report.main_finished,
            vm.command_hits().to_vec(),
            block_loops,
            block_ifs,
        )
    };
    let mut ref_none = make(false, None);
    let planned = make(true, None);
    assert!(planned.9 >= 2, "应编译出小循环块: {}", planned.9);
    assert!(planned.10 >= 4, "应编译出小 IF 分支块: {}", planned.10);
    ref_none.9 = planned.9;
    ref_none.10 = planned.10;
    assert_eq!(planned, ref_none, "block loop/if 必须与参考解释器一致");
    assert_eq!(planned.0, yu_rt::value::Value::Int(17));
    assert_eq!(planned.1, yu_rt::value::Value::Int(8));
    assert_eq!(planned.2, yu_rt::value::Value::Int(2));
    assert_eq!(planned.3, yu_rt::value::Value::Int(0));
    assert_eq!(
        planned.4.iter().filter(|(code, _)| code == "rt.var.shape").count(),
        3
    );
    let capped = make(true, Some(2));
    let mut ref_capped = make(false, Some(2));
    ref_capped.9 = capped.9;
    ref_capped.10 = capped.10;
    assert_eq!(capped, ref_capped, "有限预算切分须一致");
}

/// `CG[ID动态拼接表达式,LINT纯整数]` 快路径:Plan 特化经宿主快入口,
/// 数值/命中计数与参考一致;宿主拒绝时回落通用域路径同样一致。
#[test]
fn plan_ir_cg_lint_fast_path_matches_reference() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use yu_rt::event::{ArgValue, GraphicsHost, VmEvent};
    use yu_rt::value::{Value, VarRef, VarSpace};

    #[derive(Default)]
    struct Log {
        fast_enabled: bool,
        fast: Vec<(Vec<u8>, i64)>,
        generic: Vec<(Vec<u8>, i64)>,
    }
    struct RecHost {
        log: Rc<RefCell<Log>>,
    }
    impl GraphicsHost for RecHost {
        fn apply_event(&mut self, _ev: &VmEvent) {}
        fn apply_cg_lint_fast(
            &mut self,
            id: &[u8],
            lint: i64,
            _frame: u64,
            _script: Option<u32>,
            _pc: Option<u32>,
        ) -> bool {
            if !self.log.borrow().fast_enabled {
                return false;
            }
            self.log.borrow_mut().fast.push((id.to_vec(), lint));
            true
        }
        fn apply_domain(
            &mut self,
            _domain: yu_rt::event::Domain,
            name: &str,
            args: &[ArgValue],
            _frame: u64,
            _script: Option<u32>,
            _pc: Option<u32>,
        ) {
            if name != "CG" {
                return;
            }
            let mut id = Vec::new();
            let mut lint = 0i64;
            for a in args {
                match a.slot {
                    0 => {
                        if let Value::Str(b) = &a.value {
                            id = b.clone();
                        }
                    }
                    5 => {
                        if let Value::Int(v) = &a.value {
                            lint = *v;
                        }
                    }
                    _ => {}
                }
            }
            self.log.borrow_mut().generic.push((id, lint));
        }
        fn query(
            &mut self,
            _command: &str,
            _args: &[ArgValue],
        ) -> Result<Value, yu_rt::Diag> {
            Ok(Value::Int(0))
        }
    }

    let make = |plan_ir: bool, fast_enabled: bool| {
        let mut b = ProjectBuilder::new();
        let lc = b
            .sysvars
            .iter()
            .position(|(name, _, _)| *name == "_LC")
            .expect("_LC sysvar") as u16;
        let sys = b.sysvars.len() as u16;
        let arr = VarRef::new(VarSpace::At, sys);
        b.vars = vec![VarSpec {
            kind: 1,
            group: 0,
            script_id: 0,
            var_id: sys,
            value_type: 1,
            dims: vec![3],
            init: Init::Int(0),
        }];
        {
            let cg = b
                .commands
                .iter_mut()
                .find(|(name, _)| *name == "CG")
                .expect("CG fixture command");
            cg.1.push(("LINT", 0, 3));
        }
        let cg_op = b
            .commands
            .iter()
            .position(|(name, _)| *name == "CG")
            .expect("CG opcode") as u8;
        let set_arr = |idx: i8, v: i8| {
            GroupSpec::new(OP_LET)
                .window(
                    0,
                    ex::cat(&[
                        ex::r#ref(0x40, arr.id),
                        ex::i8_(idx),
                        ex::aload(),
                    ]),
                )
                .window(0, ex::i8_(v))
        };
        let id_expr = ex::cat(&[
            ex::s("K"),
            ex::r#ref(0x40, arr.id),
            ex::get(0x40, lc),
            ex::i8_(1),
            ex::op(0x2d),
            ex::aload(),
            ex::op(0x73),
            ex::op(0x2b),
        ]);
        let lint_expr = ex::cat(&[
            ex::get(0x40, lc),
            ex::i8_(100),
            ex::op(0x2b),
        ]);
        b.labels = vec![("SYSTEM_START", 0, 0, 0)];
        b.entry(0, 0);
        b.scripts = vec![vec![
            set_arr(0, 7),
            set_arr(1, 8),
            set_arr(2, 9),
            GroupSpec::new(OP_LOOP).window(0, ex::i8_(3)).jump(5),
            GroupSpec::new(cg_op)
                .window(0, id_expr)
                .window(5, lint_expr),
            GroupSpec::new(OP_LOOPEND),
            GroupSpec::new(OP_END),
        ]];
        let cfg = yu_rt::BootConfig {
            plan_ir,
            record_events: false,
            ..yu_rt::BootConfig::default()
        };
        let mut vm = yu_rt::Vm::boot(Box::new(b.build()), cfg).expect("boot");
        let log = Rc::new(RefCell::new(Log {
            fast_enabled,
            ..Log::default()
        }));
        vm.set_graphics_host(Box::new(RecHost { log: log.clone() }));
        vm.set_command_hit_counters(true);
        let report = vm.tick_at(0, &yu_rt::input::InputTimeline::new());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.main_finished);
        let log = log.borrow();
        (
            log.fast.clone(),
            log.generic.clone(),
            vm.command_hits().to_vec(),
            report.commands_pumped,
        )
    };
    let expected = vec![
        (b"K7".to_vec(), 101),
        (b"K8".to_vec(), 102),
        (b"K9".to_vec(), 103),
    ];
    let ref_run = make(false, true);
    assert_eq!(ref_run.0, Vec::new());
    assert_eq!(ref_run.1, expected);
    let fast = make(true, true);
    assert_eq!(fast.0, expected, "Plan 应走宿主 CG LINT 快入口");
    assert_eq!(fast.1, Vec::new());
    assert_eq!(fast.2, ref_run.2, "CG 命令命中计数须一致");
    assert_eq!(fast.3, ref_run.3, "commands_pumped 须一致");
    let fallback = make(true, false);
    assert_eq!(fallback.0, Vec::new());
    assert_eq!(fallback.1, expected, "宿主拒绝时须回落通用域路径");
    assert_eq!(fallback.2, ref_run.2);
    assert_eq!(fallback.3, ref_run.3);
}
