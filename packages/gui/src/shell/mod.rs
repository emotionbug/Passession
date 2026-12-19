//! Port of `lib/ui/shell.dart` (`PsessShell`): one shell per window owns that window's layout
//! (tabs, panes, Explorer, sidebar), mounts feature roots per tab, routes commands and
//! shortcuts, and draws the chrome (header, tab strips, sidebar, overlays).

mod accessibility;
pub mod activity;
pub mod chrome;
pub mod commands;
mod compact;
pub mod hosts;
#[cfg(not(target_arch = "wasm32"))]
mod image_share;
pub mod layout;
pub mod overlays;
pub mod panels;
pub mod permissions;
pub mod platform;
pub mod sheets;
pub mod shortcuts;
pub mod sidebar;
pub mod ui;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use makepad_widgets::event::TouchState;
use makepad_widgets::*;
use psess_gui_core::{CoreError, CoreEvent, RequestId};
use serde_json::Value;

use crate::common::layer::Layer;
use crate::common::overlay::{
    self as overlay_api, DrawLayerScrim, DrawLayerTexture, OVERLAY_ACTION, OverlayRequest,
    SHELL_OWNER,
};
use crate::common::paint::{HitMap, Painter};
use crate::common::state_delta::StateDelta;
use crate::common::wake;
use crate::common::{
    CoreRecipients, LayoutSnapshot, MAIN_WINDOW_ID, PanelActivity, Route, UiCommand, UiContext,
    json as j, set_compact_layout, tr, with_widget_timer,
};
use crate::features::files::FilesPanelWidgetRefExt;
use crate::features::git::{GitActionsButtonWidgetRefExt, GitPanelWidgetRefExt};
use crate::theme;

use layout::{CompactDestination, Layout};
use panels::PanelTemplates;
use ui::Pointer;

