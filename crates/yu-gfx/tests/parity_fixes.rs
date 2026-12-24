//! 会话 F 的确认项回归:A1/A2/A3/A6/A7/C4/E1/E3/E7。
//!
//! 每条测试对应 `docs/gfx-verification-ledger.md` 的 Confirmed 行。

mod support;

use support::*;
use yu_gfx::{
    imagefilters, imageop, json, BlendMode, ImageAction, LayerKind, LayerStatus, OpStatus,
    PassTarget, Texture, TextureRef, Transition, Op,
};

fn layer<'a>(f: &'a yu_gfx::CompositorFrame, id: &str) -> &'a yu_gfx::Layer {
    f.layers
        .iter()
        .find(|l| l.id.display() == id)
        .unwrap_or_else(|| panic!("layer {id} missing"))
}

fn screen(f: &yu_gfx::CompositorFrame) -> &yu_gfx::Pass {
    f.passes
        .iter()
        .find(|p| matches!(p.target, PassTarget::Screen))
        .expect("screen pass")
}

#[test]
fn empty_tid_clears_pairing_instead_of_w0() {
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
                arg(&table, "CG", "T", i(128)),
                arg(&table, "CG", "TA", i(256)),
                arg(&table, "CG", "TID", s("B")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("B")),
                arg(&table, "CG", "FILE", s("b")),
            ],
        ),
        // 脚本的“结束过渡/初始化”写法:Button/es_Button.yst:4526。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("A")),
                arg(&table, "CG", "TID", s("")),
                arg(&table, "CG", "T", i(256)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert!(
        !ops_all.iter()
            .any(|o| matches!(o, ProjOp::Transition(_))),
        "TID=\"\" must not become :/W0 transition"
    );
    let a = layer(&f, ":/W0/A");
    assert_eq!(a.transition.as_ref().and_then(|t| t.tid.clone()), None);
    assert!(ops_all.iter()
        .any(|o| matches!(o, ProjOp::Layer(l) if l.id.display() == ":/W0/A")));
}

/// `CG[FILE=""]` 的 1×1 空壳(没有显式 `SX/SY`)被 `COPY2` 整幅复制时,
/// 快照显示尺寸必须是 1×1,不是“无尺寸”。
#[test]
fn copy2_from_fileless_solid_layer_reports_1x1_snapshot() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("MASK")),
                arg(&table, "CG", "FILE", s("")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/MASK")),
                arg(&table, "CGACT", "ID2", s("SNAP")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert!(matches!(
        layer(&f, ":/W0/SNAP").texture,
        TextureRef::Snapshot(_)
    ));
    let q = |flag: &str| {
        gfx.query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s(":/W0/SNAP")),
                arg(&table, "CGINFO", flag, i(1)),
            ],
        )
        .expect("CGINFO 尺寸查询")
    };
    assert_eq!(q("SX"), yu_rt::value::Value::Int(1));
    assert_eq!(q("SY"), yu_rt::value::Value::Int(1));
}

#[test]
fn in_place_filter_with_id2_writes_target() {
    let table = table();
    let mut gfx = state();
    let a_px = vec![
        10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
    ];
    seed_asset(&gfx, b"a", 2, 2, a_px.clone());
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("A")),
                arg(&table, "CG", "FILE", s("a")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("B")),
                arg(&table, "CG", "FILE", s("")),
            ],
        ),
    ]);
    let a_before = surface_version(&gfx, ":/W0/A").expect("A surface");
    let b_before = surface_version(&gfx, ":/W0/B").expect("B surface");
    gfx.consume_events(&[
        // 原地滤镜的通用 ID2 形态:读 A 的像素、加工后写 B。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("A")),
                arg(&table, "CGACT", "ID2", s("B")),
                arg(&table, "CGACT", "ROTATION", i(1)),
                arg(&table, "CGACT", "SET", i(90)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    assert!(matches!(layer(&f, ":/W0/B").status, LayerStatus::Executable));
    assert_eq!(surface_size(&gfx, ":/W0/B"), Some((2, 2)));
    let b_px = layer_pixels(&gfx, ":/W0/B").expect("B pixels");
    assert_ne!(b_px.rgba, a_px, "ROTATION 应把 A 的像素加工后写入 B");
    assert!(
        surface_version(&gfx, ":/W0/B").expect("B after") > b_before,
        "ID2 目标 B 表面被改写"
    );
    assert_eq!(
        surface_version(&gfx, ":/W0/A"),
        Some(a_before),
        "源 A 表面不被改写"
    );
    assert_eq!(layer_pixels(&gfx, ":/W0/A").expect("A pixels").rgba, a_px);
}

#[test]
fn resize_updates_layer_rect_for_cginfo() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BUF")),
                arg(&table, "CG", "FILE", s("")),
            ],
        ),
        // 0.486 `es.SP.RESIZE`:空目标从 1×1 按四条边扩到旧立绘尺寸。
        // 官方 `FUN_0043c971` 同时改写 `+0x78/+0x7c`。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/BUF")),
                arg(&table, "CGACT", "RESIZE", i(1)),
                arg(&table, "CGACT", "X", i(0)),
                arg(&table, "CGACT", "Y", i(0)),
                arg(&table, "CGACT", "X2", i(1138)),
                arg(&table, "CGACT", "Y2", i(719)),
            ],
        ),
        // 第二条 RESIZE 以**第一条改后的矩形**为基数(es.SP.RESIZE 逐边
        // 调用),再缩 100 像素宽。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/BUF")),
                arg(&table, "CGACT", "RESIZE", i(1)),
                arg(&table, "CGACT", "X2", i(-100)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    assert_eq!(
        layer(&f, ":/W0/BUF").kind,
        LayerKind::Image {
            size: Some(yu_gfx::SizeU32 {
                width: 1039,
                height: 720
            })
        }
    );
    // 两条 RESIZE 按序在命令时刻作用于表面存储:第一条扩到 1139×720,
    // 第二条以执行前表面尺寸再缩 100 宽;表面实际尺寸同步为 1039×720。
    assert_eq!(surface_size(&gfx, ":/W0/BUF"), Some((1039, 720)));
    assert_eq!(
        layer_pixels(&gfx, ":/W0/BUF").expect("BUF surface").width,
        1039
    );
    let q = |flag: &str| {
        gfx.query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s(":/W0/BUF")),
                arg(&table, "CGINFO", flag, i(1)),
            ],
        )
        .expect("CGINFO 尺寸查询")
    };
    assert_eq!(q("SX"), yu_rt::value::Value::Int(1039));
    assert_eq!(q("SY"), yu_rt::value::Value::Int(720));
}

/// 5xx 立绘淡入收尾:源层 `RESIZE` 加边后 `COPY2`,复制目标的显示矩形
/// (官方 `FUN_0042f809` 把目标 `+0x78/+0x7c` 写成源层当前矩形)必须是
/// 加边后的尺寸,而不是源纹理上一份快照的旧尺寸。
///
/// 0.554 `es_Sprite`/`es.CGACT_SIZE`(`<v555-1>` 归位帧立绘被竖切):
/// `SPLBUFa601` 750×1747 → `RESIZE` 上边+150/左边+336 → 1086×1897 →
/// `COPY2 → SPLBUF601` → `CGINFO[SX](SPLBUF601)` 必须读回 1086;若仍按
/// 旧快照记 750,脚本按 `750-80-1=669` 裁切可见宽,立绘右侧 336px 消失。
#[test]
fn copy2_from_resized_snapshot_layer_records_resized_rect() {
    let table = table();
    let mut gfx = state();
    gfx.set_asset_size(
        b"cg/sprite",
        yu_gfx::SizeU32 {
            width: 750,
            height: 1747,
        },
    );
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("CACHE")),
                arg(&table, "CG", "FILE", s("cg/sprite")),
            ],
        ),
        // cache → a:COPY2 目标矩形 = 资产 750×1747(display_rect)。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/CACHE")),
                arg(&table, "CGACT", "ID2", s(":/W0/a")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        // RESIZE 加边改写层矩形(并清掉 COPY 矩形):750×1747 → 1086×1897。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/a")),
                arg(&table, "CGACT", "RESIZE", i(1)),
                arg(&table, "CGACT", "Y", i(150)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/a")),
                arg(&table, "CGACT", "RESIZE", i(1)),
                arg(&table, "CGACT", "X", i(336)),
            ],
        ),
        // a → b 全幅 COPY2:目标矩形应为 a 当前矩形 1086×1897。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/a")),
                arg(&table, "CGACT", "ID2", s(":/W0/b")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let q = |id: &str, flag: &str| {
        gfx.query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s(id)),
                arg(&table, "CGINFO", flag, i(1)),
            ],
        )
        .expect("CGINFO 尺寸查询")
    };
    assert_eq!(q(":/W0/a", "SX"), yu_rt::value::Value::Int(1086));
    assert_eq!(q(":/W0/a", "SY"), yu_rt::value::Value::Int(1897));
    assert_eq!(q(":/W0/b", "SX"), yu_rt::value::Value::Int(1086));
    assert_eq!(q(":/W0/b", "SY"), yu_rt::value::Value::Int(1897));
}

#[test]
fn empty_file_on_existing_layer_resets_rect_to_1x1() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BUF")),
                arg(&table, "CG", "FILE", s("cg/old")),
                arg(&table, "CG", "SX", i(800)),
                arg(&table, "CG", "SY", i(600)),
            ],
        ),
        // 官方 `FUN_0042b144`:空串 → `FUN_0040c5f4` 无条件写
        // `+0x78/+0x7c = 1`,已存在层也不保留旧矩形。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BUF")),
                arg(&table, "CG", "FILE", s("")),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert_eq!(
        layer(&f, ":/W0/BUF").kind,
        LayerKind::Image {
            size: Some(yu_gfx::SizeU32 {
                width: 1,
                height: 1
            })
        }
    );
    let q = |flag: &str| {
        gfx.query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s(":/W0/BUF")),
                arg(&table, "CGINFO", flag, i(1)),
            ],
        )
        .expect("CGINFO 尺寸查询")
    };
    assert_eq!(q("SX"), yu_rt::value::Value::Int(1));
    assert_eq!(q("SY"), yu_rt::value::Value::Int(1));
}

/// 任务 03 §3.4:资产换图时 `Image.size` 必须切到**新资产**尺寸,
/// 不能保留旧图矩形。资产头已注入的顺序。
#[test]
fn cg_file_asset_replacement_updates_size() {
    let table = table();
    let mut gfx = state();
    gfx.set_asset_size(
        b"cg/old",
        yu_gfx::SizeU32 {
            width: 800,
            height: 600,
        },
    );
    gfx.set_asset_size(
        b"cg/new",
        yu_gfx::SizeU32 {
            width: 320,
            height: 200,
        },
    );
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BUF")),
                arg(&table, "CG", "FILE", s("cg/old")),
                arg(&table, "CG", "SX", i(800)),
                arg(&table, "CG", "SY", i(600)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BUF")),
                arg(&table, "CG", "FILE", s("cg/new")),
            ],
        ),
        frame_end(1),
    ]);
    let q = |flag: &str| {
        gfx.query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s(":/W0/BUF")),
                arg(&table, "CGINFO", flag, i(1)),
            ],
        )
        .expect("CGINFO 尺寸查询")
    };
    assert_eq!(q("SX"), yu_rt::value::Value::Int(320));
    assert_eq!(q("SY"), yu_rt::value::Value::Int(200));
}

