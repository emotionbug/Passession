//! Direct connections to the selected daemon. Desktop can also configure its own stopped
//! daemon through the bundled CLI. Neither path changes the client's saved credentials.

#[cfg(not(target_arch = "wasm32"))]
use std::net::UdpSocket;
use std::net::{IpAddr, SocketAddr};

use makepad_widgets::dvec2;
use serde_json::{Value, json};

use crate::features::settings::host::HostView;
use crate::features::settings::i18n::{t, ta};
use crate::features::settings::pages::{View, host};
use crate::features::settings::platform;
use crate::features::settings::rpc::{Env, ReqError, handler};
use crate::features::settings::state::{Settings, SheetKind};
use crate::features::settings::ui::draw::{Font, Icon};
use crate::features::settings::ui::field::FieldSpec;
use crate::features::settings::ui::kit::{Ctl, Ui, Variant, button, icon_button, row, switch};
use crate::features::settings::ui::overlay::SheetHead;

fn tr(key: &str) -> String {
    t(&format!("desktop.daemon.directAccess.{key}"))
}

struct Config {
    listen: String,
    network: Option<bool>,
    password_set: bool,
    listen_overridden: bool,
    password_overridden: bool,
    restart_required: bool,
    lan: Option<IpAddr>,
}

impl Config {
    fn decode(value: &Value, target: Target) -> Option<Self> {
        let listen = value["listen"].as_str()?;
        let (restart_required, lan) = match target {
            Target::Remote(_) => (
                value["restartRequired"].as_bool()?,
                value["lanAddress"].as_str().and_then(|ip| ip.parse().ok()),
            ),
            #[cfg(not(target_arch = "wasm32"))]
            Target::Local => (false, lan_address(listen)),
        };
        let network = match value.get("network")? {
            Value::Null => None,
            value => Some(value.as_bool()?),
        };
        Some(Self {
            listen: listen.to_owned(),
            network,
            password_set: value["passwordSet"].as_bool()?,
            listen_overridden: value["listenOverridden"].as_bool()?,
            password_overridden: value["passwordOverridden"].as_bool()?,
            restart_required,
            lan,
        })
    }
}

#[derive(Default)]
pub(super) struct State {
    config: Option<Config>,
    loading: bool,
    saving: bool,
    error: Option<String>,
    /// A local restart replaces the worker, not the supervisor.
    #[cfg(not(target_arch = "wasm32"))]
    password_stale: Option<Value>,
}

impl State {
    fn busy(&self) -> bool {
        self.loading || self.saving
    }
}

/// Even leaving and reopening the same host on the same connection creates a new editor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    #[cfg(not(target_arch = "wasm32"))]
    Local,
    Remote(u64),
}

pub struct Remote {
    host: String,
    generation: u64,
    target: Target,
    state: State,
}

fn unavailable(host: &HostView) -> Option<&'static str> {
    if !host.feature("daemonDirectAccess") {
        return Some("unavailable");
    }
    if host.routed
        || !host.can_manage()
        || host.server_info["capabilities"]["daemon_direct_access"] != true
        || host.server_info["serverId"] != host.server_id.as_str()
    {
        return Some("forbidden");
    }
    None
}

impl Remote {
    fn current(&self, host: &HostView) -> bool {
        self.host == host.server_id
            && self.generation == host.connection_generation
            && host.connected()
            && unavailable(host).is_none()
    }
}

fn selected(s: &Settings, env: &Env) -> Option<HostView> {
    if s.section.as_deref() != Some("host/server") {
        return None;
    }
    // Match View::active_host, including its first-host default.
    s.host
        .as_deref()
        .and_then(|id| env.host(id))
        .or_else(|| env.hosts().into_iter().next())
}

impl Target {
    fn key(self, action: &str) -> String {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Local => format!("local.access.{action}"),
            Self::Remote(id) => format!("remote.access.{id}.{action}"),
        }
    }

    fn state(self, s: &mut Settings) -> Option<&mut State> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Local => Some(&mut s.local_daemon.access),
            Self::Remote(_) => s
                .remote_access
                .as_mut()
                .filter(|r| r.target == self)
                .map(|r| &mut r.state),
        }
    }

    fn current(self, s: &Settings, host: Option<&HostView>) -> bool {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Local => {
                s.section.as_deref() == Some("local-daemon")
                    || host.is_some_and(|h| h.local && platform::desktop_available())
            }
            Self::Remote(_) => s.remote_access.as_ref().is_some_and(|r| {
                r.target == self && host.is_some_and(|h| r.current(h))
            }),
        }
    }
}

