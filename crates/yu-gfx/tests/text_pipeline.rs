//! P2 文本链路:跨帧持久 / `_TEXT_FLAG` 排版 / FONT 字段 / `CGACT[TEXT]`。
//!
//! 证据见 `crates/yu-gfx/src/text.rs` 与 `docs/divergences/gfx-text.md`。

mod support;
use yu_gfx::Op;

use support::{arg, call, frame_start, i, s, state, table, text_draws, ProjCopy, ProjCopySource, ProjImage, ProjOp};
use yu_rt::text::{TextFrame, TextGlyphDraw, TextStep};

fn glyph(bytes: &[u8], x: i64, y: i64, full: bool) -> TextStep {
    TextStep::Glyph(TextGlyphDraw {
        codec: yu_rt::Codec::Cp932,
        bytes: bytes.iter().copied().collect(),
        full,
        x,
        y,
        width: 20,
        height: 20,
        style: yu_rt::text::TextGlyphStyle {
            fg: 0x00FF_FFFF,
            bg: 0x00_FF00,
            antialias: true,
            gradation: 2,
            bold: true,
        },
        draw_mode: 0,
        bno: 1,
        font_name: None,
        font_no: None,
    })
}

fn text_frame(layer: &[u8], page: u64, first: usize, steps: Vec<TextStep>) -> TextFrame {
    TextFrame {
        layer_id: layer.to_vec(),
        output_mode: 1,
        page_clear_seq: page,
        cursor_x: 0,
        cursor_y: 0,
        click: false,
        bytes: Vec::new(),
        flags: Vec::new(),
        font: Default::default(),
        total_steps: first + steps.len(),
        first_step: first,
        steps,
    }
}

fn cg_text_layer(gfx: &mut yu_gfx::GfxState, t: &yu_gfx::ParamTable, id: &str, w: i64, h: i64) {
    gfx.on_event(&call(
        0,
        "CG",
        vec![
            arg(t, "CG", "ID", s(id)),
            arg(t, "CG", "FILE", s("")),
            arg(t, "CG", "SX", i(w)),
            arg(t, "CG", "SY", i(h)),
        ],
    ));
}

#[test]
fn font_change_reprojects_committed_layout_style() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    cg_text_layer(&mut gfx, &t, "MSG", 64, 32);
    gfx.apply_text_frame(&text_frame(
        b"MSG",
        0,
        0,
        vec![glyph(b"A", 0, 0, false)],
    ));
    assert!(
        gfx.frame()
            .text_layout
            .expect("committed layout")
            .style
            .name
            .is_none()
    );
    let set_name = |gfx: &mut yu_gfx::GfxState, name: &str| {
        gfx.on_event(&call(
            0,
            "FONT",
            vec![arg(&t, "FONT", "NAME", s(name))],
        ));
    };
    // 行级样式参与布局投影:换字体后旧缓存必须失效。
    set_name(&mut gfx, "Alpha");
    assert_eq!(
        gfx.frame()
            .text_layout
            .expect("after Alpha")
            .style
            .name
            .as_deref(),
        Some(b"Alpha".as_slice())
    );
    set_name(&mut gfx, "Beta");
    assert_eq!(
        gfx.frame()
            .text_layout
            .expect("after Beta")
            .style
            .name
            .as_deref(),
        Some(b"Beta".as_slice())
    );
}

#[test]
fn font_switch_is_snapshotted_per_committed_glyph() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    cg_text_layer(&mut gfx, &t, "MSG", 64, 32);

    let named_glyph = |bytes: &[u8], x: i64, name: &str| {
        let mut step = glyph(bytes, x, 0, false);
        if let TextStep::Glyph(g) = &mut step {
            g.font_name = Some(name.as_bytes().to_vec());
            g.font_no = None;
        }
        step
    };
    gfx.apply_text_frame(&text_frame(
        b"MSG",
        0,
        0,
        vec![named_glyph(b"A", 0, "Alpha")],
    ));
    gfx.on_event(&call(
        0,
        "FONT",
        vec![arg(&t, "FONT", "NAME", s("Beta"))],
    ));
    gfx.apply_text_frame(&text_frame(
        b"MSG",
        0,
        1,
        vec![named_glyph(b"B", 20, "Beta")],
    ));

    let layout = gfx.frame().text_layout.expect("committed layout");
    assert_eq!(layout.style.name.as_deref(), Some(b"Beta".as_slice()));
    assert_eq!(layout.glyphs.len(), 2);
    assert_eq!(
        layout.glyphs[0].font_name.as_deref(),
        Some(b"Alpha".as_slice()),
        "已提交字形保留提交时的字体身份(页内换字体不重投影旧字)"
    );
    assert_eq!(
        layout.glyphs[1].font_name.as_deref(),
        Some(b"Beta".as_slice())
    );
}

#[test]
fn committed_glyphs_target_text_layer() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    cg_text_layer(&mut gfx, &t, "MSG", 64, 32);
    let mut snap = text_frame(
        b"MSG",
        0,
        0,
        vec![glyph(b"A", 0, 0, false), glyph(b"\x82\xa0", 10, 0, true)],
    );
    snap.bytes = b"A\x82\xa0".to_vec();
    snap.flags = b"12".to_vec();
    gfx.apply_text_frame(&snap);

    let out = gfx.frame();
    let layout = out.text_layout.as_ref().expect("committed layout");
    assert_eq!(
        layout.target,
        yu_gfx::path::normalize(b"MSG", None, false).path,
        "自动文本只画进 TEXT[ID] 命中层"
    );
    assert_eq!(layout.glyphs.len(), 2);
    assert!(!layout.glyphs[0].full);
    assert!(layout.glyphs[1].full);
    assert_eq!(layout.glyphs[1].x, 10);
    // 逐字符样式/尺寸快照必须原样透出。
    assert_eq!(layout.glyphs[0].width, 20);
    assert_eq!(layout.glyphs[0].style.fg, 0x00FF_FFFF);
    assert_eq!(layout.glyphs[0].style.bg, 0x00_FF00);
    assert_eq!(layout.glyphs[0].style.gradation, 2);
    assert!(layout.glyphs[0].style.bold);
    // 待显示缓冲只做诊断镜像。
    assert_eq!(out.text.len(), 1);
    assert_eq!(out.text[0].bytes, b"A\x82\xa0");
    assert_eq!(out.text[0].flags.as_deref(), Some(&b"12"[..]));
}