/// 任务 03 §3.4:资产头**未注入**时,换图后的 `CGINFO[SX]` 必须返回
/// `gfx.info.asset_size` 等待回填,不得静默返回旧图 800×600;
/// `note_asset_size` 到达后返回新图尺寸。
#[test]
fn cg_file_asset_replacement_before_header_injection_is_not_old_size() {
    let table = table();
    let mut gfx = state();
    gfx.set_asset_size(
        b"cg/old",
        yu_gfx::SizeU32 {
            width: 800,
            height: 600,
        },
    );
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BUF")),
                arg(&table, "CG", "FILE", s("cg/old")),
                arg(&table, "CG", "SX", i(800)),
                arg(&table, "CG", "SY", i(600)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BUF")),
                arg(&table, "CG", "FILE", s("cg/new")),
            ],
        ),
        frame_end(1),
    ]);
    let ask = |gfx: &yu_gfx::GfxState, flag: &str| {
        gfx.query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s(":/W0/BUF")),
                arg(&table, "CGINFO", flag, i(1)),
            ],
        )
    };
    let err = ask(&gfx, "SX").expect_err("资产头未注入时必须等待回填");
    assert_eq!(err.code, "gfx.info.asset_size");
    gfx.set_asset_size(
        b"cg/new",
        yu_gfx::SizeU32 {
            width: 320,
            height: 200,
        },
    );
    assert_eq!(ask(&gfx, "SX").expect("SX"), yu_rt::value::Value::Int(320));
    assert_eq!(ask(&gfx, "SY").expect("SY"), yu_rt::value::Value::Int(200));
}

#[test]
fn solid_black_with_sx_sy_draws_at_that_size() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("CGS1")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(800)),
                arg(&table, "CG", "SY", i(600)),
                arg(&table, "CG", "E", i(1)),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let l = layer(&f, ":/W0/CGS1");
    assert_eq!(
        l.kind,
        LayerKind::Image {
            size: Some(yu_gfx::SizeU32 {
                width: 800,
                height: 600
            })
        }
    );
    assert!(matches!(l.status, LayerStatus::Executable));
    assert!(ops_all.iter().any(
        |o| matches!(o, ProjOp::Layer(x) if x.id.display() == ":/W0/CGS1")
            && o.status() == OpStatus::Executable
    ));
    let js = json::to_json(&f);
    assert!(js.contains("\"kind\":{\"kind\":\"image\",\"size\":{\"width\":800,\"height\":600}}"));
}

#[test]
fn asset_with_sx_sy_draws_at_layer_rect() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("PIC")),
                arg(&table, "CG", "FILE", s("pic")),
                arg(&table, "CG", "SX", i(100)),
                arg(&table, "CG", "SY", i(50)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let l = layer(&f, ":/W0/PIC");
    // 官方 `+0x78/+0x7c` 是绘制目标矩形,纹理由绘制体按矩形缩放;
    // 不再因“资源图 + 显式尺寸”把整层标不可执行(DIV-GFX-022)。
    assert!(matches!(l.status, LayerStatus::Executable));
    assert_eq!(
        l.image_size(),
        Some(yu_gfx::SizeU32 {
            width: 100,
            height: 50
        })
    );
    assert!(ops_all.iter()
        .any(|o| matches!(o, ProjOp::Layer(x) if x.id.display() == ":/W0/PIC")));
    assert!(!f
        .diagnostics
        .iter()
        .any(|d| d.code == "gfx.image.size.unsupported"));
}

#[test]
fn cgact_size_keeps_sx_sy_and_resize_trim_are_recognized() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BG")),
                arg(&table, "CG", "FILE", s("bg")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("BG")),
                arg(&table, "CGACT", "SIZE", i(1)),
                arg(&table, "CGACT", "SX", i(315)),
                arg(&table, "CGACT", "SY", i(190)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    assert_eq!(
        surface_size(&gfx, ":/W0/BG"),
        Some((315, 190)),
        "SIZE 的 SX/SY(含浮点回退)必须作用于表面"
    );
    assert!(matches!(layer(&f, ":/W0/BG").status, LayerStatus::Executable));
    let v1 = surface_version(&gfx, ":/W0/BG").expect("BG after SIZE");

    gfx.consume_events(&[
        frame_start(2),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("BG")),
                arg(&table, "CGACT", "RESIZE", i(1)),
                arg(&table, "CGACT", "X", i(10)),
                arg(&table, "CGACT", "Y", i(20)),
                arg(&table, "CGACT", "X2", i(-30)),
                arg(&table, "CGACT", "Y2", i(-40)),
            ],
        ),
        frame_end(2),
    ]);
    // RESIZE 四边扩缩:315+10-30=295,190+20-40=170。
    assert_eq!(surface_size(&gfx, ":/W0/BG"), Some((295, 170)));
    let v2 = surface_version(&gfx, ":/W0/BG").expect("BG after RESIZE");
    assert!(v2 > v1);

    gfx.consume_events(&[
        frame_start(3),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("BG")),
                arg(&table, "CGACT", "TRIM", i(1)),
                arg(&table, "CGACT", "SET", i(15)),
            ],
        ),
        frame_end(3),
    ]);
    let v3 = surface_version(&gfx, ":/W0/BG").expect("BG after TRIM");
    assert!(v3 > v2, "TRIM 命令时刻写入表面");
    assert_eq!(surface_size(&gfx, ":/W0/BG"), Some((295, 170)));
    assert!(!gfx
        .diagnostics()
        .iter()
        .any(|d| d.code == "gfx.imageop.unsupported"));
}

/// 任务 02 取证:0.495 `FUN_0043c539` 的调用点 0x42e500..0x42e52e。
///
/// `SET` 缺失时值槽初始化为 0(0x42c998..0x42c9b6);TRIM=1 单独出现
/// 是掩码 0(四边都不裁、原地 no-op),**不是** `gfx.imageop.set.missing`。
/// <game-b> `macro.yst` s27 pc5803 正是这种用法。
#[test]
fn trim_without_set_is_executable_with_zero_mask() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BG")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(10)),
                arg(&table, "CG", "SY", i(10)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("BG")),
                arg(&table, "CGACT", "TRIM", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    // 缺失 SET 视为 0:TRIM 原地 no-op,但命令时刻仍写入表面(版本推进),
    // 不报 set.missing/unsupported。
    assert_eq!(surface_size(&gfx, ":/W0/BG"), Some((10, 10)));
    assert!(matches!(layer(&f, ":/W0/BG").status, LayerStatus::Executable));
    assert!(
        !gfx.diagnostics()
            .iter()
            .any(|d| d.code == "gfx.imageop.unsupported" || d.detail.contains("set.missing")),
        "缺失 SET 应按 0 处理而非未实现:{:?}",
        gfx.diagnostics()
    );
    // 透明面 mask=0 不裁边,像素/尺寸保持不变。
    assert_eq!(
        layer_pixels(&gfx, ":/W0/BG").expect("BG surface").width,
        10
    );
}

/// 0.495 `FUN_0043c539` 调用点 0x42e50b:`cmp eax,0xf; ja` ——
/// `SET` 只允许 0..=15,越界走错误上报(0x42f12d)并返回 -1。
#[test]
fn trim_set_above_15_is_not_executable() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BG")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(10)),
                arg(&table, "CG", "SY", i(10)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("BG")),
                arg(&table, "CGACT", "TRIM", i(1)),
                arg(&table, "CGACT", "SET", i(16)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    assert_eq!(
        layer(&f, ":/W0/BG").status,
        LayerStatus::Executable
    );
    // SET > 0xF 未执行:表面保持不变,并留 imageop.unsupported 诊断。
    assert_eq!(surface_size(&gfx, ":/W0/BG"), Some((10, 10)));
    let reasons: Vec<String> = gfx
        .diagnostics()
        .into_iter()
        .filter(|d| d.code == "gfx.imageop.unsupported")
        .map(|d| d.detail)
        .collect();
    assert!(
        reasons.iter().any(|d| d.contains("gfx.imageop.set.range")),
        "SET > 0xF 官方报错返回 -1,不得执行: {reasons:?}"
    );
}

#[test]
fn font_no_is_recorded_and_bno_selects_style_slot() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(1, "FONT", vec![arg(&table, "FONT", "NO", i(3))]),
        // `BNO=1` = 切到第 2 套样式(REA `FUN_004039d0` 写 `[0x5d1684]`),
        // 不是字体序号 ⇒ `NO` 保持不变。
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "BNO", i(1)),
                arg(&table, "FONT", "COLOR", i(0x00_1234_56)),
            ],
        ),
        yu_rt::VmEvent::Text {
            frame: 1,
            id: b"MSG".to_vec(),
            bytes: b"abc".to_vec(),
        },
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    // 文本按**当前槽**(槽 1)的样式绘制:槽 0 的 `NO=3` 不生效。
    assert_eq!(f.text[0].style.font_no, None);
    assert_eq!(f.text[0].style.color, 0x00_1234_56, "槽 1 的 COLOR");
    let js = json::to_json(&f);
    // BNO 不是样式字段,JSON 不再输出 `font_bno`。
    assert!(!js.contains("font_bno"));

    // 切回槽 0:槽 0 的 NO 与默认 COLOR 都还在,槽 1 的改动不外溢。
    gfx.consume_events(&[
        frame_start(2),
        call(2, "FONT", vec![arg(&table, "FONT", "BNO", i(0))]),
        yu_rt::VmEvent::Text {
            frame: 2,
            id: b"MSG".to_vec(),
            bytes: b"abc".to_vec(),
        },
        frame_end(2),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert_eq!(
        f.text[0].style.color, 0x00FF_FFFF,
        "槽 0 未被槽 1 的写入污染"
    );
    assert_eq!(f.text[0].style.font_no, Some(3), "槽 0 的 NO 仍在");
    let js = json::to_json(&f);
    assert!(js.contains("\"font_no\":3"));
    assert!(
        !gfx.diagnostics().iter().any(|d| d.detail.contains("BNO")),
        "BNO 归类后不得再挂未实现:{:?}",
        gfx.diagnostics()
    );
}

#[test]
fn mode_update_keeps_layer_executable() {
    // REA 0.495 `FUN_00414ba4`:MODE 分派链只比 1/2/3/5/6/7/9,
    // 4/8/10..18 没有 case(手册名仅文档)⇒ 归约到通常路径,层照常绘制。
    // 所以 MODE=4 也是可执行的;层保留原始 MODE(4),渲染期才归约。
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                arg(&table, "CG", "FILE", s("l")),
                arg(&table, "CG", "MODE", i(4)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert!(matches!(
        layer(&f, ":/W0/L").status,
        LayerStatus::Executable
    ));
    assert_eq!(
        layer(&f, ":/W0/L").blend,
        BlendMode::Divide,
        "层保留原始 MODE(4)"
    );
    assert_eq!(
        layer(&f, ":/W0/L").blend.engine_effective(),
        BlendMode::Normal,
        "官方无 case ⇒ 渲染期归约为通常"
    );

    gfx.consume_events(&[
        frame_start(2),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                arg(&table, "CG", "MODE", i(0)),
            ],
        ),
        frame_end(2),
    ]);
    assert!(matches!(
        layer(&gfx.frame(), ":/W0/L").status,
        LayerStatus::Executable
    ));
    assert_eq!(layer(&gfx.frame(), ":/W0/L").blend, BlendMode::Normal);
}

