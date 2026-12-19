//! `WaTerminalView`: the interactive terminal surface (original `TerminalEmulator` of
//! `terminal-pane.tsx`): the shared cell grid sized to the viewport, the cursor, scrollback
//! with follow-bottom on output and input, selection with copy, find highlights, links,
//! and keyboard, paste, wheel and input-method input written to the daemon terminal.
//!
//! The grid size fits the viewport; changes are debounced 100ms, then the local emulator
//! reflows and the size is sent: the focused pane `claim`s the PTY size, other visible
//! panes send `update`, which applies only while they own it (`terminal-pane-focus-claim.ts`).
//!
//! Over a full-screen program (alternate screen or mouse tracking) the wheel and touch
//! swipes go to the program instead of the local scrollback ([`input::wheel_route`]).

use makepad_widgets::event::TextImeEvent;
use makepad_widgets::*;
use psess_gui_core::CoreHandle;
use psess_terminal::{CellStyle, CursorShape, Key, Line, Modifiers};

use super::find::{FindHits, FindMatch, SearchMode};
use super::grid::{CellGrid, GridInput, GridKind, GridPaint, GridSelection, selected_text};
use super::input::{self, IME_SENTINEL, ImeBridge, KeyCommand, ReplaceTracker, WheelRoute};
use super::stream::Stream;
use crate::common::{UiContext, UiEffect};
use crate::theme;

live_design! {
    use link::theme::*;
    use link::shaders::*;
    use link::widgets::*;
    use crate::theme::*;
    use crate::features::terminal::grid::*;

    pub WaTerminalView = {{WaTerminalView}} {
        width: Fill, height: Fill
        scroll_bars: <ScrollBars> { show_scroll_x: true, show_scroll_y: true }
        grid: <WaCellGrid> {}
        draw_hit: { color: #0000 }
    }
}

const MOBILE: bool = cfg!(any(target_os = "android", target_os = "ios"));
const APPLE: bool = cfg!(target_vendor = "apple");
/// `TERMINAL_RESIZE_DEBOUNCE_MS`.
const RESIZE_DEBOUNCE: f64 = 0.1;

#[derive(Clone, Debug, DefaultNone)]
pub enum WaTerminalViewAction {
    None,
    /// Sticky key-bar modifiers were consumed by typed input.
    ModifiersConsumed,
    /// Ctrl+Shift+F / Cmd+F: open the pane's find card.
    FindRequested,
    /// The local screen reflowed, invalidating displayed row/column coordinates.
    Reflowed,
}

#[derive(Live, LiveHook, Widget)]
pub struct WaTerminalView {
    #[redraw]
    #[live]
    scroll_bars: ScrollBars,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[live]
    grid: CellGrid,
    #[live]
    draw_hit: DrawColor,
    #[rust]
    pub session: Option<Stream>,
    /// The host connection (set by the panel).
    #[rust]
    pub connected: bool,
    #[rust]
    pub follow: bool,
    #[rust(GridSelection::new(cx, GridKind::Terminal))]
    selection: GridSelection,
    #[rust]
    hit_origin: DVec2,
    #[rust]
    viewport: DVec2,
    #[rust]
    max_scroll: f64,
    /// The pane is focused: keyboard focus and the size claim.
    #[rust]
    claim: bool,
    #[rust]
    focus_requested: bool,
    #[rust]
    has_focus: bool,
    /// The soft keyboard was asked for (tap, key-bar toggle); mobile only opens it then.
    #[rust]
    show_ime: bool,
    #[rust(LiveId::unique().0)]
    ime_id: u64,
    #[rust]
    ime_caret: Area,
    #[rust]
    ime: ImeBridge,
    /// The input method's text and UTF-8 selection as last reported or published.
    #[rust(IME_SENTINEL.to_owned())]
    ime_text: String,
    #[rust((IME_SENTINEL.len(), IME_SENTINEL.len()))]
    ime_selection: (usize, usize),
    /// Republish [`IME_SENTINEL`] on the next draw without active composition.
    #[rust]
    ime_reset: bool,
    /// The input method's composing text (a Hangul syllable being typed): drawn at the
    /// cursor and sent only once committed.
    #[rust]
    preedit: String,
    #[rust]
    replaced: ReplaceTracker,
    /// The `TextInput` of an encoded Ctrl/Alt key press is not sent again.
    #[rust]
    suppress_text: bool,
    /// Sticky key-bar modifiers for the next key or character.
    #[rust]
    sticky: Modifiers,
    /// The grid size the viewport fits.
    #[rust]
    fitted: Option<(u16, u16)>,
    /// The last size sent: rows, cols, claim.
    #[rust]
    sent: Option<(u16, u16, bool)>,
    #[rust]
    resize_timer: Timer,
    /// Find matches painted over the rows.
    #[rust]
    pub find: FindHits,
    /// A match to scroll into view on the next draw.
    #[rust]
    reveal: Option<FindMatch>,
    #[rust]
    find_pending: bool,
    /// Fractional rows of wheel scrolling not yet sent to a full-screen program.
    #[rust]
    wheel_carry: f64,
    /// A touch swipe sent to a full-screen program: the last finger y and the carried rows.
    #[rust]
    touch_pan: Option<(f64, f64)>,
}

fn core_of(scope: &mut Scope) -> Option<CoreHandle> {
    scope.data.get_mut::<UiContext>().map(|ui| ui.core.clone())
}

#[derive(Debug, PartialEq)]
struct CursorCell<'a> {
    col: usize,
    text: &'a str,
    style: CellStyle,
    span: usize,
}