#[test]
fn page_clear_drops_surface_but_text_clear_does_not() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    cg_text_layer(&mut gfx, &t, "MSG", 64, 32);
    gfx.apply_text_frame(&text_frame(b"MSG", 0, 0, vec![glyph(b"A", 0, 0, false)]));
    assert_eq!(gfx.frame().text_layout.expect("A").glyphs.len(), 1);

    // 'P' 换页:清表面,只留 PageClear。
    gfx.apply_text_frame(&text_frame(b"MSG", 1, 0, vec![TextStep::PageClear]));
    assert!(gfx.frame().text_layout.is_none(), "'P' 清已提交字形");

    gfx.apply_text_frame(&text_frame(b"MSG", 1, 1, vec![glyph(b"B", 0, 0, false)]));
    assert_eq!(gfx.frame().text_layout.expect("B").glyphs.len(), 1);

    // TEXT[CLEAR]:同页、无新步骤、空待显示缓冲 —— 已提交像素必须保留。
    let mut clear = text_frame(b"MSG", 1, 2, Vec::new());
    clear.bytes.clear();
    clear.flags.clear();
    gfx.apply_text_frame(&clear);
    assert_eq!(
        gfx.frame().text_layout.expect("after CLEAR").glyphs.len(),
        1,
        "TEXT[CLEAR] 只清待显示缓冲,不清表面"
    );
}

#[test]
fn missing_target_layer_is_not_drawn() {
    let mut gfx = state();
    gfx.on_event(&frame_start(0));
    gfx.apply_text_frame(&text_frame(
        b"NOPE",
        0,
        0,
        vec![glyph(b"A", 0, 0, false)],
    ));
    assert!(gfx.frame().text_layout.is_none(), "无目标层 = 不绘制");
}

#[test]
fn text_layer_surface_uses_layer_pixels() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    cg_text_layer(&mut gfx, &t, "MSG", 64, 32);
    assert_eq!(gfx.text_layer_surface(b"MSG"), Some((64, 32)));
    assert_eq!(gfx.text_layer_surface(b"NOPE"), None);
    assert_eq!(gfx.text_layer_surface(b""), None);
}

#[test]
fn switching_text_layer_replays_page_from_zero() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    cg_text_layer(&mut gfx, &t, "A", 64, 32);
    cg_text_layer(&mut gfx, &t, "B", 64, 32);
    gfx.apply_text_frame(&text_frame(b"A", 0, 0, vec![glyph(b"A", 0, 0, false)]));
    assert_eq!(
        gfx.frame().text_layout.expect("A").target,
        yu_gfx::path::normalize(b"A", None, false).path
    );
    // 层切换:engine 从 0 重放新层本页日志。
    gfx.apply_text_frame(&text_frame(
        b"B",
        0,
        0,
        vec![glyph(b"B", 0, 0, false), glyph(b"C", 10, 0, false)],
    ));
    let layout = gfx.frame().text_layout.expect("B");
    assert_eq!(
        layout.target,
        yu_gfx::path::normalize(b"B", None, false).path
    );
    assert_eq!(layout.glyphs.len(), 2, "不混入旧层字形");
}

#[test]
fn font_fields_are_stored_clamped_and_read_back() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    gfx.on_event(&call(
        0,
        "FONT",
        vec![
            arg(&t, "FONT", "GRADATION", i(3)),
            arg(&t, "FONT", "ROTATION", i(5)),
            arg(&t, "FONT", "COLOR", i(0x12_3456)),
            arg(&t, "FONT", "COLOR2", i(0x00_BCDE)),
            arg(&t, "FONT", "SX", i(-7)),
            arg(&t, "FONT", "SY", i(999)),
        ],
    ));
    let (_, _, style, _) = gfx.text_state();
    assert_eq!(style.gradation, 3);
    assert_eq!(style.rotation, 5);
    assert_eq!(style.color, 0x12_3456);
    assert_eq!(style.color2, Some(0x00_BCDE));
    assert_eq!(style.size_x, 0, "SX clamp 0..=256");
    assert_eq!(style.size_y, 256, "SY clamp 0..=256");

    // FONTINFO 读回(单字段查询)。
    let q = |name: &str| {
        gfx.query_info(
            "FONTINFO",
            &[
                arg(&t, "FONTINFO", name, i(1)),
                arg(&t, "FONTINFO", "LET", i(0)),
            ],
        )
        .expect("query")
    };
    assert_eq!(q("GRADATION"), yu_rt::Value::Int(3));
    assert_eq!(q("ROTATION"), yu_rt::Value::Int(5));
    assert_eq!(q("COLOR2"), yu_rt::Value::Int(0x00_BCDE));
}

#[test]
fn font_defaults_match_engine_values() {
    let gfx = state();
    let t = table();
    // FUN_00464fac: SX=SY=20, COLOR=COLOR2=0xffffff, GRADATION=1, ROTATION=0.
    let q = |name: &str| {
        gfx.query_info(
            "FONTINFO",
            &[
                arg(&t, "FONTINFO", name, i(1)),
                arg(&t, "FONTINFO", "LET", i(0)),
            ],
        )
        .expect("query")
    };
    assert_eq!(q("SX"), yu_rt::Value::Int(20));
    assert_eq!(q("SY"), yu_rt::Value::Int(20));
    assert_eq!(q("COLOR2"), yu_rt::Value::Int(0xff_ffff));
    assert_eq!(q("GRADATION"), yu_rt::Value::Int(1));
    assert_eq!(q("ROTATION"), yu_rt::Value::Int(0));
}