#[test]
fn persistent_unsupported_attributes_keep_layer_unimplemented() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                arg(&table, "CG", "FILE", s("l")),
                // 手册 MODE 域 0..18;19 超出声明域 ⇒ 无状态可照,持久不可执行。
                // (MODE 3 走已取证固定管线;MID 自 2026-11-05 起不再毒化整层。)
                arg(&table, "CG", "MODE", i(19)),
            ],
        ),
        frame_end(1),
    ]);
    // 只做一次无参数更新,不得把持久 MODE 的不可执行状态洗掉。
    gfx.consume_events(&[
        frame_start(2),
        call(2, "CG", vec![arg(&table, "CG", "ID", s("L"))]),
        frame_end(2),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert!(matches!(
        layer(&f, ":/W0/L").status,
        LayerStatus::Unimplemented(_)
    ));
}

/// `MID` 外部掩码的合成本身未取证,但不得因此让整层消失:
/// 基图按普通层绘制,`Layer.mask` 保留在帧 JSON,诊断是 recoverable。
#[test]
fn mid_keeps_layer_drawable_and_retains_mask() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                arg(&table, "CG", "FILE", s("l")),
                arg(&table, "CG", "MID", s("mask")),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let l = layer(&f, ":/W0/L");
    assert!(matches!(l.status, LayerStatus::Executable));
    assert_eq!(
        l.mask.as_ref().map(|m| m.display()),
        Some(":/W0/mask".into())
    );
    let screen = f
        .passes
        .iter()
        .find(|p| matches!(&p.target, yu_gfx::PassTarget::Screen))
        .expect("screen pass");
    assert!(
        screen
            .ops
            .iter()
            .any(|op| matches!(op, Op::Layer(layer) if layer.id.display() == ":/W0/L")),
        "MID 层必须以普通 Op::Layer 进入屏幕列表,实际 {:?}",
        screen.ops
    );
    assert!(
        f.diagnostics
            .iter()
            .any(|d| d.code == "gfx.mask.unsupported" && d.severity == "Recoverable"),
        "掩码未取证必须显式诊断,实际 {:?}",
        f.diagnostics
    );
}

#[test]
fn file_replacement_clears_old_copy_status() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SRC")),
                arg(&table, "CG", "FILE", s("src")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    assert!(matches!(
        layer(&gfx.frame(), ":/W0/DST").status,
        LayerStatus::Executable
    ));
    assert!(matches!(
        layer(&gfx.frame(), ":/W0/DST").texture,
        TextureRef::Snapshot(_)
    ));
    gfx.consume_events(&[
        frame_start(2),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("DST")),
                arg(&table, "CG", "FILE", s("fresh")),
            ],
        ),
        frame_end(2),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let dst = layer(&f, ":/W0/DST");
    assert_eq!(dst.texture, TextureRef::Asset(b"fresh".to_vec()));
    assert!(matches!(dst.status, LayerStatus::Executable));
}

#[test]
fn window_cgid_selects_main_layer_set_and_e_zero_hides_screen() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(":/W1/")),
                arg(&table, "CG", "SX", i(320)),
                arg(&table, "CG", "SY", i(240)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(":/W1/X")),
                arg(&table, "CG", "FILE", s("x")),
            ],
        ),
        window_call(
            1,
            "WINDOW",
            vec![
                arg(&table, "WINDOW", "NO", i(0)),
                arg(&table, "WINDOW", "CGID", s(":/W1/")),
                arg(&table, "WINDOW", "X", i(11)),
                arg(&table, "WINDOW", "Y", i(22)),
                arg(&table, "WINDOW", "SX", i(640)),
                arg(&table, "WINDOW", "SY", i(480)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let win = &f.windows[0];
    assert_eq!(win.layer_set.as_ref().unwrap().display(), ":/W1");
    assert_eq!((win.x, win.y), (11, 22));
    assert_eq!(win.size.unwrap().width, 640);
    // 主组直绘(DIV-GFX-008/041):CGID 指定的主组不再包成 Group op,
    // 它的子层直接进屏幕 pass。
    assert!(
        screen(&f).ops.iter().all(|op| !matches!(op, Op::Group(_))),
        "main layer set must be drawn directly"
    );
    assert!(
        screen(&f)
            .ops
            .iter()
            .any(|op| matches!(op, Op::Layer(l) if l.id.display() == ":/W1/X")),
        "CGID 指定的组子层必须在屏幕 pass 里"
    );

    gfx.consume_events(&[
        frame_start(2),
        window_call(
            2,
            "WINDOW",
            vec![
                arg(&table, "WINDOW", "NO", i(0)),
                arg(&table, "WINDOW", "E", i(0)),
            ],
        ),
        frame_end(2),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert!(screen(&f).ops.is_empty(), "E=0 hides main window content");
}

#[test]
fn image_children_are_drawn_before_the_parent() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("PARENT")),
                arg(&table, "CG", "FILE", s("p")),
                arg(&table, "CG", "Z", i(5)),
            ],
        ),
        // 引擎遍历对任意节点先递归子层(FUN_00413dc8 0x413e1a),图像层
        // 下的子层同样先画。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("PARENT/CHILD")),
                arg(&table, "CG", "FILE", s("c")),
                arg(&table, "CG", "Z", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    // 主组直绘:W0 的子层在屏幕 pass 里(不再有 W0 离屏 pass)。
    let w0 = f
        .passes
        .iter()
        .find(|p| matches!(p.target, PassTarget::Screen))
        .expect("screen pass");
    let pos = |name: &str| {
        w0.ops
            .iter()
            .position(|o| matches!(o, Op::Layer(l) if l.id.display() == name))
            .unwrap_or_else(|| panic!("{name} not drawn"))
    };
    assert!(
        pos(":/W0/PARENT/CHILD") < pos(":/W0/PARENT"),
        "children must be drawn before their parent image"
    );
}

#[test]
fn hidden_image_parent_still_draws_visible_children() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("P")),
                arg(&table, "CG", "FILE", s("p")),
                arg(&table, "CG", "E", i(0)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("P/C")),
                arg(&table, "CG", "FILE", s("c")),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let ops: Vec<&ProjOp> = ops_all.iter().collect();
    assert!(ops
        .iter()
        .any(|o| matches!(o, ProjOp::Layer(l) if l.id.display() == ":/W0/P/C")));
    assert!(!ops
        .iter()
        .any(|o| matches!(o, ProjOp::Layer(l) if l.id.display() == ":/W0/P")));
}

#[test]
fn deep_path_and_deep_group_nesting_do_not_recurse() {
    let table = table();
    let mut gfx = state();
    // 600 级路径 + 嵌套组:旧实现会在 ensure_parents / 组遍历递归爆栈。
    let mut id = String::new();
    for _ in 0..600 {
        id.push_str("g/");
    }
    id.push_str("leaf");
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(&id)),
                arg(&table, "CG", "FILE", s("leaf")),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert!(f.layers.iter().any(|l| l.id.display().ends_with("/leaf")));
    assert!(f
        .passes
        .iter()
        .any(|p| matches!(p.target, PassTarget::Screen)));
}

