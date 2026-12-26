//! Port of `lib/main.dart` + `lib/app.dart`: process bootstrap, the core event pump, theme and
//! locale resolution, platform lifecycle and multi-window dispatch.
//!
//! One `GuiCore` serves every window (Flutter ran one engine and store per window; host
//! connections are now shared, identity and routes stay per window).

#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use makepad_widgets::*;
use psess_gui_core::{CoreConfig, CoreEvent, EventStage, GuiCore};
#[cfg(target_os = "android")]
use psess_gui_platform::{TailnetPresence, TailnetPresenceState};
use serde_json::Value;

use crate::common::state_delta::StateDelta;
use crate::common::{self, CoreRecipients, UiContext, i18n, wake};
use crate::features::{composer, files, git, timeline};
use crate::fonts::{self, FontRoles, SystemFontState};
use crate::shell::{self, PsessShellWidgetRefExt, platform as shell_platform};
use crate::theme;

live_design! {
    use link::theme::*;
    use link::shaders::*;
    use link::widgets::*;
    // Manual editors construct handles lazily; wildcard imports prune unused Live types.
    use makepad_widgets::text_selection_handles::DrawTextSelectionHandle;
    use crate::shell::PsessWindow;
    use crate::fonts::PsessFontRoles;

    App = {{App}} {
        ui: <Root> {
            main_window = <PsessWindow> {}
        }
        window_template: <PsessWindow> {}
        font_roles: <PsessFontRoles> {}
    }
}

app_main!(App);

static LAUNCH_ARGS: OnceLock<Vec<String>> = OnceLock::new();

/// `main.rs` records argv (relative paths already made absolute) before Makepad starts.
pub fn set_launch_args(argv: Vec<String>) {
    let _ = LAUNCH_ARGS.set(argv);
}

fn launch_args() -> Vec<String> {
    LAUNCH_ARGS
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::args().collect())
}