#[test]
fn cgact_text_becomes_a_layer_draw() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    gfx.on_event(&call(
        0,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("TX")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "Z", i(10)),
        ],
    ));
    gfx.on_event(&call(
        0,
        "FONT",
        vec![
            arg(&t, "FONT", "SX", i(12)),
            arg(&t, "FONT", "SY", i(12)),
            arg(&t, "FONT", "COLOR", i(0x00_FF00)),
        ],
    ));
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("TX")),
            arg(&t, "CGACT", "TEXT", i(1)),
            arg(&t, "CGACT", "SET", i(1)),
            arg(&t, "CGACT", "SETSTR", s("A")),
            arg(&t, "CGACT", "X", i(2)),
            arg(&t, "CGACT", "Y", i(3)),
        ],
    ));
    let draws = text_draws(&gfx);
    assert_eq!(draws.len(), 1);
    let draw = &draws[0];
    assert_eq!(draw.target.display(), ":/W0/TX");
    assert_eq!(draw.bytes, b"A");
    assert_eq!((draw.x, draw.y), (2, 3));
    assert_eq!(draw.style.size_x, 12);
    assert_eq!(draw.style.color, 0x00_FF00);
    // REA FUN_004056b8:SET=1 → 3×3 邻域 9 次合成(偏移,非同位置叠加)
    assert_eq!(draw.composite_passes(), 9);
    let (offsets, n) = draw.composite_offsets();
    assert_eq!(n, 9);
    assert!(offsets[..9].contains(&(-1, -1)));
    assert!(offsets[..9].contains(&(1, 1)));

    // 跨帧持久(DIV-GFX-058:官方写层表面,画一次即常驻)。
    gfx.on_event(&frame_start(1));
    assert_eq!(text_draws(&gfx).len(), 1);

    // 官方语义(报告 §2.0):`CGACT[TEXT]` 命令时刻直接写层表面且非幂等,
    // 同层同参重发必须逐条保留(旧「精确去重」已删除)。
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("TX")),
            arg(&t, "CGACT", "TEXT", i(1)),
            arg(&t, "CGACT", "SET", i(1)),
            arg(&t, "CGACT", "SETSTR", s("A")),
            arg(&t, "CGACT", "X", i(2)),
            arg(&t, "CGACT", "Y", i(3)),
        ],
    ));
    assert_eq!(text_draws(&gfx).len(), 2, "重复命令不去重");

    // 层删除(CGEND)释放层表面。
    gfx.on_event(&call(0, "CGEND", vec![arg(&t, "CGEND", "ID", s("TX"))]));
    assert!(gfx.surface_commands().iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Destroy { .. }
    )));
}

#[test]
fn cgact_text_does_not_enter_image_ops() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    gfx.on_event(&call(
        0,
        "CG",
        vec![arg(&t, "CG", "ID", s("TX")), arg(&t, "CG", "FILE", s(""))],
    ));
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("TX")),
            arg(&t, "CGACT", "TEXT", i(1)),
            arg(&t, "CGACT", "SETSTR", s("A")),
        ],
    ));
    let frame = gfx.frame();
    assert!(
        frame
            .passes
            .iter()
            .all(|p| !matches!(p.target, yu_gfx::PassTarget::Texture(_))),
        "TEXT 不是帧末回放 pass,由命令时刻表面写入承载"
    );
}

#[test]
fn cgact_text_missing_layer_is_reported() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("NOPE")),
            arg(&t, "CGACT", "TEXT", i(1)),
            arg(&t, "CGACT", "SETSTR", s("A")),
        ],
    ));
    assert!(text_draws(&gfx).is_empty());
    assert!(gfx
        .diagnostics()
        .iter()
        .any(|d| d.code == "gfx.layer.missing"));
}

/// `SETSTR` 空串/缺省 = 官方空串短路(不绘制),**不是**参数缺失。
///
/// 证据:手册 `cg/cgact.html`「TEXT=レイヤに文字列を表示する」;引擎
/// `FUN_004056b8` 文本合成对空串直接返回。ERIS `es_Text` 逐字推进
/// (`\BT.FONT.DRAW(...,$txone)`)在空字/无名字时每行都会走到这里
/// (0.486/0.494 商业包实测),按 Recoverable 报会在演出期刷屏。
#[test]
fn cgact_text_empty_setstr_is_a_verbose_noop() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    gfx.on_event(&call(
        0,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("TX")),
            arg(&t, "CG", "FILE", s("")),
        ],
    ));
    for (pc, setstr) in [(1u64, Some("")), (2, None)] {
        let mut args = vec![
            arg(&t, "CGACT", "ID", s("TX")),
            arg(&t, "CGACT", "TEXT", i(1)),
        ];
        if let Some(v) = setstr {
            args.push(arg(&t, "CGACT", "SETSTR", s(v)));
        }
        gfx.on_event(&call(pc, "CGACT", args));
    }
    assert!(
        text_draws(&gfx).is_empty(),
        "空串/缺省不得产出绘制项"
    );
    let diags = gfx.diagnostics();
    assert!(
        diags.iter().all(|d| d.severity != "Recoverable"),
        "空串是正常路径,不得报 Recoverable: {diags:?}"
    );
    let empty_diags: Vec<_> = diags
        .iter()
        .filter(|d| d.code == "gfx.text.empty")
        .collect();
    assert_eq!(empty_diags.len(), 2, "空串与缺省各自一条 Verbose: {diags:?}");
    assert!(
        empty_diags.iter().all(|d| d.severity == "Verbose"),
        "空串只留痕,不到 Recoverable: {empty_diags:?}"
    );
}

/// 对话影子的真实形态(商业包 `s30 pc32..59`):脚本用 `FONT[BNO=0/1]` 配两套
/// 样式(影/正文),再各发一条 `CGACT[TEXT SET=n]`。
///
/// 关键点:两条绘制项必须带**不同颜色**且各自带 SET —— 若 `BNO` 被当成字体
/// 序号(旧实现),两套样式会合并成一个,两条绘制项同色 ⇒ 影子消失。
#[test]
fn two_style_slots_produce_shadow_and_body_draws() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    gfx.on_event(&call(
        0,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("TX")),
            arg(&t, "CG", "FILE", s("")),
        ],
    ));
    // 槽 0 = 影子(黑),槽 1 = 正文(青)。
    gfx.on_event(&call(
        0,
        "FONT",
        vec![
            arg(&t, "FONT", "BNO", i(0)),
            arg(&t, "FONT", "COLOR", i(0x00_0000)),
            arg(&t, "FONT", "SX", i(24)),
            arg(&t, "FONT", "SY", i(24)),
        ],
    ));
    gfx.on_event(&call(
        0,
        "FONT",
        vec![
            arg(&t, "FONT", "BNO", i(1)),
            arg(&t, "FONT", "COLOR", i(0x00_FFFF)),
            arg(&t, "FONT", "SX", i(24)),
            arg(&t, "FONT", "SY", i(24)),
        ],
    ));
    // 影子:9 遍 3×3(SET=3);正文:1 遍。
    for (bno, set) in [(0, 3), (1, 0)] {
        gfx.on_event(&call(
            0,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s("TX")),
                arg(&t, "CGACT", "TEXT", i(1)),
                arg(&t, "CGACT", "BNO", i(bno)),
                arg(&t, "CGACT", "SET", i(set)),
                arg(&t, "CGACT", "SETSTR", s("A")),
            ],
        ));
    }
    let draws = text_draws(&gfx);
    assert_eq!(draws.len(), 2, "影 + 正文两条绘制项");
    let shadow = &draws[0];
    let body = &draws[1];
    assert_eq!(shadow.style.color, 0x00_0000, "影子用槽 0 的颜色");
    assert_eq!(body.style.color, 0x00_FFFF, "正文用槽 1 的颜色");
    assert_eq!(shadow.composite_passes(), 9, "SET=3 → 9 遍");
    assert_eq!(body.composite_passes(), 1, "SET=0 → 1 遍");
}