/// A block cursor on either half of a wide glyph covers the whole cell.
fn cell_at(line: &Line, col: usize) -> Option<CursorCell<'_>> {
    let (last, cell_end) = line.cell_at_column(col)?;
    let col = line.columns[last];
    let first = line.columns[..last].partition_point(|&start| start < col);
    let mut chars = line.text.char_indices();
    let (start, _) = chars.nth(first)?;
    let end = chars.nth(last - first).map_or(line.text.len(), |(i, _)| i);
    let mut run_end = 0;
    let run = line.runs.iter().find(|run| {
        run_end += run.cells;
        col < run_end
    })?;
    Some(CursorCell {
        col,
        text: &line.text[start..end],
        style: run.style,
        span: cell_end - col,
    })
}

impl WaTerminalView {
    pub fn sticky(&self) -> Modifiers {
        self.sticky
    }

    pub fn set_sticky(&mut self, sticky: Modifiers) {
        self.sticky = sticky;
    }

    /// Whether the soft keyboard was requested.
    pub fn keyboard_requested(&self) -> bool {
        self.show_ime
    }

    /// The sticky modifiers merged into `mods`, then released.
    fn take_sticky(&mut self, mods: Modifiers) -> (Modifiers, bool) {
        let sticky = std::mem::take(&mut self.sticky);
        let merged = Modifiers {
            shift: mods.shift || sticky.shift,
            control: mods.control || sticky.control,
            alt: mods.alt || sticky.alt,
            logo: mods.logo,
        };
        (merged, sticky != Modifiers::default())
    }

