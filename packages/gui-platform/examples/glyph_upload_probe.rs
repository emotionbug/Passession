//! Linux X11 fixture for tools/glyph-upload-probe.py.

use makepad_widgets::makepad_draw::text::{
    font::FontId,
    fonts::Fonts,
    loader::FontDefinition,
    rasterizer::{AtlasKind, RasterizedGlyph},
};
use makepad_widgets::*;
use std::{cell::RefCell, rc::Rc, sync::Arc};

live_design! {
    use makepad_draw::shader::draw_text::DrawText;
    use link::theme::*;

    App = {{App}} {
        window: { title: "Makepad glyph upload probe", inner_size: vec2(440, 150) }
        pass: { clear_color: #102030 }
        text: <DrawText> {
            text_style: <THEME_FONT_REGULAR> { font_size: 34.0 }
            color: #ffffff
        }
    }
}

app_main!(App);

fn main() {
    app_main();
}

#[derive(Live, LiveHook)]
struct App {
    #[live]
    window: WindowHandle,
    #[live]
    pass: Pass,
    #[live]
    text: DrawText,
    #[live]
    list: DrawList2d,
    #[rust]
    advance: Timer,
    #[rust]
    stage: usize,
    #[rust]
    reference: bool,
    #[rust]
    direct: bool,
}

impl LiveRegister for App {
    fn live_register(cx: &mut Cx) {
        makepad_widgets::live_design(cx);
    }
}

// Keep the visible glyph coordinates identical in both modes. Place enough
// real, unsampled letters before g to put M and W across a packing seam.
fn position_wrap(cx: &mut Cx2d, text: &DrawText) {
    let dpi = cx.current_dpi_factor() as f32;
    let padding = cx
        .fonts
        .borrow()
        .rasterizer()
        .borrow()
        .sdfer()
        .settings()
        .padding;
    let visible = text.layout(cx, 0.0, 0.0, None, false, Align::default(), "gQMW");
    let [g, q, m, w]: [usize; 4] = std::array::from_fn(|index| {
        let glyph = &visible.rows[0].glyphs[index];
        let scale = if glyph.font_size_in_lpxs * dpi < 32.0 {
            64.0
        } else {
            128.0
        };
        let outline = glyph
            .font
            .glyph_outline_bounds_in_ems(glyph.id, &mut None)
            .unwrap();
        (outline.size.width * scale).ceil() as usize + padding * 2
    });
    let padding = text.layout(
        cx,
        0.0,
        0.0,
        None,
        false,
        Align::default(),
        "abcdefhijklnopqrstuvwxyz",
    );
    for glyph in &padding.rows[0].glyphs {
        let image = glyph.rasterize(glyph.font_size_in_lpxs * dpi).unwrap();
        assert!(matches!(image.atlas_kind, AtlasKind::Grayscale));
        let remaining = image.atlas_size.width - image.atlas_image_bounds.max().x;
        if remaining < g + q + m + w {
            assert!(remaining >= g + q + m);
            return;
        }
    }
    panic!("not enough padding glyphs to reach the row seam");
}

fn paint(
    cx: &mut Cx2d,
    text: &mut DrawText,
    direct: bool,
    x: f64,
    value: &str,
) -> Option<RasterizedGlyph> {
    let layout = text.layout(cx, 0.0, 0.0, None, false, Align::default(), value);
    let glyph = direct.then(|| {
        let glyph = &layout.rows[0].glyphs[0];
        glyph
            .rasterize(glyph.font_size_in_lpxs * cx.current_dpi_factor() as f32)
            .unwrap()
    });
    text.draw_abs_laidout(cx, dvec2(x, 36.0), &layout);
    glyph
}

fn texels(glyph: RasterizedGlyph) -> usize {
    let size = glyph.atlas_image_bounds.size;
    size.width * size.height
}

impl AppMain for App {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        if matches!(event, Event::Startup) {
            self.reference = std::env::var_os("GLYPH_PROBE_FULL").is_some();
            self.direct = std::env::var_os("GLYPH_PROBE_DIRECT").is_some();
            let emoji_path = std::env::var_os("GLYPH_PROBE_EMOJI")
                .expect("set GLYPH_PROBE_EMOJI to NotoColorEmoji.ttf");
            let emoji_id = FontId::from("glyph-upload-probe-emoji");
            let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
            let mut fonts = fonts.borrow_mut();
            fonts.define_font(
                emoji_id,
                FontDefinition {
                    data: Arc::new(std::fs::read(emoji_path).unwrap()),
                    index: 0,
                    variations: Vec::new(),
                    ascender_fudge_in_ems: 0.0,
                    descender_fudge_in_ems: 0.0,
                },
            );
            let family_id = self.text.text_style.font_family.font_family_id();
            let mut family = fonts.font_family_definition(family_id).unwrap().clone();
            family.font_ids.insert(0, emoji_id);
            fonts.redefine_font_family(family_id, family);
            self.window.set_pass(cx, &self.pass);
            self.advance = cx.start_timeout(1.8);
            eprintln!("GLYPH_PROBE_STAGE=0");
        } else if self.advance.is_event(event).is_some() {
            self.stage += 1;
            if self.stage == 3 + usize::from(self.direct) {
                cx.quit();
            } else {
                eprintln!("GLYPH_PROBE_STAGE={}", self.stage);
                cx.redraw_all();
                self.advance = cx.start_timeout(1.8);
            }
        } else if let Event::Draw(event) = event {
            let mut draw = CxDraw::new(cx, event);
            let mut draw_2d = Cx2d::new(&mut draw);
            draw_2d.begin_pass(&self.pass, None);
            self.list.begin_always(&mut draw_2d);
            draw_2d.begin_pass_sized_turtle(Layout::default());
            if self.stage == 0 {
                position_wrap(&mut draw_2d, &self.text);
            }
            let mut glyph = |x, value| paint(&mut draw_2d, &mut self.text, self.direct, x, value);
            let gray = glyph(20.0, "g");
            let color = glyph(230.0, "😀");
            if self.stage == 0 && self.direct {
                eprintln!(
                    "GLYPH_PROBE_INITIAL_BYTES={},{}",
                    texels(gray.unwrap()),
                    texels(color.unwrap()) * 4,
                );
            }
            if self.stage >= 1 {
                glyph(100.0, "Q");
            }
            if self.stage >= 2 {
                glyph(320.0, "🤓");
            }
            if self.stage == 3 {
                let m = glyph(155.0, "M").unwrap();
                let w = glyph(375.0, "W").unwrap();
                assert!(matches!(m.atlas_kind, AtlasKind::Grayscale));
                assert!(matches!(w.atlas_kind, AtlasKind::Grayscale));
                assert_eq!(m.atlas_page, w.atlas_page);
                assert_eq!(w.atlas_image_bounds.origin.x, 0);
                assert!(w.atlas_image_bounds.origin.y > m.atlas_image_bounds.origin.y);
                eprintln!("GLYPH_PROBE_WRAP_BYTES={}", texels(m) + texels(w));
            }
            draw_2d.end_pass_sized_turtle();
            self.list.end(&mut draw_2d);
            draw_2d.end_pass(&self.pass);
            drop(draw_2d);
            drop(draw);

            // CxDraw's destructor has handed the updated CPU atlas pages to
            // the renderer. In the reference run, upload each of them in full.
            if self.reference {
                let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
                for texture in fonts.borrow().atlas_textures() {
                    match texture.get_format(cx) {
                        TextureFormat::VecRu8 { updated, .. } if !updated.is_empty() => {
                            let data = texture.take_vec_u8(cx);
                            texture.put_back_vec_u8(cx, data, None);
                        }
                        TextureFormat::VecBGRAu8_32 { updated, .. } if !updated.is_empty() => {
                            let data = texture.take_vec_u32(cx);
                            texture.put_back_vec_u32(cx, data, None);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}