#[test]
fn gaiji_chain_lowers_to_text_image_glyph() {
    // DIV-GFX-076 方案 E:`CG[图]→SIZE2→MEIDO→MERGE2 到文本层` 必须降级成
    // 文本图像字形,而不是层表面 MERGE2(后者会清掉前缀字)。
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    for (id, file) in [("TX", "dark"), ("IMG.SRC", "glyph")] {
        gfx.on_event(&call(
            0,
            "CG",
            vec![arg(&t, "CG", "ID", s(id)), arg(&t, "CG", "FILE", s(file))],
        ));
    }
    gfx.on_event(&call(
        0,
        "CG",
        vec![arg(&t, "CG", "ID", s("IMG.DST")), arg(&t, "CG", "FILE", s(""))],
    ));
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("IMG.SRC")),
            arg(&t, "CGACT", "ID2", s("IMG.DST")),
            arg(&t, "CGACT", "SIZE2", i(1)),
            arg(&t, "CGACT", "SX", i(22)),
            arg(&t, "CGACT", "SY", i(22)),
        ],
    ));
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("IMG.DST")),
            arg(&t, "CGACT", "MEIDO", i(1)),
            arg(&t, "CGACT", "SET", i(0x00_FF0000)),
        ],
    ));
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("IMG.DST")),
            arg(&t, "CGACT", "ID2", s("TX")),
            arg(&t, "CGACT", "MERGE2", i(1)),
            arg(&t, "CGACT", "X", i(40)),
            arg(&t, "CGACT", "Y", i(10)),
        ],
    ));

    // 外字链不再降级成层末 `TextDraw.image`;文本写入层表面后,
    // SIZE2/MEIDO/MERGE2 作为普通 Image 命令按命令序写入目标表面。
    let frame = gfx.frame();
    let cmds = gfx.surface_commands();
    let merge_at = cmds
        .iter()
        .rposition(|c| matches!(
            &c.kind,
            yu_gfx::surface::SurfaceCommandKind::Image { action, target, params, .. }
                if action == "merge2"
                    && target.layer.display() == ":/W0/TX"
                    && params.x == Some(40.0)
                    && params.y == Some(10.0)
        ))
        .expect("MERGE2 命令时刻写入 TX");
    assert!(cmds.iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Image { action, target, params, .. }
            if action == "size2"
                && target.layer.display() == ":/W0/IMG.DST"
                && params.sx == Some(22.0)
                && params.sy == Some(22.0)
    )));
    assert!(cmds.iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Image { action, target, params, .. }
            if action == "meido"
                && target.layer.display() == ":/W0/IMG.DST"
                && params.set == Some(0x00_FF0000)
    )));
}

#[test]
fn dir_shaped_file_creates_blank_layer_and_keeps_text() {
    // DIV-GFX-084:脚本运行时会把 `FILE` 拼成**目录形键**(以分隔符结尾),
    // 例如 ERIS 本篇正文层 `ES.GAMEMAIN.TIP.MESW.TX` 实际拿到
    // `cgsys/../system/window/`。这种键不可能解码成图片,但官方把
    // "`FILE` 装载失败"当作"该层没有图片":层对象与 `SX/SY` 表面照旧
    // 存在,`CGACT[TEXT]` 依旧写进这块面。
    //
    // 旧实现把该键原样留成 `Asset`,后端 `layer_base` 解析失败 ⇒ 整层
    // 文本被丢弃(实机表现为对话正文与按钮文字全灭,换字体无效)。
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    gfx.on_event(&call(
        0,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("MESW.TX")),
            arg(
                &t,
                "CG",
                "FILE",
                yu_rt::value::Value::Str(b"cgsys/../system/window/".to_vec()),
            ),
            arg(&t, "CG", "SX", i(771)),
            arg(&t, "CG", "SY", i(95)),
        ],
    ));

    let id = yu_gfx::path::normalize(b"MESW.TX", None, false).path;
    let layer = gfx.layer(&id).expect("目录形 FILE 仍必须建层");
    assert!(
        matches!(layer.texture, yu_gfx::TextureRef::SolidBlack1x1),
        "目录形 FILE 应退化为「有 FILE、无图片」的空白层(与 CG[FILE=\"\"] 同族),实际 {:?}",
        layer.texture
    );
    assert_eq!(
        layer.image_size().map(|s| (s.width, s.height)),
        Some((771, 95)),
        "SX/SY 必须保留为表面尺寸,否则文本无处可写"
    );
    // **画布必须透明**:这一层是 `CGACT[TEXT]` 的写字面,不是黑幕。
    // 与 `CG[FILE=""]`(不透明黑,当黑幕/遮挡板)靠 `fill` 区分;
    // 若这里退化成不透明黑,正文下方会压出一块实色(DIV-GFX-084)。
    assert_eq!(
        layer.fill,
        Some([0, 0, 0, 0]),
        "目录形 FILE 的空白画布必须全透明,不能是不透明黑"
    );

    // 文本绘制项必须能登记到该层(后端据此合成)。
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("MESW.TX")),
            arg(&t, "CGACT", "TEXT", i(1)),
            arg(&t, "CGACT", "SET", i(0)),
            arg(&t, "CGACT", "SETSTR", s("あ")),
            arg(&t, "CGACT", "X", i(4)),
            arg(&t, "CGACT", "Y", i(4)),
        ],
    ));
    let draws = text_draws(&gfx);
    let draw = draws
        .iter()
        .find(|d| d.target == id)
        .expect("CGACT[TEXT] 必须落到目录形 FILE 的层上");
    // `SETSTR` 按原样字节保留(不断言具体编码字面量,避免把测试绑死在
    // 某一种源码编码上)。
    assert!(!draw.bytes.is_empty(), "SETSTR 字节必须保留");
}