/// `PSESS_VERSION` from the build (xtask always sets it), else the crate version for plain
/// `cargo run`.
pub fn app_version() -> &'static str {
    option_env!("PSESS_VERSION")
        .filter(|v| !v.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

#[cfg(not(target_arch = "wasm32"))]
fn core_config() -> CoreConfig {
    let state_dir = psess_gui_platform::paths::app_paths().support_dir.clone();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let daemon_home = std::env::var_os("PSESS_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let daemon_home = None;
    CoreConfig {
        state_dir,
        daemon_home,
        default_endpoint: None,
        tailnet_key_store: Some(psess_gui_platform::tailnet_key_store()),
    }
}

/// The browser core keeps its state in the page's storage and connects only to the
/// daemon that served the page.
#[cfg(target_arch = "wasm32")]
fn core_config() -> CoreConfig {
    CoreConfig {
        state_dir: PathBuf::new(),
        default_endpoint: None,
    }
}

// Leave event-loop turns between transcript batches for input and painting.
const CORE_BATCH_BUDGET: Duration = Duration::from_millis(4);
const LAYOUT_RETIREMENT_INTERVAL: f64 = 1.0 / 60.0;
/// Browser: how often the core's timers (reconnects, heartbeats, request
/// deadlines) get a turn when nothing else wakes the app.
#[cfg(target_arch = "wasm32")]
const BROWSER_TICK_SECONDS: f64 = 0.1;
/// Browser: background work per event turn, so input and painting keep going.
#[cfg(target_arch = "wasm32")]
const BROWSER_WORK_BUDGET: Duration = Duration::from_millis(8);

/// Narrow store updates and host-local output frames only. A raw response
/// without a known store owner may belong to a hidden mutation, a sheet,
/// a terminal close shared across windows, or any other retained reader.
#[derive(Default)]
struct CoreStores {
    timeline: bool,
    files: bool,
    git: bool,
}

impl CoreStores {
    fn route(
        wakeup: Option<UiSignal>,
        events: &[CoreEvent],
        recipients: &mut CoreRecipients,
    ) -> Option<Self> {
        if wakeup != Some(wake::CORE) || events.is_empty() {
            return None;
        }
        let mut stores = Self::default();
        for event in events {
            if !stores.include(event, recipients) {
                recipients.clear();
                return None;
            }
        }
        // Output panes consume the wire events in order, unlike the stores'
        // readers. Keep mixed envelopes intact (especially final output + exit).
        if !recipients.output_hosts.is_empty() && (stores.timeline || stores.files || stores.git) {
            recipients.clear();
            return None;
        }
        Some(stores)
    }

    fn include(&mut self, event: &CoreEvent, recipients: &mut CoreRecipients) -> bool {
        match event {
            CoreEvent::HostEvent { host_id, event } => {
                match event["type"].as_str() {
                    Some("agent_stream" | "agent.timeline.replacement") => self.timeline = true,
                    Some("agent.provider_subagents.update")
                        if event["payload"]["kind"] == "timeline" =>
                    {
                        self.timeline = true
                    }
                    Some("terminal.frame") => {
                        if !recipients.output_hosts.contains(host_id) {
                            recipients.output_hosts.push(host_id.clone());
                        }
                    }
                    Some("fs.file.update") => self.files = true,
                    Some("checkout_status_update") => self.git = true,
                    _ => return false,
                }
                !composer::delivery::handles_stream(event)
            }
            CoreEvent::Response {
                request_id, result, ..
            } => {
                if timeline::store::with_store(|s| s.route_response(request_id, result, recipients))
                {
                    self.timeline = true;
                } else if files::store::with(|s| s.route_response(request_id, recipients)) {
                    self.files = true;
                } else if git::store::with_store(|s| s.route_response(request_id, recipients)) {
                    self.git = true;
                } else {
                    return false;
                }
                true
            }
            _ => false,
        }
    }
}

/// Everything that exists once startup succeeded.
struct Runtime {
    core: GuiCore,
    ui: UiContext,
    platform: Option<psess_gui_platform::Platform>,
    /// Secondary windows (`desktop_multi_window` engines in Flutter), by window id.
    windows: Vec<(String, WidgetRef)>,
    next_window: u32,
    system_dark: bool,
    theme_key: String,
    window_ready: bool,
    /// The language the native application menu was last built in.
    menu_locale: &'static str,
    /// The embedded Tailscale presence last handed to the Android foreground service.
    #[cfg(target_os = "android")]
    tailnet_presence: Option<TailnetPresence>,
    /// The core's last `State` publication: batch deltas compare publications, so a local
    /// optimistic write (`write_preference`) still reaches every window with its echo.
    published: Arc<psess_gui_core::CoreState>,
}

#[derive(Live, LiveHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
    #[live]
    window_template: Option<LivePtr>,
    #[rust]
    runtime: Option<Runtime>,
    #[rust]
    text_menu_paste: Option<(psess_gui_platform::PlatformRequestId, u64)>,
    #[rust]
    startup_error: Option<String>,
    #[rust]
    layout_retirement_timer: Timer,
    #[rust]
    wake_roots: Vec<TimerOwner>,
    #[live]
    font_roles: FontRoles,
    #[rust]
    system_fonts: SystemFontState,
    #[cfg(target_arch = "wasm32")]
    #[rust]
    browser_tick: Timer,
}

impl LiveRegister for App {
    fn live_register(cx: &mut Cx) {
        common::widgets::configure_touch_motion();
        makepad_widgets::live_design(cx);
        // Re-link `link::theme` to the PSESS copy (Hangul font fallback in every stock widget).
        crate::theme_makepad::live_design(cx);
        cx.link(live_id!(theme), live_id!(psess_makepad_theme));
        theme::live_design(cx);
        fonts::live_design(cx);
        common::live_design(cx);
        crate::features::live_design(cx);
        shell::panels::live_design(cx);
        shell::sheets::live_design(cx);
        shell::live_design(cx);
    }
}

fn prepare_window(cx: &mut Cx, window: &WidgetRef, id: &str) -> shell::PsessShellRef {
    // Wayland compositors remember the first committed size when maximizing.
    // On X11, mapping at the default size can also overwrite the saved frame
    // with a ConfigureNotify while the maximize request is in flight.
    #[cfg(target_os = "linux")]
    if let Some(geometry) = shell_platform::window_geometry(id)
        && let Some(native) = window.as_window().window_id()
    {
        let model = &mut cx.windows[native];
        model.create_inner_size = Some(dvec2(geometry.width, geometry.height));
        model.create_position = geometry.x.zip(geometry.y).map(|(x, y)| dvec2(x, y));
    }
    let shell = window.widget(id!(shell)).as_psess_shell();
    shell.set_window(cx, id);
    shell
}

impl App {
    fn start(&mut self, cx: &mut Cx) {
        #[cfg(target_arch = "wasm32")]
        {
            // Browser callbacks (socket data, fetches, picked files) queue work for the
            // core; the signal brings it to the next event turn.
            psess_browser::set_wake(SignalToUI::set_ui_signal);
            self.browser_tick = cx.start_interval(BROWSER_TICK_SECONDS);
        }
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| wake::CORE.raise());
        let core = match GuiCore::start(core_config(), wake) {
            Ok(core) => core,
            Err(error) => {
                self.startup_error = Some(format!("{error:#}"));
                shell::set_startup_error(self.startup_error.clone());
                return;
            }
        };
        let handle = core.handle();
        let platform = match psess_gui_platform::Platform::start(
            cx,
            psess_gui_platform::PlatformConfig {
                app_version: app_version().to_string(),
                argv: launch_args(),
                core: handle.clone(),
            },
        ) {
            Ok(platform) => Some(platform),
            Err(error) => {
                shell::set_startup_error(Some(format!("{error:#}")));
                None
            }
        };
        let system_dark = shell_platform::system_prefers_dark();
        theme::update(&Value::Null, system_dark);
        self.runtime = Some(Runtime {
            core,
            ui: UiContext::new(handle),
            platform,
            windows: Vec::new(),
            next_window: 1,
            system_dark,
            theme_key: String::new(),
            window_ready: false,
            menu_locale: "",
            #[cfg(target_os = "android")]
            tailnet_presence: None,
            published: Arc::new(psess_gui_core::CoreState::default()),
        });
        prepare_window(
            cx,
            &self.ui.widget(id!(main_window)),
            common::MAIN_WINDOW_ID,
        );
        shell::register_window(common::MAIN_WINDOW_ID);
        #[cfg(feature = "desktop-smoke")]
        crate::smoke::start(cx);
    }

    /// Graphics changes do not require recomputing fonts, theme or locale.
    fn appearance(runtime: &mut Runtime, cx: &mut Cx) {
        let preferences = runtime.ui.state.get("preferences").unwrap_or(&Value::Null);
        common::clock::set_frame_rate(
            cx,
            crate::features::settings::graphics_frame_rate(preferences),
        );
        let fields = [
            "theme",
            "uiFontFamily",
            "monoFontFamily",
            "uiBaseFontSize",
            "contentFontSize",
            "codeFontSize",
            "contentMaxWidth",
            "language",
        ];
        let key = serde_json::to_string(
            &fields
                .iter()
                .map(|f| preferences.get(f))
                .collect::<Vec<_>>(),
        )
        .unwrap_or_default()
            + if runtime.system_dark { "d" } else { "l" };
        if key == runtime.theme_key {
            return;
        }
        runtime.theme_key = key;
        let themed = theme::update(preferences, runtime.system_dark);
        #[cfg(target_os = "android")]
        {
            let palette = theme::current_palette();
            let color = palette.background;
            let background = 0xff000000
                | (((color.x * 255.0).round() as u32) << 16)
                | (((color.y * 255.0).round() as u32) << 8)
                | (color.z * 255.0).round() as u32;
            psess_gui_platform::appearance::set_system_bars(palette.is_dark, background);
        }
        // Desktop title bars (Windows caption, macOS title bar, X11 frame) match the palette.
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        cx.set_window_dark_appearance(theme::current_palette().is_dark);
        let localized = i18n::set_language(preferences.get("language"));
        if runtime.menu_locale != i18n::locale_tag() {
            runtime.menu_locale = i18n::locale_tag();
            update_native_menu(cx);
        }
        if themed || localized {
            // Palette, typography and strings change every layer of every window.
            #[allow(clippy::disallowed_methods)]
            cx.redraw_all();
        }
    }

    fn apply_core(runtime: &mut Runtime) {
        let ui = &mut runtime.ui;
        let platform = &mut runtime.platform;
        let published = &mut runtime.published;
        for event in &ui.events {
            if let Some(platform) = platform.as_mut() {
                platform.observe_core_event(event);
            }
            crate::features::workspace::host::learn(event);
            ui.usage_requests.observe(event);
            match event {
                CoreEvent::Response {
                    request_id, result, ..
                } => ui.terminal_terminations.settle(request_id, result),
                CoreEvent::State { state } => {
                    let mut delta = StateDelta::between(published, state);
                    // A publication may also replace an optimistic preference, even
                    // when the previous durable publication was identical.
                    if !Arc::ptr_eq(published, &ui.state) {
                        delta.workspace_catalog |= ui.state["preferences"]["navigation"]
                            != state["preferences"]["navigation"];
                        ui.host_facts_revision += 1;
                    } else if delta.content {
                        ui.host_facts_revision += 1;
                    }
                    ui.state_delta.merge(delta);
                    *published = state.clone();
                    ui.state = state.clone();
                }
                CoreEvent::Connected {
                    host_id,
                    server_info,
                } => {
                    ui.host_facts_revision += 1;
                    std::rc::Rc::make_mut(&mut ui.server_infos)
                        .insert(host_id.clone(), server_info.clone());
                }
                _ => {}
            }
        }
    }

    fn open_window(&mut self, cx: &mut Cx, request: shell::WindowRequest) {
        let Some(runtime) = self.runtime.as_mut() else {
            return;
        };
        // Original `openNew`: a dormant first window is shown again instead of a new one.
        if shell::window_state(common::MAIN_WINDOW_ID) == Some(shell::WindowState::Dormant) {
            let main = self.ui.widget(id!(main_window.shell)).as_psess_shell();
            if let Some(window) = main.os_window() {
                shell_platform::show_window(cx, window);
            }
            shell::register_window(common::MAIN_WINDOW_ID);
            main.route(cx, request.route);
            return;
        }
        let id = runtime.next_window.to_string();
        runtime.next_window += 1;
        let window = WidgetRef::new_from_ptr(cx, self.window_template);
        let shell = prepare_window(cx, &window, &id);
        shell.route(cx, request.route);
        shell::register_window(&id);
        runtime.windows.push((id, window));
        // Each new window's `window_menu` rebuilds the native menu from its English DSL names.
        update_native_menu(cx);
    }

    /// The shell of window `id` (`main` or a secondary window).
    #[cfg_attr(not(feature = "desktop-smoke"), allow(dead_code))]
    fn shell_of(&self, id: &str) -> Option<shell::PsessShellRef> {
        if id == common::MAIN_WINDOW_ID {
            return Some(self.ui.widget(id!(main_window.shell)).as_psess_shell());
        }
        let runtime = self.runtime.as_ref()?;
        runtime
            .windows
            .iter()
            .find(|(w, _)| w == id)
            .map(|(_, window)| window.widget(id!(shell)).as_psess_shell())
    }

    /// Hands the event to the lifecycle smoke driver after it was dispatched and drawn.
    #[cfg(feature = "desktop-smoke")]
    fn smoke_event(&self, cx: &mut Cx, event: &Event) {
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let shell_of = |id: &str| self.shell_of(id);
        crate::smoke::handle_event(
            cx,
            event,
            &crate::smoke::Ctx {
                state: &runtime.ui.state,
                shell: &shell_of,
            },
        );
    }
}