    fn send(&mut self, cx: &mut Cx, core: &CoreHandle, bytes: &[u8]) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        if !self.connected || bytes.is_empty() {
            return;
        }
        session.send_input(core, bytes);
        // Typing scrolls back to the prompt and ends the selection.
        self.follow = true;
        if self.selection.range().is_some() {
            self.selection.clear(cx, self.draw_hit.area());
        }
        self.redraw(cx);
    }

    /// Sends an encoded key; returns whether sticky modifiers were consumed.
    pub fn key(&mut self, cx: &mut Cx, core: &CoreHandle, key: Key, mods: Modifiers) -> bool {
        self.replaced.clear();
        // Both physical keys and the mobile key bar finish the editor's line.
        self.ime_reset |= key == Key::Enter;
        let (mods, consumed) = self.take_sticky(mods);
        let Some(session) = self.session.as_mut() else {
            return consumed;
        };
        let bytes = session.screen.encode_key(key, mods);
        self.send(cx, core, &bytes);
        consumed
    }

    /// Sends committed text; returns whether sticky modifiers were consumed.
    pub fn text(&mut self, cx: &mut Cx, core: &CoreHandle, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let (sticky, consumed) = self.take_sticky(Modifiers::default());
        if !consumed && !text.contains('\n') {
            self.send(cx, core, text.as_bytes());
            return false;
        }
        let bytes = if sticky.control || sticky.alt {
            match (input::sticky_key(text, sticky), self.session.as_mut()) {
                (Some((key, mods)), Some(session)) => session.screen.encode_key(key, mods),
                _ => {
                    let mut bytes = if sticky.alt { vec![0x1b] } else { Vec::new() };
                    bytes.extend(input::text_bytes(text));
                    bytes
                }
            }
        } else if sticky.shift {
            input::text_bytes(&text.to_uppercase())
        } else {
            input::text_bytes(text)
        };
        self.send(cx, core, &bytes);
        consumed
    }

    fn rub_out(&mut self, cx: &mut Cx, core: &CoreHandle, count: usize) {
        if count == 0 {
            return;
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let bytes = session
            .screen
            .encode_key(Key::Backspace, Modifiers::default())
            .repeat(count);
        self.send(cx, core, &bytes);
    }

    /// Pastes text: sanitized, bracketed when the program enabled bracketed paste.
    pub fn paste(&mut self, cx: &mut Cx, core: &CoreHandle, text: &str) {
        self.suppress_text = false;
        self.replaced.clear();
        self.ime_reset |= !text.is_empty();
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let bytes = session.screen.encode_paste(text);
        self.send(cx, core, &bytes);
    }

    fn selected_text(&mut self) -> String {
        let Some((start, end)) = self.selection.ordered() else {
            return String::new();
        };
        let Some(session) = self.session.as_mut() else {
            return String::new();
        };
        let lines = session.read(start.row, end.row - start.row + 1);
        selected_text(&lines, start, end)
    }

    /// An error draft must never fall back to the entire scrollback like toolbar copy.
    pub(super) fn selected_excerpt(&mut self) -> Option<String> {
        let (mut start, end) = self.selection.ordered()?;
        if start == end {
            return None;
        }
        let clipped = end.row - start.row >= 96;
        if clipped {
            start.row = end.row - 95;
            start.col = 0;
        }
        let lines = self
            .session
            .as_mut()?
            .read(start.row, end.row - start.row + 1);
        let mut text = selected_text(&lines, start, end);
        if text.trim().is_empty() {
            return None;
        }
        if clipped || text.len() > 4096 {
            let from = text.ceil_char_boundary(text.len().saturating_sub(4096));
            text.replace_range(..from, "…\n");
        }
        Some(text)
    }

    /// The selection, or every output row without one (toolbar copy).
    pub fn copy_text(&mut self) -> String {
        if self.selection.has_text() {
            return self.selected_text();
        }
        self.session
            .as_ref()
            .map(Stream::rendered_text)
            .unwrap_or_default()
    }

    fn copy_selection(&mut self, cx: &mut Cx) {
        let text = self.selected_text();
        if !text.is_empty() {
            cx.copy_to_clipboard(&text);
        }
        self.clear_selection(cx);
    }

    pub fn clear_selection(&mut self, cx: &mut Cx) {
        self.selection.clear(cx, self.draw_hit.area());
        self.redraw(cx);
    }

    fn select_all(&mut self, cx: &mut Cx) {
        self.selection
            .select_all(cx, self.draw_hit.area(), self.session.as_mut());
    }

    /// Takes keyboard focus on the next draw.
    pub fn focus(&mut self, cx: &mut Cx) {
        self.focus_requested = true;
        self.redraw(cx);
    }

    pub fn blur(&mut self, cx: &mut Cx) {
        self.focus_requested = false;
        self.reset_input(cx);
        cx.clear_key_focus_if(self.draw_hit.area());
    }

    pub fn detach_input(&mut self, cx: &mut Cx) {
        self.blur(cx);
        cx.stop_timer(std::mem::take(&mut self.resize_timer));
    }

    fn reset_input(&mut self, cx: &mut Cx) {
        self.show_ime = false;
        self.has_focus = false;
        self.touch_pan = None;
        self.scroll_bars.cancel_touch_scroll();
        self.selection.clear(cx, self.draw_hit.area());
        self.clear_editor(cx);
    }

    /// A lost focus or a different terminal ends the editor, not just its overlay.
    pub(super) fn clear_editor(&mut self, cx: &mut Cx) {
        cx.clear_text_input(self.draw_hit.area());
        self.preedit.clear();
        self.replaced.clear();
        self.suppress_text = false;
        self.reset_document();
    }

    fn reset_document(&mut self) {
        self.ime_reset = false;
        self.ime.reset();
        self.ime_text.clear();
        self.ime_text.push_str(IME_SENTINEL);
        self.ime_selection = (IME_SENTINEL.len(), IME_SENTINEL.len());
    }

    fn apply_ime<'a>(&mut self, cx: &mut Cx, edit: &'a TextImeEvent) -> input::ImeEdit<'a> {
        self.replaced.clear();
        self.suppress_text = false;
        let change = self.ime.apply(&edit.text, edit.composing);
        // Acknowledge exactly the native snapshot. A reset is a separate
        // publication after all the edits in this frame have been applied.
        if self.ime_text != edit.text {
            let (start, end, replacement) = edit.replacement(&self.ime_text);
            self.ime_text.replace_range(start..end, replacement);
        }
        self.ime_selection = edit.selection_utf8();
        cx.update_terminal_text_input(
            self.draw_hit.area(),
            self.ime_id,
            &self.ime_text,
            self.ime_selection.0,
            self.ime_selection.1,
        );
        self.ime_reset |= change.reset;
        if change.preedit != self.preedit {
            change.preedit.clone_into(&mut self.preedit);
            self.redraw(cx);
        } else if change.reset {
            self.redraw(cx);
        }
        change
    }

    pub fn show_keyboard(&mut self, cx: &mut Cx) {
        self.show_ime = true;
        let area = self.draw_hit.area();
        if area.is_valid(cx) {
            // An explicit tap re-arms Android's IME, even if the terminal still
            // has key focus after a system keyboard dismissal.
            self.focus_requested = false;
            cx.set_key_focus(area);
            self.redraw(cx);
        } else {
            self.focus(cx);
        }
    }

    fn sync_text_input(
        &mut self,
        cx: &mut Cx,
        area: Area,
        caret_size: Option<DVec2>,
        mobile: bool,
    ) {
        if !self.has_focus || (!mobile && caret_size.is_none()) {
            return;
        }
        // Enter (or a long commit) and the next syllable can arrive before
        // one draw. Replacing that newer snapshot would unmark unsent text.
        if self.ime_reset && self.preedit.is_empty() {
            self.reset_document();
        }
        cx.update_terminal_text_input(
            area,
            self.ime_id,
            &self.ime_text,
            self.ime_selection.0,
            self.ime_selection.1,
        );
        if !mobile || self.show_ime {
            if let Some(size) = caret_size {
                cx.show_text_ime_caret(
                    self.ime_caret,
                    Rect {
                        pos: DVec2::default(),
                        size,
                    },
                );
            } else {
                cx.show_text_ime(area, DVec2::default());
            }
        }
    }

    pub fn hide_keyboard(&mut self, cx: &mut Cx) {
        self.show_ime = false;
        cx.hide_text_ime();
        self.redraw(cx);
    }

    /// The pane focus: focused panes claim the PTY size.
    pub fn set_claim(&mut self, claim: bool) {
        self.claim = claim;
    }

    /// Forgets the last sent size (a new subscription or terminal).
    pub fn reset_size(&mut self) {
        self.sent = None;
    }

    /// Reflows the local screen to the fitted size and sends it to the daemon.
    pub fn sync_size(&mut self, core: &CoreHandle, force: bool) -> bool {
        let (Some((rows, cols)), Some(session)) = (self.fitted, self.session.as_mut()) else {
            return false;
        };
        let reflowed = match session.screen.resize(rows, cols) {
            Ok(true) => {
                session.publish();
                self.reveal = None;
                true
            }
            Ok(false) => false,
            Err(_) => return false,
        };
        if !self.connected || !session.live(true) || !session.is_visible() {
            return reflowed;
        }
        let next = (rows, cols, self.claim);
        if !force && self.sent == Some(next) {
            return reflowed;
        }
        session.send_resize(core, rows, cols, self.claim);
        self.sent = Some(next);
        reflowed
    }

    fn key_down(
        &mut self,
        cx: &mut Cx,
        core: Option<&CoreHandle>,
        key: &KeyEvent,
        select_all: bool,
    ) -> bool {
        self.suppress_text = false;
        match input::key_command(
            key.key_code,
            key.modifiers,
            self.selection.has_text(),
            APPLE,
            select_all,
        ) {
            KeyCommand::Send(code, mods) => {
                self.suppress_text = matches!(code, Key::Char(_) | Key::Space);
                core.is_some_and(|core| self.key(cx, core, code, mods))
            }
            KeyCommand::Copy => {
                self.copy_selection(cx);
                false
            }
            KeyCommand::SelectAll => {
                self.select_all(cx);
                false
            }
            KeyCommand::Find => {
                self.find_pending = true;
                false
            }
            KeyCommand::Ignore => false,
        }
    }

    /// The cell under `abs` without snapping: (presented row, column).
    fn raw_cell(&self, cx: &Cx, abs: DVec2) -> Option<(usize, usize)> {
        let (width, height) = self.grid.cell()?;
        let local = abs - self.draw_hit.area().rect(cx).pos + self.hit_origin;
        if local.x < 0.0 || local.y < 0.0 {
            return None;
        }
        Some((
            (local.y / height).floor() as usize,
            (local.x / width).floor() as usize,
        ))
    }

    /// Where wheel and swipes go now: a live full-screen program, else the scrollback.
    fn wheel_route(&self) -> WheelRoute {
        match self.session.as_ref() {
            Some(session) if self.connected && session.live(true) => {
                input::wheel_route(session.screen.modes())
            }
            _ => WheelRoute::Scrollback,
        }
    }

    /// Sends `rows` of scrolling (negative = up) at `abs` to a full-screen program.
    fn scroll_program(
        &mut self,
        cx: &Cx,
        core: &CoreHandle,
        route: WheelRoute,
        rows: i64,
        abs: DVec2,
        mods: Modifiers,
    ) {
        if rows == 0 {
            return;
        }
        let up = rows < 0;
        let count = rows.unsigned_abs().min(64) as usize;
        let cell = self.raw_cell(cx, abs);
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let bytes = match route {
            WheelRoute::Mouse => {
                let history = session.screen.history();
                let (row, col) = cell.unwrap_or((history, 0));
                let row = row
                    .saturating_sub(history)
                    .min(usize::from(session.screen.rows().saturating_sub(1)));
                let col = col.min(session.cols().saturating_sub(1));
                session
                    .screen
                    .encode_mouse_wheel(up, col as u16, row as u16, mods, count)
            }
            WheelRoute::Arrows => session
                .screen
                .encode_key(if up { Key::Up } else { Key::Down }, Modifiers::default())
                .repeat(count),
            WheelRoute::Scrollback => return,
        };
        session.send_input(core, &bytes);
    }

    /// Searches the output for the panel's find card and reveals the chosen match.
    pub fn run_find(&mut self, cx: &mut Cx, query: &str, mode: SearchMode) {
        match self.session.as_ref() {
            Some(session) => {
                if let Some(target) = self.find.search(session, query, mode) {
                    self.follow = false;
                    self.reveal = Some(target);
                }
            }
            None => self.find.clear(),
        }
        self.redraw(cx);
    }

    pub fn clear_find(&mut self, cx: &mut Cx) {
        self.find.clear();
        self.redraw(cx);
    }
}

