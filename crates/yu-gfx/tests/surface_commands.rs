//! 表面命令序回归:命令时刻发出的 SurfaceCommand 必须可观测且顺序正确。

mod support;
use support::*;
use yu_gfx::surface::{SurfaceCommandKind, SurfaceSource};
use yu_gfx::CopyKind;

#[test]
fn command_time_surface_sequence_covers_cg_copy_text_image_swap_destroy() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(1, "CG", vec![arg(&table, "CG", "ID", s("A")), arg(&table, "CG", "FILE", s("a"))]),
        call(1, "CG", vec![arg(&table, "CG", "ID", s("B")), arg(&table, "CG", "FILE", s("b"))]),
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
        // 文本与图像命令交错
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "TEXT", i(1)),
                arg(&table, "CGACT", "ID", s("B")),
                arg(&table, "CGACT", "SETSTR", s("x")),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "MEIDO", i(1)),
                arg(&table, "CGACT", "ID", s("B")),
                arg(&table, "CGACT", "SET", i(128)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "SWAP2", i(1)),
                arg(&table, "CGACT", "ID", s("A")),
                arg(&table, "CGACT", "ID2", s("B")),
            ],
        ),
        call(1, "CGEND", vec![arg(&table, "CGEND", "ID", s("A"))]),
        frame_end(1),
    ]);
    let cmds = gfx.surface_commands();
    let kinds: Vec<&'static str> = cmds
        .iter()
        .map(|c| match &c.kind {
            SurfaceCommandKind::Create { .. } => "create",
            SurfaceCommandKind::ResetBase { .. } => "reset",
            SurfaceCommandKind::Clear { .. } => "clear",
            SurfaceCommandKind::Destroy { .. } => "destroy",
            SurfaceCommandKind::Copy { .. } => "copy",
            SurfaceCommandKind::Image { .. } => "image",
            SurfaceCommandKind::Text { .. } => "text",
            SurfaceCommandKind::TextGlyph { .. } => "text_glyph",
            SurfaceCommandKind::Swap { .. } => "swap",
            SurfaceCommandKind::Load { .. } => "load",
            SurfaceCommandKind::Present { .. } => "present",
        })
        .collect();
    // 文本与 MEIDO 必须按真实命令序相邻:Text 在 Image 之前。
    let text_at = kinds.iter().position(|k| *k == "text").expect("text command");
    let image_at = kinds.iter().position(|k| *k == "image").expect("image command");
    assert!(text_at < image_at, "text 必须先于其后的 MEIDO: {kinds:?}");
    assert!(kinds.contains(&"copy"), "COPY2 必须发 Copy: {kinds:?}");
    assert!(kinds.contains(&"swap"), "SWAP2 必须发 Swap: {kinds:?}");
    assert!(kinds.contains(&"destroy"), "CGEND 必须发 Destroy: {kinds:?}");

    // Copy 语义:目标独立、源为命令时刻层键、类型为 Copy2。
    let copy = cmds
        .iter()
        .find_map(|c| match &c.kind {
            SurfaceCommandKind::Copy { dest, source, kind, .. } => Some((dest, source, *kind)),
            _ => None,
        })
        .expect("copy");
    assert_eq!(copy.0.layer, yu_gfx::LayerId::new(b":/W0/B".to_vec()));
    assert!(matches!(copy.1, SurfaceSource::Layer(_)));
    assert_eq!(copy.2, CopyKind::Copy2);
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
        call(1, "CG", vec![arg(&table, "CG", "ID", s("T")), arg(&table, "CG", "FILE", s(""))]),
        text_cmd(),
        text_cmd(),
        frame_end(1),
    ]);
    let n = gfx
        .surface_commands()
        .iter()
        .filter(|c| matches!(c.kind, SurfaceCommandKind::Text { .. }))
        .count();
    assert_eq!(n, 2, "官方 CGACT[TEXT] 非幂等,两次相同命令必须逐条记录");
}

#[test]
fn trim_surface_size_is_fed_back_to_layer_rectangle() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use yu_gfx::host::SurfaceDriver;
    use yu_gfx::surface::{SurfaceAck, SurfaceCommand, SurfaceVersionId};
    use yu_gfx::{GfxHost, SizeU32};
    use yu_rt::event::{Domain, GraphicsHost};

    struct TrimDriver;
    impl SurfaceDriver for TrimDriver {
        fn apply_surface(
            &mut self,
            _cmd: &SurfaceCommand,
            _state: &yu_gfx::GfxState,
        ) -> Result<SurfaceAck, yu_log::Diag> {
            Ok(SurfaceAck {
                version: SurfaceVersionId(1),
            })
        }
        fn applied_surface_size(&mut self, cmd: &SurfaceCommand) -> Option<SizeU32> {
            matches!(
                &cmd.kind,
                SurfaceCommandKind::Image { action, .. } if action == "trim"
            )
            .then_some(SizeU32 {
                width: 1,
                height: 1,
            })
        }
    }

    let table = table();
    let state = Rc::new(RefCell::new(state()));
    let mut host = GfxHost::new(Rc::clone(&state));
    host.set_surface_driver(Box::new(TrimDriver));
    let event = call(
        1,
        "CG",
        vec![
            arg(&table, "CG", "ID", s("T")),
            arg(&table, "CG", "FILE", s("")),
            arg(&table, "CG", "SX", i(4)),
            arg(&table, "CG", "SY", i(4)),
        ],
    );
    host.apply_event(&event);
    // 通过域接口走 CGACT;GfxHost 在同步回调末尾驱动表面命令并回写尺寸。
    let trim_args = [
        arg(&table, "CGACT", "ID", s("T")),
        arg(&table, "CGACT", "TRIM", i(1)),
        arg(&table, "CGACT", "SET", i(15)),
    ];
    host.apply_domain(Domain::Graphics, "CGACT", &trim_args, 1, None, None);
    let info = state
        .borrow()
        .query_info(
            "CGINFO",
            &[
                arg(&table, "CGINFO", "ID", s("T")),
                arg(&table, "CGINFO", "SX", i(1)),
            ],
        )
        .expect("CGINFO query");
    assert_eq!(info.as_int(), Some(1), "TRIM must update layer +0x78 width");
}
