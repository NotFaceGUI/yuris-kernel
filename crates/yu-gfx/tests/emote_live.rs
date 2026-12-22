//! E-mote（kind==2）层必须保持实时外部画面绑定。
//!
//! - `CGACT[COPY2]` 写目标表面，但官方仍保留图层种类/玩家绑定；
//!   脚本 `es.SP.INFO.CHANGE` 用它把过渡缓冲复制回 `$LIDBUF`。
//! - 加载期 `CGACT[MEIDO]`/`SAIDO` 不能以普通图像加工方式烘到外部层上；
//!   着色由每帧 `FMD` 驱动 `SetColor`。

mod support;

use support::*;
use yu_gfx::{GfxState, LayerId, PsbProbe, SizeU32, TextureRef};
use yu_rt::event::VmEvent;
use yu_rt::value::Value;

struct ModelProbe;

impl PsbProbe for ModelProbe {
    fn probe_layer(
        &mut self,
        _layer: &LayerId,
        _seq: u64,
        _asset: &[u8],
        _size: Option<SizeU32>,
    ) -> Option<SizeU32> {
        Some(SizeU32 {
            width: 800,
            height: 1080,
        })
    }
}

fn state_with_probe() -> GfxState {
    let mut gfx = state();
    gfx.set_psb_probe(Box::new(ModelProbe));
    gfx
}

fn cg_psb(gfx: &mut GfxState, frame: u64, id: &str, file: &str) {
    let t = table();
    gfx.consume_events(&[
        if frame == 1 {
            frame_start(frame)
        } else {
            VmEvent::FrameStart { frame }
        },
        call(
            frame,
            "CG",
            vec![
                arg(&t, "CG", "ID", s(id)),
                arg(&t, "CG", "FILE", s(file)),
                arg(&t, "CG", "E", i(1)),
                arg(&t, "CG", "A", i(256)),
            ],
        ),
    ]);
}

fn tex_of(gfx: &GfxState, id: &str) -> Value {
    let t = table();
    gfx.query_info(
        "CGINFO",
        &[
            arg(&t, "CGINFO", "ID", s(id)),
            arg(&t, "CGINFO", "TEX", i(1)),
        ],
    )
    .expect("TEX query")
}

fn frame_layer<'a>(frame: &'a yu_gfx::CompositorFrame, id: &str) -> &'a yu_gfx::Layer {
    let want = LayerId::new(format!(":/W0/{id}").into_bytes());
    frame
        .layers
        .iter()
        .find(|layer| layer.id == want)
        .map(|layer| layer.as_ref())
        .expect("layer exists")
}

#[test]
fn copy2_into_live_emote_layer_preserves_binding() {
    let mut gfx = state_with_probe();
    cg_psb(&mut gfx, 1, "SPLBUF601", "cg/stand/emote_test.psb");
    cg_psb(&mut gfx, 1, "SPLBUFa601", "cg/stand/emote_test.psb");
    let before_version = surface_version(&gfx, ":/W0/SPLBUF601");
    let before_pixels = layer_pixels(&gfx, ":/W0/SPLBUF601");
    let t = table();
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s("SPLBUFa601")),
                arg(&t, "CGACT", "ID2", s("SPLBUF601")),
                arg(&t, "CGACT", "COPY2", i(1)),
            ],
        ),
        frame_end(1),
    ]);

    let frame = gfx.frame();
    let layer = frame_layer(&frame, "SPLBUF601");
    assert!(layer.emote, "COPY2 不得把活跃 E-mote 目标降级为普通图层");
    assert_eq!(
        layer.texture,
        TextureRef::Asset(b"cg/stand/emote_test.psb".to_vec()),
        "COPY2 不得用静态快照替换 E-mote 玩家的实时纹理绑定"
    );
    assert_eq!(
        tex_of(&gfx, "SPLBUF601"),
        Value::Int(2),
        "CGINFO[TEX] 必须继续返回 E-mote 种类码 2"
    );
    assert_eq!(
        surface_version(&gfx, ":/W0/SPLBUF601"),
        before_version,
        "E-mote 目标上的 COPY2 不应写入静态表面复制"
    );
    assert_eq!(layer_pixels(&gfx, ":/W0/SPLBUF601"), before_pixels);
}