#[test]
fn diagnostics_are_per_frame_and_count_duplicates() {
    let mut gfx = state();
    let bad = || call(1, "NOT_A_COMMAND", vec![]);
    gfx.consume_events(&[frame_start(1), bad(), bad(), bad(), frame_end(1)]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let d = f
        .diagnostics
        .iter()
        .find(|d| d.code == "gfx.command.unknown")
        .expect("unknown-command diag");
    assert_eq!(d.count, 3);

    gfx.consume_events(&[frame_start(2), frame_end(2)]);
    assert!(
        gfx.frame().diagnostics.is_empty(),
        "diagnostics are per-frame"
    );
}

#[test]
fn missing_required_graphics_command_fails_validation() {
    assert!(table().validate().is_ok());
    for missing in ["CG", "CGACT", "CGEND"] {
        let t = table_without(missing);
        let err = t.validate().expect_err("must fail fast");
        assert_eq!(err.code, "gfx.table.missing");
        assert!(err.detail.contains(missing));
    }
}

#[test]
fn transition_defaults_to_t_256() {
    let t = Transition::default();
    assert_eq!(t.t, 256);
    assert_eq!(t.ta, 0);
    assert!(t.tid.is_none());
}

/// `es_Sprite.yst` 的中画质分支(`quo != 0`)只发 `FX/FY/FX2/FY2/FSX/FSY`
/// 百分位定点键,没有整数 `X/SX` 键:
///
/// ```text
/// CGACT[ID=$src ID2=$dst SIZE2=1 FX=@X1*100+@FLX FY=... FX2=... FY2=...
///        FSX=@SIZE_X*100 FSY=@SIZE_Y*100]
/// ```
///
/// 脚本注释原文:「表示位��� @LEFT_X,@LEFT_Y の小数点値を掃い、それを
/// CGACT[SIZE2=1 ～] に伝える」⇒ ÷100 回退。若不回退,整条 SIZE2 被判定
/// 「尺寸缺失」(`gfx.imageop.size.missing`)⇒ 目标层标 Unimplemented ⇒
/// 立绘/CG 永久不上屏。
#[test]
fn cgact_size_accepts_fixed_point_fx_fsx_keys() {
    let table = table();
    let mut gfx = state();
    seed_asset(&gfx, b"spl", 500, 400, vec![10, 20, 30, 255].repeat(500 * 400));
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SPLBUF")),
                arg(&table, "CG", "FILE", s("spl")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SPL")),
                arg(&table, "CG", "FILE", s("")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SPLBUF")),
                arg(&table, "CGACT", "ID2", s("SPL")),
                arg(&table, "CGACT", "SIZE2", i(1)),
                arg(&table, "CGACT", "FX", f(1234.0)),
                arg(&table, "CGACT", "FY", f(5678.0)),
                arg(&table, "CGACT", "FX2", f(1234.0 + 39900.0)),
                arg(&table, "CGACT", "FY2", f(5678.0 + 29900.0)),
                arg(&table, "CGACT", "FSX", f(39900.0)),
                arg(&table, "CGACT", "FSY", f(29900.0)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    // 固定点键回退:FSX/FSY ÷100 = 399×299;FX/FY/FX2/FY2 ÷100 保留亚像素
    // 作为源区域,输出表面尺寸与像素按 SIZE2 命令时刻生成。
    assert_eq!(surface_size(&gfx, ":/W0/SPL"), Some((399, 299)));
    let px = layer_pixels(&gfx, ":/W0/SPL").expect("SPL surface");
    assert_eq!((px.width, px.height), (399, 299));
    assert_eq!(&px.rgba[..4], &[10, 20, 30, 255]);
    assert!(matches!(layer(&f, ":/W0/SPL").status, LayerStatus::Executable));
    assert!(!gfx
        .diagnostics()
        .iter()
        .any(|d| d.code == "gfx.imageop.unsupported"));
}

/// `SIZE4` 在语料里与 `SIZE2` 同形(同为 `SX/SY` + 可选源区域):
/// `es_ERIS.yst:631` `CGACT[ID=$id SIZE4=1 SX=@sx/2 SY=@sy/2]`、
/// `es_System.yst:261` 二分降采样。手册 `cg/cgact.html` 无 SIZE4 页
/// ⇒ `partial(no-manual)`;几何语义按缩放执行,不再毒化整层。
#[test]
fn cgact_size4_executes_as_scale() {
    let table = table();
    let mut gfx = state();
    seed_asset(&gfx, b"big", 4, 4, vec![200, 100, 50, 255].repeat(16));
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BIG")),
                arg(&table, "CG", "FILE", s("big")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("BIG")),
                arg(&table, "CGACT", "SIZE4", i(1)),
                arg(&table, "CGACT", "SX", i(400)),
                arg(&table, "CGACT", "SY", i(300)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    assert_eq!(surface_size(&gfx, ":/W0/BIG"), Some((400, 300)));
    let px = layer_pixels(&gfx, ":/W0/BIG").expect("BIG surface");
    assert_eq!((px.width, px.height), (400, 300));
    // 双线性缩放内部像素保持原色(边缘按透明采样衰减)。
    assert_eq!(layer_pixel(&gfx, ":/W0/BIG", 200, 150), Some([200, 100, 50, 255]));
    assert_eq!(layer(&f, ":/W0/BIG").status, LayerStatus::Executable);
    assert!(!gfx
        .diagnostics()
        .iter()
        .any(|d| d.code == "gfx.imageop.unsupported"));
}

/// 同一 `(源, 目标)` 的重复缩放必须折叠:引擎的 `CGACT` 加工是立即执行的破坏性
/// 写入,旧版本像素不会再被看到;本内核逐帧重放若不折叠,`image_log` 线性增长
/// ⇒ `frame()` 每帧产出更多 pass ⇒ 渲染耗时随游玩时长上升(实测 passes
/// 103→139、skip 累计到 336)。
///
/// 但原地加工(`ID` 无 `ID2`)会叠加,必须保留历史。
#[test]
fn repeated_scale_ops_collapse_but_in_place_ops_stay() {
    let table = table();
    let mut gfx = state();
    seed_asset(&gfx, b"src", 8, 8, vec![200, 100, 50, 255].repeat(64));
    seed_asset(&gfx, b"self", 8, 8, vec![50, 100, 200, 255].repeat(64));
    gfx.surface_store_handle().borrow_mut().set_perf_enabled(true);
    let image_calls = |gfx: &yu_gfx::GfxState| {
        gfx.surface_store_handle().borrow().perf_snapshot().apply_calls
            [yu_gfx::surface::kind::IMAGE] as usize
    };
    let scale = |sx: i64| {
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "SIZE", i(1)),
                arg(&table, "CGACT", "SX", i(sx)),
                arg(&table, "CGACT", "SY", i(sx)),
            ],
        )
    };
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SRC")),
                arg(&table, "CG", "FILE", s("src")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("DST")),
                arg(&table, "CG", "FILE", s("")),
            ],
        ),
        scale(100),
        scale(200),
        scale(300),
        frame_end(1),
    ]);
    // 命令时刻表面动作逐条执行,不再折叠旧回放日志;三次缩放全部执行,
    // 最终目标表面为最后一次 SIZE 的 300×300。
    assert_eq!(image_calls(&gfx), 3, "每次命令时刻缩放都执行(无日志折叠/重放)");
    assert_eq!(surface_size(&gfx, ":/W0/DST"), Some((300, 300)));
    assert_eq!(
        layer(&gfx.frame(), ":/W0/DST").status,
        LayerStatus::Executable
    );

    // 原地缩放(源 = 目标):每次都要在上一版像素上再缩放,不能折叠。
    gfx.consume_events(&[
        frame_start(2),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SELF")),
                arg(&table, "CG", "FILE", s("self")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SELF")),
                arg(&table, "CGACT", "SIZE", i(1)),
                arg(&table, "CGACT", "SX", i(50)),
                arg(&table, "CGACT", "SY", i(50)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SELF")),
                arg(&table, "CGACT", "SIZE", i(1)),
                arg(&table, "CGACT", "SX", i(25)),
                arg(&table, "CGACT", "SY", i(25)),
            ],
        ),
        frame_end(2),
    ]);
    assert_eq!(
        image_calls(&gfx),
        5,
        "原地缩放必须逐次保留(总 3 + 2)"
    );
    assert_eq!(surface_size(&gfx, ":/W0/SELF"), Some((25, 25)));
}

/// `CGACT[TRANSITION=1 SET=f ID=from ID2=to ID3=dst]`:
/// 两源按 `f`(0..256)插值写成**第三层**。
///
/// 语料唯一用法 `es_Sprite.yst:7978`
/// `CGACT[TRANSITION=1 SET=@L.F2(@LNO) ID=$LB1 ID2=$LB2 ID3=$LB3]`:
/// `$LB1`=上一帧采样结果、`$LB2`=目标图、`$LB3`=本帧采样源;产物随后被
/// `es.CGACT_SIZE` 缩放到可见层。缺这条 ⇒ 动画分支的输出层永远全透明
/// ⇒「有动画的立绘/背景不显示,静态 CG 正常」。
///
/// 注意参数方向:这里 `ID2` 是**第二输入**(不是目标),目标在 `ID3`。
#[test]
fn cgact_transition_blends_two_sources_into_id3() {
    let table = table();
    let mut gfx = state();
    let from_px = vec![200, 0, 0, 255].repeat(4);
    let to_px = vec![0, 200, 0, 255].repeat(4);
    seed_asset(&gfx, b"from", 2, 2, from_px.clone());
    seed_asset(&gfx, b"to", 2, 2, to_px.clone());
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("FROM")),
                arg(&table, "CG", "FILE", s("from")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("TO")),
                arg(&table, "CG", "FILE", s("to")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("FROM")),
                arg(&table, "CGACT", "ID2", s("TO")),
                arg(&table, "CGACT", "ID3", s("DST")),
                arg(&table, "CGACT", "TRANSITION", i(1)),
                arg(&table, "CGACT", "SET", i(128)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let expected = imageop::blend_transition(
        &Texture {
            width: 2,
            height: 2,
            rgba: from_px.clone(),
        },
        &Texture {
            width: 2,
            height: 2,
            rgba: to_px.clone(),
        },
        128,
    );
    // ID3 是输出层;两输入按 SET=128 的权重在命令时刻写入 DST 表面。
    assert_eq!(surface_size(&gfx, ":/W0/DST"), Some((2, 2)));
    assert_eq!(
        layer_pixels(&gfx, ":/W0/DST").expect("DST surface").rgba,
        expected.rgba,
        "ID2 是第二输入、ID3 才是输出层,且 SET 参与混合"
    );
    assert_eq!(layer_pixels(&gfx, ":/W0/FROM").expect("FROM").rgba, from_px);
    assert_eq!(layer_pixels(&gfx, ":/W0/TO").expect("TO").rgba, to_px);
    assert_eq!(layer(&f, ":/W0/DST").status, LayerStatus::Executable);
}

/// `TRANSITION` 的 `X/Y` 是落点(REA `0x43bad0` → `FUN_0043b518`),必须
/// 原样进入 直接表面 Image 命令,不能丢。
#[test]
fn cgact_transition_records_anchor_xy() {
    let table = table();
    let mut gfx = state();
    let from_px = vec![200, 0, 0, 255].repeat(4);
    let to_px = vec![0, 200, 0, 255].repeat(4);
    seed_asset(&gfx, b"from", 2, 2, from_px.clone());
    seed_asset(&gfx, b"to", 2, 2, to_px.clone());
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("FROM")),
                arg(&table, "CG", "FILE", s("from")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("TO")),
                arg(&table, "CG", "FILE", s("to")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("DST")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(8)),
                arg(&table, "CG", "SY", i(8)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("FROM")),
                arg(&table, "CGACT", "ID2", s("TO")),
                arg(&table, "CGACT", "ID3", s("DST")),
                arg(&table, "CGACT", "TRANSITION", i(1)),
                arg(&table, "CGACT", "SET", i(100)),
                arg(&table, "CGACT", "X", i(3)),
                arg(&table, "CGACT", "Y", i(4)),
            ],
        ),
        frame_end(1),
    ]);
    let base = Texture {
        width: 8,
        height: 8,
        rgba: vec![128, 128, 128, 0].repeat(64),
    };
    let expected = imageop::transition_into(
        base,
        &Texture {
            width: 2,
            height: 2,
            rgba: from_px,
        },
        &Texture {
            width: 2,
            height: 2,
            rgba: to_px,
        },
        3,
        4,
        100,
    );
    // X/Y 是落点:混合结果从 (3,4) 起写入，其余区域保持目标原像素。
    assert_eq!(surface_size(&gfx, ":/W0/DST"), Some((8, 8)));
    assert_eq!(
        layer_pixels(&gfx, ":/W0/DST").expect("DST surface").rgba,
        expected.rgba,
        "TRANSITION X/Y 落点必须作用于目标表面"
    );
}

