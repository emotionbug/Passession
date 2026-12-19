//! Git Log, selected-file Commit, historical commit diff and pull-request tabs.
//! Each retained tab owns its form/selection and releases read observations.

use super::changes::{ChangesView, OverlayParts};
use super::commit_view::CommitView;
use super::log_view::{LogInputs, LogView};
use super::paint::GitPaint;
use super::pr_view::PrView;
use super::store::{GitStoreChanged, with_store};
use crate::common::{PanelTarget, UiContext, is_compact_layout};
use crate::features::timeline::canvas::ChatKit;
use crate::theme::DrawBox;
use makepad_widgets::*;

enum View {
    Changes(Box<ChangesView>),
    Pr(Box<PrView>),
    Log(Box<LogView>),
    Commit(Box<CommitView>),
}

impl View {
    fn dispose(&mut self, store: &mut super::store::GitStore) {
        match self {
            View::Changes(view) => view.dispose(store),
            View::Pr(view) => view.dispose(store),
            View::Log(view) => view.dispose(store),
            View::Commit(view) => view.dispose(store),
        }
    }

    fn invalidate_media(&mut self, cx: &mut Cx) {
        match self {
            View::Changes(view) => view.invalidate_media(cx),
            View::Pr(view) => view.invalidate_media(cx),
            View::Log(view) => view.invalidate_media(cx),
            View::Commit(view) => view.invalidate_media(cx),
        }
    }
}

#[derive(Live, LiveHook, Widget)]
pub struct GitPanel {
    #[walk]
    walk: Walk,
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    paint: GitPaint,
    #[live]
    overlay_bg: DrawBox,
    #[live]
    input: TextInput,
    /// The Git Log's message search and branches-panel search fields.
    #[live]
    search_input: TextInput,
    #[live]
    branch_input: TextInput,
    #[live]
    commit_input: TextInput,
    /// Draw primitives of the native Markdown painter (pull request bodies).
    #[live]
    chat_kit: ChatKit,
    #[rust(DrawList2d::new(cx))]
    overlay_list: DrawList2d,
    #[rust]
    target: Option<PanelTarget>,
    #[rust]
    visible: bool,
    #[rust]
    view: Option<View>,
    /// A retained view owns reads only from first visible dispatch until hide.
    #[rust]
    attached: bool,
    /// `(files::revision(), timeline images::version())` at the last check.
    #[rust]
    media_revision: (u64, u64),
}

impl Drop for GitPanel {
    fn drop(&mut self) {
        if self.attached
            && let Some(view) = self.view.as_mut()
        {
            with_store(|store| view.dispose(store));
        }
    }
}

impl GitPanel {
    /// Binds the view for the current target once a `UiContext` is available.
    fn ensure_view(&mut self, cx: &mut Cx, ui: &UiContext) {
        if self.attached || !self.visible {
            return;
        }
        let Some(target) = self.target.as_ref() else {
            return;
        };
        self.attached = true;
        if let Some(view) = &mut self.view {
            with_store(|store| match view {
                View::Changes(changes) => changes.controller.resume(ui, store),
                _ => store.acquire_checkout(cx, ui, &target.server_id, &target.cwd),
            });
            return;
        }
        let target = target.clone();
        let view = with_store(|store| {
            if target.kind == "pull_request" {
                View::Pr(Box::new(PrView::new(cx, ui, store, target)))
            } else if target.kind == "git_log" {
                View::Log(Box::new(LogView::new(cx, ui, store, target)))
            } else if target.kind == "git_commit" {
                View::Commit(Box::new(CommitView::new(cx, ui, store, target)))
            } else {
                View::Changes(Box::new(ChangesView::new(cx, ui, store, target)))
            }
        });
        self.view = Some(view);
        self.redraw(cx);
    }

    fn detach(&mut self, cx: &mut Cx) {
        if std::mem::take(&mut self.attached)
            && let Some(view) = self.view.as_mut()
        {
            match view {
                View::Changes(changes) => {
                    changes.close_overlay(cx);
                    self.input.release_focus(cx);
                }
                View::Pr(pr) => pr.close_overlay(cx),
                View::Log(log) => {
                    log.close_overlay(cx);
                    self.search_input.release_focus(cx);
                    self.branch_input.release_focus(cx);
                }
                View::Commit(commit) => commit.hide_input(cx, &mut self.commit_input),
            }
            with_store(|store| view.dispose(store));
        }
    }
}