pub fn reset(s: &mut Settings, host: &str) {
    if s.remote_access.as_ref().is_some_and(|r| r.host == host) {
        s.remote_access = None;
    }
}

/// Only the visible, authorized server page owns a remote editor. Drop its fields on
/// navigation or reconnect, including when the same host is already online again.
pub fn sync(s: &mut Settings, env: &mut Env, view: &View) {
    let host = if s.section.as_deref() == Some("host/server") {
        view.active_host(s)
    } else {
        None
    };
    let remote = host.filter(|h| {
        !(h.local && platform::desktop_available()) && h.connected() && unavailable(h).is_none()
    });
    if let Some(h) = remote {
        if !s.remote_access.as_ref().is_some_and(|r| r.current(h)) {
            let target = Target::Remote(s.next_id());
            s.remote_access = Some(Remote {
                host: h.server_id.clone(),
                generation: h.connection_generation,
                target,
                state: State::default(),
            });
            request_remote(s, env, h, target, None, None);
        }
    } else {
        s.remote_access = None;
    }
    if let Some(id) = s.sheets.iter().find_map(|sheet| match &sheet.kind {
        SheetKind::DaemonAccess(p) if !p.target.current(s, host) => Some(sheet.id),
        _ => None,
    }) {
        s.close_sheet(env, id);
    }
}

/// Never display raw RPC errors or serialize an unexpected reply from a credential change.
fn message(error: &ReqError) -> String {
    let key = match error.code.as_str() {
        "DIRECT_ACCESS_PASSWORD_REQUIRED" => "required",
        "DIRECT_ACCESS_LISTEN_OVERRIDDEN" => "listenOverride",
        "DIRECT_ACCESS_PASSWORD_OVERRIDDEN" => "passwordOverride",
        "DIRECT_ACCESS_UNSUPPORTED_LISTEN" => "socket",
        "DIRECT_ACCESS_INVALID_PASSWORD" => "invalid",
        "DIRECT_ACCESS_INVALID_LISTEN" => "invalidListen",
        "DIRECT_ACCESS_FORBIDDEN" | "PERMISSION_DENIED" => "forbidden",
        "DAEMON_DIRECT_ACCESS_UNAVAILABLE" => "unavailable",
        _ if error.is_reconnect() => "unconfirmed",
        _ => "failed",
    };
    tr(key)
}