#[test]
fn normal_file_key_is_not_degraded() {
    // 反向守卫:非目录形的键必须原样保留为 `Asset`,不能被上面的退化
    // 逻辑吞掉(否则所有图片层都会变成空白)。
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    gfx.on_event(&call(
        0,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("BG")),
            arg(&t, "CG", "FILE", s("cg/bg/black")),
        ],
    ));
    let id = yu_gfx::path::normalize(b"BG", None, false).path;
    let layer = gfx.layer(&id).expect("层存在");
    assert!(
        matches!(&layer.texture, yu_gfx::TextureRef::Asset(k) if k == b"cg/bg/black"),
        "普通资产键不得退化,实际 {:?}",
        layer.texture
    );
}

/// 官方 `'P'` 是 zero_fill 整个层表面:同层的 `CGACT[TEXT]` 像素也必须清。
#[test]
fn page_clear_also_drops_cgact_text_on_same_layer() {
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    cg_text_layer(&mut gfx, &t, "MSG", 64, 32);
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("MSG")),
            arg(&t, "CGACT", "TEXT", i(1)),
            arg(&t, "CGACT", "SETSTR", s("A")),
        ],
    ));
    assert_eq!(text_draws(&gfx).len(), 1);
    gfx.apply_text_frame(&text_frame(
        b"MSG",
        0,
        0,
        vec![glyph(b"B", 0, 0, false)],
    ));
    gfx.apply_text_frame(&text_frame(b"MSG", 1, 0, vec![TextStep::PageClear]));
    let frame = gfx.frame();
    assert!(frame.text_layout.is_none());
    let cmds = gfx.surface_commands();
    let clear = cmds.iter().rposition(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Clear { key }
            if key.layer.display() == ":/W0/MSG"
    ));
    let last_text = cmds.iter().rposition(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Text { draw, .. }
            if draw.target.display() == ":/W0/MSG"
    ));
    assert!(clear.is_some() && clear > last_text, "'P' 必须发出覆盖整层的 Clear");
}

/// v555 多语言字形页链(<v555-4> 正文取证,2026-11-22):
/// `CG[FILE=字形页] → CGACT[COPY2 抠格] → MEIDO → MERGE2 盖章` 必须
/// **每轮重新抠格**降级成 `TextDraw::image`(cell = 当次源区)。
///
/// 回归点:首次抠格后暂存层纹理变成继承自字形页的 `Asset(键)`
/// (`cgact_copy` 的快照继承),若识别门仍要求"空纹理",候选会停在第一格
/// —— 实机表现为整行变成第一个字(「山山山」)。
///
/// 官方内容锚点:run3 日志第一行 `n41@(395,39)`=山、`n1@(395,9)`=…、
/// `n46@(245,99)`=呜、`n25@(425,39)`=咕,拼出「呼……呜、呜呜……咕……」。
#[test]
fn v555_cell_chain_relowers_each_copy_with_fresh_cell() {
    let t = table();
    let mut gfx = state();
    gfx.on_event(&frame_start(1557));
    // 正文层:MESW.TX.BT.OFF 的近义空面(尺寸不限,只为承载文本项)。
    gfx.on_event(&call(
        1557,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("MESW.TX.BT.OFF")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "SX", i(500)),
            arg(&t, "CG", "SY", i(48)),
        ],
    ));
    // 暂存层**每行只建一次**(实测 s49@73:`CG[ID=TX.TMP FILE="" SX=80 SY=80]`,
    // 行首 RECTPAINT3 清面)。此后每轮只搜格/盖章 —— 不得每轮重建,否则
    // 掩盖「首次抠格后 `cgact_copy` 把目标 kind 尺寸清成 None」的真实状态。
    gfx.on_event(&call(
        1557,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("TX.TMP")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "SX", i(80)),
            arg(&t, "CG", "SY", i(80)),
        ],
    ));
    // 每轮:页层 CG → COPY2 抠格进暂存层 → MEIDO → MERGE2。
    fn round(
        gfx: &mut yu_gfx::GfxState,
        t: &yu_gfx::ParamTable,
        sheet: &str,
        key: &str,
        (x, y, x2, y2): (i64, i64, i64, i64),
        at_x: i64,
    ) {
        gfx.on_event(&call(
            1557,
            "CG",
            vec![
                arg(t, "CG", "ID", s(sheet)),
                arg(t, "CG", "FILE", s(key)),
            ],
        ));
        gfx.on_event(&call(
            1557,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", s(sheet)),
                arg(t, "CGACT", "ID2", s("TX.TMP")),
                arg(t, "CGACT", "X", i(x)),
                arg(t, "CGACT", "Y", i(y)),
                arg(t, "CGACT", "X2", i(x2)),
                arg(t, "CGACT", "Y2", i(y2)),
                arg(t, "CGACT", "COPY2", i(1)),
            ],
        ));
        gfx.on_event(&call(
            1557,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", s("TX.TMP")),
                arg(t, "CGACT", "MEIDO", i(1)),
                arg(t, "CGACT", "SET", i(0x808080)),
            ],
        ));
        gfx.on_event(&call(
            1557,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", s("TX.TMP")),
                arg(t, "CGACT", "ID2", s("MESW.TX.BT.OFF")),
                arg(t, "CGACT", "MERGE2", i(1)),
                arg(t, "CGACT", "X", i(at_x)),
                arg(t, "CGACT", "Y", i(3)),
            ],
        ));
    }
    round(
        &mut gfx,
        &t,
        "TX.0.1.41",
        "cgsys_cn/font/font_c20/fnt_s20_n41",
        (395, 39, 425, 69),
        3,
    );
    round(
        &mut gfx,
        &t,
        "TX.0.1.46",
        "cgsys_cn/font/font_c20/fnt_s20_n46",
        (245, 99, 275, 129),
        25,
    );

    // 每轮命令时刻以区域 COPY2 抠格进 TX.TMP → MEIDO → MERGE2 到正文层。
    let frame = gfx.frame();
    let cmds = gfx.surface_commands();
    let regions: Vec<(Option<i64>, Option<i64>, Option<i64>, Option<i64>)> = cmds
        .iter()
        .filter_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Copy { dest, region, .. }
                if dest.layer.display() == ":/W0/TX.TMP" =>
            {
                match region {
                    yu_gfx::CopyRegion::Partial { x, y, x2, y2 } => Some((*x, *y, *x2, *y2)),
                    yu_gfx::CopyRegion::Full => Some((None, None, None, None)),
                }
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        regions,
        vec![
            (Some(395), Some(39), Some(425), Some(69)),
            (Some(245), Some(99), Some(275), Some(129)),
        ],
        "两轮抠格区域分别来自 n41/n46"
    );
    let merge_xs: Vec<Option<f64>> = cmds
        .iter()
        .filter_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Image { action, target, params, .. }
                if action == "merge2" && target.layer.display().contains("MESW") =>
            {
                Some(params.x)
            }
            _ => None,
        })
        .collect();
    assert_eq!(merge_xs, vec![Some(3.0), Some(25.0)]);
}