/// Whether an event can change this panel's state (core batches, store
/// changes, timers, visibility). Pointer events go to input handling only.
fn processes(event: &Event, ui: &UiContext) -> bool {
    !ui.events.is_empty()
        || matches!(event, Event::Timer(_) | Event::Signal)
        || matches!(event, Event::Actions(actions) if actions.iter().any(|a| a.downcast_ref::<GitStoreChanged>().is_some()))
}

impl Widget for GitPanel {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let Some(ui) = scope.data.get_mut::<UiContext>() else {
            return;
        };
        if !self.visible {
            // Submitted mutations still own their replies, not reads or input.
            if !ui.events.is_empty() {
                match &mut self.view {
                    Some(View::Commit(commit)) if commit.submitting() => {
                        with_store(|store| commit.process(cx, ui, store, false));
                    }
                    Some(View::Log(log)) if log.switching_branch() => {
                        with_store(|store| log.process(cx, event, ui, store, false));
                    }
                    _ => {}
                }
            }
            return;
        }
        let process = !self.attached || processes(event, ui);
        self.ensure_view(cx, ui);
        // Decoded file icons and avatar images bump their caches' revisions
        // (on Signal, possibly after this widget saw it), so compare on every event.
        let revision = (
            crate::features::files::revision(),
            crate::features::timeline::images::version(),
        );
        if revision != self.media_revision {
            self.media_revision = revision;
            let pending = match &self.view {
                Some(View::Changes(changes)) => changes.icons_pending,
                Some(View::Pr(pr)) => pr.images_pending,
                Some(View::Log(log)) => log.icons_pending,
                Some(View::Commit(commit)) => commit.icons_pending,
                None => false,
            };
            if pending && let Some(view) = &mut self.view {
                view.invalidate_media(cx);
            }
        }
        let compact = is_compact_layout(cx);
        let Self {
            view,
            overlay_list,
            overlay_bg,
            input,
            search_input,
            branch_input,
            commit_input,
            area,
            ..
        } = self;
        let Some(view) = view.as_mut() else { return };
        let area = *area;
        let mut parts = OverlayParts {
            list: overlay_list,
            bg: overlay_bg,
            input,
        };
        with_store(|store| match view {
            View::Changes(changes) => {
                let mut redraw = process && changes.process(ui, store);
                let (consumed, changed) =
                    changes.handle_overlay(cx, event, ui, &mut parts, store, compact);
                redraw |= changed;
                if changed {
                    parts.list.redraw(cx);
                }
                if !consumed {
                    redraw |=
                        changes.handle_pointer(cx, event, area, ui, &mut parts, store, compact);
                }
                // Menus, confirmations and selects opened above go to the shell.
                if changes.flush_overlay(ui) {
                    parts.list.redraw(cx);
                }
                if redraw {
                    changes.invalidate(cx, ui, compact);
                }
            }
            View::Pr(pr) => {
                let mut redraw = process && pr.process(cx, event, ui, store);
                redraw |= pr.handle_overlay(ui);
                redraw |= pr.handle_pointer(cx, event, area, ui, store);
                if redraw {
                    pr.invalidate(cx);
                }
            }
            View::Log(log) => {
                let mut inputs = LogInputs {
                    search: search_input,
                    branch: branch_input,
                };
                let mut redraw = process && log.process(cx, event, ui, store, true);
                redraw |= log.handle_overlay(ui);
                redraw |= log.handle_inputs(cx, event, ui, &mut inputs);
                redraw |= log.handle_pointer(cx, event, area, ui, &mut inputs);
                // Menus and selects opened above go to the shell.
                log.flush_overlay(ui);
                if redraw {
                    log.invalidate(cx);
                }
            }
            View::Commit(commit) => {
                let mut redraw = process && commit.process(cx, ui, store, true);
                redraw |= commit.handle_input(cx, event, commit_input);
                redraw |= commit.handle_pointer(cx, event, area, ui);
                if redraw {
                    commit.invalidate(cx);
                }
            }
        });
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        if !self.visible {
            return DrawStep::done();
        }
        let Some(ui) = scope.data.get_mut::<UiContext>() else {
            return DrawStep::done();
        };
        self.ensure_view(cx, ui);
        let rect = cx.walk_turtle_with_area(&mut self.area, walk);
        let compact = is_compact_layout(cx);
        let Self {
            view,
            overlay_list,
            overlay_bg,
            input,
            search_input,
            branch_input,
            commit_input,
            paint,
            chat_kit,
            ..
        } = self;
        let Some(view) = view.as_mut() else {
            return DrawStep::done();
        };
        let mut parts = OverlayParts {
            list: overlay_list,
            bg: overlay_bg,
            input,
        };
        paint.begin_clip(cx, rect);
        with_store(|store| match view {
            View::Changes(changes) => {
                changes.draw(cx, ui, self.area, paint, &mut parts, rect, compact);
            }
            View::Pr(pr) => {
                pr.draw(cx, ui, store, paint, rect, chat_kit, self.area);
            }
            View::Log(log) => {
                let mut inputs = LogInputs {
                    search: search_input,
                    branch: branch_input,
                };
                log.draw(cx, ui, paint, &mut inputs, rect, compact);
            }
            View::Commit(commit) => {
                commit.draw(cx, ui, paint, commit_input, rect, compact);
            }
        });
        paint.end_clip(cx);
        DrawStep::done()
    }
}

