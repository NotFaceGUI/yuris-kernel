//! FreeType backend smoke tests against the host's installed font.
//!
//! Missing system fonts are explicitly skipped; `YURIS_REQUIRE_SAMPLES=1`
//! turns that skip into a hard failure.

use yu_font::cache::CacheLimits;
use yu_font::{code, FontRenderer, FontSource, StylePolicy, TextStyle};

fn load_source() -> Option<FontSource> {
    match FontSource::load_system_fonts() {
        Ok(source) => Some(source),
        Err(diag) => {
            if std::env::var_os("YURIS_REQUIRE_SAMPLES").is_some_and(|v| v != "0" && !v.is_empty()) {
                panic!("no system font for FreeType tests: {diag}");
            }
            println!("SKIP[font-freetype] {diag}");
            None
        }
    }
}

fn setup() -> Option<(FontSource, yu_font::FaceId, FontRenderer)> {
    let source = load_source()?;
    let face = source.default_face().ok()?;
    let renderer = FontRenderer::new(
        FontSource::load_system_fonts().ok()?,
        CacheLimits::default(),
        Box::new(yu_font_freetype::FreeTypeRasterizer::new()),
    );
    Some((source, face, renderer))
}

#[test]
fn rasterizes_ascii_kana_and_is_deterministic() {
    let Some((_source, face, mut renderer)) = setup() else {
        return;
    };
    let style = TextStyle::engine_default(face);
    for ch in ['A', 'あ', '漢'] {
        let a = renderer
            .render_glyph(ch, &style, StylePolicy::Strict)
            .expect("glyph must rasterize");
        assert!(a.width > 0 && a.height > 0, "U+{:04X} has ink", ch as u32);
        assert!(a.advance > 0, "U+{:04X} has advance", ch as u32);
        assert!(a.alpha_mass() > 0);
        let b = renderer
            .render_glyph(ch, &style, StylePolicy::Strict)
            .expect("cached glyph must rasterize");
        assert_eq!(a.hash64(), b.hash64(), "deterministic glyph hash");
    }
}

#[test]
fn missing_glyph_is_explicit_diag() {
    let Some((_source, face, mut renderer)) = setup() else {
        return;
    };
    let style = TextStyle::engine_default(face);
    let err = renderer
        .render_glyph('\u{10FFFF}', &style, StylePolicy::Strict)
        .unwrap_err();
    assert_eq!(err.code, code::font::GLYPH_MISSING);
}

#[test]
fn bold_and_italic_change_shape() {
    let Some((_source, face, mut renderer)) = setup() else {
        return;
    };
    let normal = TextStyle::engine_default(face);
    let mut bold = normal.clone();
    bold.bold = true;
    let a = renderer
        .render_glyph('漢', &normal, StylePolicy::Strict)
        .unwrap();
    let b = renderer
        .render_glyph('漢', &bold, StylePolicy::Reference)
        .unwrap();
    assert!(
        b.alpha_mass() > a.alpha_mass(),
        "bold must add ink ({} -> {})",
        a.alpha_mass(),
        b.alpha_mass()
    );

    let mut italic = normal.clone();
    italic.italic = yu_font::Italic::Synthetic { degrees: 12.0 };
    let c = renderer
        .render_glyph('A', &normal, StylePolicy::Reference)
        .unwrap();
    let d = renderer
        .render_glyph('A', &italic, StylePolicy::Reference)
        .unwrap();
    assert_ne!(c.hash64(), d.hash64(), "italic shear must change shape");
    assert!(d.width >= c.width, "shear should not shrink the box");
}
