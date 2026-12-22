//! 表面命令时刻状态回归:命令时刻直接写入层表面/快照(真实像素与版本为真值)。

mod support;
use support::*;
use yu_gfx::TextureRef;

#[test]
fn command_time_surface_sequence_covers_cg_copy_text_image_swap_destroy() {
    let table = table();
    let mut gfx = state();
    seed_asset(&gfx, b"a", 1, 1, vec![10, 20, 30, 255]);
    seed_asset(&gfx, b"b", 1, 1, vec![40, 50, 60, 255]);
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
                arg(&table, "CG", "FILE", s("b")),
            ],
        ),
        // COPY2:独立目标 + 命令时刻源
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "COPY2", i(1)),
                arg(&table, "CGACT", "ID", s("A")),
                arg(&table, "CGACT", "ID2", s("B")),
            ],
        ),
    ]);
    let snap_id = {
        let f = gfx.frame();
        let b = f
            .layers
            .iter()
            .find(|l| l.id.display() == ":/W0/B")
            .expect("B layer");
        match b.texture {
            TextureRef::Snapshot(id) => id.0,
            ref other => panic!("B expected snapshot texture, got {other:?}"),
        }
    };
    assert_eq!(
        layer_pixels(&gfx, ":/W0/B").expect("B surface").rgba,
        vec![10, 20, 30, 255],
        "COPY2 写目标为命令时刻源像素"
    );
    assert_eq!(
        snapshot_pixels(&gfx, snap_id).expect("copy snapshot").rgba,
        vec![10, 20, 30, 255]
    );
    assert_eq!(
        layer_pixels(&gfx, ":/W0/A").expect("A surface").rgba,
        vec![10, 20, 30, 255],
        "COPY2 不修改源表面"
    );
    let b_copy_version = surface_version(&gfx, ":/W0/B").expect("B version");

    // 文本与图像命令交错:Text 必须在命令时刻先写目标表面,随后 MEIDO 再写。
    gfx.consume_events(&[call(
        1,
        "CGACT",
        vec![
            arg(&table, "CGACT", "TEXT", i(1)),
            arg(&table, "CGACT", "ID", s("B")),
            arg(&table, "CGACT", "SETSTR", s("x")),
        ],
    )]);
    let b_text_version = surface_version(&gfx, ":/W0/B").expect("B version after text");
    assert!(
        b_text_version > b_copy_version,
        "text 必须先于其后的 MEIDO 写入目标表面"
    );
    assert_eq!(
        snapshot_pixels(&gfx, snap_id).expect("snapshot frozen").rgba,
        vec![10, 20, 30, 255],
        "后续文本写入不得回改已冻结的 COPY2 快照"
    );

    gfx.consume_events(&[call(
        1,
        "CGACT",
        vec![
            arg(&table, "CGACT", "MEIDO", i(1)),
            arg(&table, "CGACT", "ID", s("B")),
            arg(&table, "CGACT", "SET", i(128)),
        ],
    )]);
    let b_meido_version = surface_version(&gfx, ":/W0/B").expect("B version after meido");
    assert!(
        b_meido_version > b_text_version,
        "MEIDO 必须在 text 之后执行"
    );
    let b_after_meido = layer_pixels(&gfx, ":/W0/B").expect("B after meido").rgba;

    // SWAP2:脚本名 A/B 指向的当前表面互换。
    gfx.consume_events(&[call(
        1,
        "CGACT",
        vec![
            arg(&table, "CGACT", "SWAP2", i(1)),
            arg(&table, "CGACT", "ID", s("A")),
            arg(&table, "CGACT", "ID2", s("B")),
        ],
    )]);
    assert_eq!(
        layer_pixels(&gfx, ":/W0/A").expect("A after swap").rgba,
        b_after_meido,
        "SWAP2 后 A 持有 B 原表面"
    );
    assert_eq!(
        layer_pixels(&gfx, ":/W0/B").expect("B after swap").rgba,
        vec![10, 20, 30, 255],
        "SWAP2 后 B 持有 A 原表面"
    );

    // CGEND A:销毁 A 的当前表面;已 COPY 到别层/快照的像素不受影响。
    gfx.consume_events(&[
        call(1, "CGEND", vec![arg(&table, "CGEND", "ID", s("A"))]),
        frame_end(1),
    ]);
    assert!(surface_version(&gfx, ":/W0/A").is_none(), "CGEND 销毁 A 表面");
    assert_eq!(
        layer_pixels(&gfx, ":/W0/B").expect("B survives").rgba,
        vec![10, 20, 30, 255]
    );
    assert_eq!(
        snapshot_pixels(&gfx, snap_id).expect("snapshot survives").rgba,
        vec![10, 20, 30, 255]
    );
}

#[test]
fn repeated_text_commands_are_not_deduplicated_in_surface_sequence() {
    let table = table();
    let mut gfx = state();
    let text_cmd = || {
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "TEXT", i(1)),
                arg(&table, "CGACT", "ID", s("T")),
                arg(&table, "CGACT", "SET", i(1)),
                arg(&table, "CGACT", "SETSTR", s("あ")),
            ],
        )
    };
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("T")),
                arg(&table, "CG", "FILE", s("")),
            ],
        ),
    ]);
    let v0 = surface_version(&gfx, ":/W0/T").expect("T surface");
    gfx.consume_events(&[text_cmd()]);
    let v1 = surface_version(&gfx, ":/W0/T").expect("T after first text");
    assert!(v1 > v0, "首次 CGACT[TEXT] 必须写入表面");
    gfx.consume_events(&[text_cmd(), frame_end(1)]);
    let v2 = surface_version(&gfx, ":/W0/T").expect("T after second text");
    assert!(v2 > v1, "官方 CGACT[TEXT] 非幂等,两次相同命令必须逐条写入");
}

#[test]
fn trim_surface_size_is_fed_back_to_layer_rectangle() {
    let table = table();
    let mut gfx = state();
    let mut rgba = vec![0u8; 4 * 4 * 4];
    let at = ((2 * 4 + 2) * 4) as usize;
    rgba[at..at + 4].copy_from_slice(&[9, 8, 7, 255]);
    seed_asset(&gfx, b"trim4", 4, 4, rgba);
    gfx.set_asset_size(
        b"trim4",
        yu_gfx::SizeU32 {
            width: 4,
            height: 4,
        },
    );
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("T")),
                arg(&table, "CG", "FILE", s("trim4")),
                arg(&table, "CG", "SX", i(4)),
                arg(&table, "CG", "SY", i(4)),
            ],
        ),
    ]);
    assert_eq!(surface_size(&gfx, ":/W0/T"), Some((4, 4)));
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("T")),
                arg(&table, "CGACT", "TRIM", i(1)),
                arg(&table, "CGACT", "SET", i(15)),
            ],
        ),
        frame_end(1),
    ]);
    assert_eq!(surface_size(&gfx, ":/W0/T"), Some((1, 1)));
    assert_eq!(
        layer_pixel(&gfx, ":/W0/T", 0, 0),
        Some([9, 8, 7, 255]),
        "TRIM 裁到唯一不透明像素"
    );
    let info = gfx
        .query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s("T")),
                arg(&table, "CGINFO", "SX", i(1)),
            ],
        )
        .expect("CGINFO query");
    assert_eq!(info.as_int(), Some(1), "TRIM must update layer +0x78 width");
    let info = gfx
        .query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s("T")),
                arg(&table, "CGINFO", "SY", i(1)),
            ],
        )
        .expect("CGINFO query");
    assert_eq!(info.as_int(), Some(1), "TRIM must update layer +0x7c height");
}
