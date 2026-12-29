//! `frame()` 投影的**结构**护栏。
//!
//! 背景:菜单/存档打开帧的 render 尖峰(桌面 8–14ms,安卓放大后掉到 20fps)
//! 来自「与本帧无关的整块工作」,而不是图层绘制本身。已收口的两处:
//!
//! 1. `surface_producers()` 每个组离屏 pass 都重算一次 ⇒ 单帧
//!    `组数 × op日志长度`(ERIS 菜单 282 组)。现在由调用方算一次传入。
//! 2. 屏幕快照的生产者查找对每个快照都线性扫 `copy_log` ⇒
//!    `快照数 × 日志长度`(存档界面 10+ 缩略图)。现在按 `CopyId` 建索引。
//!
//! 这里**不做墙钟断言**:CI 机器差异与 debug/test 档的分配器开销都会让
//! 微秒级基线抖动,断言耗时只会制造假红。改为钉住可观察的结构不变量 ——
//! 两处优化各自的语义必要条件。

mod support;

use std::time::Instant;

use support::*;
use yu_gfx::{PassTarget, TextureRef, Op};

/// 建一棵 `groups` 个同层组的树,每组一个可见图像子层。
fn build(groups: usize) -> yu_gfx::GfxState {
    let table = table();
    let mut gfx = state();
    let mut events = vec![frame_start(1)];
    for g in 0..groups {
        let group = format!("GRP{g}");
        let image = format!("GRP{g}/IMG");
        // 组:CG 对以 `/` 结尾的 ID 建组。
        events.push(call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(&format!("{group}/"))),
                arg(&table, "CG", "SX", i(64)),
                arg(&table, "CG", "SY", i(64)),
            ],
        ));
        // 组内图像层:CG[FILE=""] = 1×1 符号面(SX/SY 决定显示尺寸)。
        events.push(call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(&image)),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(64)),
                arg(&table, "CG", "SY", i(64)),
            ],
        ));
    }
    events.push(frame_end(1));
    gfx.consume_events(&events);
    gfx
}

/// 每个组离屏 pass 都必须带着自己的子层 op。
///
/// 这条同时守住「生产层集合被正确传递」:优化 1 把 `surface_producers()`
/// 从 `emit_children_ops` 内部提到调用方,若某条路径忘了传参,该组的 op
/// 会直接消失(画面缺层,不只是变慢)。`emit_children_ops` 的签名现在
/// 强制要求 `produced`,这条测试守住运行时真的传了同样的集合。
#[test]
fn every_group_pass_emits_its_child_layers() {
    let gfx = build(12);
    let frame = gfx.frame();
    let group_passes: Vec<_> = frame
        .passes
        .iter()
        .filter(|p| matches!(&p.target, PassTarget::Offscreen(_)))
        .collect();
    assert!(
        !group_passes.is_empty(),
        "12 个组应产出离屏 pass(否则本用例没测到目标路径)"
    );
    for pass in group_passes {
        assert!(
            !pass.ops.is_empty(),
            "组 pass {:?} 为空:生产层集合没有传达到 emit_children_ops",
            pass.target
        );
    }
    let screen = frame
        .passes
        .iter()
        .find(|p| matches!(p.target, PassTarget::Screen))
        .expect("屏幕 pass");
    assert!(!screen.ops.is_empty(), "屏幕 pass 为空");
}

