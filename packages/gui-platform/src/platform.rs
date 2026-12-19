//! The GUI-thread `Platform` owner and its cloneable `PlatformHandle`.

use crate::{
    action::*,
    audio::{self, engine::AudioEngine},
    native,
    notification_policy::NotificationRequest,
};
use makepad_widgets::makepad_platform::ClipboardContent;
use makepad_widgets::{Cx, Event, SignalToUI};
use psess_gui_core::{CoreEvent, CoreHandle};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

pub struct PlatformConfig {
    pub app_version: String,
    pub argv: Vec<String>,
    pub core: CoreHandle,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Native desktop host, tray and window lifecycle integration.
    pub desktop_host: bool,
    pub editors: bool,
    pub updater: bool,
    pub directory_picker: bool,
    pub save_dialog: bool,
    pub push: bool,
    pub share: bool,
    /// Images can be saved straight into the device's photo library ([`PlatformHandle::save_image`]).
    pub photo_library: bool,
    pub idle: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PickFilesOptions {
    pub multiple: bool,
    pub images_only: bool,
    pub title: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpenEditorRequest {
    pub editor_id: String,
    pub workspace_path: PathBuf,
    pub file_path: Option<PathBuf>,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WindowGeometry {
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub width: f64,
    pub height: f64,
    pub maximized: bool,
}

/// GUI-thread work submitted from other threads.
pub(crate) type MainTask = Box<dyn FnOnce(&mut Cx, &mut PlatformState) + Send>;

/// A single completion for one request; native code finishes it exactly once.
#[must_use]
pub(crate) struct Completion(PlatformRequestId);

impl Completion {
    pub fn id(&self) -> PlatformRequestId {
        self.0
    }
    pub fn finish(self, result: Result<PlatformValue, PlatformError>) {
        post_result(self.0, result);
    }
    pub fn ok(self, value: PlatformValue) {
        self.finish(Ok(value));
    }
    pub fn fail(self, error: PlatformError) {
        self.finish(Err(error));
    }
}

pub(crate) struct Shared {
    next_request: AtomicU64,
    #[cfg(not(target_arch = "wasm32"))]
    pub runtime: tokio::runtime::Runtime,
    main_tasks: Mutex<Vec<MainTask>>,
    pub audio: audio::engine::AudioQueue,
    pub insets: Mutex<SafeInsets>,
    /// Mobile push registration sends through the core's host connections.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub core: CoreHandle,
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    pub desktop: crate::desktop::DesktopShared,
    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub mobile: crate::mobile::MobileShared,
}

impl Shared {
    pub fn next_id(&self) -> PlatformRequestId {
        self.next_request.fetch_add(1, Ordering::Relaxed)
    }
    pub fn completion(&self) -> Completion {
        Completion(self.next_id())
    }
    /// Runs on the GUI thread at the next event (wakes the UI).
    pub fn on_main(&self, task: impl FnOnce(&mut Cx, &mut PlatformState) + Send + 'static) {
        self.main_tasks.lock().unwrap().push(Box::new(task));
        SignalToUI::set_ui_signal();
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.runtime.spawn(future);
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn spawn_blocking<F>(&self, work: F)
    where
        F: FnOnce() + Send + 'static,
    {
        self.runtime.spawn_blocking(work);
    }
    /// Finishes `done` with the result of blocking `work` on a worker thread.
    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    ))]
    pub fn complete_blocking<F>(&self, done: Completion, work: F)
    where
        F: FnOnce() -> Result<PlatformValue, PlatformError> + Send + 'static,
    {
        self.runtime.spawn_blocking(move || done.finish(work()));
    }
}

/// GUI-thread-only state (native objects that are not `Send`).
pub(crate) struct PlatformState {
    pub audio: AudioEngine,
}

pub struct Platform {
    shared: Arc<Shared>,
    state: PlatformState,
}

#[derive(Clone)]
pub struct PlatformHandle(pub(crate) Arc<Shared>);

static HANDLE: OnceLock<PlatformHandle> = OnceLock::new();

/// The process-global handle, available after `Platform::start`.
pub fn platform() -> Option<PlatformHandle> {
    HANDLE.get().cloned()
}

/// Runs one request to completion on the calling (non-GUI) thread. Used by the
/// blocking facades (`desktop::invoke`, `notifications::*`, the tone test).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn blocking(
    start: impl FnOnce(&Arc<Shared>, Completion),
) -> Result<PlatformValue, PlatformError> {
    let handle = platform()
        .ok_or_else(|| PlatformError::new("not_started", "The platform layer has not started."))?;
    let id = handle.0.next_id();
    let receiver = crate::action::wait_for(id);
    start(&handle.0, Completion(id));
    receiver
        .recv()
        .map_err(|_| PlatformError::native("The platform request was dropped."))?
}

