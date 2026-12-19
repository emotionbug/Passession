//! Who may connect to the local daemon directly. Settings are read and written on the daemon
//! computer through the bundled CLI, never via a remote host RPC, and a running daemon only
//! takes them up when it restarts.

use std::net::{IpAddr, UdpSocket};

use makepad_widgets::dvec2;
use serde_json::{Value, json};

use crate::features::settings::host::HostView;
use crate::features::settings::i18n::{t, ta};
use crate::features::settings::pages::host;
use crate::features::settings::rpc::{Env, ReqError, handler};
use crate::features::settings::state::{Settings, SheetKind};
use crate::features::settings::ui::draw::{Font, Icon};
use crate::features::settings::ui::field::FieldSpec;
use crate::features::settings::ui::kit::{Ctl, Ui, Variant, button, icon_button, row, switch};
use crate::features::settings::ui::overlay::SheetHead;

fn tr(key: &str) -> String {
    t(&format!("desktop.daemon.directAccess.{key}"))
}

#[derive(Default)]
pub(super) struct State {
    /// The saved settings as the bundled CLI last reported them.
    config: Option<Value>,
    loading: bool,
    /// A switch change is being written.
    saving: bool,
    error: Option<String>,
    /// `workerPid` of the daemon that was running when the password changed: that worker
    /// still checks the old one. A restart keeps the supervisor and replaces the worker.
    password_stale: Option<Value>,
    /// This computer's address on its default network.
    lan: Option<String>,
}

/// Bridge failures arrive in English with a stable code: the known ones get the app's wording.
fn message(error: &ReqError) -> String {
    let key = match error.code.as_str() {
        "DIRECT_ACCESS_PASSWORD_REQUIRED" => "required",
        "DIRECT_ACCESS_LISTEN_OVERRIDDEN" => "listenOverride",
        "DIRECT_ACCESS_PASSWORD_OVERRIDDEN" => "passwordOverride",
        "DIRECT_ACCESS_UNSUPPORTED_LISTEN" => "socket",
        "DIRECT_ACCESS_INVALID_PASSWORD" => "invalid",
        "DAEMON_DIRECT_ACCESS_UNAVAILABLE" => "unavailable",
        _ => return error.text(),
    };
    tr(key)
}

pub(super) fn load(s: &mut Settings, env: &mut Env) {
    let state = &mut s.local_daemon.access;
    // A write in flight returns the settings it saved.
    if state.loading || state.saving {
        return;
    }
    state.loading = true;
    s.desktop(
        env,
        "desktop_daemon_direct_access_get",
        json!({}),
        |s, _, result| {
            let state = &mut s.local_daemon.access;
            state.loading = false;
            match result {
                Ok(config) => {
                    state.config = Some(config);
                    state.error = None;
                    state.lan = lan_address();
                }
                Err(error) => state.error = Some(message(&error)),
            }
        },
    );
}