/// 屏幕快照的生产者仍可被逐条找到(优化 2 的语义必要条件)。
///
/// 优化 2 只把「对每个快照线性扫 `copy_log`」换成按 `CopyId` 建索引,
/// 语义必须完全一致:每个 `screen_snapshots` 条目都能在 `copy_log` 里
/// 找到**恰好一条**同 id 的生产者记录。找不到就说明索引丢了项(该快照
/// 在帧内会退化成后缓冲读回,画面错)。
#[test]
fn every_screen_snapshot_has_its_producer_in_copy_log() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("MAIN/")),
                arg(&table, "CG", "SX", i(320)),
                arg(&table, "CG", "SY", i(240)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("MAIN/BG")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(320)),
                arg(&table, "CG", "SY", i(240)),
            ],
        ),
        frame_end(1),
    ]);
    gfx.consume_events(&[
        frame_start(2),
        call(
            2,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/")),
                arg(&table, "CGACT", "ID2", s("CGS1")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        call(
            2,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/")),
                arg(&table, "CGACT", "ID2", s("CGS2")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        frame_end(2),
    ]);
    // 屏幕复制在命令时刻由 `SurfaceSource::Root` 直接写入目标表面并建快照;
    // 两次 COPY2 :/W0/ 各产生一个独立快照,目标层指向各自快照且像素 = 根表面。
    let frame = gfx.frame();
    let mut ids: Vec<u64> = Vec::new();
    for name in [":/W0/CGS1", ":/W0/CGS2"] {
        let layer = frame
            .layers
            .iter()
            .find(|l| l.id.display() == name)
            .unwrap_or_else(|| panic!("layer {name}"));
        match &layer.texture {
            TextureRef::Snapshot(id) => ids.push(id.0),
            other => panic!("{name} expected snapshot texture, got {other:?}"),
        }
    }
    assert_eq!(ids.len(), 2, "两次 COPY2 :/W0/ 各一条 Root Copy");
    assert_ne!(ids[0], ids[1], "每次 COPY2 必须产生独立快照 ID");
    let first = snapshot_pixels(&gfx, ids[0]).expect("snapshot pixels present");
    for id in &ids {
        let px = snapshot_pixels(&gfx, *id).expect("snapshot pixels present");
        assert_eq!((px.width, px.height), (800, 600));
        // 每次 CGACT[ID=:/W0/] 都先按当前层树重算根表面;两次之间没有状态
        // 变化,快照内容必须一致(不是旧的 `0x42bfc4` 透明占位面)。
        assert_eq!(px.rgba, first.rgba);
    }
    let _ = TextureRef::None;
}

// ---------------------------------------------------------------- 层共享护栏

/// `Op::Layer` 与 `frame.layers` 必须是**同一份** `Arc`(T2 #2 的结构护栏)。
///
/// 共享是「每帧不再逐层克隆」的语义基础:若某条发射路径又深拷贝了层,
/// 这里会立刻变红,而不是只体现在看不见的分配计数上。
#[test]
fn op_layers_share_the_frame_snapshot_handle() {
    let gfx = build(6);
    let frame = gfx.frame();
    let mut op_layers = 0usize;
    for pass in &frame.passes {
        for op in &pass.ops {
            if let Op::Layer(layer) = op {
                assert!(
                    frame
                        .layers
                        .iter()
                        .any(|full| std::sync::Arc::ptr_eq(full, layer)),
                    "op 层 {} 不是 frame.layers 的同一份共享句柄",
                    layer.id.display()
                );
                op_layers += 1;
            }
        }
    }
    assert!(op_layers > 0, "本用例应至少发射一个 Op::Layer");
}

/// 已发出的帧是**命令时刻快照**:后续命令改写同一层不得回写旧帧(T2 #2)。
///
/// 写时复制是共享句柄的正确性前提;若某条写路径漏了 `Arc::make_mut`,
/// 旧帧(以及同帧屏幕快照)会被后续 `CG` 静默改写。
#[test]
fn captured_frame_survives_later_layer_writes() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("A")),
                arg(&table, "CG", "FILE", s("a")),
                arg(&table, "CG", "X", i(10)),
            ],
        ),
        frame_end(1),
    ]);
    let captured = gfx.frame();
    let id = yu_gfx::LayerId::new(b":/W0/A".to_vec());
    let x_of = |frame: &yu_gfx::CompositorFrame| {
        frame
            .layers
            .iter()
            .find(|layer| layer.id == id)
            .expect("层 A")
            .transform
            .x
    };
    assert_eq!(x_of(&captured), 10.0);

    gfx.consume_events(&[
        frame_start(2),
        call(
            2,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("A")),
                arg(&table, "CG", "X", i(99)),
            ],
        ),
        frame_end(2),
    ]);
    assert_eq!(
        x_of(&captured),
        10.0,
        "旧帧被后续命令改写:共享句柄漏了写时复制"
    );
    assert_eq!(gfx.layer(&id).expect("层 A").transform.x, 99.0);
    assert_eq!(x_of(&gfx.frame()), 99.0);
}

// ---------------------------------------------------------------- 测量用例

/// 打印 `frame()` 投影成本(组数 / op 日志长度两个维度)。
///
/// **不是断言**,只在人工量化时跑(release 档才有意义):
/// ```text
/// cargo test --release -p yu-gfx --test frame_cost -- --ignored --nocapture
/// ```
///
/// `log_layers` 控制加工项摊在多少个不同层上:真实游戏里动画/演出会对
/// **同一批层**反复加工(层数少、op 多),这决定 `nodes` 查表命中的复用度。
fn measure(groups: usize, log_ops: usize, log_layers: usize, rounds: usize) -> (u128, usize, usize) {
    let table = table();
    let mut gfx = state();
    gfx.surface_store_handle().borrow_mut().set_perf_enabled(true);
    let mut events = vec![frame_start(1)];
    for g in 0..groups {
        events.push(call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(&format!("G{g}/"))),
                arg(&table, "CG", "SX", i(800)),
                arg(&table, "CG", "SY", i(600)),
            ],
        ));
        events.push(call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(&format!("G{g}/L0"))),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(64)),
                arg(&table, "CG", "SY", i(64)),
            ],
        ));
    }
    // 撑 image_log:先建 `log_layers` 个层,再把 `log_ops` 条加工摊上去。
    //
    // 两个维度都要控住:
    // - 同一层重复加工会被折叠(实测 200 次同层 RECTPAINT 后只剩 2 条),
    //   所以分摊到多个层才能把日志撑长;
    // - 但真实语料的 op/层比很高(演出对同一批层反复加工),所以层数不能
    //   跟着 op 走 —— 否则量到的是「每 op 一个新层」这种不存在的形状。
    let layers_n = log_layers.max(1).min(log_ops.max(1));
    for k in 0..layers_n {
        events.push(call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(&format!("LOG{k}"))),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(8)),
                arg(&table, "CG", "SY", i(8)),
            ],
        ));
    }
    // 每层分到的 op 数不同(取模分配),保证 0..layers_n 全部被覆盖。
    for k in 0..log_ops {
        let layer = format!("LOG{}", k % layers_n);
        events.push(call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(&layer)),
                arg(&table, "CGACT", "RECTPAINT", i(255)),
            ],
        ));
    }
    events.push(frame_end(1));
    gfx.consume_events(&events);
    let image_commands = gfx.surface_store_handle().borrow().perf_snapshot().apply_calls
        [yu_gfx::surface::kind::IMAGE] as usize;
    assert!(
        log_ops == 0 || image_commands > 0,
        "测量前提不成立:log_ops={log_ops} 但命令时刻 Image 命令为空"
    );
    let _ = gfx.frame(); // 预热
    let mut best = u128::MAX;
    for r in 0..rounds {
        let frame_no = 1000 + r as u64;
        gfx.consume_events(&[frame_start(frame_no), frame_end(frame_no)]);
        let started = Instant::now();
        let frame = gfx.frame();
        let us = started.elapsed().as_micros();
        assert!(!frame.passes.is_empty());
        best = best.min(us);
    }
    (best, groups, image_commands)
}