impl Platform {
    pub fn start(cx: &mut Cx, config: PlatformConfig) -> anyhow::Result<Platform> {
        anyhow::ensure!(
            HANDLE.get().is_none(),
            "Platform::start was already called."
        );
        #[cfg(target_arch = "wasm32")]
        let _ = (cx, config);
        #[cfg(not(target_arch = "wasm32"))]
        native::prepare_process(cx)?;
        #[cfg(not(target_arch = "wasm32"))]
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("psess-platform")
            .enable_all()
            .build()?;
        let audio = AudioEngine::default();
        let shared = Arc::new(Shared {
            next_request: AtomicU64::new(1),
            #[cfg(not(target_arch = "wasm32"))]
            runtime,
            main_tasks: Mutex::new(Vec::new()),
            audio: audio.queue(),
            insets: Mutex::new(SafeInsets::default()),
            #[cfg(any(target_os = "android", target_os = "ios"))]
            core: config.core.clone(),
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
            desktop: crate::desktop::DesktopShared::new(
                config.app_version.clone(),
                &crate::paths::app_paths().support_dir,
            ),
            #[cfg(any(target_os = "android", target_os = "ios"))]
            mobile: crate::mobile::MobileShared::new(),
        });
        let state = PlatformState { audio };
        let _ = HANDLE.set(PlatformHandle(shared.clone()));
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        crate::desktop::start(&shared, &config);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let state = {
            let mut state = state;
            crate::mobile::start(cx, &shared, &mut state);
            state
        };
        Ok(Platform { shared, state })
    }

    pub fn handle(&self) -> PlatformHandle {
        PlatformHandle(self.shared.clone())
    }

