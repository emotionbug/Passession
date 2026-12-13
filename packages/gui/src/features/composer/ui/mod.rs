//! Native composer surfaces: the inline composer (`ComposerPanel`), the new-session draft
//! pane (`CreationPanel`) and their overlays (autocomplete, model sheet, forge picker,
//! image preview, fullscreen editor, context window details, tooltips).

pub mod creation_panel;
pub mod draw;
pub mod layout;
pub mod look;
mod markup;
pub mod overlays;
pub mod panel;
mod quick_prompts;
pub mod sheet;

use makepad_widgets::Cx;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn insert_paths(
    cx: &mut Cx,
    input: &mut makepad_widgets::TextInput,
    mut paths: String,
) -> bool {
    if paths.is_empty() {
        return false;
    }
    let selection = input.selection();
    let text = input.text_ref();
    if text[..selection.start().index].ends_with(|ch: char| !ch.is_whitespace()) {
        paths.insert(0, '\n');
    }
    if text[selection.end().index..].starts_with(|ch: char| !ch.is_whitespace()) {
        paths.push('\n');
    }
    input.insert_text(cx, paths, true)
}

pub fn live_design(cx: &mut Cx) {
    draw::live_design(cx);
    panel::live_design(cx);
    creation_panel::live_design(cx);
}