/// The macOS application menu (`PsessWindow`'s `window_menu`: app ▸ Quit, File ▸ New Window)
/// in the active language, with the same commands and keys.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn native_menu() -> MacosMenu {
    let item = |name: String, command: LiveId, shift: bool, key: KeyCode| MacosMenu::Item {
        name,
        command,
        shift,
        key,
        enabled: true,
    };
    MacosMenu::Main {
        items: vec![
            MacosMenu::Sub {
                name: "Passession".into(),
                items: vec![item(
                    common::tr("shell.menu.quitApp"),
                    live_id!(psess_quit),
                    false,
                    KeyCode::KeyQ,
                )],
            },
            MacosMenu::Sub {
                name: common::tr("shell.menu.file"),
                items: vec![item(
                    common::tr("shell.menu.newWindow"),
                    live_id!(new_window),
                    true,
                    KeyCode::KeyN,
                )],
            },
        ],
    }
}

/// Rebuilds the native application menu in the active language (macOS; other platforms have
/// no native menu).
fn update_native_menu(cx: &mut Cx) {
    #[cfg(target_os = "macos")]
    cx.update_macos_menu(native_menu());
    #[cfg(not(target_os = "macos"))]
    let _ = cx;
}

/// The Android notification's background presence, labelled in the active language. None
/// while it is off, or when no platform secret store lets a node run.
#[cfg(target_os = "android")]
fn tailnet_presence(tailnet: &Value) -> Option<TailnetPresence> {
    if tailnet["enabled"] != true || tailnet["available"] != true {
        return None;
    }
    let (state, status) = match tailnet["backendState"].as_str().unwrap_or("") {
        "Running" => (TailnetPresenceState::Connected, "tailnet.states.running"),
        "Paused" => (TailnetPresenceState::Paused, "tailnet.states.paused"),
        "Starting" | "NoState" | "" => {
            (TailnetPresenceState::Connecting, "tailnet.states.starting")
        }
        // Sign-in, device approval, a stopped node or an error.
        _ => (
            TailnetPresenceState::NeedsAttention,
            "tailnet.presence.attention",
        ),
    };
    Some(TailnetPresence {
        state,
        title: common::tr("tailnet.embedded"),
        status: common::tr(status),
        pause: common::tr("tailnet.pause"),
        resume: common::tr("tailnet.resume"),
        stop: common::tr("tailnet.stop"),
    })
}

