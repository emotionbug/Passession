//! `CreationPanel`: the new-session draft pane (Flutter `PanelTarget(kind: 'draft')` in
//! `AgentPanel`: an empty stage above the composer, which switches provider, model, mode and
//! features and creates the agent on submit). The shell allocates the usable viewport;
//! child panels must not reserve system-bar or keyboard space again.

use crate::common::UiContext;
use crate::common::file_drop::FileDropZone;
use crate::common::paint::{Font, Painter, TextSpec, rect};
use crate::features::composer::controller::ComposerTarget;
use crate::features::composer::creation::StartingChat;
use crate::features::composer::i18n::t as tr;
use makepad_widgets::*;

use super::panel::{ComposerPanelWidgetExt, ComposerPanelWidgetRefExt};

live_design! {
    use link::theme::*;
    use link::widgets::*;
    use crate::common::file_drop::FileDropZone;
    use crate::common::paint::PsessPainter;
    use crate::features::composer::ui::panel::ComposerPanel;

    pub CreationPanelBase = {{CreationPanel}} {}
    pub CreationPanel = <CreationPanelBase> {
        width: Fill, height: Fill,
        flow: Down,
        composer = <ComposerPanel> {}
        starting: <PsessPainter> {}
        file_drop: <FileDropZone> {}
    }
}

#[derive(Live, LiveHook, Widget)]
pub struct CreationPanel {
    #[deref]
    view: View,
    #[live]
    starting: Painter,
    /// composer/draft/workspace-tab.tsx: the whole draft pane takes dropped files.
    #[live]
    file_drop: FileDropZone,
}

impl StartingChat<'_> {
    pub fn draw(
        &self,
        cx: &mut Cx2d,
        ui: &UiContext,
        painter: &mut Painter,
        bounds: Rect,
        connected: bool,
    ) {
        let p = crate::theme::palette(ui);
        let t = crate::theme::typography(ui);
        let width = (bounds.size.x - 48.0).min(820.0);
        let left = bounds.pos.x + (bounds.size.x - width) * 0.5;
        let small = TextSpec::new(Font::Regular, t.ui_size(13.0), p.muted);
        let line = painter.line_height(cx, small).max(18.0);
        if width < 48.0 || bounds.size.y < line {
            return;
        }
        // Makepad batches by primitive, not by individual call. Reserve the
        // background before drawing any text, including the status line.
        painter.new_layer(cx);
        let bottom = bounds.pos.y + bounds.size.y;
        let status = (bottom - line - 24.0).max(bounds.pos.y);
        let label = tr(if connected {
            "agentPanel.states.startingSession"
        } else {
            "agentPanel.states.reconnecting"
        });
        painter.icon(cx, rect(left, status, 16.0, line), "clock", 15.0, p.muted);
        painter.text_in(
            cx,
            rect(left + 22.0, status, width - 22.0, line),
            small,
            &label,
            0.0,
        );

        let has_attachment = !self.attachment.is_empty();
        if !has_attachment && self.prompt.is_empty() {
            return;
        }
        let attachment_h = if has_attachment { line + 8.0 } else { 0.0 };
        let available = status - bounds.pos.y - 48.0 - attachment_h;
        let text = TextSpec::new(Font::Regular, t.content_font_size, p.foreground);
        let max_width = width - 32.0;
        let prefix = self.prompt.as_ref();
        let (mut text_width, mut text_height) = (0.0, 0.0);
        let mut single = false;
        if !prefix.is_empty() {
            let layout = painter.layout(cx, text, prefix, Some(max_width));
            text_height = layout.size_in_lpxs.height as f64;
            single = self.truncated || text_height > available;
            if single {
                text_width = max_width;
                text_height = painter.line_height(cx, text);
            } else {
                text_width = layout.size_in_lpxs.width as f64;
            }
        }
        if text_height > available {
            return;
        }
        if has_attachment {
            text_width = text_width.max(painter.measure(cx, small, &self.attachment).x + 22.0);
        }
        let w = text_width.min(max_width) + 32.0;
        let h = text_height + attachment_h + 32.0;
        let x = left + width - w;
        let y = status - h - 16.0;
        painter.fill(cx, rect(x, y, w, h), p.surface3, 16.0);
        if has_attachment {
            painter.icon(
                cx,
                rect(x + 16.0, y + 16.0, 16.0, line),
                "paperclip",
                14.0,
                p.muted,
            );
            painter.text_in(
                cx,
                rect(x + 38.0, y + 16.0, w - 54.0, line),
                small,
                &self.attachment,
                0.0,
            );
        }
        let pos = dvec2(x + 16.0, y + 16.0 + attachment_h);
        if single {
            painter.text_in(
                cx,
                rect(pos.x, pos.y, max_width, text_height),
                text,
                prefix,
                0.0,
            );
        } else if !prefix.is_empty() {
            painter.paragraph(cx, pos, max_width, text, prefix);
        }
    }
}

impl Widget for CreationPanel {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let composer = self.view.composer_panel(id!(composer));
        if let Some(ui) = scope.data.get_mut::<crate::common::UiContext>()
            && let Some(paths) = self.file_drop.handle_event(
                cx,
                event,
                composer.accepts_file_drop(ui.activity.visible),
            )
        {
            composer.drop_files(cx, ui, paths);
        }
        self.view.handle_event(cx, event, scope);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, Layout::flow_down());
        let rect = cx.turtle().rect();
        let composer = self.view.widget(id!(composer));
        let _ = composer.draw_walk(cx, scope, Walk::abs_rect(rect));
        // Sending removes the attachment tray; use this frame's measured dock
        // so the first bubble doesn't jump when its height changes.
        if let Some(inner) = composer.as_composer_panel().borrow()
            && let Some(ctl) = inner.st.ctl.as_ref()
            && ctl.sending()
            && let Some(ui) = scope.data.get::<UiContext>()
        {
            let draft = ctl.draft_fields();
            let mut stage = rect;
            stage.size.y -= composer.area().rect(cx).size.y;
            StartingChat::from_message(&draft["pending"]).draw(
                cx,
                ui,
                &mut self.starting,
                stage,
                ctl.connected(),
            );
        }
        // The drop backdrop covers the stage and the composer.
        self.file_drop.draw(cx, rect);
        cx.end_turtle();
        DrawStep::done()
    }
}

impl CreationPanelRef {
    pub(crate) fn composer_consumes_escape(&self, cx: &Cx, event: &Event) -> bool {
        self.borrow().is_some_and(|panel| {
            panel
                .view
                .composer_panel(id!(composer))
                .consumes_escape(cx, event)
        })
    }

    pub fn set_target(&self, cx: &mut Cx, target: ComposerTarget) {
        if let Some(inner) = self.borrow() {
            inner
                .view
                .composer_panel(id!(composer))
                .set_target(cx, target);
        }
    }
}