/// `TRANSITION2`:三源 + 遮罩、`SET/SET2`、落点与目标 `ID4` 全量登记。
///
/// 官方 `0x43bca0`:ID=源 A、ID2=源 B、ID3=遮罩、ID4=目标;`SET`=进度、
/// `SET2`=遮罩对比。语料 `es_sprite.yst` 的动画分支有实际调用。
#[test]
fn cgact_transition2_records_mask_dst_and_two_sets() {
    let table = table();
    let mut gfx = state();
    let from_px = vec![200, 0, 0, 255].repeat(4);
    let to_px = vec![0, 0, 200, 255].repeat(4);
    let mask_px = vec![255, 255, 255, 255, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 0];
    // 官方 `CG[FILE]` 装载把 alpha=0 像素归一化为透明灰 0x00808080
    // (`0x40c748` / v479 `0x428468`),MASK 层表面按归一化后像素参与过渡。
    let mask_px_loaded = vec![
        255, 255, 255, 255, 128, 128, 128, 0, 255, 255, 255, 255, 128, 128, 128, 0,
    ];
    seed_asset(&gfx, b"from", 2, 2, from_px.clone());
    seed_asset(&gfx, b"to", 2, 2, to_px.clone());
    seed_asset(&gfx, b"mask", 2, 2, mask_px);
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("FROM")),
                arg(&table, "CG", "FILE", s("from")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("TO")),
                arg(&table, "CG", "FILE", s("to")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("MASK")),
                arg(&table, "CG", "FILE", s("mask")),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("DST")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(8)),
                arg(&table, "CG", "SY", i(8)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("FROM")),
                arg(&table, "CGACT", "ID2", s("TO")),
                arg(&table, "CGACT", "ID3", s("MASK")),
                arg(&table, "CGACT", "ID4", s("DST")),
                arg(&table, "CGACT", "TRANSITION2", i(1)),
                arg(&table, "CGACT", "SET", i(128)),
                arg(&table, "CGACT", "SET2", i(200)),
                arg(&table, "CGACT", "X", i(3)),
                arg(&table, "CGACT", "Y", i(4)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let expected = imageop::transition2_into(
        Texture {
            width: 8,
            height: 8,
            rgba: vec![128, 128, 128, 0].repeat(64),
        },
        &Texture {
            width: 2,
            height: 2,
            rgba: from_px,
        },
        &Texture {
            width: 2,
            height: 2,
            rgba: to_px,
        },
        &Texture {
            width: 2,
            height: 2,
            rgba: mask_px_loaded,
        },
        3,
        4,
        128,
        200,
    );
    // ID4 才是输出层,ID3 是遮罩,SET/SET2/X/Y 全量进入三源遮罩过渡。
    assert_eq!(surface_size(&gfx, ":/W0/DST"), Some((8, 8)));
    assert_eq!(
        layer_pixels(&gfx, ":/W0/DST").expect("DST surface").rgba,
        expected.rgba
    );
    assert_eq!(layer(&f, ":/W0/DST").status, LayerStatus::Executable);
}

/// `TRANSITION2` 缺 `ID3`(遮罩)必须报错,不能静默降级成 `TRANSITION`。
#[test]
fn cgact_transition2_missing_mask_is_rejected() {
    let table = table();
    let mut gfx = state();
    let mut events = vec![frame_start(1)];
    for id in ["FROM", "TO", "DST"] {
        events.push(call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(id)),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(8)),
                arg(&table, "CG", "SY", i(8)),
            ],
        ));
    }
    gfx.consume_events(&events);
    let before_version = surface_version(&gfx, ":/W0/DST").expect("DST surface");
    let before_px = layer_pixels(&gfx, ":/W0/DST").expect("DST pixels");
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("FROM")),
                arg(&table, "CGACT", "ID2", s("TO")),
                arg(&table, "CGACT", "ID4", s("DST")),
                arg(&table, "CGACT", "TRANSITION2", i(1)),
                arg(&table, "CGACT", "SET", i(128)),
                arg(&table, "CGACT", "SET2", i(0)),
            ],
        ),
        frame_end(1),
    ]);
    assert_eq!(
        surface_version(&gfx, ":/W0/DST"),
        Some(before_version),
        "缺遮罩时不应写入任何过渡表面"
    );
    assert_eq!(layer_pixels(&gfx, ":/W0/DST"), Some(before_px));
    assert!(
        gfx.diagnostics()
            .iter()
            .any(|d| d.detail.contains("TRANSITION2 缺 ID3(遮罩)")),
        "应留下 ARG_MISSING 诊断"
    );
}

/// `TRANSITION2` 落点覆盖整个目标表面时,旧帧的同类过渡可折叠;逐帧动画
/// 不会让 `image_log`/pass 数线性上涨。
#[test]
fn transition2_full_cover_supersedes_previous_frames() {
    let table = table();
    let mut gfx = state();
    gfx.surface_store_handle().borrow_mut().set_perf_enabled(true);
    let mut events = vec![frame_start(1)];
    for id in ["FROM", "TO", "MASK", "DST"] {
        events.push(call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(id)),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(8)),
                arg(&table, "CG", "SY", i(8)),
            ],
        ));
    }
    events.push(frame_end(1));
    gfx.consume_events(&events);
    for frame in 2..=5 {
        gfx.consume_events(&[
            frame_start(frame),
            call(
                frame,
                "CGACT",
                vec![
                    arg(&table, "CGACT", "ID", s("FROM")),
                    arg(&table, "CGACT", "ID2", s("TO")),
                    arg(&table, "CGACT", "ID3", s("MASK")),
                    arg(&table, "CGACT", "ID4", s("DST")),
                    arg(&table, "CGACT", "TRANSITION2", i(1)),
                    arg(&table, "CGACT", "SET", i(128)),
                    arg(&table, "CGACT", "SET2", i(0)),
                ],
            ),
            frame_end(frame),
        ]);
    }
    // 每条 TRANSITION2 都在命令时刻执行(表面覆盖结果等价于逐帧最新),
    // 不再折叠日志/重放;4 帧 4 条命令全部执行。
    let perf = gfx.surface_store_handle().borrow().perf_snapshot();
    assert_eq!(
        perf.apply_calls[yu_gfx::surface::kind::IMAGE], 4,
        "每帧命令时刻各执行一条 transition2"
    );
    assert_eq!(surface_size(&gfx, ":/W0/DST"), Some((8, 8)));
}

/// 带落点且只写部分矩形时不能折叠:矩形外仍依赖目标旧像素。
#[test]
fn transition2_anchored_partial_keeps_history() {
    let table = table();
    let mut gfx = state();
    gfx.surface_store_handle().borrow_mut().set_perf_enabled(true);
    let mut events = vec![frame_start(1)];
    for id in ["FROM", "TO", "MASK", "DST"] {
        events.push(call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(id)),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(8)),
                arg(&table, "CG", "SY", i(8)),
            ],
        ));
    }
    events.push(frame_end(1));
    gfx.consume_events(&events);
    for frame in 2..=4 {
        gfx.consume_events(&[
            frame_start(frame),
            call(
                frame,
                "CGACT",
                vec![
                    arg(&table, "CGACT", "ID", s("FROM")),
                    arg(&table, "CGACT", "ID2", s("TO")),
                    arg(&table, "CGACT", "ID3", s("MASK")),
                    arg(&table, "CGACT", "ID4", s("DST")),
                    arg(&table, "CGACT", "TRANSITION2", i(1)),
                    arg(&table, "CGACT", "SET", i(128)),
                    arg(&table, "CGACT", "SET2", i(0)),
                    arg(&table, "CGACT", "X", i(1)),
                    arg(&table, "CGACT", "Y", i(1)),
                ],
            ),
            frame_end(frame),
        ]);
    }
    let perf = gfx.surface_store_handle().borrow().perf_snapshot();
    assert_eq!(
        perf.apply_calls[yu_gfx::surface::kind::IMAGE], 3,
        "部分落点每帧命令时刻各执行一条 transition2"
    );
    assert_eq!(surface_size(&gfx, ":/W0/DST"), Some((8, 8)));
}

/// 中间项把旧目标当作 `source2` 读取时,不能折叠生产该目标的过渡。
#[test]
fn transition2_target_read_as_source_blocks_supersede() {
    let table = table();
    let mut gfx = state();
    gfx.surface_store_handle().borrow_mut().set_perf_enabled(true);
    let make = |frame: u64, id: &str| {
        call(
            frame,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(id)),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(8)),
                arg(&table, "CG", "SY", i(8)),
            ],
        )
    };
    let mut events = vec![frame_start(1)];
    for id in ["A1", "B1", "M1", "D1", "D2"] {
        events.push(make(1, id));
    }
    events.push(frame_end(1));
    gfx.consume_events(&events);
    let t2 = |frame: u64, id2: &str, dst: &str| {
        call(
            frame,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("A1")),
                arg(&table, "CGACT", "ID2", s(id2)),
                arg(&table, "CGACT", "ID3", s("M1")),
                arg(&table, "CGACT", "ID4", s(dst)),
                arg(&table, "CGACT", "TRANSITION2", i(1)),
                arg(&table, "CGACT", "SET", i(128)),
                arg(&table, "CGACT", "SET2", i(0)),
            ],
        )
    };
    // #1 写 D1;#2 把 D1 当第二源写 D2;#3 再整面覆盖 D1。
    gfx.consume_events(&[frame_start(2), t2(2, "B1", "D1"), frame_end(2)]);
    gfx.consume_events(&[frame_start(3), t2(3, "D1", "D2"), frame_end(3)]);
    gfx.consume_events(&[frame_start(4), t2(4, "B1", "D1"), frame_end(4)]);
    let perf = gfx.surface_store_handle().borrow().perf_snapshot();
    assert_eq!(
        perf.apply_calls[yu_gfx::surface::kind::IMAGE], 3,
        "三条 transition2 命令全部按命令序执行"
    );
    assert_eq!(surface_size(&gfx, ":/W0/D1"), Some((8, 8)));
    assert_eq!(surface_size(&gfx, ":/W0/D2"), Some((8, 8)));
}

/// `VERTICAL` 与 `HORIZONTAL` 同类(整层几何翻转),必须判可执行而不是毒化。
/// 语料 `es_Sprite.yst:8233/8240` 成对出现,各自由 `IF[@POSTF_*]` 门控。
#[test]
fn cgact_vertical_executes_like_horizontal() {
    let table = table();
    let mut gfx = state();
    let rows = vec![
        10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
    ];
    seed_asset(&gfx, b"v", 2, 2, rows.clone());
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("V")),
                arg(&table, "CG", "FILE", s("v")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("V")),
                arg(&table, "CGACT", "VERTICAL", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    assert_eq!(layer(&f, ":/W0/V").status, LayerStatus::Executable);
    assert_eq!(surface_size(&gfx, ":/W0/V"), Some((2, 2)));
    // VERTICAL 上下翻转:原底行成为新顶行。
    assert_eq!(
        layer_pixels(&gfx, ":/W0/V").expect("V surface").rgba,
        vec![
            70, 80, 90, 255, 100, 110, 120, 255, 10, 20, 30, 255, 40, 50, 60, 255
        ]
    );
    assert!(!gfx
        .diagnostics()
        .iter()
        .any(|d| d.code == "gfx.imageop.unsupported"));
}