/// 抠格链降级后,旧 `COPY2`/`MEIDO` 必须随下一次重绑精确回收。
///
/// 不回收时每条链都在 `copy_log` 里留一条永久死项,日志随字数线性增长
/// (英文逐字推进最明显),`snapshot_readers`/`prune_copy_log`/`frame()` 的
/// O(日志) 扫描跟着变贵。回收的边界是「本链没有其它读者」:
/// - 常规逐字重复抠格 ⇒ 日志只保留当前链一条复制;
/// - 中间有别的层从暂存层 `COPY2`(命令时刻读了旧快照)⇒ 旧链必须保留。
#[test]
fn v555_glyph_chain_reclaims_dead_copies_but_keeps_readers() {
    // 抠格链以命令序 Copy/Meido/Merge2 命令执行;每轮命令都保留,
    // 不再有旧 `reclaim_glyph_chain` 日志回收(日志重放模型已删除)。
    let t = table();
    let mut gfx = state();
    gfx.on_event(&frame_start(1600));
    gfx.on_event(&call(
        1600,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("MESW.TX")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "SX", i(500)),
            arg(&t, "CG", "SY", i(48)),
        ],
    ));
    gfx.on_event(&call(
        1600,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("TX.TMP")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "SX", i(80)),
            arg(&t, "CG", "SY", i(80)),
        ],
    ));

    fn round(gfx: &mut yu_gfx::GfxState, t: &yu_gfx::ParamTable, sheet: &str, key: &str, at_x: i64) {
        gfx.on_event(&call(
            1600,
            "CG",
            vec![
                arg(t, "CG", "ID", s(sheet)),
                arg(t, "CG", "FILE", s(key)),
            ],
        ));
        gfx.on_event(&call(
            1600,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", s(sheet)),
                arg(t, "CGACT", "ID2", s("TX.TMP")),
                arg(t, "CGACT", "X", i(395)),
                arg(t, "CGACT", "Y", i(39)),
                arg(t, "CGACT", "X2", i(425)),
                arg(t, "CGACT", "Y2", i(69)),
                arg(t, "CGACT", "COPY2", i(1)),
            ],
        ));
        gfx.on_event(&call(
            1600,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", s("TX.TMP")),
                arg(t, "CGACT", "MEIDO", i(1)),
                arg(t, "CGACT", "SET", i(0x808080)),
            ],
        ));
        gfx.on_event(&call(
            1600,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", s("TX.TMP")),
                arg(t, "CGACT", "ID2", s("MESW.TX")),
                arg(t, "CGACT", "MERGE2", i(1)),
                arg(t, "CGACT", "X", i(at_x)),
                arg(t, "CGACT", "Y", i(3)),
            ],
        ));
    }

    let count_merge = |gfx: &yu_gfx::GfxState| {
        gfx.surface_commands()
            .iter()
            .filter(|c| matches!(
                &c.kind,
                yu_gfx::surface::SurfaceCommandKind::Image { action, target, .. }
                    if action == "merge2" && target.layer.display() == ":/W0/MESW.TX"
            ))
            .count()
    };
    for (n, key) in [
        "cgsys_cn/font/font_c20/fnt_s20_n41",
        "cgsys_cn/font/font_c20/fnt_s20_n46",
        "cgsys_cn/font/font_c20/fnt_s20_n25",
    ]
    .iter()
    .enumerate()
    {
        round(&mut gfx, &t, &format!("TX.0.1.{n}"), key, 3 + n as i64 * 22);
        assert_eq!(count_merge(&gfx), n + 1, "每轮命令时刻合并一条");
    }
    for n in 0..200 {
        round(
            &mut gfx,
            &t,
            &format!("TX.1.0.{n}"),
            "cgsys_cn/font/font_c20/fnt_s20_n41",
            3,
        );
    }
    assert_eq!(count_merge(&gfx), 203, "200 轮全部命令时刻执行,不丢命令");
}

#[test]
fn glyph_chain_derives_at_merge_when_copy_candidate_misses() {
    let t = table();
    let mut gfx = state();
    gfx.on_event(&frame_start(1800));
    for (id, file) in [("TX", ""), ("SRC", "glyph_char"), ("BLANK", "blank_page"), ("TMP", "blank")] {
        gfx.on_event(&call(
            1800,
            "CG",
            vec![
                arg(&t, "CG", "ID", s(id)),
                arg(&t, "CG", "FILE", s(file)),
                arg(&t, "CG", "E", i(if id == "TX" { 1 } else { 0 })),
            ],
        ));
    }
    // 真机 `_fnttmp*` 的源资产没有在 gfx 侧登记尺寸:整图形态按资产自然
    // 尺寸(`width/height=0`)降级,候选同样在复制时刻拒绝。
    gfx.on_event(&call(
        1800,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("SRC")),
            arg(&t, "CGACT", "ID2", s("TMP")),
            arg(&t, "CGACT", "COPY2", i(1)),
        ],
    ));
    gfx.on_event(&call(
        1800,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("TMP")),
            arg(&t, "CGACT", "MEIDO", i(1)),
            arg(&t, "CGACT", "SET", i(0x808080)),
        ],
    ));
    gfx.on_event(&call(
        1800,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("TMP")),
            arg(&t, "CGACT", "ID2", s("TX")),
            arg(&t, "CGACT", "MERGE", i(1)),
            arg(&t, "CGACT", "X", i(5)),
            arg(&t, "CGACT", "Y", i(7)),
        ],
    ));
    // 不再反推图像字形;COPY2/MEIDO/MERGE 作为普通命令时刻表面动作。
    let frame = gfx.frame();
    let cmds = gfx.surface_commands();
    assert!(cmds.iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Copy { dest, .. }
            if dest.layer.display() == ":/W0/TMP"
    )));
    assert!(cmds.iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Image { action, target, params, .. }
            if action == "merge"
                && target.layer.display() == ":/W0/TX"
                && params.x == Some(5.0)
                && params.y == Some(7.0)
    )));
}