/// Hands the platform a presence only when it changed.
#[cfg(target_os = "android")]
fn sync_tailnet_presence(runtime: &mut Runtime) {
    let presence = tailnet_presence(runtime.ui.state.get("tailnet").unwrap_or(&Value::Null));
    if presence == runtime.tailnet_presence {
        return;
    }
    if let Some(platform) = psess_gui_platform::platform() {
        platform.set_tailnet_presence(presence.clone());
    }
    runtime.tailnet_presence = presence;
}

fn window_accepts_event(
    cx: &Cx,
    event: &Event,
    group: u64,
    timer: Option<TimerOwner>,
    native_window: impl FnOnce() -> Option<WindowId>,
) -> bool {
    if matches!(event, Event::Timer(_)) {
        return timer.is_some_and(|owner| owner.group == group);
    }
    let source = match event {
        Event::WindowGeomChange(e) => Some(e.window_id),
        Event::WindowCloseRequested(e) => Some(e.window_id),
        Event::WindowClosed(e) => Some(e.window_id),
        Event::WindowDragQuery(e) => Some(e.window_id),
        Event::MouseDown(e) => Some(e.window_id),
        Event::MouseMove(e) => Some(e.window_id),
        Event::MouseUp(e) => Some(e.window_id),
        Event::MouseLeave(e) => Some(e.window_id),
        Event::TouchUpdate(e) => Some(e.window_id),
        Event::LongPress(e) => Some(e.window_id),
        Event::Scroll(e) => Some(e.window_id),
        _ => None,
    };
    if source.is_none()
        && !event.is_keyboard_input()
        && !matches!(event, Event::Drag(_) | Event::Drop(_))
    {
        return true;
    }
    native_window().is_none_or(|id| {
        source.is_none_or(|source| source == id)
            && cx.keyboard_event_is_for_window(event, id)
            && cx.drag_event_is_for_window(event, id)
    })
}