/// `RESIZE` / `TRIM` / `MEIDO` 都是**单层原地**动作(手册例 7/21/22 均无 ID2),
/// 必须判可执行而不是毒化整层。
///
/// 语料 live 用量(`es_Sprite.yst`):`RESIZE` 12 次(含 `:5877` 立绘加载路径的
/// 无条件调用)、`SAIDO` 5、`MEIDO` 5。未实现时它们会把源层标成
/// `Unimplemented` ⇒ 该层永不绘制。
#[test]
fn cgact_resize_trim_meido_execute_in_place() {
    let table = table();
    // 各动作按手册例子的**真实形态**构造:
    // - 例 21 RESIZE:`RESIZE=1 X=10 Y=20 X2=-30 Y2=-40`
    // - 例 22 TRIM:只有 `SET=15`
    // - 例 7  MEIDO:只有 `SET=0xffff00`
    for (action, extra, with_edges) in [
        ("RESIZE", None, true),
        ("TRIM", Some(15i64), false),
        ("MEIDO", Some(0x808080i64), false),
    ] {
        let mut gfx = state();
        let color = vec![200, 100, 50, 255].repeat(50 * 50);
        seed_asset(&gfx, b"l", 50, 50, color);
        gfx.consume_events(&[
            frame_start(1),
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", s("L")),
                    arg(&table, "CG", "FILE", s("l")),
                ],
            ),
        ]);
        let before_version = surface_version(&gfx, ":/W0/L").expect("L surface");
        let mut args = vec![
            arg(&table, "CGACT", "ID", s("L")),
            arg(&table, "CGACT", action, i(1)),
        ];
        if with_edges {
            args.push(arg(&table, "CGACT", "X", i(10)));
            args.push(arg(&table, "CGACT", "Y", i(20)));
            args.push(arg(&table, "CGACT", "X2", i(-30)));
            args.push(arg(&table, "CGACT", "Y2", i(-40)));
        }
        if let Some(v) = extra {
            args.push(arg(&table, "CGACT", "SET", i(v)));
        }
        gfx.consume_events(&[call(1, "CGACT", args), frame_end(1)]);
        let f = gfx.frame();
        assert_eq!(
            layer(&f, ":/W0/L").status,
            LayerStatus::Executable,
            "{action} 不得毒化源层"
        );
        assert!(
            surface_version(&gfx, ":/W0/L").expect("L after") > before_version,
            "{action} 必须在命令时刻执行"
        );
        assert!(
            !gfx.diagnostics()
                .iter()
                .any(|d| d.code == "gfx.imageop.unsupported"),
            "{action} 不应记未实现: {:?}",
            gfx.diagnostics()
        );
        let size = surface_size(&gfx, ":/W0/L").expect("L size");
        match action {
            // 50×50 + X=10 + X2=-30 = 30×30;原图向右下偏移 (10,20)。
            "RESIZE" => {
                assert_eq!(size, (30, 30));
                assert_eq!(
                    layer_pixel(&gfx, ":/W0/L", 10, 20),
                    Some([200, 100, 50, 255])
                );
            }
            // 全不透明图 + mask=15 不裁边。
            "TRIM" => assert_eq!(size, (50, 50)),
            _ => assert_eq!(size, (50, 50)),
        }
    }
}

/// 手册例 5..17 与 yscm 表内全部逐层滤镜动作,都必须判**可执行**,不得毒化。
///
/// 「手册无页」的键(`SEPIA`/`XOR`/`AND`/`RASTER2..3`/`BLUR2..6`/`ROTATION2`)
/// 按同族约定实现(见 `DIV-GFX-062`),等级是 `partial(no-manual)`,
/// 但**不允许残留 Unimplemented**。
#[test]
fn all_layer_filter_actions_are_executable() {
    let table = table();
    // 按手册例子给参数;无页键用同族默认值。
    let cases: &[(&str, &[(&str, i64)])] = &[
        ("ROTATION", &[("SET", 30)]),
        ("SAIDO", &[("SET", 64)]),
        ("MEIDO", &[("SET", 0x00ff_ff00)]),
        ("AKARUSA", &[("SET", 192)]),
        ("MONO", &[("SET", 160)]),
        ("MOSAIC", &[("SET", 4)]),
        ("BLUR", &[("SET", 8)]),
        ("DIFFUSION", &[("SET", 8)]),
        ("REVERSE", &[]),
        ("WHIRLPOOL", &[("SET", 3000)]),
        ("RASTER", &[("SET", 5), ("SET2", 1)]),
        ("RASTER2", &[("SET", 5), ("SET2", 1)]),
        ("RASTER3", &[("SET", 5), ("SET2", 1)]),
        ("BLUR2", &[("SET", 4)]),
        ("BLUR3", &[("SET", 4)]),
        ("BLUR4", &[("SET", 4)]),
        ("BLUR5", &[("SET", 4)]),
        ("BLUR6", &[("SET", 4)]),
        ("ROTATION2", &[("SET", 45)]),
        ("SEPIA", &[]),
        ("VERTICAL", &[]),
        ("HORIZONTAL", &[]),
        ("TRIM", &[("SET", 15)]),
    ];
    for (action, params) in cases {
        let mut gfx = state();
        let mut pattern = Vec::with_capacity(16 * 16 * 4);
        for i in 0..256u32 {
            pattern.extend_from_slice(&[
                (i % 256) as u8,
                ((i * 3) % 256) as u8,
                ((i * 7) % 256) as u8,
                255,
            ]);
        }
        seed_asset(&gfx, b"f", 16, 16, pattern);
        gfx.consume_events(&[
            frame_start(1),
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", s("F")),
                    arg(&table, "CG", "FILE", s("f")),
                ],
            ),
        ]);
        let before_version = surface_version(&gfx, ":/W0/F").expect("F surface");
        let mut args = vec![
            arg(&table, "CGACT", "ID", s("F")),
            arg(&table, "CGACT", action, i(1)),
        ];
        for (name, v) in *params {
            args.push(arg(&table, "CGACT", name, i(*v)));
        }
        gfx.consume_events(&[call(1, "CGACT", args), frame_end(1)]);
        let f = gfx.frame();
        assert_eq!(
            layer(&f, ":/W0/F").status,
            LayerStatus::Executable,
            "{action} 不得毒化图层"
        );
        assert!(
            !gfx.diagnostics()
                .iter()
                .any(|d| d.code == "gfx.imageop.unsupported"),
            "{action} 不得残留 Unimplemented: {:?}",
            gfx.diagnostics()
        );
        assert!(
            surface_version(&gfx, ":/W0/F").expect("F after") > before_version,
            "{action} 必须在命令时刻执行"
        );
    }
}

/// `MERGE` / `MERGE2` / `XOR` / `AND`:两层合成,`ID` 上层、`ID2` 下层、结果写 `ID2`。
/// 手册例 23/24 原文明示「結合した結果はレイヤ「BG2」(=ID2)のほうに格納」。
#[test]
fn layer_composite_actions_write_to_id2() {
    let table = table();
    for action in ["MERGE", "MERGE2", "XOR", "AND"] {
        let mut gfx = state();
        let up = vec![200, 100, 50, 255].repeat(4);
        let low = vec![20, 30, 40, 255].repeat(4);
        seed_asset(&gfx, b"up", 2, 2, up.clone());
        seed_asset(&gfx, b"low", 2, 2, low.clone());
        gfx.consume_events(&[
            frame_start(1),
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", s("UP")),
                    arg(&table, "CG", "FILE", s("up")),
                ],
            ),
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", s("LOW")),
                    arg(&table, "CG", "FILE", s("low")),
                ],
            ),
        ]);
        let up_version = surface_version(&gfx, ":/W0/UP").expect("UP");
        let low_version = surface_version(&gfx, ":/W0/LOW").expect("LOW");
        gfx.consume_events(&[
            call(
                1,
                "CGACT",
                vec![
                    arg(&table, "CGACT", "ID", s("UP")),
                    arg(&table, "CGACT", "ID2", s("LOW")),
                    arg(&table, "CGACT", action, i(1)),
                ],
            ),
            frame_end(1),
        ]);
        let f = gfx.frame();
        assert_eq!(layer(&f, ":/W0/LOW").status, LayerStatus::Executable);
        assert!(
            surface_version(&gfx, ":/W0/LOW").expect("LOW after") > low_version,
            "{action} 结果必须写 ID2(LOW)"
        );
        assert_eq!(
            surface_version(&gfx, ":/W0/UP"),
            Some(up_version),
            "{action} 不改写 ID 上层源"
        );
        assert_eq!(layer_pixels(&gfx, ":/W0/UP").expect("UP px").rgba, up);
        assert_ne!(
            layer_pixels(&gfx, ":/W0/LOW").expect("LOW px").rgba,
            low,
            "{action} 必须合成到 ID2 目标"
        );
    }
}

/// `CGEND` 删除本就不存在的层 = 幂等空操作(`Verbose`,默认不显示)。
///
/// 证据:ERIS 精灵清理助手 `es.SP.DEL2.SET`(`yst00066` pc2008..)对每个
/// 精灵槽**无条件**发 `CGEND`,不先查 `EXIST`;演出期实测刷出 1301 条
/// WARN。后置条件在删除前已成立 ⇒ 与成功等价。
///
/// 级别选 `Verbose` 而非 `Info`:这不是运维信息,更不是告警 —— 默认输出里
/// 出现 1300+ 条只会训练使用者忽略日志。只有 `--log-level verbose` 才看得到。
#[test]
fn cgend_on_absent_layer_is_idempotent_verbose() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CGEND",
            vec![arg(&table, "CGEND", "ID", s("NEVER_CREATED"))],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let has_warn = f.diagnostics.iter().any(|d| d.severity == "Recoverable");
    assert!(!has_warn, "删除不存在的层不应产生 Recoverable 告警");
    let entry = f
        .diagnostics
        .iter()
        .find(|d| d.code == "gfx.layer.already_absent")
        .expect("应有幂等删除的留痕记录");
    assert_eq!(entry.severity, "Verbose", "幂等删除属最低档,默认不显示");
}

/// `CGINFO[TEX]` 读**图层种类**(REA `0x43d962`:`movsx [层+0xa4]`;
/// 1=图像,2=组);不是 `CG[TEX=]` 的写入值。层不存在时回 0(类型探测语义)。
///
/// `es_Sprite.yst` 四处 `CGINFO[... TEX=1 LET=@texchk]` + `IF[@texchk==2]`
/// 的注释是「E-moteレイヤなら」——官方 E-mote 层在 `+0xa4` 上也表现为组。
/// 这四处 ID 由 `$LIDBUF+槽号` 拼出,未装载的槽自然不存在,且中间没有
/// `EXIST` 前置检查 ⇒ 缺层必须答 0 而不是报 `gfx.info.missing`。
#[test]
fn cginfo_tex_reads_layer_kind_and_absent_is_zero() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SP")),
                arg(&table, "CG", "FILE", s("cg/bg/x")),
                // 官方 `CG[TEX=2]` 无副作用;`CGINFO[TEX]` 读 `+0xa4` 层种类。
                arg(&table, "CG", "TEX", i(2)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("GRP/")),
                arg(&table, "CG", "SX", i(10)),
                arg(&table, "CG", "SY", i(10)),
            ],
        ),
        frame_end(1),
    ]);
    let q = |gfx: &yu_gfx::GfxState, id: &str| {
        gfx.query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s(id)),
                arg(&table, "CGINFO", "TEX", i(1)),
            ],
        )
    };
    assert_eq!(
        q(&gfx, "SP").expect("TEX 查询"),
        yu_rt::value::Value::Int(1),
        "图像层种类码 = 1(REA 0x43d962 读 [+0xa4])"
    );
    assert_eq!(
        q(&gfx, "GRP/").expect("组 TEX 查询"),
        yu_rt::value::Value::Int(2),
        "图层组种类码 = 2"
    );
    assert_eq!(
        q(&gfx, "NOT_LOADED").expect("缺层 TEX 应回 0 而不是报错"),
        yu_rt::value::Value::Int(0)
    );
}