    pub fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        let tasks = std::mem::take(&mut *self.shared.main_tasks.lock().unwrap());
        for task in tasks {
            task(cx, &mut self.state);
        }
        match event {
            Event::AudioDevices(devices) => self.state.audio.devices(cx, devices),
            Event::Signal => self.state.audio.update(cx),
            _ => {}
        }
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        crate::desktop::handle_event(&self.shared);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        crate::mobile::handle_event(cx, &self.shared, &mut self.state, event);
    }

    pub fn finish_event(&mut self, cx: &mut Cx, event: &Event) {
        #[cfg(target_arch = "wasm32")]
        let _ = (cx, event);
        #[cfg(not(target_arch = "wasm32"))]
        if let Event::BackPressed { handled } = event
            && !handled.get()
        {
            // Leaving the app must not stop remote sessions: background the task.
            native::background_app(cx);
            handled.set(true);
        }
    }

    pub fn observe_core_event(&mut self, event: &CoreEvent) {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        crate::mobile::observe_core_event(&self.shared, event);
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        crate::desktop::observe_core_event(&self.shared, event);
        #[cfg(target_arch = "wasm32")]
        let _ = event;
    }

    pub fn window_ready(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        self.shared.desktop.window_ready();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        self.shared.mobile.window_ready();
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
impl Drop for Platform {
    fn drop(&mut self) {
        crate::mobile::shutdown(&self.shared);
    }
}

fn validate_external_url(url: &str) -> Result<String, PlatformError> {
    let parsed = psess_url::Url::parse(url.trim())
        .map_err(|_| PlatformError::invalid(format!("Not a valid URL: {url}")))?;
    match parsed.scheme() {
        "http" | "https" | "mailto" | "psess" => Ok(parsed.to_string()),
        scheme => Err(PlatformError::invalid(format!(
            "Refusing to open a {scheme}: link."
        ))),
    }
}

impl PlatformHandle {
    fn shared(&self) -> &Arc<Shared> {
        &self.0
    }

    #[cfg(target_os = "android")]
    pub(crate) fn network_changed(&self) {
        self.0.core.network_changed();
    }

    pub fn capabilities(&self) -> Capabilities {
        native::capabilities()
    }

    /// Browser calls complete with `Submitted`; whether a new tab opened is unknown.
    pub fn open_external(&self, url: &str) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        match validate_external_url(url) {
            Ok(url) => native::open_external(self.shared(), url, done),
            Err(error) => done.fail(error),
        }
        id
    }

    pub fn open_path(&self, path: &Path) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(not(target_arch = "wasm32"))]
        if !path.is_absolute() {
            done.fail(PlatformError::invalid(format!(
                "Paths must be absolute: {}",
                path.display()
            )));
        } else {
            native::open_path(self.shared(), path.to_owned(), done);
        }
        #[cfg(target_arch = "wasm32")]
        native::open_path(path, done);
        id
    }

    pub fn reveal_path(&self, path: &Path) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(not(target_arch = "wasm32"))]
        native::reveal_path(self.shared(), path.to_owned(), done);
        #[cfg(target_arch = "wasm32")]
        native::reveal_path(path, done);
        id
    }

    /// Completes with `Files` on native clients or `FileBytes` in the browser.
    /// The browser supplies the chooser's title.
    /// Neither backend returns a file when the user cancels.
    pub fn pick_files(&self, options: PickFilesOptions) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::pick_files(self.shared(), options, done);
        id
    }

    pub fn pick_directory(&self, title: Option<String>) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::pick_directory(self.shared(), title, done);
        id
    }

    pub fn save_location(&self, suggested_name: &str) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(not(target_arch = "wasm32"))]
        native::save_location(self.shared(), suggested_name.to_owned(), done);
        #[cfg(target_arch = "wasm32")]
        native::save_location(suggested_name, done);
        id
    }

    /// Hands bytes to the browser's download manager without a local staging file.
    /// Completes with `Submitted`, not confirmation that the user saved the file.
    #[cfg(target_arch = "wasm32")]
    pub fn download_file(&self, name: &str, mime_type: &str, bytes: &[u8]) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::download_file(name, mime_type, bytes, done);
        id
    }

    /// Copy a generated file to a user-selected native document destination.
    /// The caller retains the source until completion; cancellation is `Bool(false)`.
    /// Browser callers use `download_file` instead.
    pub fn save_file(&self, path: &Path, mime_type: &str, name: &str) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(not(target_arch = "wasm32"))]
        native::save_file(
            self.shared(),
            path.to_owned(),
            mime_type.to_owned(),
            name.to_owned(),
            done,
        );
        #[cfg(target_arch = "wasm32")]
        native::save_file(path, mime_type, name, done);
        id
    }

    /// Save an image into the device's photo library without a location prompt (Android:
    /// Pictures/Passession in the gallery; iOS: Photos). Only where
    /// [`Capabilities::photo_library`] is true; completes `PhotoLibrarySaved` once published.
    /// Android's pre-10 document fallback returns `Bool(saved)` instead. The caller retains
    /// the source until completion.
    pub fn save_image(&self, path: &Path, mime_type: &str, name: &str) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(not(target_arch = "wasm32"))]
        native::save_image(
            self.shared(),
            path.to_owned(),
            mime_type.to_owned(),
            name.to_owned(),
            done,
        );
        #[cfg(target_arch = "wasm32")]
        native::save_image(path, mime_type, name, done);
        id
    }

    pub fn share_file(&self, path: &Path, mime_type: &str, name: &str) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(not(target_arch = "wasm32"))]
        native::share_file(
            self.shared(),
            path.to_owned(),
            mime_type.to_owned(),
            name.to_owned(),
            done,
        );
        #[cfg(target_arch = "wasm32")]
        native::share_file(path, mime_type, name, done);
        id
    }

    pub fn transfer_staging_file(&self, name: &str) -> std::io::Result<PathBuf> {
        crate::paths::transfer_staging_file(name)
    }

    /// Browser calls complete with `Submitted`; clipboard permission may still be refused.
    pub fn copy_text(&self, text: String) -> PlatformRequestId {
        self.copy_content(ClipboardContent { text, html: None })
    }

    /// Publish a single clipboard item with plain text and a body-level HTML fragment.
    pub fn copy_html(&self, text: String, html: String) -> PlatformRequestId {
        self.copy_content(ClipboardContent {
            text,
            html: Some(html),
        })
    }

    fn copy_content(&self, content: ClipboardContent) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::copy_text(self.shared(), content, done);
        id
    }

    /// Request only text. Some clipboard owners reject image probes outright.
    pub fn read_clipboard_text(&self) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::read_clipboard_text(self.shared(), done);
        id
    }

    pub fn read_clipboard_images(&self) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::read_clipboard_images(self.shared(), done);
        id
    }

    pub fn copy_image(&self, bytes: Vec<u8>, mime_type: &str) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(not(target_arch = "wasm32"))]
        native::copy_image(self.shared(), bytes, mime_type.to_owned(), done);
        #[cfg(target_arch = "wasm32")]
        native::copy_image(bytes, mime_type, done);
        id
    }

    pub fn notify(&self, request: NotificationRequest) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::notify(self.shared(), request, done);
        id
    }

    /// Shows the OS notification prompt when it still can and completes with
    /// the resulting [`PermissionState`]. On mobile a grant also registers
    /// push on builds provisioned for it.
    pub fn request_notification_permission(&self) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::request_notification_permission(self.shared(), done);
        id
    }

    /// The current notification permission, without prompting.
    pub fn notification_permission_status(&self) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::notification_permission_status(self.shared(), done);
        id
    }

    /// Whether this mobile build has push credentials, independent of permission.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub fn push_availability(&self) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        let shared = self.0.clone();
        self.0.spawn(async move {
            done.finish(
                shared
                    .mobile
                    .push_available()
                    .await
                    .map(PlatformValue::Bool),
            );
        });
        id
    }

    /// Opens the system settings screen for `target`; completes with
    /// `Bool(true)` once it opened, or fails `unsupported` where the OS has no
    /// such screen. Recheck the permission when the app returns to the
    /// foreground.
    pub fn open_permission_settings(&self, target: PermissionSettings) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::open_permission_settings(self.shared(), target, done);
        id
    }

    /// Android power management that may stop the app in the background:
    /// `Json({"batteryOptimized": bool, "backgroundRestricted": bool})`.
    /// Fails `unsupported` on other platforms. Never prompts.
    pub fn background_restrictions(&self) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::background_restrictions(self.shared(), done);
        id
    }

    pub fn set_badge_count(&self, count: u32) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::set_badge_count(self.shared(), count, done);
        id
    }

    pub fn idle_milliseconds(&self) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        native::idle_milliseconds(self.shared(), done);
        id
    }

    /// Plays after everything already queued; completes with `Bool(true)` when
    /// finished or `Bool(false)` when cancelled.
    pub fn play_audio(&self, bytes: Vec<u8>, mime_type: &str) -> PlatformRequestId {
        let id = self.0.next_id();
        submit_audio(&self.0, id, bytes, mime_type);
        id
    }

    pub fn cancel_audio(&self) {
        self.0.on_main(|cx, state| state.audio.cancel(cx));
    }

    pub fn safe_insets(&self) -> SafeInsets {
        *self.0.insets.lock().unwrap()
    }

    pub fn report_error(&self, message: &str) {
        native::report_error(self.shared(), message);
    }

    /// Shows (`Some`) or removes (`None`) the Android background presence of the
    /// embedded Tailscale connection; its controls arrive as
    /// [`PlatformEvent::TailnetControl`](crate::PlatformEvent::TailnetControl).
    #[cfg(target_os = "android")]
    pub fn set_tailnet_presence(&self, presence: Option<crate::action::TailnetPresence>) {
        native::set_tailnet_presence(self.shared(), presence);
    }

    // ----- Desktop host -----

    pub fn desktop_invoke(&self, command: &str, args: Value) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        crate::desktop::invoke_command(self.shared(), command.to_owned(), args, done);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let _ = (command, args);
            done.fail(PlatformError::unsupported(
                "Mobile clients never manage a local daemon.",
            ));
        }
        #[cfg(target_arch = "wasm32")]
        native::desktop_invoke(command, args, done);
        id
    }

    pub fn list_editor_targets(&self) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        self.0.complete_blocking(done, || {
            Ok(PlatformValue::EditorTargets(
                crate::desktop::editors::list_editor_targets(),
            ))
        });
        #[cfg(any(target_os = "android", target_os = "ios"))]
        done.ok(PlatformValue::EditorTargets(Vec::new()));
        #[cfg(target_arch = "wasm32")]
        native::list_editor_targets(done);
        id
    }

    pub fn open_editor(&self, request: OpenEditorRequest) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        self.0.complete_blocking(done, move || {
            crate::desktop::editors::open_editor(&request).map(|()| PlatformValue::None)
        });
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let _ = request;
            done.fail(PlatformError::unsupported(
                "Opening a local editor is a desktop feature.",
            ));
        }
        #[cfg(target_arch = "wasm32")]
        native::open_editor(request, done);
        id
    }

    /// Returns true if closing this window requests a guarded application quit.
    pub fn window_close_requested(&self, open_windows: usize) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            crate::desktop::window_close_requested(self.shared(), open_windows)
        }
        #[cfg(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))]
        {
            let _ = open_windows;
            false
        }
    }

    /// Hides one window without destroying it (the dormant first window kept
    /// for the next New Window). GUI thread. The op runs on Makepad's own
    /// top-level frame for `window` when the platform ops are processed
    /// (Windows: the `CreateWindowExW` frame HWND, resolved then, never a
    /// cached child handle). Routes from notification clicks and links can reopen it.
    /// Only supported with `Capabilities::desktop_host`.
    pub fn hide_window(&self, cx: &mut Cx, window: makepad_widgets::WindowId) {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            cx.push_unique_platform_op(makepad_widgets::CxOsOp::HideWindow(window));
            self.0.desktop.set_dormant(true);
        }
        #[cfg(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))]
        let _ = (cx, window);
    }

    /// Shows a window hidden with [`Self::hide_window`] (restoring it if
    /// minimized) and activates it. GUI thread; same frame resolution.
    pub fn show_window(&self, cx: &mut Cx, window: makepad_widgets::WindowId) {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            cx.push_unique_platform_op(makepad_widgets::CxOsOp::Deminiaturize(window));
            self.0.desktop.set_dormant(false);
        }
        #[cfg(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))]
        let _ = (cx, window);
    }

    pub fn window_geometry(&self, key: &str) -> Option<WindowGeometry> {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        return self.0.desktop.geometry.get(key);
        #[cfg(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))]
        {
            let _ = key;
            None
        }
    }

    pub fn record_window_geometry(&self, key: &str, geometry: WindowGeometry) {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        self.0.desktop.geometry.record(&self.0, key, geometry);
        #[cfg(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))]
        let _ = (key, geometry);
    }

    pub fn request_quit(&self, reason: QuitReason, force: bool) {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        crate::desktop::request_quit(self.shared(), reason, force);
        #[cfg(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))]
        let _ = (reason, force);
    }

    pub fn respond_quit(&self, token: u64, allowed: bool) {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        crate::desktop::respond_quit(self.shared(), token, allowed);
        #[cfg(any(target_os = "android", target_os = "ios", target_arch = "wasm32"))]
        let _ = (token, allowed);
    }

    // ----- Mobile -----

    pub fn revoke_push_host(&self, host_id: &str) -> PlatformRequestId {
        let done = self.0.completion();
        let id = done.id();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        crate::mobile::revoke_host(self.shared(), host_id.to_owned(), done);
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        {
            let _ = host_id;
            done.ok(PlatformValue::None);
        }
        #[cfg(target_arch = "wasm32")]
        native::revoke_push_host(host_id, done);
        id
    }
}

/// Local file paths from a Makepad drop event (`DragItem::FilePath`).
pub fn dropped_file_paths(event: &makepad_widgets::DropEvent) -> Vec<PathBuf> {
    event
        .items
        .iter()
        .filter_map(|item| match item {
            makepad_widgets::DragItem::FilePath { path, .. } => Some(PathBuf::from(path)),
            _ => None,
        })
        .collect()
}

/// Admits `id` to the FIFO before decoding. Native clients decode off the GUI thread.
pub(crate) fn submit_audio(
    shared: &Arc<Shared>,
    id: PlatformRequestId,
    bytes: Vec<u8>,
    mime: &str,
) {
    let queue = &shared.audio;
    let generation = queue.admit(id);
    #[cfg(not(target_arch = "wasm32"))]
    {
        let queue = queue.clone();
        let mime = mime.to_owned();
        shared.spawn_blocking(move || {
            let decoded = audio::decode_source(&bytes, &mime);
            queue.decoded(id, generation, decoded);
        });
    }
    #[cfg(target_arch = "wasm32")]
    queue.decoded(id, generation, audio::decode_source(&bytes, mime));
    SignalToUI::set_ui_signal();
}