live_design! {
    use link::theme::*;
    use link::shaders::*;
    use link::widgets::*;
    use crate::theme::*;
    use crate::common::overlay::DrawLayerScrim;
    use crate::common::overlay::DrawLayerTexture;
    use crate::common::paint::PsessPainter;
    use crate::common::widgets::*;
    use crate::shell::panels::*;
    use psess_gui_platform::qr::QrScanView;

    pub PsessShell = {{PsessShell}} {
        width: Fill, height: Fill,
        painter: <PsessPainter> {}
        overlay_painter: <PsessPainter> {}
        overlay_composite: <DrawLayerTexture> {}
        motion_scrim: <DrawLayerScrim> {}
        draw_icon: { fn get_color(self) -> vec4 { return self.color; } }
        overlay_icon: { fn get_color(self) -> vec4 { return self.color; } }
        templates: <PanelTemplates> {}
        text_field: <PTextField> {}
        search_field: <PTextField> { bare: true }
        qr_scan: <QrScanView> {}
    }

    pub PsessWindow = <Window> {
        pass: { clear_color: (PSESS_DARK_SURFACE1) }
        window: { title: "Passession", inner_size: vec2(1280, 820) }
        caption_bar = { caption_label = { label = { text: "Passession" } } }
        window_menu = {
            main = Main { items: [app, file] }
            app = Sub { name: "Passession", items: [psess_quit] }
            psess_quit = Item { name: "Quit Passession", shift: false, key: KeyQ, enabled: true }
            file = Sub { name: "File", items: [new_window] }
            new_window = Item { name: "New Window", shift: true, key: KeyN, enabled: true }
        }
        // Native surface resize and shell safe insets own keyboard avoidance.
        // Window's default KeyboardView would pan the already-adjusted UI again.
        body = <View> {
            width: Fill, height: Fill,
            shell = <PsessShell> {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Process-wide shell signals read by `App`.

/// A new desktop window (`DesktopHost.openNew`), optionally opening a route in it.
#[derive(Clone, Debug, Default)]
pub struct WindowRequest {
    pub route: Option<psess_gui_platform::PlatformRoute>,
}

/// Lifetime of one desktop window (Flutter `_logicalOpen` + visibility).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowState {
    Visible,
    /// The first window after the user closed it while others stayed open: hidden, not
    /// destroyed (it still handles application events), reused by the next New Window.
    Dormant,
}

thread_local! {
    static WINDOW_REQUESTS: RefCell<Vec<WindowRequest>> = const { RefCell::new(Vec::new()) };
    static QUIT: Cell<bool> = const { Cell::new(false) };
    static STARTUP_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    static WINDOW_STATES: RefCell<Vec<(String, WindowState)>> = const { RefCell::new(Vec::new()) };
}

pub fn request_window(request: WindowRequest) {
    WINDOW_REQUESTS.with(|r| r.borrow_mut().push(request));
    SignalToUI::set_ui_signal();
}

pub fn take_window_requests() -> Vec<WindowRequest> {
    WINDOW_REQUESTS.with(|r| std::mem::take(&mut *r.borrow_mut()))
}

pub(crate) fn request_quit_now() {
    QUIT.with(|q| q.set(true));
}

pub fn take_quit() -> bool {
    QUIT.with(|q| q.replace(false))
}

pub fn set_startup_error(error: Option<String>) {
    STARTUP_ERROR.with(|e| *e.borrow_mut() = error);
}

pub(crate) fn startup_error() -> Option<String> {
    STARTUP_ERROR.with(|e| e.borrow().clone())
}

/// App: a window exists (visible) until `unregister_window`.
pub fn register_window(id: &str) {
    WINDOW_STATES.with(|states| {
        let mut states = states.borrow_mut();
        match states.iter_mut().find(|(w, _)| w == id) {
            Some(entry) => entry.1 = WindowState::Visible,
            None => states.push((id.to_string(), WindowState::Visible)),
        }
    });
}

pub fn unregister_window(id: &str) {
    WINDOW_STATES.with(|states| states.borrow_mut().retain(|(w, _)| w != id));
}

pub fn window_state(id: &str) -> Option<WindowState> {
    WINDOW_STATES.with(|states| {
        states
            .borrow()
            .iter()
            .find(|(w, _)| w == id)
            .map(|(_, s)| *s)
    })
}

pub fn window_states() -> Vec<(String, WindowState)> {
    WINDOW_STATES.with(|states| states.borrow().clone())
}

pub(crate) fn set_window_state(id: &str, state: WindowState) {
    WINDOW_STATES.with(|states| {
        if let Some(entry) = states.borrow_mut().iter_mut().find(|(w, _)| w == id) {
            entry.1 = state;
        }
    });
}

/// Open windows are counted for close decisions and quit votes.
pub(crate) fn open_windows() -> usize {
    WINDOW_STATES.with(|states| {
        states
            .borrow()
            .iter()
            .filter(|(_, s)| *s != WindowState::Dormant)
            .count()
    })
}

// ---------------------------------------------------------------------------------------------

/// Desktop pages shown beside the sidebar (`ShellPages`) or pushed full screen.
#[derive(Clone, Debug, PartialEq)]
pub enum Page {
    /// `SettingsScreen` (always full window, a pushed route in Flutter).
    Settings {
        host_id: Option<String>,
        page: String,
    },
    Schedules {
        host_id: String,
    },
    /// `/sessions` history (`showSessionHistory`).
    Sessions {
        host_id: String,
        all_hosts: bool,
        cwd: String,
        project_key: String,
    },
}

/// Cadence (seconds) for repainting recency lists after activity-only state changes.
pub(crate) const RECENCY_INTERVAL: f64 = 1.0;

/// What a core response we issued means to the shell.
#[derive(Clone, Debug)]
pub enum Pending {
    /// `openAgent`: `fetch_agent_request`, then the tab opens (with a submission error).
    OpenAgent {
        host_id: String,
        error: Option<String>,
        placement: crate::common::TabPlacement,
    },
    /// `navigationRequest` whose success refreshes the host; failures toast.
    Refresh { host_id: String },
    /// `archive_agent_request`: mark History archived only after the daemon confirms.
    ArchiveSession { host_id: String, agent_id: String },
    /// `project.remove.request`: close tabs of the removed workspaces.
    RemoveProject { host_id: String },
    /// `refresh_agent_request`, then `conversation.sync` to the tab (`_reloadAgent`).
    ReloadAgent { tab_key: String },
    /// Only failures toast.
    Plain,
    /// A sheet's (or the sessions page's) request; routed by tag.
    Sheet { sheet: u64, tag: String },
    /// `workspace.label.list.request` for the sidebar display menu catalog.
    LabelCatalog,
    /// Silent (child tab labels).
    Silent,
    /// `AppPreferenceSettings.save`: a failed durable write of `key` restores `previous`
    /// (`None`: the key was absent) and toasts the error.
    SavePreference {
        key: String,
        previous: Option<Value>,
    },
    /// `list_terminals_request` deciding whether closing `key` needs the terminal confirmation.
    TerminalCloseCheck {
        key: String,
        host_id: String,
        terminal_id: String,
    },
    /// `workspace.terminal.new`: `create_terminal_request`, then the terminal tab opens.
    CreateTerminal {
        host_id: String,
        workspace_id: String,
        cwd: String,
        placement: crate::common::TabPlacement,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DispatchRevision {
    layout: u64,
    compact: bool,
    page: bool,
    explorer_moving: bool,
    window_hidden: bool,
    asleep: bool,
}

struct DispatchLayout {
    revision: DispatchRevision,
    snapshot: Rc<LayoutSnapshot>,
    visible: HashSet<String>,
    focused: Option<String>,
    explorer: Option<String>,
    mounted: Vec<String>,
    hidden_files: Vec<String>,
    timer_roots: HashMap<u64, usize>,
    // Indices into mounted. Rebuilt only when the tab/visibility revision changes.
    worker_roots: WorkerRoots,
}

/// A root belongs to exactly one bucket, even when several channels wake
/// together. Looking up a window with no subscribers never scans its tabs.
#[derive(Default)]
struct WorkerRoots(Vec<(UiSignal, Vec<usize>)>);

impl WorkerRoots {
    fn subscribe(&mut self, index: usize, kind: panels::RootKind, visible: bool) {
        use panels::RootKind::*;
        let mask = match kind {
            Chat => wake::CHAT | wake::COMPOSER,
            Creation | Workspace => wake::COMPOSER,
            Files if visible => wake::FILES | wake::EDITOR,
            Files => wake::EDITOR,
            Git if visible => wake::FILES | wake::TIMELINE_IMAGES,
            Git | Terminal | Logs => return,
        };
        if let Some((_, roots)) = self.0.iter_mut().find(|(m, _)| *m == mask) {
            roots.push(index);
        } else {
            self.0.push((mask, vec![index]));
        }
    }

    fn matching(&self, signal: UiSignal) -> impl Iterator<Item = usize> {
        self.0
            .iter()
            .filter(move |(mask, _)| signal.includes(*mask))
            .flat_map(|(_, roots)| roots.iter().copied())
    }
}

impl DispatchLayout {
    fn workers(&self, signal: UiSignal) -> impl Iterator<Item = &String> {
        self.worker_roots
            .matching(signal)
            .map(|index| &self.mounted[index])
    }

    fn timer_root(&self, target: u64) -> Option<&String> {
        self.timer_roots
            .get(&target)
            .map(|&index| &self.mounted[index])
    }
}

#[derive(Default)]
pub struct Data {
    pub window_id: String,
    pub layout: Layout,
    pub restored: bool,
    pub save_timer: Timer,
    pub compact: bool,
    pub size: DVec2,
    pub page: Option<Page>,
    pub page_serial: u64,
    /// Mounted roots by tab key (Flutter `_activated` + retained panels).
    pub panels: HashMap<String, panels::Panel>,
    dispatch_layout: Option<Rc<DispatchLayout>>,
    layout_snapshot: Option<(u64, Rc<LayoutSnapshot>)>,
    visibility_sync_pending: bool,
    pub page_root: Option<(Page, WidgetRef)>,
    schedule_actions: crate::features::schedules::panel::DetachedActions,
    pub command_center: Option<WidgetRef>,
    pub command_center_open: bool,
    pub header_git: Option<WidgetRef>,
    pub header_open_in: Option<WidgetRef>,
    header_shown: bool,
    /// Unlike focus loss, these states mean the surface cannot be seen.
    asleep: bool,
    zero_sized: bool,
    sidebar_observing: bool,
    /// Dirty close guards by owner (`SetCloseGuard`; modified tab dot).
    pub dirty: HashSet<String>,
    pub focus_scope: shortcuts::FocusScope,
    pub pending: HashMap<RequestId, Pending>,
    pub commands: Vec<UiCommand>,
    pub router: shortcuts::Router,
    pub hits: HitMap<String>,
    pub tooltips: HashMap<String, String>,
    pub pointer: Pointer,
    pub overlays: overlays::Overlays,
    pub sidebar: sidebar::SidebarState,
    pub chrome: chrome::ChromeState,
    compact_navigation: compact::Navigation,
    pub activity: activity::Activity,
    pub notification_permission: permissions::NotificationPermission,
    pub os_window: Option<WindowId>,
    pub geometry_applied: bool,
    pub closing: Option<commands::Closing>,
    pub quit_token: Option<u64>,
    pub file_links: HashMap<psess_gui_platform::PlatformRequestId, commands::PendingFileLink>,
    pub file_reveals: HashSet<psess_gui_platform::PlatformRequestId>,
    /// Host removals waiting for their push revocation (request, host, 2.5 s bound).
    pub revoking: Vec<(psess_gui_platform::PlatformRequestId, String, Timer)>,
    /// A route this window opens once its host is known (New Window with a route).
    pub pending_route: Option<psess_gui_platform::PlatformRoute>,
    #[cfg(not(target_arch = "wasm32"))]
    pending_image_share: Option<std::sync::Arc<psess_gui_platform::SharedImages>>,
    /// A close of this window was requested programmatically; runs the same guarded flow as
    /// the OS close button on the next event.
    pub close_requested: bool,
    pub search: Option<WidgetRef>,
    /// Shell-owned menus/dialogs awaiting an answer, by overlay id.
    pub menus: HashMap<u64, commands::ShellOverlay>,
    /// The sessions page (`/sessions`) while shown.
    pub history: Option<sheets::history::HistoryPage>,
    /// Merged label catalog for the display menu (`workspace.label.list`), by label key.
    pub label_catalog: Vec<(String, String, String)>,
    /// The open display menu, rebuilt when preferences change.
    pub display_menu: Option<u64>,
    /// Child agent tabs this window marked open (`psess.open-agent-tab.<clientId>`).
    pub marked_child_tabs: HashSet<String>,
    /// Close allowed for the OS window after guards ran (next close request passes).
    pub close_approved: bool,
    /// Window lost focus or the app went to the background (Flutter not `resumed`).
    pub app_inactive: bool,
    /// A notification asked to open this agent (server, agent id) showing what it waits on.
    pub reveal_agent: Option<(String, String)>,
    /// The agent tab whose chat root reveals its pending permission/question on next draw.
    pub reveal_attention: Option<String>,
    /// Captured session key; the panel may not be mounted until the next paint.
    pub reveal_background: Option<String>,
    /// The layout revision the shell layers last presented.
    pub presented_layout: u64,
    /// Pending repaint of recency lists after activity-only state changes.
    pub recency_timer: Timer,
    recency_sidebar: bool,
    recency_sessions: bool,
}

/// The presentation that changed; layout composition checks each retained region's rect.
pub(crate) enum ShellRegion<'a> {
    Chrome,
    Sidebar,
    Page,
    Sessions,
    Overlays,
    Pane(&'a str),
}

/// The retained layers one window composes (see `common::layer`); pane roots own theirs in
/// `panels::Panel`.
#[derive(Default)]
pub struct ShellLayers {
    /// Window-wide capture box under every layer (shell pointer hits).
    pub bg: Area,
    /// Header, banner, tab strips, dividers and empty states.
    pub chrome: Layer,
    pub sidebar: Layer,
    /// A mounted page root (Settings, Schedules, ...).
    pub page: Layer,
    /// The shell-drawn sessions page.
    pub sessions: Layer,
}

impl ShellLayers {
    fn area(&self) -> Area {
        self.bg
    }

    /// Widget-level redraw requests a composition pass, not every retained child.
    fn redraw(&self, cx: &mut Cx) {
        self.chrome.invalidate(cx);
    }

    fn finish_frame(&mut self, cx: &mut Cx2d) {
        for layer in [
            &mut self.chrome,
            &mut self.sidebar,
            &mut self.page,
            &mut self.sessions,
        ] {
            layer.finish_frame(cx);
        }
    }
}

#[derive(Live, LiveHook, Widget)]
pub struct PsessShell {
    #[live]
    painter: Painter,
    #[redraw]
    #[rust]
    layers: ShellLayers,
    #[live]
    overlay_painter: Painter,
    #[live]
    overlay_composite: DrawLayerTexture,
    #[live]
    motion_scrim: DrawLayerScrim,
    #[live]
    draw_icon: DrawIcon,
    #[live]
    overlay_icon: DrawIcon,
    #[walk]
    walk: Walk,
    #[live]
    templates: PanelTemplates,
    #[live]
    text_field: Option<LivePtr>,
    #[live]
    search_field: Option<LivePtr>,
    #[live]
    qr_scan: Option<LivePtr>,
    #[rust(DrawList2d::new(cx))]
    overlay_list: DrawList2d,
    #[rust]
    data: Data,
}

impl PsessShell {
    fn ui<'a>(scope: &'a mut Scope) -> Option<&'a mut UiContext> {
        scope.data.get_mut::<UiContext>()
    }

    fn is_main(&self) -> bool {
        self.data.window_id == MAIN_WINDOW_ID || self.data.window_id.is_empty()
    }

    /// A modal layer covers the window's pages: a shell dialog, menu or sheet, a panel's
    /// full-window sheet or the Command Center.
    pub(crate) fn pages_covered(&self) -> bool {
        self.data.overlays.is_modal()
            || self.data.command_center_open
            || overlay_api::window_modal_open(&self.data.window_id)
    }

    pub(crate) fn invalidate_region(&self, cx: &mut Cx, region: ShellRegion<'_>) {
        match region {
            ShellRegion::Chrome => {
                self.layers.chrome.invalidate(cx);
                self.data.compact_navigation.invalidate(cx);
                self.data.chrome.invalidate_explorer(cx);
            }
            ShellRegion::Sidebar => {
                self.layers.sidebar.invalidate(cx);
                self.data.sidebar.header_layer.invalidate(cx);
                self.data.sidebar.tree_layer.invalidate(cx);
                self.data.sidebar.footer_layer.invalidate(cx);
            }
            ShellRegion::Page => self.layers.page.invalidate(cx),
            ShellRegion::Sessions => {
                self.layers.sessions.invalidate(cx);
                if let Some(history) = &self.data.history {
                    history.invalidate(cx);
                }
            }
            ShellRegion::Overlays => self.overlay_list.redraw(cx),
            ShellRegion::Pane(key) => {
                if let Some(panel) = self.data.panels.get(key) {
                    panel.layer.invalidate(cx);
                }
            }
        }
    }

    /// Recompute slots; Layer::begin compares the old/new rect and presentation inputs.
    /// Unmoved siblings replay, removed slots detach, new slots paint on first attachment.
    pub(crate) fn invalidate_layout(&self, cx: &mut Cx) {
        self.invalidate_region(cx, ShellRegion::Chrome);
    }

    /// Retained and transient hits both have explicit paint owners. A stale id paints nothing.
    pub(crate) fn redraw_hit_owners(&self, cx: &mut Cx, ids: &[Option<&str>]) {
        for id in ids.iter().flatten() {
            if self
                .data
                .overlays
                .hits
                .since(0)
                .iter()
                .any(|hit| hit.item.as_str() == *id)
            {
                self.data.chrome.invalidate_explorer(cx);
                self.invalidate_region(cx, ShellRegion::Overlays);
            } else if self.data.sidebar.tree_layer.owns_hit(id) {
                self.data.sidebar.tree_layer.invalidate(cx);
            } else if self.data.sidebar.header_layer.owns_hit(id) {
                self.data.sidebar.header_layer.invalidate(cx);
            } else if self.data.sidebar.footer_layer.owns_hit(id) {
                self.data.sidebar.footer_layer.invalidate(cx);
            } else if self
                .data
                .history
                .as_ref()
                .is_some_and(|page| page.redraw_hit(cx, id))
            {
                // The history header or one retained visible row owns this hit.
            } else if self.data.compact_navigation.owns_hit(id) {
                self.data.compact_navigation.invalidate(cx);
            } else if let Some(layer) = [
                &self.layers.chrome,
                &self.layers.sidebar,
                &self.layers.page,
                &self.layers.sessions,
            ]
            .into_iter()
            .find(|layer| layer.owns_hit(id))
            {
                layer.invalidate(cx);
            } else if let Some(panel) = self.data.panels.values().find(|p| p.layer.owns_hit(id)) {
                panel.layer.invalidate(cx);
            }
        }
    }

    /// First state: restore this window's layout (Flutter `_restoreLayout`).
    fn restore(&mut self, ui: &UiContext) {
        if self.data.restored || !j::boolean(&ui.state, "initialized", false) {
            return;
        }
        self.data.restored = true;
        let id = if self.data.window_id.is_empty() {
            MAIN_WINDOW_ID
        } else {
            self.data.window_id.as_str()
        };
        let saved = ui.state.layouts.get(id).cloned().unwrap_or(Value::Null);
        if saved.is_object() {
            self.data.layout = Layout::restore(&saved);
            self.data.dispatch_layout = None;
            self.data.layout_snapshot = None;
        }
        self.data.layout.dirty = false;
        for key in ui.terminal_terminations.tab_keys(&self.data.layout) {
            self.data.layout.close_tab(&key);
        }
    }

    fn schedule_save(&mut self, cx: &mut Cx) {
        if !self.data.layout.dirty || !self.data.restored {
            return;
        }
        self.data.layout.dirty = false;
        cx.stop_timer(self.data.save_timer);
        self.data.save_timer = cx.start_timeout(0.35);
    }

    fn save_layout(&self, ui: &UiContext) {
        let key = if self.is_main() {
            "layout".to_string()
        } else {
            format!("layout:{}", self.data.window_id)
        };
        ui.core.save_state(&key, self.data.layout.to_json());
    }

    /// Shell-level reactions to the core batch (identity remaps, responses).
    fn handle_core_batch(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        self.data.schedule_actions.settle(ui);
        let events = std::mem::take(&mut ui.events);
        let mut published = false;
        for event in &events {
            match event {
                CoreEvent::State { .. } => {
                    self.restore(ui);
                    published = true;
                }
                CoreEvent::HostEvent { event, .. } => {
                    let kind = j::text(event, "type");
                    if kind == "host.identity_changed" || kind == "host.merged" {
                        let payload = j::object(event, "payload");
                        let previous = j::text(payload, "previousHostId");
                        let next = j::text(payload, "hostId");
                        if !previous.is_empty() && !next.is_empty() {
                            let moved = self.data.layout.remap_server(previous, next);
                            for (old, new) in moved {
                                if self.data.marked_child_tabs.remove(&old) {
                                    self.data.marked_child_tabs.insert(new.clone());
                                }
                                if self.data.dirty.remove(&old) {
                                    self.data.dirty.insert(new.clone());
                                }
                                let Some(mut panel) = self.data.panels.remove(&old) else {
                                    continue;
                                };
                                if let std::collections::hash_map::Entry::Vacant(slot) =
                                    self.data.panels.entry(new)
                                {
                                    Rc::make_mut(&mut panel.target).server_id = next.to_owned();
                                    panels::retarget(cx, &panel);
                                    slot.insert(panel);
                                } else {
                                    panels::release(cx, &panel, &mut self.data.focus_scope);
                                }
                            }
                            self.invalidate_layout(cx);
                        }
                    }
                }
                CoreEvent::Response {
                    request_id, result, ..
                } => {
                    if let Some(pending) = self.data.pending.remove(request_id) {
                        commands::on_response(self, cx, ui, request_id, pending, result);
                    }
                }
                // Directory and connection changes reach the layers through the `State`
                // publication the core schedules for each of them.
                CoreEvent::Connected { .. } => {
                    if self.is_main() {
                        permissions::host_connected(self, ui);
                    }
                }
                CoreEvent::Disconnected { .. } | CoreEvent::HostResync { .. } => {}
                CoreEvent::Error { error, .. } => {
                    if error.code != "INVALID_STATE_KEY" {
                        overlays::toast(
                            &mut self.data.overlays,
                            cx,
                            crate::common::error_message(error),
                            true,
                        );
                    }
                }
            }
        }
        ui.events = events;
        if published {
            self.invalidate_for_state(cx, &ui.state_delta);
        }
    }

    /// Invalidate presenters, never the transport envelope. Chat does not display directory
    /// activity timestamps; the filtered sidebar and visible history own recency.
    fn invalidate_for_state(&mut self, cx: &mut Cx, delta: &StateDelta) {
        if delta.is_empty() {
            return;
        }
        if delta.content {
            cx.stop_timer(self.data.recency_timer);
            self.data.recency_timer = Timer::empty();
            self.data.recency_sidebar = false;
            self.data.recency_sessions = false;
            self.invalidate_region(cx, ShellRegion::Chrome);
            self.invalidate_region(cx, ShellRegion::Sidebar);
            self.invalidate_region(cx, ShellRegion::Page);
            self.invalidate_region(cx, ShellRegion::Sessions);
            if self.data.overlays.is_modal() {
                self.invalidate_region(cx, ShellRegion::Overlays);
            }
        } else if !delta.agent_activity.is_empty() && !self.pages_covered() {
            if self.data.chrome.sidebar_rect.size.x > 0.0 {
                self.data.recency_sidebar |=
                    sidebar::touches_visible_activity(&self.data.sidebar, &delta.agent_activity);
            }
            self.data.recency_sessions |= matches!(&self.data.page, Some(Page::Sessions { host_id, all_hosts, .. })
                if *all_hosts || delta.agent_activity.iter().any(|(server, _)| server == host_id));
            if (self.data.recency_sidebar || self.data.recency_sessions)
                && self.data.recency_timer.is_empty()
            {
                self.data.recency_timer = cx.start_timeout(RECENCY_INTERVAL);
            }
        }
        if !delta.content
            && delta.prefs_keys.contains(activity::HISTORY)
            && self.data.overlays.is_modal()
        {
            self.invalidate_region(cx, ShellRegion::Overlays);
        }
        if delta.preference_panels() && matches!(self.data.page, Some(Page::Settings { .. })) {
            self.invalidate_region(cx, ShellRegion::Page);
        }
        for panel in self.data.panels.values() {
            if panel.visible
                && (delta.content
                    || (delta.preference_panels() && panel.kind == panels::RootKind::Git))
            {
                panel.layer.invalidate(cx);
            }
        }
    }

    fn redraw_recency(&mut self, cx: &mut Cx) {
        let sidebar = std::mem::take(&mut self.data.recency_sidebar);
        let sessions = std::mem::take(&mut self.data.recency_sessions);
        if self.pages_covered() {
            return;
        }
        if sidebar && self.data.chrome.sidebar_rect.size.x > 0.0 {
            self.data.sidebar.tree_layer.invalidate(cx);
        }
        if sessions && matches!(self.data.page, Some(Page::Sessions { .. })) {
            self.invalidate_region(cx, ShellRegion::Sessions);
        }
    }

    /// Applies effects pushed by feature roots, hooks and the shell itself, in order.
    fn apply_effects(&mut self, cx: &mut Cx, ui: &mut UiContext) {
        let mut guard = 0;
        while !ui.effects.is_empty() && guard < 16 {
            guard += 1;
            let effects = std::mem::take(&mut ui.effects);
            for effect in effects {
                commands::apply_effect(self, cx, ui, effect);
            }
        }
        for request in overlay_api::take_requests(&self.data.window_id) {
            self.open_overlay(cx, request);
        }
        if let Some(tip) = overlay_api::take_tooltip(&self.data.window_id) {
            let tip = if self.data.overlays.is_modal() {
                None
            } else {
                tip
            };
            overlays::show_tooltip(&mut self.data.overlays, cx, tip);
        }
    }

    fn open_overlay(&mut self, cx: &mut Cx, request: OverlayRequest) {
        let ptr = self.text_field;
        self.data.overlays.open(cx, request, ptr);
        self.invalidate_region(cx, ShellRegion::Overlays);
    }

    /// Answers an overlay back to its owner (feature tab, page, or the shell itself).
    pub(crate) fn overlay_answer(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        owner: &str,
        id: u64,
        args: Value,
    ) {
        if owner == SHELL_OWNER {
            commands::shell_overlay_result(self, cx, ui, id, &args);
            return;
        }
        let mut args = args;
        if let Value::Object(map) = &mut args {
            map.insert("id".into(), Value::from(id));
        }
        if owner.starts_with(overlay_api::WIDGET_OWNER_PREFIX) {
            overlay_api::deliver_widget_answer(owner, id, args);
            return;
        }
        self.queue_command(owner.to_string(), OVERLAY_ACTION.to_string(), args);
    }

    /// Commands go to one tab root on the next signal (Flutter `PsessCommands.invoke`).
    pub(crate) fn queue_command(&mut self, tab_key: String, action: String, args: Value) {
        self.data.commands.push(UiCommand {
            tab_key,
            action,
            args,
            handled: false,
        });
        SignalToUI::set_ui_signal();
    }

    fn dispatch_layout(&mut self) -> Rc<DispatchLayout> {
        self.data.dispatch_layout()
    }

    /// Dispatches one timer owner, visible roots, or retained consumers of
    /// lifecycle/async events. A tab hidden on this frame still owns its work.
    fn dispatch_panels(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        scope: &mut Scope,
        window_modal: bool,
    ) {
        let Some(ui) = Self::ui(scope) else { return };
        let timer_target = ui.timer_target;
        let worker = ui.panel_wake;
        if timer_target == Some(0) {
            return;
        }
        let batch = !ui.events.is_empty();
        let deliver_hidden = batch
            || matches!(
                event,
                Event::Signal
                    | Event::Actions(_)
                    | Event::Startup
                    | Event::Shutdown
                    | Event::Foreground
                    | Event::Background
                    | Event::Resume
                    | Event::Pause
                    | Event::AppGotFocus
                    | Event::AppLostFocus
                    | Event::KeyFocus(_)
                    | Event::KeyFocusLost(_)
                    | Event::DragEnd
                    | Event::LiveEdit
            );
        if timer_target.is_none()
            && !deliver_hidden
            && !crate::common::is_user_input(event)
            && !matches!(
                event,
                Event::NextFrame(_) | Event::Trigger(_) | Event::VirtualKeyboard(_)
            )
        {
            return;
        }
        let requires_visibility = crate::common::is_user_input(event);
        // The compact sidebar replaces the pane. Its controls must not reach
        // retained editors, but the Command Center above the sidebar still owns its input.
        if requires_visibility
            && self.data.compact
            && !self.data.command_center_open
            && chrome::sidebar_visible(self)
        {
            return;
        }
        let mut commands =
            if worker.is_none() && timer_target.is_none() && matches!(event, Event::Signal) {
                std::mem::take(&mut self.data.commands)
            } else {
                Vec::new()
            };
        let mut unhandled: Vec<UiCommand> = Vec::new();
        let layout = self.dispatch_layout();
        if self.data.visibility_sync_pending {
            chrome::sync_panel_activity(self, cx);
        }
        let command_center_input = requires_visibility && self.data.command_center_open;
        let explorer_input = requires_visibility
            && !command_center_input
            && self.data.compact
            && self.data.chrome.explorer_visible();
        let modal_tab = window_modal
            .then(|| {
                layout
                    .visible
                    .iter()
                    .find(|key| overlay_api::window_modal_accepts_tab(&self.data.window_id, key))
            })
            .flatten();
        let page_accepts_input = !command_center_input
            && !explorer_input
            && (!window_modal
                || overlay_api::window_modal_accepts_tab(
                    &self.data.window_id,
                    overlay_api::PAGE_OWNER,
                ));
        let all = (timer_target.is_none() && worker.is_none() && deliver_hidden)
            .then_some(&layout.mounted);
        let visible = (timer_target.is_none() && !deliver_hidden).then_some(&layout.visible);
        // File observation suspension is scheduled by set_visible(false) even
        // though the root just stopped painting. Only its own wake is relevant.
        let hidden_files = matches!(event, Event::NextFrame(_)).then_some(&layout.hidden_files);
        let window_roots = std::mem::take(&mut ui.window_roots);
        let keys = timer_target
            .and_then(|target| layout.timer_root(target))
            .into_iter()
            .chain(worker.into_iter().flat_map(|signal| layout.workers(signal)))
            .chain(window_roots.iter().filter_map(|&id| layout.timer_root(id)))
            .chain(all.into_iter().flatten())
            .chain(visible.into_iter().flatten())
            .chain(hidden_files.into_iter().flatten());
        let app_active = !self.data.app_inactive;
        let compact = self.data.compact;
        let window_id = &self.data.window_id;
        for key in keys {
            let Some(panel) = self.data.panels.get(key) else {
                continue;
            };
            let is_visible = layout.visible.contains(key);
            if (!is_visible
                && panel.kind == panels::RootKind::Git
                && (!batch || !panel.widget.as_git_panel().awaiting_mutation()))
                || command_center_input
                || (explorer_input && layout.explorer.as_ref() != Some(key))
                || (window_modal && modal_tab != Some(key))
                || (requires_visibility && !is_visible)
                || (!deliver_hidden
                    && !is_visible
                    && timer_target.is_none()
                    && !panel.widget.as_files_panel().has_visibility_wake(event))
            {
                continue;
            }
            let widget = panel.widget.clone();
            let target = panel.target.clone();
            {
                let Some(ui) = Self::ui(scope) else { return };
                ui.route = Route::from_target(&target);
                ui.target = Some(target);
                ui.tab_key = Some(key.clone());
                ui.activity = PanelActivity {
                    visible: is_visible,
                    focused: is_visible && layout.focused.as_ref() == Some(key),
                    app_active,
                };
                ui.compact = compact;
                ui.window_id.clone_from(window_id);
                ui.layout = Rc::clone(&layout.snapshot);
                ui.commands
                    .extend(commands.extract_if(.., |command| &command.tab_key == key));
            }
            with_widget_timer(cx, &widget, |cx| widget.handle_event(cx, event, scope));
            if let Some(ui) = Self::ui(scope) {
                unhandled.extend(ui.commands.drain(..).filter(|c| !c.handled));
                ui.target = None;
                ui.tab_key = None;
                ui.activity = PanelActivity::default();
            }
        }
        // Pages and the command center (no tab key; owner "page").
        if worker.is_none()
            && page_accepts_input
            && !(requires_visibility && self.data.command_center_open)
            && let Some((page, widget)) = &self.data.page_root
            && timer_target.is_none_or(|target| target == widget.widget_uid().0)
        {
            if let Some(ui) = Self::ui(scope) {
                ui.route = commands::page_route(page);
                ui.layout = Rc::clone(&layout.snapshot);
                ui.commands.extend(
                    commands.extract_if(.., |command| command.tab_key == overlay_api::PAGE_OWNER),
                );
            }
            with_widget_timer(cx, widget, |cx| widget.handle_event(cx, event, scope));
            if let Some(ui) = Self::ui(scope) {
                ui.commands.clear();
            }
        }
        if (self.data.command_center_open
            || timer_target.is_some()
            || batch
            || matches!(
                event,
                Event::KeyFocus(_) | Event::KeyFocusLost(_) | Event::Actions(_)
            ))
            && (!window_modal || command_center_input)
            && worker.is_none_or(|s| s.includes(wake::FILES))
            && let Some(widget) = &self.data.command_center
            && timer_target.is_none_or(|target| target == widget.widget_uid().0)
        {
            if let Some(ui) = Self::ui(scope) {
                ui.route = Route::CommandCenter;
                ui.layout = Rc::clone(&layout.snapshot);
                ui.compact = compact;
            }
            with_widget_timer(cx, widget, |cx| widget.handle_event(cx, event, scope));
        }
        unhandled.extend(commands);
        if let Some(ui) = Self::ui(scope) {
            ui.window_roots = window_roots;
            for command in unhandled {
                if command.action == OVERLAY_ACTION {
                    continue;
                }
                commands::execute(self, cx, ui, &command.action, &command.args);
            }
        }
    }

    fn dispatch_header(
        &self,
        cx: &mut Cx,
        event: &Event,
        scope: &mut Scope,
        timer_target: Option<u64>,
    ) {
        let shown = self.data.header_shown;
        // An editor launch may finish after the header has gone away.
        let completion = matches!(event, Event::Actions(actions) if actions.iter().any(|a|
            a.downcast_ref::<psess_gui_platform::PlatformAction>().is_some()));
        for widget in [
            self.data.search.as_ref(),
            self.data.header_git.as_ref().filter(|_| shown),
            self.data
                .header_open_in
                .as_ref()
                .filter(|_| shown || completion),
        ]
        .into_iter()
        .flatten()
        {
            if timer_target.is_none_or(|target| target == widget.widget_uid().0) {
                with_widget_timer(cx, widget, |cx| widget.handle_event(cx, event, scope));
            }
        }
    }

    // Sidebar directory streams are independent of the terminal tabs. A
    // hidden sidebar must release them even if no more core batches arrive.
    fn sync_sidebar_terminals(&mut self, cx: &mut Cx, ui: &UiContext) {
        let shown = !self.data.asleep
            && !self.data.window_hidden()
            && self.data.size.x > 0.0
            && self.data.size.y > 0.0
            && chrome::sidebar_visible(self);
        let was_shown = std::mem::replace(&mut self.data.sidebar_observing, shown);
        if shown {
            if !was_shown
                || (!ui.targeted_core() && !ui.events.is_empty())
                || ui.state_delta.workspace_catalog
            {
                let changed = self.data.sidebar.terminals.sync(ui, !was_shown);
                if changed || !was_shown {
                    self.data.sidebar.tree_layer.invalidate(cx);
                }
            }
        } else if was_shown {
            self.data.sidebar.terminals = Default::default();
        }
    }

    fn finish_dispatch(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        scope: &mut Scope,
        overlay_key: (usize, Option<u64>),
    ) {
        if let Some(ui) = Self::ui(scope) {
            sidebar::handle_actions(self, cx, event, ui);
            if let Some(host_id) = self.data.sidebar.expand_host.take() {
                sidebar::expand(ui, &format!("host:{host_id}"));
            }
            self.apply_effects(cx, ui);
            self.schedule_save(cx);
            self.sync_sidebar_terminals(cx, ui);
            if self.is_main() {
                let layout = self.dispatch_layout();
                let target = layout
                    .focused
                    .as_deref()
                    .and_then(|key| self.data.layout.tabs.get(key));
                self.data
                    .activity
                    .update_view(ui, target, !self.data.app_inactive);
            }
        }
        crate::features::timeline::store::set_window_visible(
            cx,
            &self.data.window_id,
            window_state(&self.data.window_id) == Some(WindowState::Visible),
        );
        // Commands above can change the destination. Arm motion in the same event,
        // and consume animation frames even when a modal temporarily owns input.
        self.data.overlays.sync_focus(cx);
        compact::animate(self, cx, event);
        chrome::animate_explorer(self, cx, event);
        chrome::sync_panel_activity(self, cx);
        overlay_api::shield_content(cx, &self.data.window_id, self.data.overlays.area, false);
        if self.data.layout.revision != self.data.presented_layout {
            self.data.presented_layout = self.data.layout.revision;
            self.invalidate_layout(cx);
        }
        if self.data.overlays.presentation_key() != overlay_key {
            self.invalidate_region(cx, ShellRegion::Overlays);
        }
    }
}

impl Widget for PsessShell {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        // A dismissing key still belongs to the modal that was open when it arrived.
        let shell_modal = self.data.overlays.is_modal();
        let command_center = self.data.command_center_open;
        let overlay_key = self.data.overlays.presentation_key();
        // Native web views paint above the app: they step aside for menus, dialogs and sheets,
        // the shell's own and those holding the window's modal slot.
        if let Some(window) = self.data.os_window {
            psess_gui_platform::webview::set_covered(
                window,
                !self.data.overlays.stack.is_empty()
                    || command_center
                    || overlay_api::window_modal_open(&self.data.window_id),
            );
        }
        // Only the matching native window can receive a geometry event.
        if let Event::WindowGeomChange(e) = event
            && Some(e.window_id) == self.data.os_window
        {
            let size = e.new_geom.inner_size;
            self.data.zero_sized = size.x <= 0.0 || size.y <= 0.0;
            commands::record_geometry(self, &e.new_geom);
        }
        match event {
            Event::Background | Event::Pause => self.data.asleep = true,
            Event::Foreground | Event::Resume if self.data.asleep => {
                self.data.asleep = false;
                self.invalidate_layout(cx);
            }
            _ => {}
        }
        commands::apply_initial_geometry(self, cx);
        sheets::register_field_ptr(self.text_field);
        sheets::register_qr_ptr(self.qr_scan);

        let Some(ui) = Self::ui(scope) else {
            // Startup failed: only redraw on resize.
            return;
        };
        set_compact_layout(self.data.compact);
        ui.window_id.clone_from(&self.data.window_id);
        ui.compact = self.data.compact;
        self.restore(ui);
        if self.data.presents_checkout(&ui.core_recipients) {
            self.invalidate_region(cx, ShellRegion::Chrome);
        }
        if ui.panel_wake.is_some() {
            self.dispatch_panels(cx, event, scope, false);
            self.finish_dispatch(cx, event, scope, overlay_key);
            return;
        }
        if let Some(target) = ui.timer_target.filter(|target| *target != 0) {
            self.dispatch_panels(cx, event, scope, false);
            self.dispatch_header(cx, event, scope, Some(target));
            self.finish_dispatch(cx, event, scope, overlay_key);
            return;
        }
        if self.is_main() {
            self.data.activity.handle_event(cx, event, ui);
            if self.data.activity.take_notify_failure() {
                permissions::notify_failed(self);
            }
        }
        if !ui.events.is_empty() {
            self.handle_core_batch(cx, ui);
            commands::apply_terminal_terminations(self, cx, ui);
        }
        self.data.router.update(ui.preferences());
        self.data.router.handle_timer(event);
        if self.data.save_timer.is_event(event).is_some() {
            self.save_layout(ui);
        }
        if self.data.recency_timer.is_event(event).is_some() {
            self.data.recency_timer = Timer::empty();
            self.redraw_recency(cx);
        }
        commands::handle_platform_actions(self, cx, event, ui);
        commands::handle_window_events(self, cx, event, ui);
        overlays::handle_timers(&mut self.data.overlays, cx, event);
        if sidebar::track_modifier(&mut self.data.sidebar, event) {
            self.data.sidebar.tree_layer.invalidate(cx);
        }

        // The toast is painted last, above even standalone tool-call sheets.
        let toast_input = overlays::handle_toast(self, cx, event);
        // Tool-call sheets otherwise take input before the shell's modal stack and content.
        let tool_sheet = !toast_input
            && crate::features::timeline::handle_tool_call_sheets(cx, event, &self.data.window_id);
        let input = crate::common::is_user_input(event);
        let locked = input && (toast_input || tool_sheet || shell_modal);
        // A panel's full-window sheet (`overlay::set_window_modal`) owns the window's input:
        // panels still dispatch (the sheet lives in one), the shell's chrome does not. Shell
        // overlays opened above it (its confirm dialogs) still take input first.
        let window_modal = input
            && overlay_api::window_modal_open(&self.data.window_id)
            && !shell_modal
            && !command_center;
        // The compact explorer's controls own input before its full-window
        // backdrop. Dispatch only that root, not the conversation underneath.
        let explorer_input = input
            && !toast_input
            && self.data.compact
            && self.data.chrome.explorer_visible()
            && !self.data.chrome.explorer.is_moving()
            && !tool_sheet
            && !shell_modal
            && !window_modal
            && !command_center;
        if explorer_input {
            cx.sweep_unlock(self.data.overlays.area);
            self.dispatch_panels(cx, event, scope, false);
        }

        // Modal overlays get the event first and lock the sweep for the content below.
        let modal = if toast_input || tool_sheet || window_modal || (command_center && !shell_modal)
        {
            true
        } else {
            overlays::handle_event(self, cx, event, scope)
        };
        let modal = shell_modal || modal;
        let motion_blocks = input
            && (self.data.compact_navigation.moving() || self.data.chrome.explorer.is_moving());
        // Feature surfaces painted above the panels and the chrome own the pointer inside
        // them: popovers, and the full-window sheet a panel holds. The shell's own layers
        // were dispatched before and need no shield.
        let shell_owns = tool_sheet || shell_modal || (modal && !window_modal && !command_center);
        let popover_key = overlay_api::handle_anchored_popover(
            cx,
            &self.data.window_id,
            self.data.overlays.area,
            event,
            !shell_owns && !command_center,
        );
        overlay_api::shield_content(
            cx,
            &self.data.window_id,
            self.data.overlays.area,
            input && !shell_owns,
        );
        let sidebar_blocked = !chrome::sidebar_visible(self)
            || self.data.app_inactive
            || motion_blocks
            || modal
            || overlay_api::window_modal_open(&self.data.window_id)
            || (self.data.compact && self.data.chrome.explorer_visible());
        let fresh_pointer = matches!(event, Event::MouseDown(_) | Event::TextHandle(_))
            || matches!(event, Event::TouchUpdate(e) if e.touches.iter().any(|t| matches!(t.state, TouchState::Start)));
        if sidebar_blocked || fresh_pointer {
            self.data.sidebar.stop_motion();
        }
        if !sidebar_blocked {
            sidebar::animate(self, cx, event);
        }

        // Autocomplete is not modal. Snapshot its keyboard ownership before
        // dispatch so one Escape can't also interrupt an agent or navigate back.
        let composer_escape = !modal
            && !popover_key
            && matches!(
                event,
                Event::KeyDown(KeyEvent {
                    key_code: KeyCode::Escape,
                    ..
                })
            )
            && self.dispatch_layout().visible.iter().any(|key| {
                self.data
                    .panels
                    .get(key)
                    .is_some_and(|panel| panels::composer_consumes_escape(panel, cx, event))
            });
        let mut key_consumed = popover_key;
        if !modal
            && !key_consumed
            && !composer_escape
            && let Event::KeyDown(key) = event
            && let Some(ui) = Self::ui(scope)
        {
            key_consumed = commands::handle_shortcut(self, cx, ui, key);
        }
        if !modal && !locked && !motion_blocks {
            chrome::observe_pane_focus(self, cx, event);
        }
        if !key_consumed
            && !locked
            && !explorer_input
            && (!motion_blocks || window_modal || command_center)
        {
            self.dispatch_panels(cx, event, scope, window_modal);
        }
        key_consumed |= composer_escape;
        // Feature-owned modal/editor layers must see Back before shell navigation.
        // Keep the arrival-time modal lock even when that event closes its owner.
        if !modal
            && let Event::BackPressed { handled } = event
            && !handled.get()
            && let Some(ui) = Self::ui(scope)
            && commands::back(self, cx, ui)
        {
            handled.set(true);
        }
        if !modal
            && !key_consumed
            && self.data.compact
            && matches!(event, Event::KeyDown(_))
            && overlay_api::take_dismissal(event)
            && let Some(ui) = Self::ui(scope)
        {
            key_consumed = commands::back(self, cx, ui);
        }
        if !(matches!(event, Event::Timer(_))
            || locked
            || window_modal
            || explorer_input
            || key_consumed
            || motion_blocks
            || input && command_center)
        {
            self.dispatch_header(cx, event, scope, None);
        }
        if !modal && !popover_key && !motion_blocks && !key_consumed {
            chrome::handle_event(self, cx, event, scope);
        }
        self.finish_dispatch(cx, event, scope, overlay_key);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(walk);
        // The OS window this shell draws into (close, hide, geometry).
        if self.data.os_window.is_none() {
            self.data.os_window = cx.get_current_window_id();
        }
        let geometry_changed = self.data.size != rect.size;
        self.data.size = rect.size;
        let compact = crate::common::is_compact_width(rect.size.x)
            || theme::MOBILE && rect.size.x < crate::common::COMPACT_WIDTH;
        if compact != self.data.compact {
            self.data.compact = compact;
        }
        if geometry_changed {
            let explorer = compact
                && self.data.page.is_none()
                && self.data.layout.compact_destination == CompactDestination::Explorer;
            self.data
                .chrome
                .explorer
                .snap(if explorer { 1.0 } else { 0.0 });
        }
        set_compact_layout(compact);
        if let Some(ui) = Self::ui(scope) {
            ui.compact = compact;
            ui.window_id.clone_from(&self.data.window_id);
            ui.layout = Rc::clone(&self.dispatch_layout().snapshot);
        }
        if compact && self.data.page.is_none() {
            compact::draw(self, cx, scope, rect);
        } else {
            self.data.compact_navigation.clear(cx);
            chrome::draw_live(self, cx, scope, rect, true);
        }
        // The Command Center (its own overlay draw list) above the content; the shell overlay
        // layer below begins after it, so menus, dialogs and toasts stay on top.
        if self.data.command_center_open
            && let Some(widget) = self.data.command_center.clone()
        {
            if let Some(ui) = Self::ui(scope) {
                ui.route = Route::CommandCenter;
                ui.compact = compact;
            }
            cx.begin_turtle(Walk::abs_rect(rect), makepad_widgets::Layout::default());
            let previous = cx.set_timer_target(widget.widget_uid().0);
            widget.draw_all(cx, scope);
            cx.set_timer_owner(previous);
            cx.end_turtle();
        }
        overlays::draw(self, cx, scope, rect);
        // Width changes can move the sidebar aside during layout, without
        // any navigation command or host event.
        if let Some(ui) = Self::ui(scope) {
            self.sync_sidebar_terminals(cx, ui);
        }
        chrome::sync_panel_activity(self, cx);
        if !self.data.compact_navigation.moving() {
            self.layers.finish_frame(cx);
            for panel in self.data.panels.values_mut() {
                panel.layer.finish_frame(cx);
            }
        }
        accessibility::publish(self, cx, rect);
        DrawStep::done()
    }
}

impl PsessShellRef {
    /// App: names the window (layout file and geometry key).
    pub fn set_window(&self, cx: &mut Cx, id: &str) {
        if let Some(mut shell) = self.borrow_mut() {
            shell.data.window_id = id.to_string();
            shell.data.restored = false;
            shell.invalidate_layout(cx);
        }
    }

    /// App: a routed new window opens this route once its host is known.
    pub fn route(&self, cx: &mut Cx, route: Option<psess_gui_platform::PlatformRoute>) {
        if let Some(mut shell) = self.borrow_mut() {
            shell.data.pending_route = route;
            shell.invalidate_layout(cx);
            SignalToUI::set_ui_signal();
        }
    }

    pub(crate) fn collect_store_roots(
        &self,
        recipients: &CoreRecipients,
        roots: &mut Vec<u64>,
    ) -> bool {
        self.borrow_mut()
            .is_some_and(|mut shell| shell.data.collect_store_roots(recipients, roots))
    }

    pub(crate) fn accepts_wake(&self, signal: UiSignal) -> bool {
        self.borrow_mut().is_some_and(|mut shell| {
            (shell.data.command_center_open && signal.includes(wake::FILES))
                || shell.dispatch_layout().workers(signal).next().is_some()
        })
    }

    /// The OS window this shell draws into, once known.
    pub fn os_window(&self) -> Option<WindowId> {
        self.borrow().and_then(|shell| shell.data.os_window)
    }

    /// Closes this window like its close button, including the document guard.
    pub fn request_close(&self) {
        if let Some(mut shell) = self.borrow_mut() {
            shell.data.close_requested = true;
            SignalToUI::set_ui_signal();
        }
    }

    /// Last drawn size of this window's shell and whether it laid out compact.
    pub fn drawn_layout(&self) -> Option<(DVec2, bool)> {
        self.borrow()
            .map(|shell| (shell.data.size, shell.data.compact))
    }
}

/// `navigationRequest` failure: transport errors, and payloads with `error`,
/// `accepted: false`, `success: false` or `status: agent_create_failed`.
pub fn response_message(result: &Result<Value, CoreError>) -> Option<String> {
    match result {
        Err(error) => Some(crate::common::error_message(error)),
        Ok(payload) => {
            let rejected = !j::is_null_or_missing(payload, "error")
                || payload.get("accepted") == Some(&Value::Bool(false))
                || payload.get("success") == Some(&Value::Bool(false))
                || j::text(payload, "status") == "agent_create_failed";
            rejected.then(|| match payload.get("error") {
                Some(Value::String(error)) if !error.is_empty() => error.clone(),
                Some(error @ Value::Object(_)) => hosts::error_text(error),
                _ => tr("shell.commands.hostRejected"),
            })
        }
    }
}

impl Data {
    fn window_hidden(&self) -> bool {
        self.zero_sized
            || self.close_approved
            || window_state(&self.window_id) == Some(WindowState::Dormant)
    }

    fn hide_header(&mut self, cx: &mut Cx) {
        if std::mem::take(&mut self.header_shown)
            && let Some(widget) = &self.header_git
        {
            widget.as_git_actions_button().unbind(cx);
        }
    }

    fn presents_checkout(&self, recipients: &CoreRecipients) -> bool {
        !recipients.checkouts.is_empty()
            && self.header_shown
            && self
                .layout
                .selected()
                .is_some_and(|t| recipients.has_checkout(&t.server_id, &t.cwd))
    }

    fn collect_store_roots(&mut self, recipients: &CoreRecipients, roots: &mut Vec<u64>) -> bool {
        for owner in &recipients.files {
            if let Some(panel) = self.panels.get(owner) {
                roots.push(panel.widget.widget_uid().0);
            }
        }
        if recipients.checkouts.is_empty() && recipients.output_hosts.is_empty() {
            return false;
        }
        // Hidden Git and output views release their observations. Submitted
        // mutations still have panel-owned responses on the normal core path.
        let layout = self.dispatch_layout();
        for key in &layout.visible {
            let Some(panel) = self.panels.get(key) else {
                continue;
            };
            let host = &panel.target.server_id;
            let accepts = match panel.kind {
                panels::RootKind::Git => recipients.has_checkout(host, &panel.target.cwd),
                panels::RootKind::Logs | panels::RootKind::Terminal => {
                    recipients.output_hosts.contains(host)
                }
                _ => false,
            };
            if accepts {
                roots.push(panel.widget.widget_uid().0);
            }
        }
        self.presents_checkout(recipients)
    }

    pub fn compact_destination(&self) -> CompactDestination {
        self.layout.compact_destination
    }

    fn dispatch_layout(&mut self) -> Rc<DispatchLayout> {
        let revision = DispatchRevision {
            layout: self.layout.revision,
            compact: self.compact,
            page: self.page.is_some(),
            explorer_moving: self.chrome.explorer_visible(),
            window_hidden: self.window_hidden(),
            asleep: self.asleep,
        };
        if let Some(layout) = &self.dispatch_layout
            && layout.revision == revision
        {
            return Rc::clone(layout);
        }
        let explorer = chrome::explorer_keys_for(self).1;
        let mut visible = chrome::visible_tabs(self, explorer.as_deref());
        if revision.window_hidden || revision.asleep {
            visible.retain(|key| {
                let kind = self
                    .layout
                    .target(key)
                    .and_then(|t| panels::root_kind(&t.kind));
                match kind {
                    Some(panels::RootKind::Git) => false,
                    Some(panels::RootKind::Logs | panels::RootKind::Terminal) => {
                        // A real app switch, not focus loss to a permission dialog.
                        !revision.window_hidden
                            && !cfg!(any(
                                target_os = "android",
                                target_os = "ios",
                                target_arch = "wasm32"
                            ))
                    }
                    _ => true,
                }
            });
        }
        let focused = chrome::focused_tab_for(self, explorer.as_deref());
        let mut mounted = Vec::with_capacity(self.panels.len());
        let mut timer_roots = HashMap::with_capacity(self.panels.len());
        let mut worker_roots = WorkerRoots::default();
        let mut hidden_files = Vec::new();
        for (key, panel) in &self.panels {
            let shown = visible.contains(key);
            worker_roots.subscribe(mounted.len(), panel.kind, shown);
            timer_roots.insert(panel.widget.widget_uid().0, mounted.len());
            mounted.push(key.clone());
            if panel.kind == panels::RootKind::Files && !shown {
                hidden_files.push(key.clone());
            }
        }
        let snapshot = match &self.layout_snapshot {
            Some((revision, snapshot)) if *revision == self.layout.revision => Rc::clone(snapshot),
            _ => {
                let snapshot = Rc::new(self.layout.snapshot());
                self.layout_snapshot = Some((self.layout.revision, Rc::clone(&snapshot)));
                snapshot
            }
        };
        let layout = Rc::new(DispatchLayout {
            revision,
            snapshot,
            visible,
            focused,
            explorer,
            mounted,
            hidden_files,
            timer_roots,
            worker_roots,
        });
        self.dispatch_layout = Some(Rc::clone(&layout));
        self.visibility_sync_pending = true;
        layout
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    #[test]
    fn git_visibility_tracks_window_and_tab_without_losing_the_selection() {
        let mut window = Data {
            window_id: "git-visibility".into(),
            ..Data::default()
        };
        let git = crate::common::PanelTarget::new("git_commit", "host", "ws", "/repo");
        let key = git.key();
        window.layout.open(git, false);
        register_window(&window.window_id);
        assert!(window.dispatch_layout().visible.contains(&key));
        window.app_inactive = true;
        assert!(window.dispatch_layout().visible.contains(&key));
        window.asleep = true;
        assert!(!window.dispatch_layout().visible.contains(&key));
        set_window_state(&window.window_id, WindowState::Dormant);
        window.asleep = false;
        assert!(!window.dispatch_layout().visible.contains(&key));
        register_window(&window.window_id);
        assert!(window.dispatch_layout().visible.contains(&key));
        unregister_window(&window.window_id);
        window.layout.open(
            crate::common::PanelTarget::agent("host", "ws", "/repo", "a", ""),
            false,
        );
        assert!(!window.dispatch_layout().visible.contains(&key));
        window.layout.select_tab(&key);
        assert!(window.dispatch_layout().visible.contains(&key));
    }

    #[test]
    fn mixed_worker_wake_visits_each_subscriber_once_without_waking_unrelated_tabs() {
        use panels::RootKind::*;
        let tabs = [
            (Chat, true, "chat"),
            (Git, true, "diff"),
            (Files, false, "background editor"),
            (Files, true, "editor"),
            (Git, false, "hidden git"),
            (Terminal, true, "terminal"),
        ];
        let mut roots = WorkerRoots::default();
        for (index, &(kind, visible, _)) in tabs.iter().enumerate() {
            roots.subscribe(index, kind, visible);
        }
        let subscribers = |mask| {
            roots
                .matching(mask)
                .map(|index| tabs[index].2)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            subscribers(wake::FILES | wake::TIMELINE_IMAGES),
            ["diff", "editor"]
        );
        assert_eq!(subscribers(wake::EDITOR), ["background editor", "editor"]);
        assert_eq!(subscribers(wake::CHAT | wake::COMPOSER), ["chat"]);
        assert!(subscribers(wake::HIGHLIGHT | wake::DIAGRAMS).is_empty());
    }

    #[test]
    fn dispatch_layout_reuses_snapshot_until_revision_changes() {
        let mut window = Data::default();
        let before = window.dispatch_layout();
        assert!(Rc::ptr_eq(&before, &window.dispatch_layout()));
        window.compact = true;
        let compact = window.dispatch_layout();
        assert!(!Rc::ptr_eq(&before, &compact));
        assert!(Rc::ptr_eq(&before.snapshot, &compact.snapshot));
        window.dispatch_layout = None; // mount/unmount invalidates the root map
        assert!(Rc::ptr_eq(
            &before.snapshot,
            &window.dispatch_layout().snapshot
        ));
        window.layout.revision += 1;
        let after = window.dispatch_layout();
        assert!(!Rc::ptr_eq(&before.snapshot, &after.snapshot));
        assert!(Rc::ptr_eq(&after, &window.dispatch_layout()));
    }

    #[cfg(target_os = "linux")]
    fn mounted_shell() -> (Cx, PsessShell) {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        PsessShell::register_main_module(&mut cx);
        crate::app::live_design(&mut cx);
        cx.live_expand();
        cx.live_scan_dependencies();
        cx.native_load_dependencies();
        let shell = PsessShell::new_local(&mut cx);
        (cx, shell)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn core_routing_reaches_the_hidden_file_and_only_the_matching_checkout() {
        use crate::common::PanelTarget;
        let (mut cx, mut shell) = mounted_shell();
        let mut mount = |target: PanelTarget| {
            let panel = panels::mount(&mut cx, &shell.templates, Rc::new(target.clone())).unwrap();
            let id = panel.widget.widget_uid().0;
            shell.data.panels.insert(target.key(), panel);
            shell.data.layout.open(target, false);
            id
        };
        let file = PanelTarget::new("file", "h", "ws", "/repo").with_id("a.rs");
        let owner = file.key();
        let file_id = mount(file);
        mount(PanelTarget::new("file", "h", "ws", "/repo").with_id("b.rs"));
        mount(PanelTarget::new("git_log", "h", "ws", "/repo"));
        let visible = mount(PanelTarget::new("git_commit", "h", "ws", "/repo"));
        shell.data.header_shown = true;
        let mut recipients = CoreRecipients::default();
        recipients.add_file(&owner);
        recipients.add_checkout("other", "/repo");
        recipients.add_checkout("h", "/other");
        let mut roots = Vec::new();
        assert!(!shell.data.collect_store_roots(&recipients, &mut roots));
        assert_eq!(roots, [file_id]);
        roots.clear();
        recipients.add_checkout("h", "/repo");
        assert!(shell.data.collect_store_roots(&recipients, &mut roots));
        assert_eq!(roots, [file_id, visible]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn back_closes_command_center_above_compact_sidebar() {
        let dir = std::env::temp_dir().join(format!("psess-search-{}", uuid::Uuid::new_v4()));
        let core = psess_gui_core::GuiCore::start(
            psess_gui_core::CoreConfig {
                state_dir: dir.join("state"),
                daemon_home: Some(dir.join("daemon")),
                default_endpoint: None,
                tailnet_key_store: None,
            },
            std::sync::Arc::new(|| {}),
        )
        .unwrap();
        let mut ui = UiContext::new(core.handle());
        let (mut cx, mut shell) = mounted_shell();
        shell.data.compact = true;
        shell.data.layout.show_sidebar(true, true);
        let palette = panels::command_center(&mut cx, &shell.templates);
        panels::open_command_center(&mut cx, &palette, false);
        shell.data.command_center = Some(palette.clone());
        shell.data.command_center_open = true;
        let back = Event::BackPressed {
            handled: std::cell::Cell::new(false),
        };
        let mut scope = Scope::with_data(&mut ui);
        shell.dispatch_panels(&mut cx, &back, &mut scope, false);
        shell.dispatch_panels(&mut cx, &Event::Actions(Vec::new()), &mut scope, false);
        assert!(matches!(back, Event::BackPressed { handled } if handled.get()));
        assert!(!panels::command_center_open(&palette));
        assert!(chrome::sidebar_visible(&shell));
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sessions_navigation_unmounts_the_previous_page_before_input_dispatch() {
        let (mut cx, mut shell) = mounted_shell();
        let page = Page::Schedules {
            host_id: "server".into(),
        };
        commands::show_page(&mut shell, &mut cx, page.clone());
        let widget = panels::page_widget(&mut cx, &shell.templates, &page);
        shell.data.page_root = Some((page, widget));
        commands::show_sessions(&mut shell, &mut cx, "server", false, "", "");
        assert!(shell.data.history.is_some());
        assert!(shell.data.page_root.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn compact_reentry_redraws_retained_transcript_on_first_frame() {
        use crate::common::PanelTarget;
        use crate::features::timeline::ChatPanelWidgetRefExt;

        let (mut cx, mut shell) = mounted_shell();
        shell.data.compact = true;
        let target = PanelTarget::agent("srv", "ws", "/w", "streaming", "");
        let panel = panels::mount(&mut cx, &shell.templates, Rc::new(target.clone())).unwrap();
        let transcript = panel
            .widget
            .as_chat_panel()
            .borrow()
            .unwrap()
            .transcript_draw_list_id();
        shell.data.panels.insert(target.key(), panel);
        shell.data.layout.open(target.clone(), false);
        chrome::sync_panel_activity(&mut shell, &mut cx);
        shell.data.layout.show_sidebar(true, true);
        chrome::sync_panel_activity(&mut shell, &mut cx);

        // Neither a new server event nor an animation tick should be needed.
        cx.new_draw_event = DrawEvent::default();
        shell.data.layout.open(target, false);
        let overlay_key = shell.data.overlays.presentation_key();
        shell.finish_dispatch(
            &mut cx,
            &Event::Actions(Vec::new()),
            &mut Scope::empty(),
            overlay_key,
        );
        assert!(cx.new_draw_event.draw_list_will_redraw(&cx, transcript));
    }
}