/// `LINT`/`REMALLOC` 等非视觉参数原样留档,不再报 Unimplemented。
///
/// 它们不进像素、不进 `CGINFO` 返回值,留档即完整语义(手册 `cg/cg.html`
/// 无页;语料里以固定常量出现)。
#[test]
fn nonvisual_cg_params_are_archived_without_unimplemented() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                arg(&table, "CG", "FILE", s("cg/x")),
                arg(&table, "CG", "LINT", i(3)),
                arg(&table, "CG", "REMALLOC", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let diag = f
        .diagnostics
        .iter()
        .find(|d| d.code == "gfx.param.nonvisual");
    assert!(diag.is_none(), "非视觉参数不应报 Unimplemented");
    let layer = layer(&f, ":/W0/L");
    assert_eq!(layer.extra.get("LINT"), Some(&yu_gfx::EngineValue::Int(3)));
    assert_eq!(
        layer.extra.get("REMALLOC"),
        Some(&yu_gfx::EngineValue::Int(1))
    );
}

/// `CG[ID,LINT]` 宿主快路径与通用路径同语义:已有图像层写入 LINT;
/// 层不存在/组层时返回 false 交由 VM 回落通用路径。
#[test]
fn cg_lint_fast_host_path_updates_existing_image_layer() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                arg(&table, "CG", "FILE", s("cg/x")),
            ],
        ),
        frame_end(1),
    ]);
    assert!(gfx.apply_cg_lint_fast_int(b"L", 7, 2, Some(5), Some(9)));
    let f = gfx.frame();
    let l = layer(&f, ":/W0/L");
    assert_eq!(l.extra.get("LINT"), Some(&yu_gfx::EngineValue::Int(7)));
    // 层不存在 → 不接管,回落通用 CG 处理(通用路径负责缺失层诊断)。
    assert!(!gfx.apply_cg_lint_fast_int(b"NO.SUCH", 7, 2, Some(5), Some(9)));
    // 组层(目录形 ID)→ 不接管。
    gfx.consume_events(&[
        frame_start(3),
        call(3, "CG", vec![arg(&table, "CG", "ID", s("G/"))]),
        frame_end(3),
    ]);
    assert!(!gfx.apply_cg_lint_fast_int(b"G/", 3, 4, Some(5), Some(10)));
}

/// `CG[… X+=v]`(参数种类 2)是**增量**,不是赋值。
///
/// 证据:0.495 窗口 `+2` 的 u16 高字节 = 官方参数类型字节 ——
/// `CG[… X=…]` 的窗口 slot=1(种类 0),`CG[… X+=…]` 的窗口 slot=257
/// (0x0101,种类 2)。语料 `es_Sprite.yst:8173`
/// `CG[ID=$L1 X+=(@es.GSX/2)-(@WSX/2) Y+=…]` 每帧在
/// `es.CGACT_SIZE` 写入的绝对位置上做旋转画布补偿;若按赋值处理,
/// 补偿量 0 会把位置清成 0 —— 立绘被钉在屏幕左上(2026-10-26 实测)。
#[test]
fn cg_numeric_offset_params_accumulate() {
    let table = table();
    let mut gfx = state();
    let offset_arg = |cmd: &str, name: &str, value: yu_rt::value::Value| {
        let mut a = arg(&table, cmd, name, value);
        a.offset = true;
        a
    };
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                arg(&table, "CG", "FILE", s("cg/x")),
                arg(&table, "CG", "X", f(240.5)),
                arg(&table, "CG", "Y", f(70.25)),
                arg(&table, "CG", "A", i(200)),
            ],
        ),
        // 零增量不得清零位置
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                offset_arg("CG", "X", f(0.0)),
                offset_arg("CG", "Y", f(0.0)),
            ],
        ),
        // 非零增量累加(含负数)
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                offset_arg("CG", "X", f(1.25)),
                offset_arg("CG", "Y", f(-2.5)),
                offset_arg("CG", "A", i(-50)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let layer = layer(&f, ":/W0/L");
    assert_eq!(layer.transform.x, 241.75);
    assert_eq!(layer.transform.y, 67.75);
    assert_eq!(layer.alpha, 150);
}

/// 未取证的图像加工只跳过该 op,**不得**把整层毒化。用 `SAIDO` 带区域
/// (区域滤镜尚未接线)锁住行为:层仍按基图绘制。
#[test]
fn unsupported_image_action_keeps_layer_drawable() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                arg(&table, "CG", "FILE", s("pic")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("L")),
                arg(&table, "CGACT", "SAIDO", i(1)),
                arg(&table, "CGACT", "SET", i(64)),
                arg(&table, "CGACT", "X", i(1)),
                arg(&table, "CGACT", "Y", i(1)),
                arg(&table, "CGACT", "X2", i(2)),
                arg(&table, "CGACT", "Y2", i(2)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let l = layer(&f, ":/W0/L");
    assert!(matches!(l.status, LayerStatus::Executable));
    assert!(
        ops_all.iter()
            .any(|o| matches!(o, ProjOp::Layer(x) if x.id.display() == ":/W0/L")),
        "未取证的图像动作不得让层从屏幕列表消失"
    );
    assert!(f
        .diagnostics
        .iter()
        .any(|d| d.code == "gfx.imageop.unsupported" && d.detail.contains("SAIDO")));
}

/// 官方 `CGINFO` 是顺序 if/else 链(REA `0x43d758..0x43dddf`):多个字段
/// 同时置位时按固定优先级回答第一个,不是报 `INFO_MULTI`。
#[test]
fn cginfo_multi_field_uses_official_priority() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("L")),
                arg(&table, "CG", "FILE", s("pic")),
                arg(&table, "CG", "A", i(123)),
                arg(&table, "CG", "T", i(200)),
                arg(&table, "CG", "X", i(10)),
            ],
        ),
        frame_end(1),
    ]);
    let q = |flags: &[&str]| {
        let mut args = vec![arg(&table, "CGINFO", "ID", s("L"))];
        for name in flags {
            args.push(arg(&table, "CGINFO", name, i(1)));
        }
        gfx.query_info("CGINFO", &args).expect("CGINFO 多字段查询")
    };
    // 优先级:E 在 A/T/X 之前。
    assert_eq!(q(&["X", "T", "A", "E"]), yu_rt::value::Value::Int(1));
    // A 在 T/X 之前。
    assert_eq!(q(&["X", "T", "A"]), yu_rt::value::Value::Int(123));
    // T 在 X/Y 之前(不是声明序)。
    assert_eq!(q(&["X", "T"]), yu_rt::value::Value::Int(200));
}

#[test]
fn cg_missing_layer_with_state_param_creates_blank() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        // 2xx 转场缓冲:`CG[ID=SRCCG A=0]` 在空白层上设属性 ⇒ 建层。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SRCCG")),
                arg(&table, "CG", "A", i(0)),
            ],
        ),
        // 0.495 ERIS 首屏的禁用按钮探测:`CG[ID E=0 X Y MODE]` 缺层时
        // 官方返回 -1、不建节点;不能因为“带状态参数”就建鬼层。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BT.PROBE")),
                arg(&table, "CG", "E", i(0)),
                arg(&table, "CG", "X", i(10)),
                arg(&table, "CG", "Y", i(20)),
                arg(&table, "CG", "MODE", i(0)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let l = layer(&f, ":/W0/SRCCG");
    assert_eq!(l.alpha, 0);
    assert!(matches!(l.kind, LayerKind::Image { .. }));
    assert!(
        !f.layers.iter().any(|l| l.id.display() == ":/W0/BT.PROBE"),
        "E/X/Y/MODE 探测不得建层"
    );
}