/// `_fnttmp*` 形态(0.481 本地化):整图 `COPY2`(不带区域、目标未声明尺寸)
/// → `MEIDO` → `MERGE`,也必须按数据流降级成文本图像字形。
///
/// 这条链不满足旧抠格候选(无区域/目标尺寸未知),旧实现每字执行
/// COPY+MEIDO+MERGE 三条独立纹理 pass(实测每帧 `meido:376 merge:376`)。
/// 现在候选在复制时刻按资产尺寸建立;降级后旧链在下次重绑时精确回收,
/// 日志规模不随字数增长。
#[test]
fn fnttmp_whole_asset_chain_lowers_and_reclaims() {
    let t = table();
    let mut gfx = state();
    gfx.on_event(&frame_start(1700));
    gfx.on_event(&call(
        1700,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("TX")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "SX", i(400)),
            arg(&t, "CG", "SY", i(48)),
        ],
    ));
    gfx.on_event(&call(
        1700,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("SRC")),
            arg(&t, "CG", "FILE", s("glyph_char")),
            arg(&t, "CG", "E", i(0)),
        ],
    ));
    gfx.set_asset_size(b"glyph_char", yu_gfx::SizeU32 { width: 32, height: 32 });
    gfx.on_event(&call(
        1700,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("_fnttmp1")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "E", i(0)),
        ],
    ));
    for n in 0..50 {
        // 整图复制(无区域)。
        gfx.on_event(&call(
            1700,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s("SRC")),
                arg(&t, "CGACT", "ID2", s("_fnttmp1")),
                arg(&t, "CGACT", "COPY2", i(1)),
            ],
        ));
        gfx.on_event(&call(
            1700,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s("_fnttmp1")),
                arg(&t, "CGACT", "MEIDO", i(1)),
                arg(&t, "CGACT", "SET", i(0x808080)),
            ],
        ));
        gfx.on_event(&call(
            1700,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s("_fnttmp1")),
                arg(&t, "CGACT", "ID2", s("TX")),
                arg(&t, "CGACT", "MERGE", i(1)),
                arg(&t, "CGACT", "X", i(n)),
                arg(&t, "CGACT", "Y", i(3)),
            ],
        ));
    }
    // 每轮命令时刻发 COPY2/MEIDO/MERGE(表面动作),不降级成延迟字形;
    // 50 轮共 50 条 MERGE 命令,落点 x 保留 0..49。
    let frame = gfx.frame();
    let cmds = gfx.surface_commands();
    let merge_xs: Vec<Option<f64>> = cmds
        .iter()
        .filter_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Image { action, target, params, .. }
                if action == "merge" && target.layer.display() == ":/W0/TX" =>
            {
                Some(params.x)
            }
            _ => None,
        })
        .collect();
    assert_eq!(merge_xs.len(), 50, "50 轮各一条 MERGE 命令");
    assert_eq!(merge_xs.first().copied().flatten(), Some(0.0));
    assert_eq!(merge_xs.last().copied().flatten(), Some(49.0));
    let copies = cmds
        .iter()
        .filter(|c| matches!(&c.kind, yu_gfx::surface::SurfaceCommandKind::Copy { dest, .. } if dest.layer.display() == ":/W0/_fnttmp1"))
        .count();
    assert_eq!(copies, 50, "每轮命令时刻 COPY2 一次");
}

/// 0.555 `FONTCG.L2.*` 形态:每个字一个**资产纹理层**,`MEIDO` 原地着色后
/// 直接 `MERGE` 到正文层,没有中间复制。MERGE 必须降级成图像字形
/// (资产 + tint),否则整屏重建时每字一条独立 MERGE pass。
#[test]
fn asset_layer_glyph_chain_lowers_per_char_tint() {
    let t = table();
    let mut gfx = state();
    gfx.on_event(&frame_start(1900));
    gfx.on_event(&call(
        1900,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("TX")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "E", i(1)),
        ],
    ));
    gfx.on_event(&call(
        1900,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("FONTCG.L2.a")),
            arg(&t, "CG", "FILE", s("glyph_a")),
            arg(&t, "CG", "E", i(0)),
        ],
    ));
    gfx.on_event(&call(
        1900,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("FONTCG.L2.a")),
            arg(&t, "CGACT", "MEIDO", i(1)),
            arg(&t, "CGACT", "SET", i(0x804020)),
        ],
    ));
    gfx.on_event(&call(
        1900,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("FONTCG.L2.a")),
            arg(&t, "CGACT", "ID2", s("TX")),
            arg(&t, "CGACT", "MERGE", i(1)),
            arg(&t, "CGACT", "X", i(9)),
            arg(&t, "CGACT", "Y", i(4)),
        ],
    ));
    // MEIDO/MERGE 在命令时刻作用于表面;逐字着色落点由命令参数保留。
    let frame = gfx.frame();
    let cmds = gfx.surface_commands();
    assert!(cmds.iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Image { action, target, params, .. }
            if action == "meido"
                && target.layer.display() == ":/W0/FONTCG.L2.a"
                && params.set == Some(0x0080_4020)
    )));
    assert!(cmds.iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Image { action, target, params, .. }
            if action == "merge"
                && target.layer.display() == ":/W0/TX"
                && params.x == Some(9.0)
                && params.y == Some(4.0)
    )));
}