fn dispatch_window(
    cx: &mut Cx,
    event: &Event,
    widget: &WidgetRef,
    timer: Option<TimerOwner>,
    ui: &mut UiContext,
    shell: impl FnOnce() -> shell::PsessShellRef,
) {
    if ui.targeted_core() {
        let group = widget.widget_uid().0;
        let recipients = &ui.core_recipients;
        ui.window_roots.extend(
            recipients
                .roots
                .iter()
                .filter(|r| r.group == group)
                .map(|r| r.target),
        );
        let shared = !recipients.files.is_empty()
            || !recipients.checkouts.is_empty()
            || !recipients.output_hosts.is_empty();
        let header = shared && shell().collect_store_roots(recipients, &mut ui.window_roots);
        if header || !ui.window_roots.is_empty() {
            deliver_window(cx, event, widget, timer, ui);
        }
        ui.window_roots.clear();
        return;
    }
    let accepts = if let Some(signal) = ui.panel_wake {
        shell().accepts_wake(signal)
    } else {
        window_accepts_event(cx, event, widget.widget_uid().0, timer, || {
            shell().os_window()
        })
    };
    if accepts {
        deliver_window(cx, event, widget, timer, ui);
    }
}

fn deliver_window(
    cx: &mut Cx,
    event: &Event,
    widget: &WidgetRef,
    timer: Option<TimerOwner>,
    ui: &mut UiContext,
) {
    ui.timer_target = timer.map(|owner| owner.target);
    let owner = TimerOwner {
        group: widget.widget_uid().0,
        target: 0,
    };
    cx.with_timer_owner(owner, |cx| {
        widget.handle_event(cx, event, &mut Scope::with_data(ui));
    });
}

/// Only the first chunk inherits the worker wake. A contended producer
/// cannot make progress by running empty chunks on the GUI thread.
fn dispatch_core_turn(
    budget: Duration,
    mut dispatch_chunk: impl FnMut(bool) -> EventStage,
) -> bool {
    let started = Instant::now();
    let mut first = true;
    loop {
        let stage = dispatch_chunk(first);
        if !matches!(stage, EventStage::Ready { more: true, .. }) || started.elapsed() >= budget {
            return stage.needs_wake();
        }
        first = false;
    }
}