/// `CG[ID=…]` 无 FILE/RID 且层不存在:官方返回 -1,脚本会逐帧轮询。
/// 诊断按层生命周期只留一条 Verbose;层真正创建后再删除,下一次探测
/// 才重新留痕。避免把正常轮询变成 WARN 洪峰(<game-b> 开场单帧 2 万次)。
#[test]
fn cg_missing_layer_poll_is_reported_once_as_verbose() {
    let table = table();
    let mut gfx = state();
    let missing = |frame: u64| call(frame, "CG", vec![arg(&table, "CG", "ID", s("POLL"))]);
    gfx.consume_events(&[
        frame_start(1),
        missing(1),
        missing(1),
        missing(1),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let diag = f
        .diagnostics
        .iter()
        .find(|d| d.code == "gfx.layer.missing" && d.command == "CG")
        .expect("缺层探测必须留一条诊断");
    assert_eq!(diag.severity, "Verbose", "正常存在性探测不得刷 WARN");
    assert_eq!(diag.count, 1, "同一层同帧多次轮询只记一次");

    // 跨帧仍然只记一次。
    gfx.consume_events(&[frame_start(2), missing(2), frame_end(2)]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert!(
        !f.diagnostics
            .iter()
            .any(|d| d.code == "gfx.layer.missing" && d.command == "CG"),
        "同一层生命周期内不得每帧重复留痕"
    );

    // 层真正创建后再删除:下一次探测是新的生命周期,允许重新留痕。
    gfx.consume_events(&[
        frame_start(3),
        call(
            3,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("POLL")),
                arg(&table, "CG", "FILE", s("p")),
            ],
        ),
        frame_end(3),
    ]);
    gfx.consume_events(&[
        frame_start(4),
        call(4, "CGEND", vec![arg(&table, "CGEND", "ID", s("POLL"))]),
        frame_end(4),
    ]);
    gfx.consume_events(&[frame_start(5), missing(5), frame_end(5)]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert!(
        f.diagnostics
            .iter()
            .any(|d| d.code == "gfx.layer.missing" && d.command == "CG"),
        "层删除后的新探测必须重新留痕"
    );
}

/// 整层 `RECTPAINT3` 把 `CG[FILE=""]` 的 1×1 符号表面变成实色表面:
/// `Layer.fill` 必须记录 `SET` 的 32 位值(EVID-J-04),后续绘制/文本
/// 基面用它,而不是每帧重放清屏(那会让快照闪烁)。
#[test]
fn full_layer_rectpaint_updates_layer_fill() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("T")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(8)),
                arg(&table, "CG", "SY", i(4)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("T")),
                arg(&table, "CGACT", "RECTPAINT3", i(1)),
                arg(&table, "CGACT", "SET", i(0)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert_eq!(
        layer(&f, ":/W0/T").fill,
        Some([0, 0, 0, 0]),
        "RECTPAINT3 SET=0 = 透明表面"
    );

    gfx.consume_events(&[
        frame_start(2),
        call(
            2,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("T")),
                arg(&table, "CGACT", "RECTPAINT3", i(1)),
                arg(&table, "CGACT", "SET", i(0x80FF8000)),
            ],
        ),
        frame_end(2),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    assert_eq!(
        layer(&f, ":/W0/T").fill,
        Some([255, 128, 0, 128]),
        "0xAARRGGBB → RGBA"
    );
}

/// 快照元数据表必须与 `copy_log` 同生命周期地收缩。
///
/// 回归:`snapshot_sizes`/`snapshot_files` 原来只插入、从不删除,而
/// `CopyId` 单调递增且**永不复用** ⇒ 反复开关菜单/存档时,每轮 `COPY2`
/// 都留下一条永不释放的陈旧条目,内存随轮次线性增长(实测一轮 2218 次
/// 复制)。本用例按「资产层 → COPY2 → CGEND」跑多轮,断言两张表不随
/// 轮次累积。
///
/// 源必须是**资产层**(`CG[FILE]` 带真文件名):只有这条路径才同时写入
/// `snapshot_sizes` 与 `snapshot_files`;`CG[FILE=""]` 的 1x1 空壳没有
/// 尺寸元数据,不会触发目标表(见 `state.rs` 的 `snap_size`/`snap_file`)。
#[test]
fn snapshot_metadata_shrinks_with_copy_log() {
    let table = table();
    let mut gfx = state();
    gfx.set_asset_size(
        b"cgsrc.png",
        yu_gfx::SizeU32 {
            width: 64,
            height: 48,
        },
    );
    // 三轮「建层 -> COPY2 切快照 -> CGEND」,模拟反复开关存档/菜单。
    for round in 1..=3u64 {
        gfx.consume_events(&[
            frame_start(round),
            call(
                round,
                "CG",
                vec![
                    arg(&table, "CG", "ID", s("SRC")),
                    arg(&table, "CG", "FILE", s("cgsrc.png")),
                ],
            ),
            call(
                round,
                "CG",
                vec![
                    arg(&table, "CG", "ID", s("TMP")),
                    arg(&table, "CG", "FILE", s("")),
                ],
            ),
            call(
                round,
                "CGACT",
                vec![
                    arg(&table, "CGACT", "ID", s(":/W0/SRC")),
                    arg(&table, "CGACT", "ID2", s("TMP")),
                    arg(&table, "CGACT", "COPY2", i(1)),
                ],
            ),
            call(round, "CGEND", vec![arg(&table, "CGEND", "ID", s("TMP"))]),
            call(round, "CGEND", vec![arg(&table, "CGEND", "ID", s("SRC"))]),
            frame_end(round),
        ]);
        let (sizes, files) = gfx.snapshot_meta_len();
        assert!(
            sizes <= 1 && files <= 1,
            "第 {} 轮 CGEND 后元数据表应回收(实际 {}/{})",
            round,
            sizes,
            files
        );
    }
    let (sizes, files) = gfx.snapshot_meta_len();
    assert!(
        sizes == 0 && files == 0,
        "三轮后元数据表应全部收缩(实际 {}/{}),否则就是只增不删的泄漏",
        sizes,
        files
    );
}

/// CG 鉴赏预览的命令链:白底目标层在 `MERGE/COPY2` 之后被 `CGEND`,
/// 加工结果仍必须被重放。
///
/// 官方 `CGACT` 在命令体内立即执行;`CGEND` 只删层、不撤销像素。
/// 旧实现因目标层在帧末已不存在,丢掉跨层 `MERGE`,并让 `RECTPAINT3`
/// 的 1×1 白底失去 `SX/SY` ⇒ `COPY2` 快照退化成 1×1 白,整屏变白
/// (`es_cgmode.yst` pc533..536)。
#[test]
fn merge_into_target_deleted_same_tick_is_replayed_for_copy2() {
    let table = table();
    let mut gfx = state();
    let cg_px = vec![10, 200, 30, 255].repeat(16 * 16);
    seed_asset(&gfx, b"cg", 16, 16, cg_px.clone());
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("CG")),
                arg(&table, "CG", "FILE", s("cg")),
                arg(&table, "CG", "E", i(0)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("BUF")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(16)),
                arg(&table, "CG", "SY", i(16)),
                arg(&table, "CG", "A", i(0)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("DST")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(16)),
                arg(&table, "CG", "SY", i(16)),
            ],
        ),
        // 白底:官方 RECTPAINT3 SET=0xFFFFFFFF。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("BUF")),
                arg(&table, "CGACT", "RECTPAINT3", i(1)),
                arg(&table, "CGACT", "SET", i(0xFFFF_FFFF)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("CG")),
                arg(&table, "CGACT", "ID2", s("BUF")),
                arg(&table, "CGACT", "MERGE", i(1)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("BUF")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        // 关键时序:白底在 COPY2 之后立即删除。
        call(1, "CGEND", vec![arg(&table, "CGEND", "ID", s("BUF"))]),
        call(1, "CGEND", vec![arg(&table, "CGEND", "ID", s("CG"))]),
        frame_end(1),
    ]);

    // 命令时刻按序写表面:BUF 白底 → MERGE 叠 CG → COPY2 BUF→DST →
    // CGEND BUF/CG;删除目标不撤销已复制像素。验证快照/目标表面像素为
    // MERGE 结果且保持 16×16(不被 1×1 白底替换)。
    let mut expected_low = Texture {
        width: 16,
        height: 16,
        rgba: vec![255, 255, 255, 255].repeat(16 * 16),
    };
    let upper = Texture {
        width: 16,
        height: 16,
        rgba: cg_px,
    };
    imagefilters::apply_merge_at_layers(&mut expected_low, &upper, false, 0, 0, 256, 256);
    assert_ne!(
        expected_low.rgba,
        vec![255, 255, 255, 255].repeat(16 * 16),
        "前置:MERGE 必须改变白底"
    );

    let f = gfx.frame();
    let dst = layer(&f, ":/W0/DST");
    let TextureRef::Snapshot(sid) = dst.texture else {
        panic!("DST expected snapshot, got {:?}", dst.texture);
    };
    let snap = snapshot_pixels(&gfx, sid.0).expect("DST snapshot pixels");
    assert_eq!((snap.width, snap.height), (16, 16));
    assert_eq!(snap.rgba, expected_low.rgba);
    let dst_px = layer_pixels(&gfx, ":/W0/DST").expect("DST surface");
    assert_eq!((dst_px.width, dst_px.height), (16, 16));
    assert_eq!(dst_px.rgba, expected_low.rgba);
    assert!(surface_version(&gfx, ":/W0/BUF").is_none());
    assert!(surface_version(&gfx, ":/W0/CG").is_none());
    let _ = gfx.frame();
}

/// 读档界面首帧直接 `LOAD[FILE DNO ID=SLTHUMBTEMP]`,没有先 `CG` 建层。
/// 官方 0.292 `FUN_00430400` 在 id 查不到时新分配层对象;内核同样在
/// `set_layer_asset` 缺层时建 Image 层,否则缩略图永远不显示。
#[test]
fn load_layer_asset_creates_missing_layer_like_official() {
    let mut gfx = state();
    let parsed = yu_gfx::path::normalize(b"SLTHUMBTEMP", None, false);
    assert!(gfx.layer(&parsed.path).is_none(), "前置:层不存在");
    let size = yu_gfx::SizeU32 {
        width: 120,
        height: 90,
    };
    assert!(
        gfx.set_layer_asset(&parsed.path, b"synthetic-thumb".to_vec(), size),
        "缺层时必须建层并接受像素"
    );
    let layer = gfx.layer(&parsed.path).expect("层已创建");
    assert!(matches!(layer.texture, TextureRef::Asset(_)));
    assert_eq!(layer.kind, LayerKind::Image { size: Some(size) });
    assert_eq!(layer.alpha, 256, "官方默认 alpha=256,脚本不再写 A");
    assert!(layer.visible, "可见,由随后的 CG[X/Y] 定位");
}

/// 读档脚本先用 `CG[FILE="" A=0]` 预建缩略图层,再 `LOAD[ID]` 装图,
/// 之后只写 X/Y/Z。官方 LOAD 后立即可见;内核必须把预建的 A=0 提回 256,
/// 否则图像已解码、位置正确但 alpha=0(0.289 实测)。
#[test]
fn load_layer_asset_restores_alpha_after_precreated_blank_layer() {
    let table = table();
    let mut gfx = state();
    let parsed = yu_gfx::path::normalize(b"SLTHUMBTEMP", Some(3), false);
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SLTHUMBTEMP")),
                arg(&table, "CG", "IDNO", i(3)),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "A", i(0)),
            ],
        ),
    ]);
    assert_eq!(
        gfx.layer(&parsed.path).expect("预建层").alpha,
        0,
        "前置:脚本以 A=0 预建"
    );
    assert!(
        gfx.set_layer_asset(&parsed.path, b"synthetic-thumb".to_vec(), yu_gfx::SizeU32 { width: 100, height: 75 }),
        "装图必须命中预建层"
    );
    let layer = gfx.layer(&parsed.path).expect("层仍存在");
    assert_eq!(layer.alpha, 256, "官方 LOAD 后立即可见");
    assert!(layer.visible);
}

/// `LEFT/RIGHT/TOP/BOTTOM` 只作为 `RESIZE` 的四边扩缩别名生效;
/// 其它动作的同名键没有取证,不能当 X/X2/Y/Y2 读。
#[test]
fn cgact_margin_aliases_are_resize_only() {
    let table = table();
    let mut gfx = state();
    seed_asset(&gfx, b"a", 2, 2, vec![255, 0, 0, 255].repeat(4));
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("A")),
                arg(&table, "CG", "FILE", s("a")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("A")),
                arg(&table, "CGACT", "RESIZE", i(1)),
                arg(&table, "CGACT", "LEFT", i(10)),
                arg(&table, "CGACT", "BOTTOM", i(20)),
            ],
        ),
        frame_end(1),
    ]);
    // LEFT→X=10、BOTTOM→Y2=20:2×2 扩成 12×22,原图向右偏移 10、
    // 底部增加 20 行透明边(原像素仍在 (10,0) 而不是下沉到 y=20)。
    assert_eq!(surface_size(&gfx, ":/W0/A"), Some((12, 22)));
    assert_eq!(
        layer_pixel(&gfx, ":/W0/A", 10, 0),
        Some([255, 0, 0, 255]),
        "LEFT 必须映射到 X(向右偏移)"
    );
    assert_eq!(layer_pixel(&gfx, ":/W0/A", 10, 20), Some([0, 0, 0, 0]));
    assert!(matches!(
        layer(&gfx.frame(), ":/W0/A").status,
        LayerStatus::Executable
    ));

    let before_rotation = surface_version(&gfx, ":/W0/A").expect("A before rotation");
    let before_rotation_px = layer_pixels(&gfx, ":/W0/A").expect("A px before rotation");
    gfx.consume_events(&[
        frame_start(2),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("A")),
                arg(&table, "CGACT", "ROTATION", i(1)),
                arg(&table, "CGACT", "SET", i(90)),
                arg(&table, "CGACT", "LEFT", i(10)),
            ],
        ),
        frame_end(2),
    ]);
    // 非 RESIZE 不读 LEFT:ROTATION 仍可执行,不得因 LEFT 被当区域字段而判未实现。
    assert!(matches!(
        layer(&gfx.frame(), ":/W0/A").status,
        LayerStatus::Executable
    ));
    assert!(!gfx
        .diagnostics()
        .iter()
        .any(|d| d.code == "gfx.imageop.unsupported"));
    assert!(
        surface_version(&gfx, ":/W0/A").expect("A after rotation") > before_rotation,
        "ROTATION 必须在命令时刻执行"
    );
    assert_ne!(
        layer_pixels(&gfx, ":/W0/A").expect("A px after rotation").rgba,
        before_rotation_px.rgba
    );
}