/// The address other devices on the default network reach this computer at. Connecting a
/// UDP socket only selects the route: nothing is sent.
fn lan_address() -> Option<String> {
    let socket = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    socket.connect(("192.0.2.1", 9)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

/// Whether a bound TCP address accepts other devices (`None`: not an IP address and port).
fn reaches_network(listen: &str) -> Option<bool> {
    let (host, _) = listen.rsplit_once(':')?;
    let ip: IpAddr = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()?;
    Some(!ip.is_loopback())
}

/// Whether the running daemon still uses settings older than the saved ones.
fn pending(daemon: &Value, state: &State) -> bool {
    if daemon["status"] != "running" {
        return false;
    }
    let old_password = state
        .password_stale
        .as_ref()
        .is_some_and(|worker| *worker == daemon["workerPid"]);
    let saved = state.config.as_ref().and_then(|c| c["network"].as_bool());
    let active = daemon["listen"].as_str().and_then(reaches_network);
    old_password || (saved.is_some() && active.is_some() && saved != active)
}

/// What the other device enters for a daemon listening on `listen`: that host, or this
/// computer's address when it listens on every interface (`None` when that is unknown).
fn endpoint(listen: &str, lan: Option<&str>) -> Option<String> {
    let (host, port) = listen.rsplit_once(':')?;
    match host {
        "0.0.0.0" | "[::]" => lan.map(|ip| format!("{ip}:{port}")),
        host => Some(format!("{host}:{port}")),
    }
}

pub(super) fn draw(ui: &mut Ui, s: &Settings, local: Option<&HostView>) {
    let state = &s.local_daemon.access;
    let daemon = &s.local_daemon.daemon;
    ui.section_title(
        &tr("title"),
        Some(("local.access.about".into(), tr("about"))),
        None,
    );
    ui.card_begin();
    let Some(config) = &state.config else {
        let line = row(tr("network"));
        ui.row(if state.loading {
            line.hint(t("common.loading"))
        } else {
            line.error(state.error.clone()).control(
                button(
                    "local.access.retry",
                    t("common.actions.retry"),
                    Some(handler(load)),
                )
                .ctl(),
            )
        });
        ui.card_end();
        ui.gap(24.0);
        return;
    };
    let busy = state.loading || state.saving;
    let network = config["network"].as_bool();
    let on = network == Some(true);
    let fixed = config["listenOverridden"] == true;
    let hint = match network {
        _ if fixed => "listenOverride",
        None => "socket",
        Some(true) => "networkOn",
        Some(false) => "networkOff",
    };
    let toggle = (!busy && !fixed && network.is_some())
        .then(|| handler(move |s, env| set_network(s, env, !on)));
    ui.row(
        row(tr("network"))
            .hint(tr(hint))
            .error(state.error.clone())
            .control(switch("local.access.network", on, toggle)),
    );

    let (hint, action) = if config["passwordOverridden"] == true {
        ("passwordOverride", None)
    } else if config["passwordSet"] == true {
        ("passwordSet", Some("change"))
    } else {
        ("passwordUnset", Some("set"))
    };
    let mut password = row(tr("password")).hint(tr(hint));
    if let Some(action) = action {
        let open = (!busy).then(|| handler(|s, _| open_password(s, false)));
        password = password.control(button("local.access.password", tr(action), open).ctl());
    }
    ui.row(password);

    let pending = pending(daemon, state);
    // The running daemon's own port, unless it is about to change.
    let listen = daemon["listen"]
        .as_str()
        .filter(|_| daemon["status"] == "running" && !pending)
        .or(config["listen"].as_str())
        .unwrap_or_default();
    // A saved port 0 is only chosen when the daemon starts.
    if on && !listen.ends_with(":0") {
        let address = row(tr("address"));
        ui.row(match endpoint(listen, state.lan.as_deref()) {
            Some(endpoint) => {
                let shown = Ctl::Label {
                    text: endpoint.clone(),
                    color: ui.pal.foreground,
                    size: 14.0,
                    font: Font::Code,
                    max_w: 320.0,
                };
                let copy = handler(move |_, env| env.copy(&endpoint, Some(tr("addressCopied"))));
                let copy = icon_button("local.access.copy", Icon::Copy, Some(copy))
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
        ui.row(match local {
            Some(host) => notice.hint(tr("pendingHint")).control(host::restart_button(
                s,
                host,
                "local.access.restart".into(),
            )),
            None => notice.hint(ta(
                "desktop.daemon.directAccess.pendingOffline",
                &[("action", &t("desktop.daemon.connect"))],
            )),
        });
    }
    ui.card_end();
    ui.gap(24.0);
}

fn set_network(s: &mut Settings, env: &mut Env, on: bool) {
    let state = &mut s.local_daemon.access;
    let Some(config) = &state.config else {
        return;
    };
    if state.loading || state.saving {
        return;
    }
    if on && config["passwordSet"] != true {
        open_password(s, true);
        return;
    }
    state.saving = true;
    state.error = None;
    let mode = if on { "network" } else { "local" };
    s.desktop(
        env,
        "desktop_daemon_direct_access_set",
        json!({"mode": mode}),
        |s, env, result| {
            s.local_daemon.access.saving = false;
            match result {
                Ok(config) => saved(s, env, config, false),
                Err(error) => s.local_daemon.access.error = Some(message(&error)),
            }
        },
    );
}

/// Takes up the settings the CLI saved, then asks what is running to say when they apply.
fn saved(s: &mut Settings, env: &mut Env, config: Value, password: bool) {
    let state = &mut s.local_daemon.access;
    state.config = Some(config);
    state.error = None;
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

// ------------------------------------------------------------ password sheet

#[derive(Default)]
pub struct PasswordSheet {
    /// Saving also lets other devices connect: the switch was turned on without a password.
    enable: bool,
    /// A password is already saved.
    replace: bool,
    reveal: bool,
    password_error: Option<String>,
    confirm_error: Option<String>,
    submit_error: Option<String>,
    saving: bool,
}

impl PasswordSheet {
    pub fn saving(&self) -> bool {
        self.saving
    }
}

fn open_password(s: &mut Settings, enable: bool) {
    let replace = s
        .local_daemon
        .access
        .config
        .as_ref()
        .is_some_and(|config| config["passwordSet"] == true);
    let id = s.next_id();
    let sheet = PasswordSheet {
        enable,
        replace,
        ..Default::default()
    };
    s.push_sheet(id, SheetKind::DaemonPassword(sheet), 460.0);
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

pub fn password_head(id: u64, p: &PasswordSheet) -> SheetHead {
    let mut head = SheetHead::new(tr(if p.replace { "changeTitle" } else { "setTitle" }));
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
    let save = if p.enable {
        tr("saveAndAllow")
    } else {
        t("common.actions.save")
    };
    head.actions.push(
        button(
            format!("sheet.{id}.save"),
            save,
            (!p.saving).then(|| handler(move |s, env| save_password(s, env, id))),
        )
        .variant(Variant::Primary)
        .loading(p.saving)
        .ctl(),
    );
    head
}

pub fn password_body(ui: &mut Ui, id: u64, p: &PasswordSheet) {
    let intro = if p.enable {
        "enableIntro"
    } else if p.replace {
        "changeIntro"
    } else {
        "setIntro"
    };
    let muted = ui.pal.muted;
    ui.para(&tr(intro), 14.0, muted);
    ui.gap(16.0);
    let enabled = !p.saving;
    let confirm_id = format!("sheet.{id}.confirm");
    let next = {
        let confirm_id = confirm_id.clone();
        handler(move |_, env| env.fields.focus(&confirm_id))
    };
    let password = FieldSpec::new(format!("sheet.{id}.password"), "")
        .password(!p.reveal)
        .enabled(enabled)
        .autofocus()
        .on_submit(next);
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
        .on_submit(handler(move |s, env| save_password(s, env, id)));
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
        if let Some(SheetKind::DaemonPassword(p)) = s.sheet_mut(id) {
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
    if let Some(error) = &p.submit_error {
        ui.gap(12.0);
        let color = ui.pal.field_error;
        ui.para(error, 14.0, color);
    }
    ui.gap(8.0);
}

fn save_password(s: &mut Settings, env: &mut Env, id: u64) {
    let password_id = format!("sheet.{id}.password");
    let confirm_id = format!("sheet.{id}.confirm");
    let password = env.fields.text(&password_id);
    let problem = problem(&password, &env.fields.text(&confirm_id));
    let Some(SheetKind::DaemonPassword(p)) = s.sheet_mut(id) else {
        return;
    };
    if p.saving {
        return;
    }
    let error_for = |field| {
        problem
            .filter(|(at, _)| *at == field)
            .map(|(_, key)| tr(key))
    };
    p.password_error = error_for(Field::Password);
    p.confirm_error = error_for(Field::Confirm);
    p.submit_error = None;
    if let Some((field, _)) = problem {
        env.fields.focus(match field {
            Field::Password => &password_id,
            Field::Confirm => &confirm_id,
        });
        return;
    }
    p.saving = true;
    let mode = if p.enable { "network" } else { "unchanged" };
    s.desktop(
        env,
        "desktop_daemon_direct_access_set",
        json!({"mode": mode, "password": password}),
        move |s, env, result| match result {
            Ok(config) => {
                s.close_sheet(env, id);
                saved(s, env, config, true);
            }
            Err(error) => {
                if let Some(SheetKind::DaemonPassword(p)) = s.sheet_mut(id) {
                    p.saving = false;
                    p.submit_error = Some(message(&error));
                }
            }
        },
    );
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

    #[test]
    fn a_running_daemon_is_pending_until_it_restarts_with_the_saved_settings() {
        let saved = |network: bool| State {
            config: Some(json!({"network": network})),
            ..Default::default()
        };
        let running = |listen: &str, worker: u32| json!({"status": "running", "listen": listen, "workerPid": worker});
        let local = running("127.0.0.1:6767", 10);
        assert!(!pending(&local, &saved(false)));
        assert!(pending(&local, &saved(true)));
        // A saved port 0 never equals the bound port: only the reach is compared.
        assert!(!pending(&running("0.0.0.0:40123", 11), &saved(true)));
        assert!(!pending(&json!({"status": "stopped"}), &saved(true)));

        let mut changed = saved(false);
        changed.password_stale = Some(json!(10));
        assert!(pending(&local, &changed));
        assert!(!pending(&running("127.0.0.1:6767", 11), &changed));
    }

    #[test]
    fn the_address_to_enter_names_this_computer_for_a_wildcard_listener() {
        assert_eq!(
            endpoint("0.0.0.0:6767", Some("192.168.0.12")).as_deref(),
            Some("192.168.0.12:6767")
        );
        assert_eq!(endpoint("0.0.0.0:6767", None), None);
        assert_eq!(
            endpoint("10.0.0.5:7000", Some("192.168.0.12")).as_deref(),
            Some("10.0.0.5:7000")
        );
    }
}