impl GitPanelRef {
    pub(crate) fn awaiting_mutation(&self) -> bool {
        self.borrow().is_some_and(|inner| match &inner.view {
            Some(View::Commit(view)) => view.submitting(),
            Some(View::Log(view)) => view.switching_branch(),
            _ => false,
        })
    }

    /// Binds the panel to a tab target. Reopening a tab replaces its target
    /// under the same key; another checkout directory or commit is another view.
    pub fn set_target(&self, cx: &mut Cx, target: PanelTarget) {
        let Some(mut inner) = self.borrow_mut() else {
            return;
        };
        let sha = |t: &PanelTarget| {
            t.data
                .get("sha")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| t.id.clone())
                .unwrap_or_default()
        };
        let same_view = inner.target.as_ref().is_some_and(|current| {
            current.kind == target.kind
                && current.server_id == target.server_id
                && current.cwd == target.cwd
                && sha(current) == sha(&target)
        });
        if !same_view {
            inner.detach(cx);
            inner.view = None;
        } else if let Some(View::Changes(changes)) = inner.view.as_mut() {
            changes.target.title = target.title.clone();
            // A new `focusRequestId` refocuses the same diff tab.
            if target.data.get("focusRequestId") != changes.target.data.get("focusRequestId")
                && let Some(path) = target.data.get("focusPath").and_then(|v| v.as_str())
            {
                changes.pending_focus = Some(path.to_owned());
            }
            changes.target.data = target.data.clone();
        } else if let Some(View::Log(log)) = inner.view.as_mut()
            && log.target.data != target.data
        {
            // Show in Git Log / Show history on an open log: apply its filters.
            log.retarget(target.clone());
        }
        inner.target = Some(target);
        if inner.visible {
            inner.redraw(cx);
        }
    }

    /// The tab became shown or hidden (original `PanelActivity.visible`).
    pub fn set_visible(&self, cx: &mut Cx, visible: bool) {
        let Some(mut inner) = self.borrow_mut() else {
            return;
        };
        if inner.visible != visible {
            inner.visible = visible;
            if !visible {
                inner.detach(cx);
                return;
            }
            {
                let revision = (
                    crate::features::files::revision(),
                    crate::features::timeline::images::version(),
                );
                if revision != inner.media_revision {
                    inner.media_revision = revision;
                    if let Some(view) = &mut inner.view {
                        view.invalidate_media(cx);
                    }
                }
            }
            inner.redraw(cx);
        }
    }
}