impl AppMain for App {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        common::transition::begin_event(event);
        // Browser: the page thread runs the core and background work between events.
        #[cfg(target_arch = "wasm32")]
        self.browser_turn();
        cx.with_timer_owner(common::APP_TIMERS, |cx| {
            if matches!(event, Event::Signal) {
                self.dispatch_signal(cx, event);
            } else {
                self.dispatch_event(cx, event, None);
                if let Event::Actions(actions) = event {
                    self.handle_text_menu_paste(cx, actions);
                }
            }
        });
        // Commands this event sent reach the core now, not at the next tick.
        #[cfg(target_arch = "wasm32")]
        if let Some(runtime) = &self.runtime {
            runtime.core.turn();
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl App {
    fn browser_turn(&mut self) {
        if let Some(runtime) = &self.runtime {
            runtime.core.turn();
        }
        if common::background::run_queued(BROWSER_WORK_BUDGET) {
            wake::BROWSER_JOBS.raise();
        }
    }
}

impl App {
    fn handle_text_menu_paste(&mut self, cx: &mut Cx, actions: &Actions) {
        use psess_gui_platform::{PlatformAction, PlatformValue};
        for action in actions {
            if let Some(&TextMenuPaste(token)) = action.downcast_ref::<TextMenuPaste>() {
                if let Some(platform) = psess_gui_platform::platform() {
                    self.text_menu_paste = Some((platform.read_clipboard_text(), token));
                } else {
                    cx.complete_text_menu_paste(token, None);
                }
            } else if let Some((id, token)) = self.text_menu_paste
                && let Some(PlatformAction::Completed { request, result }) =
                    action.downcast_ref::<PlatformAction>()
                && id == *request
            {
                self.text_menu_paste = None;
                let text = match result {
                    Ok(PlatformValue::Text(text)) => text.as_deref(),
                    _ => None,
                };
                if let Some(paste) = cx.complete_text_menu_paste(token, text) {
                    self.dispatch_event(cx, &paste, None);
                }
            }
        }
    }

    fn dispatch_signal(&mut self, cx: &mut Cx, event: &Event) {
        let signal = UiSignal::current();
        if signal.includes(wake::ROOTS) {
            wake::take_roots(&mut self.wake_roots);
        }
        if !signal.includes(wake::CORE) || self.runtime.is_none() {
            self.dispatch_event(cx, event, Some(signal));
        } else if dispatch_core_turn(CORE_BATCH_BUDGET, |first| {
            let runtime = self.runtime.as_mut().unwrap();
            let stage = runtime.core.stage_events(&mut runtime.ui.events);
            if let EventStage::Ready {
                backlog, oldest, ..
            } = stage
            {
                cx.frame_trace_core_queue(|| (backlog, oldest));
            }
            // Core and worker notifications can coalesce. Don't starve the
            // workers when the producer owns the queue, or run them twice.
            if !runtime.ui.events.is_empty() || (first && signal != wake::CORE) {
                self.dispatch_event(cx, event, Some(if first { signal } else { wake::CORE }));
            }
            stage
        }) {
            wake::CORE.raise();
        }
        self.wake_roots.clear();
    }

    fn dispatch_event(&mut self, cx: &mut Cx, event: &Event, wakeup: Option<UiSignal>) {
        let timer = match event {
            Event::Timer(e) => cx.take_timer_owner(e.timer_id),
            _ => None,
        };
        if let Event::Startup = event {
            self.start(cx);
        }
        // Retired layouts outlive their row/window. Drain independently of drawing
        // and core startup, with one paced continuation rather than a signal loop.
        // Browser: the periodic tick also polls work that native threads would signal
        // (draft save deadlines).
        #[cfg(target_arch = "wasm32")]
        let browser_tick = {
            if matches!(event, Event::Foreground | Event::Background) {
                cx.stop_timer(self.browser_tick);
                self.browser_tick = cx.start_interval(if matches!(event, Event::Background) {
                    1.0
                } else {
                    BROWSER_TICK_SECONDS
                });
            }
            self.browser_tick.is_event(event).is_some()
        };
        #[cfg(not(target_arch = "wasm32"))]
        let browser_tick = false;
        let retirement_tick = self.layout_retirement_timer.is_event(event).is_some();
        if retirement_tick {
            self.layout_retirement_timer = Timer::default();
        }
        if (retirement_tick
            || (wakeup.is_some_and(|s| s.includes(UiSignal::RETIRED_LAYOUTS))
                && self.layout_retirement_timer.is_empty()))
            && makepad_widgets::makepad_draw::text::collect_retired_layouts()
        {
            self.layout_retirement_timer = cx.start_timeout(LAYOUT_RETIREMENT_INTERVAL);
        }
        let Some(runtime) = self.runtime.as_mut() else {
            // Startup failed: the shell still renders the error (no core, no dispatch scope).
            let owner = TimerOwner {
                group: self.ui.widget_uid().0,
                target: 0,
            };
            if !matches!(event, Event::Timer(_)) || timer.is_some_and(|t| t.group == owner.group) {
                cx.with_timer_owner(owner, |cx| {
                    self.ui.handle_event(cx, event, &mut Scope::empty())
                });
            }
            return;
        };
        let woke = |channel| wakeup.is_some_and(|s| s.includes(channel));
        let signal = woke(UiSignal::BROADCAST);
        let batch = !runtime.ui.events.is_empty();
        if !signal && let Some(channels) = wakeup {
            if !batch {
                // Textures, highlight and diagram workers already know their
                // draw lists. Only secondary consumers need widget dispatch.
                if woke(wake::TIMELINE_IMAGES) {
                    crate::features::timeline::images::handle_event(cx, event, &[]);
                }
                if woke(wake::HIGHLIGHT) {
                    crate::features::timeline::highlight::poll(cx);
                }
                if woke(wake::DIAGRAMS) {
                    crate::features::timeline::mermaid::handle_event(cx, event);
                }
                if woke(UiSignal::FONTS) {
                    self.system_fonts.poll(cx, &self.font_roles);
                }
            }
            if woke(wake::DRAFT) && !woke(wake::COMPOSER) {
                crate::features::composer::service::with(|svc| svc.poll_save());
            }
            if woke(wake::ROOTS) && !batch && !woke(wake::CHAT | wake::COMPOSER) {
                for &owner in &self.wake_roots {
                    let widget = std::iter::once(&self.ui)
                        .chain(runtime.windows.iter().map(|(_, widget)| widget))
                        .find(|widget| widget.widget_uid().0 == owner.group);
                    if let Some(widget) = widget {
                        deliver_window(cx, event, widget, Some(owner), &mut runtime.ui);
                    }
                }
                runtime.ui.timer_target = None;
            }
            if !batch {
                if !woke(
                    wake::FILES
                        | wake::COMPOSER
                        | wake::TIMELINE_IMAGES
                        | wake::CHAT
                        | wake::EDITOR,
                ) {
                    return;
                }
                runtime.ui.panel_wake = Some(channels);
            }
        }
        let stores = CoreStores::route(wakeup, &runtime.ui.events, &mut runtime.ui.core_recipients);
        let global_batch = batch && stores.is_none();
        if stores.is_some() {
            runtime.ui.panel_wake = Some(wake::CORE);
        }
        if stores.is_none()
            && !matches!(event, Event::Timer(_))
            && let Some(platform) = runtime.platform.as_mut()
        {
            platform.handle_event(cx, event);
        }
        if !matches!(event, Event::Timer(_)) || timer == Some(common::APP_TIMERS) {
            common::clock::handle_event(cx, event);
        }
        let appearance_changed = matches!(event, Event::Actions(actions) if actions.iter().any(|action| {
            matches!(
                action.downcast_ref::<psess_gui_platform::PlatformAction>(),
                Some(psess_gui_platform::PlatformAction::Event(psess_gui_platform::PlatformEvent::AppearanceChanged))
            )
        }));
        // Android already invalidates its cached OS values and sends
        // AppearanceChanged on resume and configuration changes. Start,
        // resume and window focus can all accompany that single transition.
        let refresh_appearance = appearance_changed
            || (!cfg!(target_os = "android") && matches!(event, Event::AppGotFocus))
            || (!cfg!(any(target_os = "android", target_os = "ios"))
                && matches!(event, Event::Foreground | Event::Resume));
        if refresh_appearance {
            runtime.system_dark = shell_platform::system_prefers_dark();
            runtime.theme_key.clear();
        }
        if global_batch {
            Self::apply_core(runtime);
        }
        let appearance = refresh_appearance
            || matches!(event, Event::Startup)
            || runtime.ui.state_delta.sections.contains("preferences");
        if appearance {
            Self::appearance(runtime, cx);
            // Android font requests already include the OS locale and both
            // families. Keep the current fallback chain and any worker in
            // flight when only the activity, palette or text scale changed.
            let preferences = runtime.ui.state.get("preferences").unwrap_or(&Value::Null);
            self.system_fonts.request(
                preferences,
                refresh_appearance && !cfg!(target_os = "android"),
            );
        }
        // After `appearance`: a language change relabels the presence.
        #[cfg(target_os = "android")]
        if appearance || runtime.ui.state_delta.sections.contains("tailnet") {
            sync_tailnet_presence(runtime);
        }
        // Paint with bundled fonts immediately; discovery signals apply system
        // faces and invalidate retained layouts through the normal late-font path.
        if (signal || batch) && woke(UiSignal::FONTS) {
            self.system_fonts.poll(cx, &self.font_roles);
        }
        if global_batch {
            composer::handle_core_events(cx, &mut runtime.ui);
        }
        if woke(wake::COMPOSER) || browser_tick {
            crate::features::composer::poll_background(cx);
        }
        let platform_completion = matches!(event, Event::Actions(actions) if actions.iter().any(|action| {
            matches!(action.downcast_ref::<psess_gui_platform::PlatformAction>(),
                Some(psess_gui_platform::PlatformAction::Completed { .. }))
        }));
        let group = timer.map(|owner| owner.group);
        let lifecycle = matches!(
            event,
            Event::Foreground | Event::Resume | Event::Background | Event::Pause
        );
        if global_batch
            || stores.as_ref().is_some_and(|s| s.timeline)
            || signal
            || platform_completion
            || group == Some(common::TIMELINE_TIMERS.group)
            || lifecycle
        {
            crate::features::timeline::handle_event(cx, event, &mut runtime.ui);
        }
        if global_batch
            || stores.as_ref().is_some_and(|s| s.files)
            || woke(wake::FILES)
            || platform_completion
            || group == Some(common::FILE_TIMERS.group)
        {
            let timer_session = timer
                .filter(|owner| owner.group == common::FILE_TIMERS.group)
                .map(|owner| owner.target);
            crate::features::files::handle_event(cx, event, &mut runtime.ui, timer_session);
        }
        if global_batch
            || stores.as_ref().is_some_and(|s| s.git)
            || signal
            || group == Some(common::GIT_TIMERS.group)
            || lifecycle
        {
            crate::features::git::store::with_store(|store| {
                store.handle_event(cx, event, &mut runtime.ui)
            });
        }

        // No raw event in a store-only batch has a widget consumer. Present
        // the settled state once per owner, without rescanning the wire batch.
        if stores.is_some() && runtime.ui.core_recipients.output_hosts.is_empty() {
            runtime.ui.events.clear();
        }
        // Main window first: the first dispatched shell consumes global effects.
        if !runtime.ui.effects.is_empty() || runtime.ui.core_recipients.broadcast {
            runtime.ui.panel_wake = None;
        }
        dispatch_window(cx, event, &self.ui, timer, &mut runtime.ui, || {
            self.ui.widget(id!(main_window.shell)).as_psess_shell()
        });
        for (_, window) in &runtime.windows {
            dispatch_window(cx, event, window, timer, &mut runtime.ui, || {
                window.widget(id!(shell)).as_psess_shell()
            });
        }
        runtime.ui.timer_target = None;
        runtime.ui.panel_wake = None;
        if stores.is_some() {
            runtime.ui.core_recipients.clear();
        }
        if matches!(event, Event::Draw(_)) {
            common::clock::finish_draw(cx);
        }
        runtime.ui.events.clear();
        runtime.ui.terminal_terminations.finish_batch();
        runtime.ui.state_delta = StateDelta::default();

        if !runtime.window_ready {
            if let Some(platform) = runtime.platform.as_mut() {
                platform.window_ready();
            }
            runtime.window_ready = true;
        }
        if stores.is_none()
            && let Some(platform) = runtime.platform.as_mut()
        {
            platform.finish_event(cx, event);
        }

        // Windows closed this event (their shells already ran their guards).
        if let Event::Actions(actions) = event {
            runtime.windows.retain(|(id, window)| {
                let closed = matches!(
                    actions
                        .find_widget_action(window.widget_uid())
                        .cast_ref::<WindowAction>(),
                    WindowAction::WindowClosed
                );
                if closed {
                    crate::features::timeline::store::release_window(cx, id);
                    shell::unregister_window(id);
                }
                !closed
            });
        }
        for request in shell::take_window_requests() {
            self.open_window(cx, request);
        }
        if shell::take_quit() {
            cx.quit();
        }
        #[cfg(feature = "desktop-smoke")]
        self.smoke_event(cx, event);
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;

    #[test]
    fn perf_core_turn_drains_past_the_old_limit_and_yields_on_budget() {
        let mut remaining = 160_usize;
        let mut wakes = 0;
        let mut dispatch_chunk = |first: bool| {
            wakes += usize::from(first);
            let backlog = remaining;
            remaining = remaining.saturating_sub(32);
            EventStage::Ready {
                more: remaining != 0,
                backlog,
                oldest: Duration::ZERO,
            }
        };
        assert!(dispatch_core_turn(Duration::ZERO, &mut dispatch_chunk));
        assert!(!dispatch_core_turn(Duration::MAX, &mut dispatch_chunk));
        assert_eq!(remaining, 0);
        assert_eq!(wakes, 2, "one worker wake per turn, not per core chunk");
    }

    #[test]
    fn busy_core_yields_without_spinning_even_with_an_unlimited_budget() {
        assert!(dispatch_core_turn(Duration::MAX, |first| {
            assert!(first, "must yield to the producer before retrying");
            EventStage::Contended
        }));
    }

    #[test]
    fn core_routing_preserves_delivery_events_global_batches_and_mixed_wakes() {
        let host = |event| CoreEvent::HostEvent {
            host_id: "h".into(),
            event,
        };
        let stream = |kind: &str| {
            host(serde_json::json!({
                "type":"agent_stream","payload":{"agentId":"a","event":{"type":kind}}
            }))
        };
        let mut recipients = CoreRecipients::default();
        let pure = Some(wake::CORE);
        let stores = CoreStores::route(pure, &[stream("timeline")], &mut recipients).unwrap();
        assert!(stores.timeline && !stores.git && !stores.files);
        for extra in [
            UiSignal::BROADCAST,
            wake::ROOTS,
            wake::FILES,
            wake::COMPOSER,
        ] {
            assert!(
                CoreStores::route(
                    Some(wake::CORE | extra),
                    &[stream("timeline")],
                    &mut recipients
                )
                .is_none()
            );
        }
        for event in [
            stream("turn_started"),
            stream("turn_completed"),
            stream("permission_resolved"),
            host(serde_json::json!({"type":"agent_stream","payload":{"receipt":{"agentId":"a"}}})),
            host(serde_json::json!({"type":"agent_attention_required"})),
            CoreEvent::HostResync {
                host_id: "h".into(),
            },
            CoreEvent::Response {
                host_id: "h".into(),
                request_id: "hidden-mutation".into(),
                result: Ok(Value::Null),
            },
            CoreEvent::State {
                state: Arc::new(psess_gui_core::CoreState::default()),
            },
        ] {
            assert!(
                CoreStores::route(pure, &[stream("timeline"), event], &mut recipients).is_none()
            );
        }
    }

    #[test]
    fn core_routing_keeps_terminal_frames_with_their_exit_and_scopes_pure_output_by_host() {
        let frame = |host: &str| CoreEvent::HostEvent {
            host_id: host.into(),
            event: serde_json::json!({"type":"terminal.frame","payload":{"slot":2,"opcode":"output","text":"x"}}),
        };
        let exit = CoreEvent::HostEvent {
            host_id: "a".into(),
            event: serde_json::json!({"type":"terminal_stream_exit","payload":{"slot":2}}),
        };
        let mut recipients = CoreRecipients::default();
        let pure = Some(wake::CORE);
        assert!(CoreStores::route(pure, &[frame("a"), exit], &mut recipients).is_none());
        assert!(recipients.output_hosts.is_empty());
        let stores =
            CoreStores::route(pure, &[frame("a"), frame("b"), frame("a")], &mut recipients)
                .unwrap();
        assert!(!stores.timeline && !stores.git && !stores.files);
        assert_eq!(recipients.output_hosts, ["a", "b"]);
    }

    #[test]
    fn dispatch_timer_reaches_only_the_registered_owner() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let owner = TimerOwner {
            group: 20,
            target: 42,
        };
        let other = TimerOwner {
            group: 21,
            target: 42,
        };
        let timer = cx.with_timer_owner(owner, |cx| {
            cx.with_timer_owner(other, |cx| cx.start_timeout(1.0));
            cx.start_timeout(1.0)
        });
        let event = Event::Timer(makepad_widgets::event::TimerEvent {
            timer_id: timer.0,
            time: None,
        });
        let recipient = cx.take_timer_owner(timer.0);
        let mut received = Vec::new();
        for group in [19, 20, 21] {
            if window_accepts_event(&cx, &event, group, recipient, || None) {
                received.push(recipient.unwrap());
            }
        }
        assert_eq!(received, [owner]);
        assert!(cx.take_timer_owner(timer.0).is_none());
    }
}