fn request_remote(
    s: &mut Settings,
    env: &mut Env,
    host: &HostView,
    target: Target,
    change: Option<Value>,
    sheet: Option<u64>,
) {
    let Some(state) = target.state(s).filter(|state| !state.busy()) else {
        return;
    };
    let writing = change.is_some();
    state.loading = !writing;
    state.saving = writing;
    state.error = None;
    let (request, response) = match change {
        None => (
            json!({"type": "daemon.direct_access.get.request"}),
            "daemon.direct_access.get.response",
        ),
        Some(change) => {
            let mut request = json!({"type": "daemon.direct_access.set.request"});
            request["change"] = change;
            (request, "daemon.direct_access.set.response")
        }
    };
    s.request_on_connection(env, host, request, response, move |s, env, result| {
        if !target.current(s, selected(s, env).as_ref()) {
            return;
        }
        let result = result.and_then(|reply| {
            Config::decode(&reply["config"], target).ok_or_else(|| ReqError::msg(""))
        });
        finish(s, env, target, sheet, result);
    });
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn load_local(s: &mut Settings, env: &mut Env) {
    let state = &mut s.local_daemon.access;
    if state.busy() {
        return;
    }
    state.loading = true;
    s.desktop(
        env,
        "desktop_daemon_direct_access_get",
        json!({}),
        |s, env, result| {
            let result = result.and_then(|config| {
                Config::decode(&config, Target::Local).ok_or_else(|| ReqError::msg(""))
            });
            finish(s, env, Target::Local, None, result);
        },
    );
}

/// Connecting a UDP socket only selects the route: nothing is sent. A remote server
/// supplies its own address; a client network address is never a fallback.
#[cfg(not(target_arch = "wasm32"))]
fn lan_address(listen: &str) -> Option<IpAddr> {
    let host = listen.parse::<SocketAddr>().ok()?.ip();
    if !host.is_unspecified() {
        return None;
    }
    let socket = UdpSocket::bind((host, 0)).ok()?;
    let destination = if host.is_ipv4() {
        "192.0.2.1"
    } else {
        "2001:db8::1"
    };
    socket.connect((destination, 9)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

#[cfg(not(target_arch = "wasm32"))]
fn pending(daemon: &Value, state: &State) -> bool {
    if daemon["status"] != "running" {
        return false;
    }
    if state
        .password_stale
        .as_ref()
        .is_some_and(|pid| *pid == daemon["workerPid"])
    {
        return true;
    }
    let Some(config) = &state.config else {
        return false;
    };
    let Some(active) = daemon["listen"].as_str() else {
        return false;
    };
    match (
        config.listen.parse::<SocketAddr>(),
        active.parse::<SocketAddr>(),
    ) {
        (Ok(saved), Ok(active)) => {
            saved.ip() != active.ip() || (saved.port() != 0 && saved.port() != active.port())
        }
        _ => config.listen != active,
    }
}

fn endpoint(listen: &str, lan: Option<IpAddr>) -> Option<String> {
    let (host, port) = listen.rsplit_once(':')?;
    match host {
        "0.0.0.0" | "[::]" => Some(SocketAddr::new(lan?, port.parse().ok()?).to_string()),
        _ => Some(listen.to_owned()),
    }
}

/// Both the access card and the advanced settings restart button share these guards.
pub fn restart_state(s: &Settings, host: &HostView) -> (bool, bool) {
    #[cfg(not(target_arch = "wasm32"))]
    if host.local && platform::desktop_available() {
        let local = &s.local_daemon;
        return (local.access.busy(), pending(&local.daemon, &local.access));
    }
    let Some(remote) = s.remote_access.as_ref().filter(|r| r.current(host)) else {
        return (false, false);
    };
    let state = &remote.state;
    (
        state.busy(),
        state.config.as_ref().is_some_and(|c| c.restart_required),
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub fn draw_local(ui: &mut Ui, s: &Settings, local: Option<&HostView>) {
    let state = &s.local_daemon.access;
    let daemon = &s.local_daemon.daemon;
    let pending = pending(daemon, state);
    let active = daemon["listen"]
        .as_str()
        .filter(|_| daemon["status"] == "running" && !pending);
    draw(ui, s, local, Target::Local, state, pending, active);
}

pub fn draw_remote(ui: &mut Ui, s: &Settings, host: &HostView) {
    if let Some(reason) = unavailable(host) {
        ui.section_title(&tr("title"), None, None);
        ui.empty_card(&tr(reason), None, false);
        ui.gap(24.0);
        return;
    }
    let Some(remote) = s.remote_access.as_ref().filter(|r| r.current(host)) else {
        return;
    };
    let state = &remote.state;
    let pending = state.config.as_ref().is_some_and(|c| c.restart_required);
    draw(ui, s, Some(host), remote.target, state, pending, None);
}

fn draw(
    ui: &mut Ui,
    s: &Settings,
    host: Option<&HostView>,
    target: Target,
    state: &State,
    pending: bool,
    active: Option<&str>,
) {
    let restarting = host.is_some_and(|h| s.restarting.get(&h.server_id) == Some(&true));
    let busy = state.busy() || restarting;
    let refresh = state.config.is_some().then(|| {
        let action = (!busy).then(|| handler(move |s, env| reload(s, env, target)));
        icon_button(target.key("refresh"), Icon::RotateCw, action)
            .tipped(t("common.actions.reload"))
    });
    ui.section_title(
        &tr("title"),
        Some((target.key("about"), tr("about"))),
        refresh,
    );
    ui.card_begin();
    let Some(config) = &state.config else {
        let line = row(tr("network"));
        ui.row(if state.loading {
            line.hint(t("common.loading"))
        } else {
            line.error(state.error.clone()).control(
                button(
                    target.key("retry"),
                    t("common.actions.retry"),
                    Some(handler(move |s, env| reload(s, env, target))),
                )
                .ctl(),
            )
        });
        ui.card_end();
        ui.gap(24.0);
        return;
    };
    let network = config.network;
    let on = network == Some(true);
    let fixed = config.listen_overridden;
    let hint = match network {
        _ if fixed => "listenOverride",
        None => "socket",
        Some(true) => "networkOn",
        Some(false) => "networkOff",
    };
    let editable = !busy && !fixed && network.is_some();
    let toggle = editable.then(|| handler(move |s, _| set_network(s, target, !on)));
    ui.row(
        row(tr("network"))
            .hint(tr(hint))
            .error(state.error.clone())
            .control(switch(target.key("network"), on, toggle)),
    );
    if network.is_some() {
        let edit = editable.then(|| handler(move |s, _| open(s, target, Edit::Listen)));
        let mut listener = row(tr("listen")).hint(config.listen.clone());
        if !fixed {
            listener = listener.control(button(target.key("listen"), tr("change"), edit).ctl());
        }
        ui.row(listener);
    }

    let (hint, action) = if config.password_overridden {
        ("passwordOverride", None)
    } else if config.password_set {
        ("passwordSet", Some("change"))
    } else {
        ("passwordUnset", Some("set"))
    };
    let mut password = row(tr("password")).hint(tr(hint));
    if let Some(action) = action {
        let open = (!busy).then(|| handler(move |s, _| open(s, target, Edit::Password)));
        password = password.control(button(target.key("password"), tr(action), open).ctl());
    }
    ui.row(password);

    let listen = active.unwrap_or(&config.listen);
    // A saved port 0 is only chosen when the daemon starts.
    if on && !listen.ends_with(":0") {
        let address = row(tr("address"));
        ui.row(match endpoint(listen, config.lan) {
            Some(endpoint) => {
                let shown = Ctl::Label {
                    text: endpoint.clone(),
                    color: ui.pal.foreground,
                    size: 14.0,
                    font: Font::Code,
                    max_w: (ui.w - 72.0).clamp(60.0, 320.0),
                };
                let copy = handler(move |_, env| env.copy(&endpoint, Some(tr("addressCopied"))));
                let copy = icon_button(target.key("copy"), Icon::Copy, Some(copy))
                    .tipped(t("common.actions.copy"));
                address
                    .hint(tr("addressHint"))
                    .control(Ctl::Row(vec![shown, copy], 4.0))
            }
            None => {
                let port = listen.rsplit_once(':').map_or("", |(_, port)| port);
                address.hint(ta(
                    "desktop.daemon.directAccess.addressUnknown",
                    &[("port", port)],
                ))
            }
        });
    }
    if pending {
        let warning = ui.pal.warning;
        let notice = row(tr("pending")).leading(Ctl::Glyph(Icon::TriangleAlert, 16.0, warning));
        ui.row(match host {
            Some(host) => notice.hint(tr("reconnect")).control(host::restart_button(
                s,
                host,
                target.key("restart"),
            )),
            None => notice.hint(ta(
                "desktop.daemon.directAccess.pendingOffline",
                &[("action", &t("desktop.daemon.connect"))],
            )),
        });
    }
    ui.card_end();
    ui.gap(8.0);
    let status = if state.saving {
        t("settingsNative.saving")
    } else if state.loading {
        t("common.loading")
    } else {
        tr("security")
    };
    ui.para(&status, 12.0, ui.pal.muted);
    ui.gap(24.0);
}

fn reload(s: &mut Settings, _env: &mut Env, target: Target) {
    if target.state(s).is_none_or(|state| state.busy()) {
        return;
    }
    match target {
        #[cfg(not(target_arch = "wasm32"))]
        Target::Local => load_local(s, _env),
        Target::Remote(_) => s.remote_access = None, // sync starts the next read.
    }
}

fn set_network(s: &mut Settings, target: Target, on: bool) {
    let Some(state) = target.state(s).filter(|state| !state.busy()) else {
        return;
    };
    let Some(config) = &state.config else {
        return;
    };
    if on && !config.password_set {
        open(s, target, Edit::Network);
        return;
    }
    let mode = if on { "network" } else { "local" };
    let apply = handler(move |s, env| save(s, env, target, json!({"mode": mode}), None));
    let action = tr(if on { "allow" } else { "restrict" });
    let warning = format!("{}\n\n{}", tr("security"), tr("reconnect"));
    s.confirm(tr("network"), warning, action, false, apply);
}

fn save(s: &mut Settings, env: &mut Env, target: Target, change: Value, sheet: Option<u64>) {
    let host = selected(s, env);
    if !target.current(s, host.as_ref()) {
        return;
    }
    if target
        .state(s)
        .is_none_or(|state| state.busy() || state.config.is_none())
    {
        if let Some(id) = sheet
            && let Some(SheetKind::DaemonAccess(p)) = s.sheet_mut(id)
        {
            p.submit_error = Some(tr("unconfirmed"));
        }
        return;
    }
    if let Some(id) = sheet
        && let Some(SheetKind::DaemonAccess(p)) = s.sheet_mut(id)
    {
        p.saving = true;
    }
    match target {
        Target::Remote(_) => {
            if let Some(host) = host {
                request_remote(s, env, &host, target, Some(change), sheet);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        Target::Local => {
            let state = &mut s.local_daemon.access;
            state.saving = true;
            state.error = None;
            let password = change.get("password").is_some();
            s.desktop(
                env,
                "desktop_daemon_direct_access_set",
                change,
                move |s, env, result| {
                    let result = result.and_then(|config| {
                        Config::decode(&config, target).ok_or_else(|| ReqError::msg(""))
                    });
                    if finish(s, env, target, sheet, result) {
                        saved_local(s, env, password);
                    }
                },
            );
        }
    }
}

fn finish(
    s: &mut Settings,
    env: &mut Env,
    target: Target,
    sheet: Option<u64>,
    result: Result<Config, ReqError>,
) -> bool {
    let Some(state) = target.state(s) else {
        return false;
    };
    let writing = state.saving;
    state.saving = false;
    state.loading = false;
    match result {
        Ok(config) => {
            if writing && matches!(target, Target::Remote(_)) {
                let text = if config.restart_required {
                    "savedRestart"
                } else {
                    "saved"
                };
                env.toast(tr(text), false);
            }
            state.config = Some(config);
            state.error = None;
            if let Some(id) = sheet {
                s.close_sheet(env, id);
            }
            true
        }
        Err(error) => {
            let denied = matches!(
                error.code.as_str(),
                "DIRECT_ACCESS_FORBIDDEN" | "PERMISSION_DENIED"
            );
            if !writing || denied {
                state.config = None;
            }
            let text = message(&error);
            if let Some(id) = sheet.filter(|_| !denied) {
                if let Some(SheetKind::DaemonAccess(p)) = s.sheet_mut(id) {
                    p.saving = false;
                    p.submit_error = Some(text);
                }
            } else {
                state.error = Some(text);
                if let Some(id) = sheet {
                    s.close_sheet(env, id);
                }
            }
            false
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn saved_local(s: &mut Settings, env: &mut Env, password: bool) {
    s.desktop(
        env,
        "desktop_daemon_status",
        json!({}),
        move |s, env, result| {
            let local = &mut s.local_daemon;
            if let Ok(daemon) = result {
                if password {
                    local.access.password_stale =
                        Some(daemon["workerPid"].clone()).filter(|worker| !worker.is_null());
                }
                local.daemon = daemon;
            }
            if local.daemon["status"] != "running" {
                env.toast(tr("savedStopped"), false);
            } else if password || pending(&local.daemon, &local.access) {
                env.toast(tr("savedRestart"), false);
            }
        },
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    Password,
    Network,
    Listen,
}

pub struct AccessSheet {
    target: Target,
    edit: Edit,
    initial_listen: String,
    replace: bool,
    ask_password: bool,
    reveal: bool,
    listen_error: Option<String>,
    password_error: Option<String>,
    confirm_error: Option<String>,
    submit_error: Option<String>,
    pub saving: bool,
}

fn open(s: &mut Settings, target: Target, edit: Edit) {
    let Some(state) = target.state(s).filter(|state| !state.busy()) else {
        return;
    };
    let Some(config) = &state.config else {
        return;
    };
    let ask_password = edit != Edit::Listen || !config.password_set;
    if (ask_password && config.password_overridden)
        || (edit != Edit::Password && (config.listen_overridden || config.network.is_none()))
    {
        return;
    }
    let sheet = AccessSheet {
        target,
        edit,
        initial_listen: if edit == Edit::Listen {
            config.listen.clone()
        } else {
            String::new()
        },
        replace: config.password_set,
        ask_password,
        reveal: false,
        listen_error: None,
        password_error: None,
        confirm_error: None,
        submit_error: None,
        saving: false,
    };
    s.open_sheet(SheetKind::DaemonAccess(sheet), 460.0);
}

fn custom_listener(input: &str) -> Option<SocketAddr> {
    let address = input.trim();
    if address.contains('%') {
        return None;
    }
    address.parse::<SocketAddr>().ok().filter(|a| a.port() != 0)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Field {
    Password,
    Confirm,
}

/// The first reason a new password cannot be saved: the field it belongs to and its message.
/// Spaces count; the daemon accepts up to 72 UTF-8 bytes.
fn problem(password: &str, confirm: &str) -> Option<(Field, &'static str)> {
    if password.is_empty() {
        Some((Field::Password, "empty"))
    } else if password.trim().is_empty() || password.len() > 72 || password.contains('\0') {
        Some((Field::Password, "invalid"))
    } else if password != confirm {
        Some((Field::Confirm, "mismatch"))
    } else {
        None
    }
}

pub fn head(id: u64, p: &AccessSheet) -> SheetHead {
    let title = match p.edit {
        Edit::Listen => "listen",
        _ if p.replace => "changeTitle",
        _ => "setTitle",
    };
    let mut head = SheetHead::new(tr(title));
    head.dismissible = !p.saving;
    head.stretch_actions = true;
    head.actions.push(
        button(
            format!("sheet.{id}.cancel"),
            t("common.actions.cancel"),
            (!p.saving).then(|| handler(move |s, env| s.close_sheet(env, id))),
        )
        .variant(Variant::Secondary)
        .ctl(),
    );
    let save = if p.edit == Edit::Network {
        tr("saveAndAllow")
    } else {
        t("common.actions.save")
    };
    head.actions.push(
        button(
            format!("sheet.{id}.save"),
            save,
            (!p.saving).then(|| handler(move |s, env| submit(s, env, id))),
        )
        .variant(Variant::Primary)
        .loading(p.saving)
        .ctl(),
    );
    head
}

pub fn body(ui: &mut Ui, id: u64, p: &AccessSheet) {
    let muted = ui.pal.muted;
    if p.edit == Edit::Listen {
        let ask_password = p.ask_password;
        let next = handler(move |s, env| {
            if ask_password {
                env.fields.focus(&format!("sheet.{id}.password"));
            } else {
                submit(s, env, id);
            }
        });
        let field = FieldSpec::new(format!("sheet.{id}.listen"), &p.initial_listen)
            .placeholder("192.168.1.2:6767")
            .enabled(!p.saving)
            .autofocus()
            .on_submit(next);
        ui.form_field(
            Some(&tr("ipPort")),
            Some(&tr("listenHint")),
            p.listen_error.as_deref(),
            field,
            40.0,
        );
        ui.gap(16.0);
    }
    if p.ask_password {
        let intro = match p.edit {
            Edit::Listen => "listenPassword",
            Edit::Network => "enableIntro",
            Edit::Password if p.replace => "changeIntro",
            Edit::Password => "setIntro",
        };
        ui.para(&tr(intro), 14.0, muted);
        ui.gap(16.0);
        password_fields(ui, id, p);
        ui.gap(12.0);
    }
    if let Some(error) = &p.submit_error {
        let color = ui.pal.field_error;
        ui.para(error, 14.0, color);
        ui.gap(12.0);
    }
    ui.para(&tr("security"), 12.0, muted);
    ui.gap(8.0);
    ui.para(&tr("reconnect"), 12.0, muted);
    ui.gap(8.0);
}

fn password_fields(ui: &mut Ui, id: u64, p: &AccessSheet) {
    let enabled = !p.saving;
    let confirm_id = format!("sheet.{id}.confirm");
    let next = {
        let confirm_id = confirm_id.clone();
        handler(move |_, env| env.fields.focus(&confirm_id))
    };
    let mut password = FieldSpec::new(format!("sheet.{id}.password"), "")
        .password(!p.reveal)
        .enabled(enabled)
        .on_submit(next);
    if p.edit != Edit::Listen {
        password = password.autofocus();
    }
    let label = tr(if p.replace { "newPassword" } else { "password" });
    ui.form_field(
        Some(&label),
        None,
        p.password_error.as_deref(),
        password,
        40.0,
    );
    ui.gap(16.0);
    let confirm = FieldSpec::new(confirm_id, "")
        .password(!p.reveal)
        .enabled(enabled)
        .on_submit(handler(move |s, env| submit(s, env, id)));
    ui.form_field(
        Some(&tr("confirm")),
        None,
        p.confirm_error.as_deref(),
        confirm,
        40.0,
    );
    ui.gap(8.0);
    let (icon, label) = if p.reveal {
        (Icon::EyeOff, "hide")
    } else {
        (Icon::Eye, "show")
    };
    let reveal = handler(move |s, env| {
        if let Some(SheetKind::DaemonAccess(p)) = s.sheet_mut(id) {
            p.reveal = !p.reveal;
            for field in ["password", "confirm"] {
                let field = format!("sheet.{id}.{field}");
                env.fields.set_password(env.cx, &field, !p.reveal);
            }
        }
    });
    let reveal = button(
        format!("sheet.{id}.reveal"),
        t(&format!("hostConnection.direct.passwordVisibility.{label}")),
        Some(reveal),
    )
    .variant(Variant::Ghost)
    .icon(icon)
    .ctl();
    let size = ui.draw_ctl(reveal, dvec2(ui.x, ui.y));
    ui.y += size.y;
}

fn submit(s: &mut Settings, env: &mut Env, id: u64) {
    let Some(SheetKind::DaemonAccess(p)) = s.sheet_mut(id) else {
        return;
    };
    if p.saving {
        return;
    }
    p.listen_error = None;
    p.password_error = None;
    p.confirm_error = None;
    p.submit_error = None;
    let (mut change, optional) = match p.edit {
        Edit::Network => (json!({"mode": "network"}), false),
        Edit::Password => (json!({"mode": "unchanged"}), false),
        Edit::Listen => {
            let field = format!("sheet.{id}.listen");
            let Some(address) = custom_listener(&env.fields.text(&field)) else {
                p.listen_error = Some(tr("invalidListen"));
                env.fields.focus(&field);
                return;
            };
            (
                json!({"mode": "custom", "listen": address.to_string()}),
                address.ip().to_canonical().is_loopback(),
            )
        }
    };
    if p.ask_password {
        let password_id = format!("sheet.{id}.password");
        let confirm_id = format!("sheet.{id}.confirm");
        let password = env.fields.text(&password_id);
        let confirm = env.fields.text(&confirm_id);
        if !optional || !password.is_empty() || !confirm.is_empty() {
            if let Some((field, key)) = problem(&password, &confirm) {
                match field {
                    Field::Password => {
                        p.password_error = Some(tr(key));
                        env.fields.focus(&password_id);
                    }
                    Field::Confirm => {
                        p.confirm_error = Some(tr(key));
                        env.fields.focus(&confirm_id);
                    }
                }
                return;
            }
            change["password"] = password.into();
        }
    }
    let target = p.target;
    save(s, env, target, change, Some(id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_password_keeps_its_spaces_and_reports_the_field_to_fix() {
        assert_eq!(problem(" secret ", " secret "), None);
        assert_eq!(problem("", ""), Some((Field::Password, "empty")));
        assert_eq!(problem("   ", "   "), Some((Field::Password, "invalid")));
        assert_eq!(
            problem(&"가".repeat(25), &"가".repeat(25)),
            Some((Field::Password, "invalid"))
        );
        assert_eq!(
            problem("secret", "secret "),
            Some((Field::Confirm, "mismatch"))
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_running_daemon_is_pending_until_it_restarts_with_the_saved_settings() {
        let saved = |listen: &str| State {
            config: Some(Config {
                listen: listen.to_owned(),
                network: Some(!listen.starts_with("127.")),
                password_set: true,
                listen_overridden: false,
                password_overridden: false,
                restart_required: false,
                lan: None,
            }),
            ..Default::default()
        };
        let running = |listen: &str, worker: u32| json!({"status": "running", "listen": listen, "workerPid": worker});
        let local = running("127.0.0.1:6767", 10);
        assert!(!pending(&local, &saved("127.0.0.1:6767")));
        assert!(pending(&local, &saved("0.0.0.0:6767")));
        assert!(pending(&local, &saved("127.0.0.1:7676")));
        assert!(pending(&local, &saved("[::1]:6767")));
        assert!(!pending(&running("0.0.0.0:40123", 11), &saved("0.0.0.0:0")));
        assert!(!pending(&json!({"status": "stopped"}), &saved("0.0.0.0:6767")));

        let mut changed = saved("127.0.0.1:6767");
        changed.password_stale = Some(json!(10));
        assert!(pending(&local, &changed));
        assert!(!pending(&running("127.0.0.1:6767", 11), &changed));
    }

    #[test]
    fn the_address_to_enter_names_the_daemon_for_a_wildcard_listener() {
        let lan = Some("192.168.0.12".parse().unwrap());
        assert_eq!(
            endpoint("0.0.0.0:6767", lan).as_deref(),
            Some("192.168.0.12:6767")
        );
        assert_eq!(endpoint("0.0.0.0:6767", None), None);
        assert_eq!(
            endpoint("10.0.0.5:7000", lan).as_deref(),
            Some("10.0.0.5:7000")
        );
        assert_eq!(
            endpoint("[::]:9000", Some("2001:db8::1".parse().unwrap())).as_deref(),
            Some("[2001:db8::1]:9000")
        );
    }

    #[test]
    fn custom_listeners_require_an_ip_and_nonzero_port() {
        for input in ["127.0.0.1:1", " [::1]:65535 ", "0.0.0.0:6767"] {
            assert!(custom_listener(input).is_some());
        }
        for input in [
            "localhost:6767", "::1:6767", "192.0.2.1", "[::]:0", "1.2.3.4:65536",
            "[fe80::1%0]:6767", "ws://192.0.2.1:6767",
        ] {
            assert!(custom_listener(input).is_none(), "{input}");
        }
    }

    #[test]
    fn remote_listener_uses_the_host_address_and_requires_password_for_first_exposure() {
        let mut s = Settings::default();
        let target = Target::Remote(s.next_id());
        let config = Config::decode(
            &json!({
                "listen": "[::]:6767", "network": true, "passwordSet": true,
                "passwordOverridden": false, "listenOverridden": false,
                "lanAddress": "2001:db8::2", "restartRequired": true
            }),
            target,
        )
        .unwrap();
        assert!(config.restart_required);
        assert_eq!(
            endpoint(&config.listen, config.lan).as_deref(),
            Some("[2001:db8::2]:6767")
        );
        s.remote_access = Some(Remote {
            host: "workstation".into(),
            generation: 3,
            target,
            state: State {
                config: Some(config),
                ..Default::default()
            },
        });
        let state = target.state(&mut s).unwrap();
        state.saving = true;
        open(&mut s, target, Edit::Password);
        assert!(s.sheets.is_empty());
        let state = target.state(&mut s).unwrap();
        state.saving = false;
        let config = state.config.as_mut().unwrap();
        config.network = Some(false);
        config.password_set = false;
        config.listen_overridden = true;
        open(&mut s, target, Edit::Listen);
        assert!(s.sheets.is_empty());
        let state = target.state(&mut s).unwrap();
        state.config.as_mut().unwrap().listen_overridden = false;
        set_network(&mut s, target, true);
        assert!(matches!(
            &s.sheets.last().unwrap().kind,
            SheetKind::DaemonAccess(AccessSheet {
                edit: Edit::Network,
                ask_password: true,
                reveal: false,
                ..
            })
        ));
    }

    #[test]
    fn credentials_and_late_replies_are_bound_to_the_authorized_editor() {
        use crate::features::settings::host::hosts;
        use psess_gui_core::CoreState;

        let mut s = Settings::default();
        let target = Target::Remote(s.next_id());
        s.remote_access = Some(Remote {
            host: "workstation".into(),
            generation: 3,
            target,
            state: State::default(),
        });
        let mut host = hosts(&CoreState::new(json!({"hosts": [{
            "serverId": "workstation", "status": "connected", "connectionGeneration": 3,
            "serverInfo": {
                "serverId": "workstation", "permissions": ["daemon.manage"],
                "features": {"daemonDirectAccess": true},
                "capabilities": {"daemon_direct_access": true}
            }
        }]}))).remove(0);
        assert!(target.current(&s, Some(&host)));
        host.server_id = "another".into();
        assert!(!target.current(&s, Some(&host)));
        host.server_id = "workstation".into();
        host.server_info["serverId"] = "another".into();
        assert!(!target.current(&s, Some(&host)));
        host.server_info["serverId"] = "workstation".into();
        host.routed = true;
        assert!(!target.current(&s, Some(&host)));
        host.routed = false;
        host.server_info["features"]["daemonDirectAccess"] = false.into();
        assert!(!target.current(&s, Some(&host)));
        host.server_info["features"]["daemonDirectAccess"] = true.into();
        host.server_info["capabilities"]["daemon_direct_access"] = false.into();
        assert!(!target.current(&s, Some(&host)));
        host.server_info["capabilities"]["daemon_direct_access"] = true.into();
        host.server_info["permissions"] = json!(["daemon.read"]);
        assert!(!target.current(&s, Some(&host)));
        host.server_info["permissions"] = json!(["daemon.manage"]);
        host.status = crate::features::settings::host::Status::Disconnected;
        assert!(!target.current(&s, Some(&host)));
        host.status = crate::features::settings::host::Status::Connected;
        host.connection_generation += 1;
        assert!(!target.current(&s, Some(&host)));
        host.connection_generation -= 1;
        let reopened = Target::Remote(s.next_id());
        s.remote_access.as_mut().unwrap().target = reopened;
        assert!(reopened.current(&s, Some(&host)));
        assert!(!target.current(&s, Some(&host)));
        assert!(target.state(&mut s).is_none());
    }
}