/// Touch moves this surface consumed are not panned by enclosing scroll views.
fn claim_touch_moves(event: &Event, area: Area) {
    if let Event::TouchUpdate(update) = event {
        for touch in &update.touches {
            if matches!(
                touch.state,
                makepad_widgets::makepad_draw::event::TouchState::Move
            ) {
                touch.handled.set(area);
            }
        }
    }
}

impl Widget for WaTerminalView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if self.resize_timer.is_event(event).is_some() {
            self.resize_timer = Timer::default();
            if let Some(core) = core_of(scope) {
                if self.sync_size(&core, false) {
                    cx.widget_action(
                        self.widget_uid(),
                        &scope.path,
                        WaTerminalViewAction::Reflowed,
                    );
                }
                self.redraw(cx);
            }
        }
        let uid = self.widget_uid();
        let area = self.draw_hit.area();
        let before = self.scroll_bars.get_scroll_pos();
        self.scroll_bars
            .handle_main_event(cx, event, scope, &mut Vec::new());
        let mut consumed = false;
        let hit = self.selection.handle_event(
            cx,
            event,
            scope,
            GridInput {
                owner: area,
                cell: self.grid.cell(),
                session: self.session.as_mut(),
                scroll: &mut self.scroll_bars,
                follow: &mut self.follow,
            },
        );
        if !self.selection.can_pan() {
            self.touch_pan = None;
        }
        match hit {
            Hit::KeyFocus(_) => {
                self.has_focus = true;
                if let Some(ui) = scope.data.get_mut::<UiContext>() {
                    ui.push(UiEffect::SetFocusScope {
                        owner: uid,
                        scope: Some("terminal".into()),
                    });
                }
                self.redraw(cx);
            }
            Hit::KeyFocusLost(_) => {
                self.reset_input(cx);
                if let Some(ui) = scope.data.get_mut::<UiContext>() {
                    ui.push(UiEffect::SetFocusScope {
                        owner: uid,
                        scope: None,
                    });
                }
                self.redraw(cx);
            }
            Hit::FingerDown(down) => {
                self.touch_pan = (self.wheel_route() != WheelRoute::Scrollback)
                    .then_some((down.abs.y, 0.0));
            }
            Hit::FingerMove(moved) => {
                if moved.device.is_touch()
                    && let Some((last, carry)) = self.touch_pan
                {
                    // A swipe over a full-screen program scrolls the program (`less`, `vim`).
                    let route = self.wheel_route();
                    if route != WheelRoute::Scrollback
                        && let Some(core) = core_of(scope)
                    {
                        claim_touch_moves(event, area);
                        self.scroll_bars.cancel_touch_scroll();
                        let height = self.grid.cell().map(|(_, height)| height).unwrap_or(0.0);
                        let (rows, carry) = input::wheel_rows(carry, last - moved.abs.y, height);
                        self.touch_pan = Some((moved.abs.y, carry));
                        self.scroll_program(
                            cx,
                            &core,
                            route,
                            rows,
                            moved.abs,
                            Modifiers::default(),
                        );
                    }
                }
            }
            // GridSelection only passes through uncancelled, non-link taps.
            Hit::FingerUp(_) => self.show_keyboard(cx),
            Hit::TextPasteShortcut(request) => {
                request
                    .allowed
                    .set(input::paste_shortcut(request.modifiers, APPLE));
            }
            Hit::KeyDown(key) => {
                let core = core_of(scope);
                consumed =
                    self.key_down(cx, core.as_ref(), &key, matches!(event, Event::TextSelectAll));
                if std::mem::take(&mut self.find_pending) {
                    cx.widget_action(uid, &scope.path, WaTerminalViewAction::FindRequested);
                }
            }
            Hit::KeyUp(_) => self.suppress_text = false,
            Hit::TextInput(text) => {
                if let Some(core) = core_of(scope).as_ref() {
                    if text.was_paste {
                        self.paste(cx, core, &text.input);
                    } else if std::mem::take(&mut self.suppress_text) {
                        // Already sent by the key press (Option/Alt characters on macOS).
                    } else {
                        self.ime_reset |= text.input.contains(['\r', '\n']);
                        let removed = self.replaced.apply(&text.input, text.replace_last);
                        self.rub_out(cx, core, removed);
                        consumed = self.text(cx, core, &text.input);
                    }
                }
            }
            Hit::TextIme(edit) => {
                let change = self.apply_ime(cx, &edit);
                if let Some(core) = core_of(scope).as_ref() {
                    self.rub_out(cx, core, change.removed);
                    consumed = self.text(cx, core, &change.inserted);
                }
            }
            Hit::TextCopy(copy) => {
                let text = self.selected_text();
                if !text.is_empty() {
                    *copy.response.borrow_mut() = Some(text);
                }
            }
            _ => {}
        }
        if consumed {
            cx.widget_action(uid, &scope.path, WaTerminalViewAction::ModifiersConsumed);
        }
        if let Event::Scroll(scroll) = event
            && !scroll.handled_y.get()
            && area.clipped_rect(cx).contains(scroll.abs)
            && !cx.pointer_shielded(area, scroll.abs)
        {
            // The wheel over a full-screen program scrolls the program, not the scrollback.
            let route = self.wheel_route();
            if route != WheelRoute::Scrollback
                && let Some(core) = core_of(scope)
            {
                scroll.handled_y.set(true);
                let height = self.grid.cell().map(|(_, height)| height).unwrap_or(0.0);
                let (rows, carry) = input::wheel_rows(self.wheel_carry, scroll.scroll.y, height);
                self.wheel_carry = carry;
                self.scroll_program(
                    cx,
                    &core,
                    route,
                    rows,
                    scroll.abs,
                    input::modifiers(scroll.modifiers),
                );
            }
        }
        self.scroll_bars
            .handle_scroll_event(cx, event, scope, &mut Vec::new());
        let after = self.scroll_bars.get_scroll_pos();
        if (after.y - before.y).abs() > 0.5
            && !matches!(event, Event::NextFrame(_) | Event::TextHandle(_))
        {
            // Scrolling back to the bottom follows output again.
            self.follow = after.y >= self.max_scroll - 1.0;
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let (width, height) = self.grid.measure(cx);
        let palette = theme::current_palette();
        let paint = GridPaint::new(&palette);
        self.scroll_bars.begin(cx, walk, self.layout);
        let origin = cx.turtle().pos();
        let (rows, cols, history) = match self.session.as_ref() {
            Some(session) => (
                session.screen.total_rows(),
                session.cols(),
                session.screen.history(),
            ),
            None => (0, 0, 0),
        };
        // Following keeps the screen's first row at the viewport top, like a terminal window:
        // the content extends below the last row by the viewport's fractional row.
        let screen_top = history as f64 * height;
        let content = dvec2(
            cols as f64 * width,
            (rows as f64 * height).max(screen_top + self.viewport.y),
        );
        let viewport = self.viewport;
        let scroll = self.scroll_bars.get_scroll_pos();
        let visible_height = if viewport.y > 0.0 { viewport.y } else { 2000.0 };
        let first = (scroll.y / height).floor().max(0.0) as usize;
        let count = (visible_height / height).ceil() as usize + 2;
        self.hit_origin = scroll;
        self.draw_hit.draw_abs(
            cx,
            Rect {
                pos: origin + scroll,
                size: dvec2(viewport.x.max(1.0), visible_height),
            },
        );
        let area = self.draw_hit.area();
        let hit_rect = area.rect(cx);
        if std::mem::take(&mut self.focus_requested) {
            cx.set_key_focus(area);
        }
        self.grid.begin_layer(cx);
        self.selection.begin_frame(cx, area, self.session.as_ref());
        let mut caret = None;
        if let Some(session) = self.session.as_mut() {
            let cursor = session.screen.cursor();
            let exited = session.exited;
            if first < rows {
                let lines = session.read(first, count.min(rows - first));
                for (index, line) in lines.iter().enumerate() {
                    let row = first + index;
                    let span = self.selection.span(row, line.cell_count());
                    let highlights = self.find.row(row, line.columns.len());
                    if let Some(rect) = self.grid.draw_line(
                        cx,
                        dvec2(origin.x, origin.y + row as f64 * height),
                        line,
                        &paint,
                        &highlights,
                        span,
                    ) {
                        self.selection.painted(rect, hit_rect);
                    }
                }
                let row = history + usize::from(cursor.row);
                let col = usize::from(cursor.col).min(cols.saturating_sub(1));
                if (first..first + lines.len()).contains(&row) {
                    let line = lines[row - first];
                    let y = origin.y + row as f64 * height;
                    // A separate, opaque layer covers the row's glyphs, including
                    // colour emoji that cannot be erased by changing their tint.
                    let composing = if self.has_focus && !exited {
                        self.preedit.as_str()
                    } else {
                        ""
                    };
                    let (preedit_cells, preedit) = input::preedit_cells(composing, cols);
                    let mut col = col;
                    if preedit_cells > 0 {
                        self.grid.begin_layer(cx);
                        let start = col.min(cols.saturating_sub(preedit_cells));
                        let rect = Rect {
                            pos: dvec2(origin.x + start as f64 * width, y),
                            size: dvec2(preedit_cells as f64 * width, height),
                        };
                        self.grid.fill(cx, rect, palette.surface0);
                        let mut x = rect.pos.x;
                        for (grapheme, cells) in preedit {
                            self.grid.draw_glyph(
                                cx,
                                dvec2(x, y),
                                grapheme,
                                &CellStyle::default(),
                                palette.foreground,
                            );
                            x += cells as f64 * width;
                        }
                        self.grid.fill(
                            cx,
                            Rect {
                                pos: dvec2(rect.pos.x, y + height - 1.0),
                                size: dvec2(rect.size.x, 1.0),
                            },
                            palette.foreground,
                        );
                        col = (start + preedit_cells).min(cols);
                    }
                    let cell = if preedit_cells > 0 {
                        None
                    } else {
                        cell_at(line, col)
                    };
                    let span = cell.as_ref().map_or(1, |cell| cell.span);
                    let col = cell.as_ref().map_or(col, |cell| cell.col);
                    // A block in the last column would hide the final composing
                    // glyph. Keep the IME anchor at its trailing edge instead.
                    let at_edge = col == cols;
                    let mut rect = Rect {
                        pos: dvec2(origin.x + col as f64 * width, y),
                        size: dvec2(span as f64 * width, height),
                    };
                    if at_edge {
                        rect.pos.x -= 1.0;
                        rect.size.x = 1.0;
                    }
                    caret = Some(rect);
                    if cursor.visible && !exited {
                        if preedit_cells == 0 {
                            self.grid.begin_layer(cx);
                        }
                        let color = palette.foreground;
                        let line_w = 1.0_f64.max((width * 0.12).round());
                        let hollow = !self.has_focus || cursor.shape == CursorShape::BlockHollow;
                        match cursor.shape {
                            _ if at_edge => self.grid.fill(cx, rect, color),
                            CursorShape::Bar => self.grid.fill(
                                cx,
                                Rect {
                                    size: dvec2(line_w.max(2.0), height),
                                    ..rect
                                },
                                color,
                            ),
                            CursorShape::Underline => self.grid.fill(
                                cx,
                                Rect {
                                    pos: rect.pos + dvec2(0.0, height - 2.0),
                                    size: dvec2(rect.size.x, 2.0),
                                },
                                color,
                            ),
                            _ if hollow => {
                                for edge in [
                                    Rect {
                                        size: dvec2(rect.size.x, 1.0),
                                        ..rect
                                    },
                                    Rect {
                                        pos: rect.pos + dvec2(0.0, height - 1.0),
                                        size: dvec2(rect.size.x, 1.0),
                                    },
                                    Rect {
                                        size: dvec2(1.0, height),
                                        ..rect
                                    },
                                    Rect {
                                        pos: rect.pos + dvec2(rect.size.x - 1.0, 0.0),
                                        size: dvec2(1.0, height),
                                    },
                                ] {
                                    self.grid.fill(cx, edge, color);
                                }
                            }
                            _ => {
                                self.grid.fill(cx, rect, color);
                                if let Some(cell) = cell {
                                    self.grid.draw_glyph(
                                        cx,
                                        rect.pos,
                                        cell.text,
                                        &cell.style,
                                        palette.surface0,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        cx.walk_turtle(Walk::size(
            Size::Fixed(content.x.max(1.0)),
            Size::Fixed(content.y.max(1.0)),
        ));
        self.scroll_bars.end(cx);
        let viewport = self.scroll_bars.area().rect(cx).size;
        let resized = viewport != self.viewport && viewport.y > 0.0;
        if viewport.y > 0.0 {
            self.viewport = viewport;
            self.max_scroll = (content.y - viewport.y).max(0.0);
            if let (Some(target), Some(session)) = (self.reveal.take(), self.session.as_mut()) {
                // A find match: its row a third down the viewport, its column in view.
                let y = (target.start_row as f64 * height - viewport.y / 3.0)
                    .clamp(0.0, self.max_scroll);
                let x = (target.start_column(session) as f64 * width - viewport.x / 2.0)
                    .clamp(0.0, (content.x - viewport.x).max(0.0));
                self.scroll_bars.set_scroll_pos(cx, dvec2(x, y));
            } else if self.follow {
                let x = self.scroll_bars.get_scroll_pos().x;
                self.scroll_bars
                    .set_scroll_pos(cx, dvec2(x, self.max_scroll));
            }
            let fitted = (
                ((viewport.y / height).floor().max(1.0)).min(f64::from(u16::MAX)) as u16,
                ((viewport.x / width).floor().max(2.0)).min(f64::from(u16::MAX)) as u16,
            );
            if self.fitted != Some(fitted) {
                self.fitted = Some(fitted);
                cx.stop_timer(self.resize_timer);
                self.resize_timer = cx.start_timeout(RESIZE_DEBOUNCE);
            }
        }
        if let Some(caret) = caret.filter(|_| self.has_focus) {
            cx.add_aligned_rect_area(&mut self.ime_caret, caret);
        }
        // The native editor does not depend on a painted cursor; it can be offscreen
        // when the user taps from scrollback.
        self.sync_text_input(cx, area, caret.map(|rect| rect.size), MOBILE);
        self.selection
            .draw_overlays(cx, area, origin, (width, height));
        if (resized || self.scroll_bars.get_scroll_pos() != scroll)
            && let Some(draw_list) = self.scroll_bars.area().draw_list_id()
        {
            cx.redraw_list_in_draw(draw_list);
        }
        DrawStep::done()
    }
}

impl WaTerminalViewRef {
    pub fn modifiers_consumed(&self, actions: &Actions) -> bool {
        actions
            .filter_widget_actions(self.widget_uid())
            .any(|action| matches!(action.cast(), WaTerminalViewAction::ModifiersConsumed))
    }

    pub fn find_requested(&self, actions: &Actions) -> bool {
        actions
            .filter_widget_actions(self.widget_uid())
            .any(|action| matches!(action.cast(), WaTerminalViewAction::FindRequested))
    }

    pub fn reflowed(&self, actions: &Actions) -> bool {
        actions
            .filter_widget_actions(self.widget_uid())
            .any(|action| matches!(action.cast(), WaTerminalViewAction::Reflowed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use psess_terminal::Run;

    #[test]
    fn terminal_tap_requests_ime_even_without_a_painted_cursor() {
        use makepad_widgets::{
            CxRectArea, RectArea,
            event::{TouchPoint, TouchState, TouchUpdateEvent},
        };

        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::app::App::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        let list = cx.draw_lists.alloc();
        let rect = Rect {
            pos: dvec2(10.0, 10.0),
            size: dvec2(100.0, 100.0),
        };
        cx.draw_lists[list.id()].rect_areas.push(CxRectArea {
            rect,
            draw_clip: (DVec2::default(), dvec2(200.0, 200.0)),
        });
        let area = Area::Rect(RectArea {
            draw_list_id: list.id(),
            rect_id: 0,
            redraw_id: cx.draw_lists[list.id()].redraw_id,
        });
        let mut view = WaTerminalView::new(&mut cx);
        view.draw_hit.draw_vars.area = area;
        let touch = |state, time| {
            Event::TouchUpdate(TouchUpdateEvent {
                window_id: WindowId(0, 0),
                time,
                cancelled: false,
                modifiers: KeyModifiers::default(),
                touches: vec![TouchPoint {
                    state,
                    abs: dvec2(30.0, 30.0),
                    uid: 1,
                    time,
                    rotation_angle: 0.0,
                    force: 0.0,
                    radius: DVec2::default(),
                    handled: Default::default(),
                    sweep_lock: Default::default(),
                }],
            })
        };
        let scope = &mut Scope::empty();
        view.handle_event(&mut cx, &touch(TouchState::Start, 0.0), scope);
        assert!(!view.keyboard_requested());
        assert!(!cx.clear_key_focus_if(area));
        view.handle_event(&mut cx, &touch(TouchState::Stop, 0.1), scope);
        assert!(view.keyboard_requested());
        assert!(cx.clear_key_focus_if(area), "the tap requested key focus");
        view.handle_event(
            &mut cx,
            &Event::KeyFocus(KeyFocusEvent {
                prev: Area::Empty,
                focus: area,
            }),
            scope,
        );
        view.sync_text_input(&mut cx, area, None, true);
        assert_eq!(cx.get_ime_area_rect(), rect);
        cx.set_key_focus(area);
        view.detach_input(&mut cx);
        assert!(!view.keyboard_requested());
        assert!(!cx.clear_key_focus_if(area));
    }

    #[test]
    fn deferred_reset_waits_for_the_new_composition_and_blur_drops_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::app::App::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        let mut view = WaTerminalView::new(&mut cx);
        view.has_focus = true;
        let snapshot = |revision, text: String, composing: bool| {
            let n = text.encode_utf16().count();
            TextImeEvent::new(1, revision, text, (n, n), composing.then_some((n - 1, n)))
        };
        for committed in ["ls\n".to_owned(), "a".repeat(1025)] {
            let base = format!("{IME_SENTINEL}{committed}");
            let enter = snapshot(1, base.clone(), false);
            assert_eq!(view.apply_ime(&mut cx, &enter).inserted, committed);
            let composing = snapshot(2, format!("{base}ㅎ"), true);
            assert!(view.apply_ime(&mut cx, &composing).inserted.is_empty());
            view.sync_text_input(&mut cx, Area::Empty, None, true);
            assert_eq!(view.ime_text, composing.text);
            assert_eq!(view.ime_selection, composing.selection_utf8());
            assert_eq!(view.preedit, "ㅎ");

            let finish = snapshot(3, format!("{base}한"), false);
            let delta = view.apply_ime(&mut cx, &finish);
            assert_eq!((delta.removed, delta.inserted.as_str()), (0, "한"));
            view.sync_text_input(&mut cx, Area::Empty, None, true);
            assert_eq!(view.ime_text, IME_SENTINEL);
            assert!(view.preedit.is_empty());
        }

        let composing = snapshot(4, format!("{IME_SENTINEL}a\r한"), true);
        let delta = view.apply_ime(&mut cx, &composing);
        assert_eq!(delta.inserted, "a\r");
        view.blur(&mut cx);
        assert!(view.preedit.is_empty());
        assert_eq!(view.ime_text, IME_SENTINEL);
        view.has_focus = true;
        let fresh = snapshot(5, format!("{IME_SENTINEL}글"), false);
        let delta = view.apply_ime(&mut cx, &fresh);
        assert_eq!((delta.removed, delta.inserted.as_str()), (0, "글"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_paints_wide_find_and_italic_bounds_before_cursor_and_preedit() {
        use makepad_widgets::makepad_draw::CxDraw;

        let mut cx = Cx::new(Box::new(|_, _| {}));
        crate::app::App::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        cx.live_scan_dependencies();
        cx.native_load_dependencies();
        let mut view = WaTerminalView::new_local(&mut cx);
        let mut session = super::super::session::open("h", "t", 100).unwrap();
        session
            .screen
            .write("\x1b[3mA\x1b[0m\r\nA\r\nA😀\r\x1b[2 q".as_bytes());
        session.publish();
        view.find
            .search(&session, "😀", SearchMode::Reset { previous: false });
        view.session = Some(session);
        view.has_focus = true;
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(800.0, 500.0));
        let mut list = DrawList2d::new(&mut cx);
        for preedit in ["", "A"] {
            preedit.clone_into(&mut view.preedit);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            list.begin_always(&mut draw);
            let mut draw = Cx2d::new(&mut draw);
            draw.begin_pass_sized_turtle(Layout::flow_overlay());
            let _ = view.draw_walk(&mut draw, &mut Scope::empty(), Walk::fill());
            draw.end_pass_sized_turtle();
            list.end(&mut draw);
            draw.end_pass(&pass);

            // Inspect the submitted quads in GPU order, not the order of Rust calls.
            let items = &draw.draw_lists[list.id()].draw_items;
            let mut glyphs = Vec::new();
            let mut fills = Vec::new();
            for index in 0..items.len() {
                let Some(call) = items[index].draw_call() else {
                    continue;
                };
                let shader = &draw.draw_shaders[call.draw_shader.draw_shader_id];
                let Some(size) = shader.mapping.rect_size else {
                    continue;
                };
                let atlas = shader
                    .mapping
                    .instances
                    .inputs
                    .iter()
                    .find(|field| field.id == live_id!(texture_index));
                let instances = items[index].instances.as_ref().unwrap();
                for quad in instances.chunks_exact(call.total_instance_slots) {
                    if let Some(atlas) = atlas {
                        glyphs.push((index, quad[atlas.offset], quad[size], quad[size + 1]));
                    } else if shader.type_name == live_id!(DrawColor) {
                        fills.push((index, quad[size]));
                    }
                }
            }
            let (width, _) = view.grid.cell().unwrap();
            let [italic, plain, mixed, emoji, overlay] = glyphs.as_slice() else {
                panic!("unexpected terminal glyphs: {glyphs:?}");
            };
            assert!(fills
                .iter()
                .any(|&(i, w)| i < italic.0 && (w - 2.0 * width as f32).abs() < 0.01));
            assert!((italic.2 - plain.2 - 0.2 * plain.3).abs() < 0.01);
            assert_eq!((mixed.1, emoji.1, overlay.1), (0.0, 1.0, 0.0));
            assert!(fills.iter().any(|&(i, _)| emoji.0 < i && i < overlay.0));
        }
    }

    #[test]
    fn cursor_cells_know_wide_glyphs() {
        let style = CellStyle {
            bold: true,
            ..CellStyle::default()
        };
        let line = Line {
            text: "a한b".into(),
            columns: vec![0, 1, 3],
            runs: vec![
                Run {
                    text: "a".into(),
                    cells: 1,
                    style: CellStyle::default(),
                },
                Run {
                    text: "한b".into(),
                    cells: 3,
                    style,
                },
            ],
            wraps_next: false,
        };
        assert_eq!(cell_at(&line, 0).unwrap().text, "a");
        assert_eq!(
            cell_at(&line, 1),
            Some(CursorCell {
                col: 1,
                text: "한",
                style,
                span: 2,
            })
        );
        assert_eq!(cell_at(&line, 2), cell_at(&line, 1));
        assert_eq!(cell_at(&line, 3).unwrap().text, "b");
        assert_eq!(cell_at(&line, 9), None);
    }
}
