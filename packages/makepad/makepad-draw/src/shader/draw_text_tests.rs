use super::*;

live_design! {
    use link::shaders::*;
    ExtendedDrawText = {{ExtendedDrawText}} {
        focus: 0.25,
        hover: 0.75,
    }
    BundledFonts = {{BundledFonts}} {
        family: {
            split = font("crate://self/../makepad-widgets/resources/IBMPlexSans-Text.ttf",
                         "crate://self/../makepad-widgets/resources/IBMPlexSans-Italic.ttf", 0.0, 0.0),
            unresolved = font("crate://self/../makepad-widgets/resources/IBMPlexSans-Text.ttf",
                              "crate://missing_font_crate/second.bin", 0.1, 0.0),
            fallback = font("crate://self/../makepad-widgets/resources/IBMPlexSans-Text.ttf", 0.0, 0.0)
        }
    }
}

#[derive(Live, LiveHook, LiveRegister)]
struct BundledFonts {
    #[live]
    family: FontFamily,
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn missing_split_font_keeps_the_next_face_and_its_shared_bytes() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    crate::live_design(&mut cx);
    live_design(&mut cx);
    BundledFonts::register_main_module(&mut cx);
    cx.live_expand();
    cx.live_scan_dependencies();
    cx.native_load_dependencies();

    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/../makepad-widgets/resources/");
    let regular = format!("{directory}IBMPlexSans-Text.ttf");
    let italic = format!("{directory}IBMPlexSans-Italic.ttf");
    let original = cx.get_dependency(&regular).unwrap();
    cx.live_scan_dependencies();
    let parts = [Arc::new(regular.clone()), Arc::new(italic.clone())];
    let joined = font_data(&mut cx, &parts, 0, &[]).unwrap();
    let removed = cx.take_dependency(&italic).unwrap();
    assert_eq!(
        joined.split_at(original.len()),
        (original.as_slice(), removed.as_slice())
    );
    assert!(cx.get_dependency(&italic).is_err());
    let face = font_data(&mut cx, &parts[..1], 0, &[]).unwrap();
    assert!(Arc::ptr_eq(&original, &face));

    let family = BundledFonts::new_local(&mut cx).family.font_family_id();
    let fonts = cx.get_global::<Rc<RefCell<Fonts>>>();
    let mut fonts = fonts.borrow_mut();
    let [id] = *fonts
        .font_family_definition(family)
        .unwrap()
        .font_ids
        .as_slice()
    else {
        panic!("only the intact face should be registered");
    };
    assert!(fonts.get_or_load_font(id).unwrap().units_per_em() > 0.0);
}

#[derive(Live, LiveHook, LiveRegister)]
#[repr(C)]
struct ExtendedDrawText {
    #[deref]
    draw_super: DrawText,
    #[live]
    focus: f32,
    #[live]
    hover: f32,
}

#[test]
fn native_text_subclasses_upload_their_authored_instance_values() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    crate::live_design(&mut cx);
    live_design(&mut cx);
    ExtendedDrawText::register_main_module(&mut cx);
    cx.live_expand();
    let text = ExtendedDrawText::new_local(&mut cx);
    assert!(text.draw_vars.draw_shader.is_some());
    let instances = text.draw_vars.as_slice();
    // Reflection places the derived fields after 19 DrawText floats and
    // one alignment slot, not after any unreflected Rust-only state.
    assert_eq!(instances.len(), 22);
    assert_eq!(instances[20], 0.25);
    assert_eq!(instances[21], 0.75);
}