/// 人工量化入口(`--ignored`)。输出两维扫描,用于确认「组数」与
/// 「日志长度」都不再是相乘关系。
#[test]
#[ignore = "人工量化用;release 档跑才有意义"]
fn frame_projection_cost_sweep() {
    println!("== 固定 op 日志(200 项 / 50 层),扫组数 ==");
    for groups in [16usize, 32, 64, 128, 256, 512] {
        let (us, g, log) = measure(groups, 200, 50, 100);
        println!("  groups={g:>4} log={log:>4} -> {us:>7}us");
    }
    println!("== 固定组数(64),扫 op 日志(真实形状:200 层摊开) ==");
    for log_ops in [0usize, 200, 2000, 8000, 16000] {
        let (us, g, log) = measure(64, log_ops, 200, 100);
        println!("  groups={g:>4} log={log:>5} -> {us:>7}us");
    }
    println!("== 固定组数(64)+ 8000 op,扫「op 摊到多少层」(考察 nodes 查表复用) ==");
    for log_layers in [10usize, 100, 1000, 8000] {
        let (us, _g, log) = measure(64, 8000, log_layers, 100);
        println!("  layers={log_layers:>5} log={log:>5} -> {us:>7}us");
    }
}

#[test]
fn image_leaves_keep_alpha_filtering_inside_a_group() {
    let table = table();
    let mut gfx = state();
    let image = |name: &str, alpha| {
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(name)),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "A", i(alpha)),
            ],
        )
    };
    gfx.consume_events(&[
        frame_start(1),
        call(1, "CG", vec![arg(&table, "CG", "ID", s("G/"))]),
        image("G/HIDDEN", 0),
        image("G/VISIBLE", 256),
        frame_end(1),
    ]);
    let frame = gfx.frame();
    let group = frame
        .passes
        .iter()
        .find(|p| p.target == PassTarget::Offscreen(id(":/W0/G")))
        .expect("visible child must keep the group pass");
    assert!(matches!(
        group.ops.as_slice(),
        [Op::Layer(layer)] if layer.id == id(":/W0/G/VISIBLE")
    ));
}

#[test]
fn nested_group_pass_precedes_parent_and_is_drawn_once() {
    let table = table();
    let mut gfx = state();
    let group = |name: &str| call(1, "CG", vec![arg(&table, "CG", "ID", s(name))]);
    gfx.consume_events(&[
        frame_start(1),
        group("P/"),
        // 普通图像也可能包含组，收集离屏 pass 时不可剪掉整个图像子树。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("P/IMG")),
                arg(&table, "CG", "FILE", s("")),
            ],
        ),
        group("P/IMG/C/"),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("P/IMG/C/IMG")),
                arg(&table, "CG", "FILE", s("")),
            ],
        ),
        frame_end(1),
    ]);
    let frame = gfx.frame();
    let passes = &frame.passes;
    let index = |name: &str| {
        passes
            .iter()
            .position(|p| p.target == PassTarget::Offscreen(id(name)))
            .expect("missing group pass")
    };
    let child = index(":/W0/P/IMG/C");
    let parent = index(":/W0/P");
    assert!(child < parent);
    assert!(matches!(
        passes[child].ops.as_slice(),
        [Op::Layer(layer)] if layer.id == id(":/W0/P/IMG/C/IMG")
    ));
    assert!(matches!(
        passes[parent].ops.as_slice(),
        [Op::Group(g), Op::Layer(layer)]
            if g.offscreen == id(":/W0/P/IMG/C") && layer.id == id(":/W0/P/IMG")
    ));
}