#[test]
fn meido_on_live_emote_layer_is_not_a_baked_image_op() {
    let mut gfx = state_with_probe();
    cg_psb(&mut gfx, 1, "SPLBUF601", "cg/stand/emote_test.psb");
    let before_version = surface_version(&gfx, ":/W0/SPLBUF601");
    let before_pixels = layer_pixels(&gfx, ":/W0/SPLBUF601");
    let t = table();
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s("SPLBUF601")),
                arg(&t, "CGACT", "MEIDO", i(1)),
                arg(&t, "CGACT", "SET", i(0x50_50_a0)),
            ],
        ),
        frame_end(1),
    ]);

    assert_eq!(
        surface_version(&gfx, ":/W0/SPLBUF601"),
        before_version,
        "E-mote 层的 MEIDO 必须由每帧 FMD 驱动，不能写成普通表面加工"
    );
    assert_eq!(layer_pixels(&gfx, ":/W0/SPLBUF601"), before_pixels);
    let frame = gfx.frame();
    let layer = frame_layer(&frame, "SPLBUF601");
    assert!(layer.emote);
    assert_eq!(
        layer.texture,
        TextureRef::Asset(b"cg/stand/emote_test.psb".to_vec())
    );
    assert_eq!(tex_of(&gfx, "SPLBUF601"), Value::Int(2));
}

#[test]
fn meido_on_regular_image_layer_is_still_recorded() {
    let t = table();
    let mut gfx = state();
    seed_asset(&gfx, b"cg/normal.png", 1, 1, vec![200, 100, 50, 255]);
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&t, "CG", "ID", s("IMG")),
                arg(&t, "CG", "FILE", s("cg/normal.png")),
            ],
        ),
    ]);
    let before_version = surface_version(&gfx, ":/W0/IMG").expect("IMG surface");
    let before = layer_pixels(&gfx, ":/W0/IMG").expect("IMG pixels");
    assert_eq!(before.rgba, vec![200, 100, 50, 255]);
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s("IMG")),
                arg(&t, "CGACT", "MEIDO", i(1)),
                arg(&t, "CGACT", "SET", i(0x40_40_40)),
            ],
        ),
        frame_end(1),
    ]);
    let after_version = surface_version(&gfx, ":/W0/IMG").expect("IMG surface after");
    let after = layer_pixels(&gfx, ":/W0/IMG").expect("IMG pixels after");
    assert_ne!(
        after_version, before_version,
        "普通图像层的 MEIDO 仍需命令时刻执行"
    );
    assert_eq!(
        after.rgba,
        vec![100, 50, 25, 255],
        "MEIDO SET=0x404040 按半增益着色"
    );
}

#[test]
fn fmd_reaches_live_emote_layer_after_copy2() {
    let mut gfx = state_with_probe();
    cg_psb(&mut gfx, 1, "SPLBUF601", "cg/stand/emote_test.psb");
    cg_psb(&mut gfx, 1, "SPLBUFa601", "cg/stand/emote_test.psb");
    let t = table();
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s("SPLBUFa601")),
                arg(&t, "CGACT", "ID2", s("SPLBUF601")),
                arg(&t, "CGACT", "COPY2", i(1)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&t, "CG", "ID", s("SPLBUF601")),
                arg(&t, "CG", "FSD", i(128)),
                arg(&t, "CG", "FMD", i(0x50_50_a0)),
            ],
        ),
        frame_end(1),
    ]);
    let frame = gfx.frame();
    let layer = frame_layer(&frame, "SPLBUF601");
    assert!(layer.emote);
    assert_eq!(
        layer.texture,
        TextureRef::Asset(b"cg/stand/emote_test.psb".to_vec())
    );
    assert_eq!(layer.transform.affine.md, 0x50_50_a0);
    assert_eq!(tex_of(&gfx, "SPLBUF601"), Value::Int(2));
}

fn frame_end(frame: u64) -> VmEvent {
    VmEvent::FrameEnd { frame }
}