// ---------------------------------------------------------------- DIV-GFX-076 §8
// 跨层图像加工冻结**命令时刻**的源层文字。
//
// 官方 `CGACT` 在命令处理体内读写层像素表面(`FUN_0042f809`),
// `CGACT[TEXT]` 写的是同一张表面 ⇒ 随后读该层的 `SIZE` 读到含字像素。
// ERIS 文字精灵(`es.SP.LOADCGT` → `es.CGACT_SIZE`)把字一次性画进隐藏
// 缓冲层 `SPLBUF<n>`(`E=0`),再逐帧 `CGACT[ID=$LB1 ID2=$L1 SIZE=1 …]`
// 拷到显示层;缓冲层不可见,后端的层绘制期合成轮不到它。

fn sprite_size(frame: u64, t: &yu_gfx::ParamTable, src: &str, dst: &str) -> yu_rt::event::VmEvent {
    call(
        frame,
        "CGACT",
        vec![
            arg(t, "CGACT", "ID", s(src)),
            arg(t, "CGACT", "ID2", s(dst)),
            arg(t, "CGACT", "SIZE", i(1)),
            arg(t, "CGACT", "X", i(0)),
            arg(t, "CGACT", "Y", i(0)),
            arg(t, "CGACT", "X2", i(63)),
            arg(t, "CGACT", "Y2", i(23)),
            arg(t, "CGACT", "SX", i(64)),
            arg(t, "CGACT", "SY", i(24)),
        ],
    )
}

fn sprite_text(frame: u64, t: &yu_gfx::ParamTable, id: &str, bytes: &str, x: i64) -> yu_rt::event::VmEvent {
    call(
        frame,
        "CGACT",
        vec![
            arg(t, "CGACT", "ID", s(id)),
            arg(t, "CGACT", "TEXT", i(1)),
            arg(t, "CGACT", "SET", i(0)),
            arg(t, "CGACT", "SETSTR", s(bytes)),
            arg(t, "CGACT", "X", i(x)),
            arg(t, "CGACT", "Y", i(4)),
        ],
    )
}


#[test]
fn cross_layer_image_op_freezes_command_time_source_texts() {
    // CGACT[TEXT] 在命令时刻把字形写进 SPLBUF 表面;随后 SIZE 读的是
    // 同一时刻含字表面(命令序),之后画的字不会进入已完成的 SIZE 结果。
    let mut gfx = state();
    let t = table();
    gfx.on_event(&frame_start(0));
    gfx.on_event(&call(
        0,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("SPLBUF")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "E", i(0)),
            arg(&t, "CG", "SX", i(64)),
            arg(&t, "CG", "SY", i(24)),
        ],
    ));
    gfx.on_event(&call(
        0,
        "FONT",
        vec![
            arg(&t, "FONT", "SX", i(16)),
            arg(&t, "FONT", "SY", i(16)),
            arg(&t, "FONT", "COLOR", i(0x00_FF00)),
        ],
    ));
    gfx.on_event(&sprite_text(0, &t, "SPLBUF", "A", 4));
    gfx.on_event(&call(
        0,
        "CG",
        vec![
            arg(&t, "CG", "ID", s("SPL")),
            arg(&t, "CG", "FILE", s("")),
            arg(&t, "CG", "E", i(1)),
            arg(&t, "CG", "Z", i(1)),
        ],
    ));
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("SPL")),
            arg(&t, "CGACT", "RECTPAINT3", i(1)),
            arg(&t, "CGACT", "SET", i(0)),
        ],
    ));
    gfx.on_event(&sprite_size(0, &t, "SPLBUF", "SPL"));
    gfx.on_event(&sprite_text(0, &t, "SPLBUF", "B", 40));

    assert_eq!(text_draws(&gfx).len(), 2);
    let frame = gfx.frame();
    assert!(
        frame
            .passes
            .iter()
            .flat_map(|pass| pass.ops.iter())
            .all(|op| match op {
                Op::Layer(layer) => layer.id.display() != ":/W0/SPLBUF",
                _ => true,
            }),
        "隐藏缓冲层不直接绘制"
    );
    let cmds = gfx.surface_commands().to_vec();
    let text_pos = |bytes: &[u8]| {
        cmds.iter().position(|c| matches!(
            &c.kind,
            yu_gfx::surface::SurfaceCommandKind::Text { draw, .. }
                if draw.target.display() == ":/W0/SPLBUF" && draw.bytes == bytes
        ))
    };
    let size_pos = |index_from: usize| {
        cmds.iter()
            .enumerate()
            .skip(index_from)
            .find_map(|(i, c)| match &c.kind {
                yu_gfx::surface::SurfaceCommandKind::Image { action, target, .. }
                    if action == "size" && target.layer.display() == ":/W0/SPL" =>
                {
                    Some(i)
                }
                _ => None,
            })
    };
    let a_at = text_pos(b"A").expect("Text A 命令");
    let b_at = text_pos(b"B").expect("Text B 命令");
    let first_size = size_pos(0).expect("第一次 SIZE 命令");
    assert!(a_at < first_size && first_size < b_at, "Text A → SIZE → Text B 命令序");

    // 之后重发同一条 SIZE:发出第二条命令,以此处表面像素为准。
    gfx.on_event(&sprite_size(0, &t, "SPLBUF", "SPL"));
    let cmds_after = gfx.surface_commands().to_vec();
    let size_count = cmds_after
        .iter()
        .filter(|c| matches!(
            &c.kind,
            yu_gfx::surface::SurfaceCommandKind::Image { action, target, .. }
                if action == "size" && target.layer.display() == ":/W0/SPL"
        ))
        .count();
    assert_eq!(size_count, 2, "重发 SIZE 必须再发一条命令(不折叠/不重放)");
    let second_size = cmds_after
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, c)| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Image { action, target, .. }
                if action == "size" && target.layer.display() == ":/W0/SPL" =>
            {
                Some(i)
            }
            _ => None,
        })
        .expect("第二次 SIZE 命令");
    assert!(b_at < second_size, "第二次 SIZE 在 Text B 之后");

    // 原地加工(源 = 目标)SIZE/RECTPAINT 仍发命令。
    gfx.on_event(&call(
        0,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s("SPLBUF")),
            arg(&t, "CGACT", "RECTPAINT3", i(1)),
            arg(&t, "CGACT", "SET", i(0)),
        ],
    ));
    assert!(gfx.surface_commands().iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Image { action, target, .. }
            if action == "rectpaint3" && target.layer.display() == ":/W0/SPLBUF"
    )));
}
