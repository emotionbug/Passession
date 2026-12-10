//! Daemon-to-daemon links: the daemons this host's daemon reaches for its agents (`hosts.*`
//! requests), and what another daemon needs to reach this one. A link is stored by the daemon
//! that opens it; the app's own saved connections are a different list.

use makepad_widgets::dvec2;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value, json};

use super::View;
use crate::common::UiEffect;
use crate::features::settings::host::HostView;
use crate::features::settings::i18n::{t, ta};
use crate::features::settings::json::{arr, get, obj, pairs_text, parse_pairs, str_of, str_or};
use crate::features::settings::platform::MOBILE;
use crate::features::settings::rpc::{Env, ReqError, handler};
use crate::features::settings::state::{Settings, SheetKind};
use crate::features::settings::ui::draw::Icon;
use crate::features::settings::ui::field::FieldSpec;
use crate::features::settings::ui::kit::{
    BSize, Ctl, Ui, Variant, button, danger_icon_button, icon_button, row, switch,
};
use crate::features::settings::ui::overlay::SheetHead;

const DEFAULT_PORT: u16 = 6767;
/// A link that is still connecting is read again this often while its page is open.
const CONNECTING_POLL_SECONDS: f64 = 2.0;

fn pt(key: &str) -> String {
    t(&format!("settingsNative.peers.{key}"))
}

// ------------------------------------------------------------ list

#[derive(Default)]
pub struct ConnectedHostsState {
    pub hosts: Vec<Value>,
    pub error: Option<String>,
    pub loading: bool,
    pub loaded: bool,
}

pub fn ensure(s: &mut Settings, env: &mut Env, host: &HostView) {
    if !host.connected() || !host.feature("connectedHosts") {
        return;
    }
    if s.connected_hosts
        .get(&host.server_id)
        .is_some_and(|c| c.loaded || c.loading)
    {
        return;
    }
    load(s, env, &host.server_id);
}

fn load(s: &mut Settings, env: &mut Env, host: &str) {
    s.connected_hosts
        .entry(host.to_string())
        .or_default()
        .loading = true;
    let host_id = host.to_string();
    s.request(
        env,
        host,
        "hosts.list.request",
        json!({}),
        "hosts.list.response",
        move |s, env, result| {
            let state = s.connected_hosts.entry(host_id.clone()).or_default();
            state.loading = false;
            state.loaded = true;
            match result {
                Ok(r) => {
                    state.hosts = arr(get(&r, "directory"), "hosts").to_vec();
                    state.error = None;
                }
                Err(error) => state.error = Some(error.text()),
            }
            let connecting = state.hosts.iter().any(|h| link_state(h) == "connecting");
            if connecting && s.section.as_deref() == Some("host/peers") {
                s.after(env, CONNECTING_POLL_SECONDS, move |s, env| {
                    let shown = s.section.as_deref() == Some("host/peers")
                        && env.host(&host_id).is_some_and(|host| host.connected());
                    let idle = s
                        .connected_hosts
                        .get(&host_id)
                        .is_some_and(|state| !state.loading);
                    if shown && idle {
                        load(s, env, &host_id);
                    }
                });
            }
        },
    );
}

/// How many links the daemon has, once the list was read.
pub fn count(s: &Settings, host: &HostView) -> Option<usize> {
    s.connected_hosts
        .get(&host.server_id)
        .filter(|state| state.loaded && state.error.is_none())
        .map(|state| state.hosts.len())
}

/// The state shown for a link: a link turned off is `disabled` whatever it last reported.
fn link_state(entry: &Value) -> &str {
    if entry["enabled"] == false {
        return "disabled";
    }
    match str_of(entry, "status") {
        state @ ("online" | "connecting" | "offline" | "error" | "disabled") => state,
        _ => "offline",
    }
}

fn link_name(entry: &Value) -> String {
    str_or(
        entry,
        "label",
        str_or(
            entry,
            "targetDescription",
            str_or(entry, "serverId", str_of(entry, "registrationId")),
        ),
    )
    .to_string()
}

fn state_badge(ui: &Ui, entry: &Value) -> Ctl {
    let pal = ui.pal;
    let state = link_state(entry);
    let tone = match state {
        "online" => Some(pal.success),
        "connecting" => Some(pal.warning),
        "error" => Some(pal.danger),
        _ => None,
    };
    Ctl::Badge {
        label: pt(&format!("state.{state}")),
        tone,
        xs: true,
        dot: tone,
        icon: None,
    }
}

pub fn draw_page(ui: &mut Ui, s: &Settings, _v: &View, host: &HostView) {
    super::host::draw_connection_error(ui, host);
    let muted = ui.pal.muted;
    ui.para(
        &ta("settingsNative.peers.intro", &[("name", &host.label)]),
        14.0,
        muted,
    );
    ui.gap(24.0);
    if !host.connected() {
        ui.empty_card(&pt("needsConnection"), None, false);
        ui.gap(24.0);
        return;
    }
    if host.feature("connectedHosts") {
        draw_links(ui, s, host);
    } else {
        ui.section_title(&pt("outbound"), None, None);
        ui.empty_card(&pt("unsupported"), None, false);
        ui.gap(24.0);
    }
    draw_inbound(ui, host);
    super::daemon::draw_hub(ui, s, host);
}

fn draw_links(ui: &mut Ui, s: &Settings, host: &HostView) {
    let id = host.server_id.clone();
    let state = s.connected_hosts.get(&id);
    let loading = state.is_none_or(|c| c.loading);
    let manage = host.can_manage();
    let refresh_id = id.clone();
    let refresh = (!loading).then(|| handler(move |s, env| load(s, env, &refresh_id)));
    let add_id = id.clone();
    let add_label = host.label.clone();
    let add = handler(move |s, _| open(s, &add_id, &add_label, None));
    let add_button = |key: String, variant: Variant| {
        button(key, pt("add"), Some(add.clone()))
            .variant(variant)
            .size(BSize::Sm)
            .icon(Icon::Plus)
            .ctl()
    };
    let has_links = state.is_some_and(|c| c.error.is_none() && !c.hosts.is_empty());
    let mut trailing = vec![
        icon_button(
            format!("peers.{id}.refresh"),
            Icon::RotateCw,
            refresh.clone(),
        )
        .tipped(t("usage.refresh")),
    ];
    if has_links {
        trailing.push(add_button(format!("peers.{id}.add"), Variant::Outline));
    }
    ui.section_title(&pt("outbound"), None, Some(Ctl::Row(trailing, 4.0)));
    match state {
        Some(ConnectedHostsState {
            error: Some(error), ..
        }) => ui.alert(
            false,
            &pt("loadFailed"),
            Some(error.as_str()),
            Some(
                button(
                    format!("peers.{id}.retry"),
                    t("common.actions.retry"),
                    refresh,
                )
                .icon(Icon::RotateCw)
                .ctl(),
            ),
        ),
        Some(state) if !state.hosts.is_empty() => {
            ui.card_begin();
            for (i, entry) in state.hosts.iter().enumerate() {
                draw_link(ui, host, i, entry);
            }
            ui.card_end();
        }
        _ if loading => ui.empty_card(&t("common.loading"), None, false),
        _ => ui.empty_card(
            &pt("empty"),
            manage.then(|| add_button(format!("peers.{id}.add"), Variant::Primary)),
            true,
        ),
    }
    ui.gap(24.0);
}

fn draw_link(ui: &mut Ui, host: &HostView, index: usize, entry: &Value) {
    let id = host.server_id.clone();
    let name = link_name(entry);
    let mut facts = Vec::new();
    let target = str_of(entry, "targetDescription");
    if !target.is_empty() && target != name {
        facts.push(target.to_string());
    }
    if let Some(os) = entry["os"].as_str().filter(|os| !os.is_empty()) {
        facts.push(os.to_string());
    }
    // A link that works keeps no failure; one that is off reports nothing new.
    let failure = matches!(link_state(entry), "error" | "offline")
        .then(|| entry["error"]["message"].as_str())
        .flatten()
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(String::from);
    let edit_id = id.clone();
    let edit_label = host.label.clone();
    let edit_entry = entry.clone();
    let edit = handler(move |s, _| open(s, &edit_id, &edit_label, Some(edit_entry.clone())));
    let remove_id = id.clone();
    let registration = get(entry, "registrationId").clone();
    let removed = name.clone();
    let remove = handler(move |s, _| {
        let host = remove_id.clone();
        let registration = registration.clone();
        let go = handler(move |s, env| {
            let host2 = host.clone();
            s.request(
                env,
                &host,
                "hosts.remove.request",
                json!({"registrationId": registration}),
                "hosts.remove.response",
                move |s, env, result| match result {
                    Ok(_) => load(s, env, &host2),
                    Err(error) => env.error(&error),
                },
            );
        });
        s.confirm(
            pt("removeTitle"),
            ta("settingsNative.peers.removeMessage", &[("name", &removed)]),
            t("settings.host.connections.removeAction"),
            true,
            go,
        );
    });
    let badge = state_badge(ui, entry);
    let mut line = row(name)
        .one_line()
        .accessory(badge)
        .error(failure)
        .tap(format!("peers.{id}.{index}.row"), edit)
        .control(
            danger_icon_button(
                format!("peers.{id}.{index}.remove"),
                Icon::Trash,
                Some(remove),
            )
            .tipped(t("settings.host.connections.removeAction")),
        );
    if !facts.is_empty() {
        line = line.hint(facts.join(" · "));
    }
    ui.row(line);
}

/// What the owner of another daemon needs to add this one: nothing is stored here for it.
fn draw_inbound(ui: &mut Ui, host: &HostView) {
    ui.section_title(&pt("inbound"), None, None);
    ui.card_begin();
    let mut line = row(pt("inboundTitle")).hint(pt("inboundHint"));
    if !MOBILE {
        let id = host.server_id.clone();
        let show = handler(move |_, env| {
            env.ctx.effects.push(UiEffect::OpenHostPairing {
                host_id: id.clone(),
            })
        });
        line = line.control(
            button(
                format!("peers.{}.pairing", host.server_id),
                pt("showLink"),
                Some(show),
            )
            .ctl(),
        );
    }
    ui.row(line);
    ui.card_end();
    ui.gap(24.0);
}

// ------------------------------------------------------------ link sheet

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum Method {
    #[default]
    Link,
    Address,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Field {
    Link,
    Address,
    Port,
    Metadata,
}

/// Adds a link, or edits the one in `existing`.
pub struct PeerSheet {
    host: String,
    host_label: String,
    existing: Option<Value>,
    method: Method,
    /// Editing keeps the saved connection details unless this is on.
    replace: bool,
    tls: bool,
    reveal: bool,
    enabled: bool,
    accept_identity: bool,
    advanced: bool,
    error: Option<(Field, String)>,
    submit_error: Option<String>,
    saving: bool,
}

impl PeerSheet {
    pub fn saving(&self) -> bool {
        self.saving
    }

    fn field_error(&self, field: Field) -> Option<&str> {
        self.error
            .as_ref()
            .filter(|(at, _)| *at == field)
            .map(|(_, message)| message.as_str())
    }
}

fn open(s: &mut Settings, host: &str, host_label: &str, existing: Option<Value>) {
    let id = s.next_id();
    let sheet = PeerSheet {
        host: host.to_string(),
        host_label: host_label.to_string(),
        replace: existing.is_none(),
        enabled: existing
            .as_ref()
            .is_none_or(|entry| entry["enabled"] != false),
        existing,
        method: Method::default(),
        tls: false,
        reveal: false,
        accept_identity: false,
        advanced: false,
        error: None,
        submit_error: None,
        saving: false,
    };
    s.push_sheet(id, SheetKind::Peer(sheet), 560.0);
}

fn field_id(sheet: u64, name: &str) -> String {
    format!("sheet.{sheet}.{name}")
}

fn peer(s: &mut Settings, id: u64) -> Option<&mut PeerSheet> {
    match s.sheet_mut(id) {
        Some(SheetKind::Peer(sheet)) => Some(sheet),
        _ => None,
    }
}

/// The connection text the daemon stores for a direct address. The bare `host:port` form is
/// kept when nothing else is set, so the list shows what was typed.
fn direct_connection(address: &str, port: u16, password: &str, tls: bool) -> String {
    let host = if address.contains(':') && !address.starts_with('[') {
        format!("[{address}]")
    } else {
        address.to_string()
    };
    let mut query = Vec::new();
    if tls {
        query.push("ssl=true".to_string());
    }
    if !password.is_empty() {
        query.push(format!(
            "password={}",
            utf8_percent_encode(password, NON_ALPHANUMERIC)
        ));
    }
    if query.is_empty() {
        format!("{host}:{port}")
    } else {
        format!("tcp://{host}:{port}?{}", query.join("&"))
    }
}

/// The typed host name or IP address, with the port when `host:port` was typed, or the
/// problem with it.
fn address_of(text: &str) -> Result<(&str, Option<u16>), &'static str> {
    let address = text.trim();
    if address.is_empty() {
        return Err("addressRequired");
    }
    // One colon outside brackets is `host:port`; more are an IPv6 address.
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) if !address.starts_with('[') && !host.contains(':') => {
            let port = port.parse::<u16>().ok().filter(|port| *port != 0);
            (host, Some(port.ok_or("addressInvalid")?))
        }
        _ => (address, None),
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let plain = bare
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '%'));
    if !plain || bare.is_empty() {
        return Err("addressInvalid");
    }
    Ok((host, port))
}

fn port_of(text: &str) -> Result<u16, &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(DEFAULT_PORT);
    }
    text.parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or("portInvalid")
}

/// The connection text for what was entered, or the field to fix and why.
fn connection_of(
    method: Method,
    link: &str,
    address: &str,
    port: &str,
    password: &str,
    tls: bool,
) -> Result<String, (Field, &'static str)> {
    match method {
        Method::Link => {
            let link = link.trim();
            if link.is_empty() {
                Err((Field::Link, "linkRequired"))
            } else {
                Ok(link.to_string())
            }
        }
        Method::Address => {
            let (host, typed_port) =
                address_of(address).map_err(|problem| (Field::Address, problem))?;
            let port = match typed_port {
                Some(typed) if port.trim().is_empty() => typed,
                typed => {
                    let port = port_of(port).map_err(|problem| (Field::Port, problem))?;
                    if typed.is_some_and(|typed| typed != port) {
                        return Err((Field::Port, "portConflict"));
                    }
                    port
                }
            };
            Ok(direct_connection(host, port, password, tls))
        }
    }
}

/// Daemon refusals with a stable code get the app's wording; the rest are shown as sent.
fn failure(error: &ReqError) -> String {
    match error.code.as_str() {
        "invalid_connection" => pt("invalidConnection"),
        "source_conflict" => pt("duplicate"),
        _ => error.text(),
    }
}

pub fn head(id: u64, p: &PeerSheet) -> SheetHead {
    let editing = p.existing.is_some();
    let mut head = SheetHead::new(pt(if editing { "editTitle" } else { "addTitle" }));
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
    let label = if editing {
        t("common.actions.save")
    } else {
        pt("connect")
    };
    head.actions.push(
        button(
            format!("sheet.{id}.save"),
            label,
            (!p.saving).then(|| handler(move |s, env| save(s, env, id))),
        )
        .variant(Variant::Primary)
        .loading(p.saving)
        .ctl(),
    );
    head
}

pub fn body(ui: &mut Ui, id: u64, p: &PeerSheet) {
    let pal = ui.pal;
    let enabled = !p.saving;
    let submit = handler(move |s, env| save(s, env, id));
    let current = p.existing.as_ref().unwrap_or(&Value::Null);
    if p.existing.is_none() {
        ui.para(
            &ta(
                "settingsNative.peers.sheetIntro",
                &[("name", &p.host_label)],
            ),
            14.0,
            pal.muted,
        );
        ui.gap(16.0);
    }
    // Adding starts with how to reach the daemon; editing most often renames or turns it off.
    let name_field = |ui: &mut Ui| {
        let name = FieldSpec::new(field_id(id, "label"), str_of(current, "label"))
            .placeholder(pt("namePlaceholder"))
            .enabled(enabled)
            .on_submit(submit.clone());
        ui.form_field(Some(&pt("name")), None, None, name, 40.0);
        ui.gap(16.0);
    };
    if p.existing.is_some() {
        name_field(ui);
    }

    if p.existing.is_some() {
        let target = str_of(current, "targetDescription");
        let toggle = handler(move |s, _| {
            if let Some(p) = peer(s, id) {
                p.replace = !p.replace;
                p.error = None;
            }
        });
        let action = button(
            format!("sheet.{id}.replace"),
            pt(if p.replace {
                "keepConnection"
            } else {
                "changeConnection"
            }),
            enabled.then_some(toggle),
        )
        .variant(Variant::Outline)
        .size(BSize::Sm)
        .ctl();
        let action_size = ui.measure_ctl(&action);
        let text_w = (ui.w - action_size.x - 12.0).max(80.0);
        let label = ui.text(
            crate::features::settings::ui::draw::Font::Regular,
            14.0,
            pal.muted,
            dvec2(ui.x, ui.y + 6.0),
            Some(text_w),
            &ta("settingsNative.peers.currentTarget", &[("target", target)]),
        );
        ui.draw_ctl(action, dvec2(ui.x + ui.w - action_size.x, ui.y));
        ui.y += (label.y + 12.0).max(action_size.y);
        ui.gap(16.0);
    }

    if p.replace {
        let segment = |method: Method, key: &str| {
            let act = (enabled && p.method != method).then(|| {
                handler(move |s, _| {
                    if let Some(p) = peer(s, id) {
                        p.method = method;
                        p.error = None;
                    }
                })
            });
            (pt(key), p.method == method, act)
        };
        ui.place(Ctl::Segmented {
            key: format!("sheet.{id}.method"),
            items: vec![
                segment(Method::Link, "methodLink"),
                segment(Method::Address, "methodAddress"),
            ],
        });
        ui.gap(16.0);
        match p.method {
            Method::Link => {
                let mut link = FieldSpec::new(field_id(id, "link"), "")
                    .placeholder("https://…#offer=…")
                    .enabled(enabled)
                    .on_submit(submit.clone());
                if p.existing.is_none() {
                    link = link.autofocus();
                }
                ui.form_field(
                    Some(&pt("link")),
                    Some(&pt("linkHint")),
                    p.field_error(Field::Link),
                    link,
                    40.0,
                );
            }
            Method::Address => {
                let port_id = field_id(id, "port");
                let password_id = field_id(id, "password");
                let to_port = {
                    let port_id = port_id.clone();
                    handler(move |_, env| env.fields.focus(&port_id))
                };
                let to_password = {
                    let password_id = password_id.clone();
                    handler(move |_, env| env.fields.focus(&password_id))
                };
                let address = FieldSpec::new(field_id(id, "address"), "")
                    .placeholder(pt("addressPlaceholder"))
                    .enabled(enabled)
                    .on_submit(to_port);
                ui.form_field(
                    Some(&pt("address")),
                    None,
                    p.field_error(Field::Address),
                    address,
                    40.0,
                );
                ui.gap(16.0);
                let port = FieldSpec::new(port_id, "")
                    .placeholder(DEFAULT_PORT.to_string())
                    .numeric()
                    .enabled(enabled)
                    .on_submit(to_password);
                ui.form_field(
                    Some(&pt("port")),
                    None,
                    p.field_error(Field::Port),
                    port,
                    40.0,
                );
                ui.gap(16.0);
                let password = FieldSpec::new(password_id.clone(), "")
                    .password(!p.reveal)
                    .enabled(enabled)
                    .on_submit(submit.clone());
                ui.form_field(
                    Some(&pt("password")),
                    Some(&pt("passwordHint")),
                    None,
                    password,
                    40.0,
                );
                ui.gap(8.0);
                let (icon, label) = if p.reveal {
                    (Icon::EyeOff, "hide")
                } else {
                    (Icon::Eye, "show")
                };
                let reveal = handler(move |s, env| {
                    if let Some(p) = peer(s, id) {
                        p.reveal = !p.reveal;
                        env.fields.set_password(env.cx, &password_id, !p.reveal);
                    }
                });
                ui.place(
                    button(
                        format!("sheet.{id}.reveal"),
                        t(&format!("pairing.direct.passwordVisibility.{label}")),
                        Some(reveal),
                    )
                    .variant(Variant::Ghost)
                    .icon(icon)
                    .ctl(),
                );
                ui.gap(8.0);
                let tls = p.tls;
                let flip = enabled.then(|| {
                    handler(move |s, _| {
                        if let Some(p) = peer(s, id) {
                            p.tls = !tls;
                        }
                    })
                });
                ui.card_begin();
                super::daemon::checkbox_row(
                    ui,
                    &format!("sheet.{id}.tls"),
                    &pt("tls"),
                    Some(pt("tlsHint")),
                    tls,
                    flip,
                );
                ui.card_end();
            }
        }
        ui.gap(16.0);
    }
    if p.existing.is_none() {
        name_field(ui);
    }

    if p.existing.is_some() {
        let on = p.enabled;
        let flip = enabled.then(|| {
            handler(move |s, _| {
                if let Some(p) = peer(s, id) {
                    p.enabled = !on;
                }
            })
        });
        ui.card_begin();
        ui.row(
            row(pt("enabled"))
                .hint(pt("enabledHint"))
                .control(switch(format!("sheet.{id}.enabled"), on, flip)),
        );
        ui.card_end();
        ui.gap(16.0);
    }

    let advanced = p.advanced;
    let expand = handler(move |s, _| {
        if let Some(p) = peer(s, id) {
            p.advanced = !advanced;
        }
    });
    ui.place(
        button(format!("sheet.{id}.advanced"), pt("advanced"), Some(expand))
            .variant(Variant::Ghost)
            .size(BSize::Sm)
            .icon(if advanced {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            })
            .ctl(),
    );
    if advanced {
        ui.gap(12.0);
        let initial = pairs_text(obj(current, "metadata"));
        let metadata_id = field_id(id, "metadata");
        let shown = if ui.fields.exists(&metadata_id) {
            ui.fields.text(&metadata_id)
        } else {
            initial.clone()
        };
        let height = ui.multiline_height(&shown, 72.0);
        let metadata = FieldSpec::new(metadata_id, initial)
            .multiline()
            .enabled(enabled);
        ui.form_field(
            Some(&pt("metadata")),
            Some(&pt("metadataHint")),
            p.field_error(Field::Metadata),
            metadata,
            height,
        );
        if p.existing.is_some() {
            ui.gap(12.0);
            let on = p.accept_identity;
            let flip = enabled.then(|| {
                handler(move |s, _| {
                    if let Some(p) = peer(s, id) {
                        p.accept_identity = !on;
                    }
                })
            });
            ui.card_begin();
            super::daemon::checkbox_row(
                ui,
                &format!("sheet.{id}.identity"),
                &pt("acceptIdentity"),
                Some(pt("acceptIdentityHint")),
                on,
                flip,
            );
            ui.card_end();
        }
    }
    if let Some(error) = &p.submit_error {
        ui.gap(12.0);
        ui.para(error, 14.0, pal.field_error);
    }
    ui.gap(8.0);
}

fn save(s: &mut Settings, env: &mut Env, id: u64) {
    // The metadata field exists once "Advanced" was opened; metadata never shown is kept.
    let metadata_shown = env.fields.exists(&field_id(id, "metadata"));
    let text = |name: &str| env.fields.text(&field_id(id, name));
    let (label, link, address, port, password, metadata_text) = (
        text("label"),
        text("link"),
        text("address"),
        text("port"),
        text("password"),
        text("metadata"),
    );
    let Some(p) = peer(s, id) else {
        return;
    };
    if p.saving {
        return;
    }
    p.submit_error = None;
    p.error = None;
    let connection = if p.replace {
        match connection_of(p.method, &link, &address, &port, &password, p.tls) {
            Ok(connection) => Some(connection),
            Err((field, problem)) => {
                p.error = Some((field, pt(problem)));
                env.fields.focus(&field_id(
                    id,
                    match field {
                        Field::Link => "link",
                        Field::Address => "address",
                        Field::Port => "port",
                        Field::Metadata => "metadata",
                    },
                ));
                return;
            }
        }
    } else {
        None
    };
    let metadata = if metadata_shown {
        match parse_pairs(&metadata_text, &t("settingsNative.useKeyValue")) {
            Ok(metadata) => Some(metadata),
            Err(message) => {
                p.error = Some((Field::Metadata, message));
                env.fields.focus(&field_id(id, "metadata"));
                return;
            }
        }
    } else {
        None
    };
    let label = label.trim().to_string();
    let host = p.host.clone();
    let (kind, response, fields) = match &p.existing {
        None => {
            let mut input = Map::new();
            input.insert("connection".into(), json!(connection));
            if !label.is_empty() {
                input.insert("label".into(), json!(label));
            }
            input.insert(
                "metadata".into(),
                Value::Object(metadata.unwrap_or_default()),
            );
            (
                "hosts.add.request",
                "hosts.add.response",
                json!({"input": input}),
            )
        }
        Some(entry) => {
            let mut patch = Map::new();
            patch.insert(
                "label".into(),
                if label.is_empty() {
                    Value::Null
                } else {
                    json!(label)
                },
            );
            patch.insert("enabled".into(), json!(p.enabled));
            if let Some(connection) = connection {
                patch.insert("connection".into(), json!(connection));
            }
            if let Some(metadata) = metadata {
                patch.insert("metadata".into(), Value::Object(metadata));
            }
            if p.accept_identity {
                patch.insert("replaceIdentity".into(), json!(true));
            }
            (
                "hosts.update.request",
                "hosts.update.response",
                json!({"registrationId": get(entry, "registrationId"), "patch": patch}),
            )
        }
    };
    p.saving = true;
    let host_id = host.clone();
    s.request(
        env,
        &host,
        kind,
        fields,
        response,
        move |s, env, result| match result {
            Ok(_) => {
                s.close_sheet(env, id);
                load(s, env, &host_id);
            }
            Err(error) => {
                if let Some(p) = peer(s, id) {
                    p.saving = false;
                    p.submit_error = Some(failure(&error));
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_address_keeps_the_typed_form_and_encodes_a_password() {
        assert_eq!(
            direct_connection("192.168.0.10", 6767, "", false),
            "192.168.0.10:6767"
        );
        assert_eq!(
            direct_connection("host.example", 7000, "p w+d&x=1", true),
            "tcp://host.example:7000?ssl=true&password=p%20w%2Bd%26x%3D1"
        );
        assert_eq!(
            direct_connection("fd00::1", 6767, "", false),
            "[fd00::1]:6767"
        );
    }

    #[test]
    fn entered_details_name_the_field_to_fix() {
        let link = |text| connection_of(Method::Link, text, "", "", "", false);
        assert_eq!(link("  "), Err((Field::Link, "linkRequired")));
        assert_eq!(
            link(" https://app.example/#offer=abc "),
            Ok("https://app.example/#offer=abc".into())
        );
        let address = |address, port| connection_of(Method::Address, "", address, port, "", false);
        assert_eq!(address("", ""), Err((Field::Address, "addressRequired")));
        for wrong in ["ws://host", "host/path", "two words", "host:0", "host:port"] {
            assert_eq!(
                address(wrong, ""),
                Err((Field::Address, "addressInvalid")),
                "{wrong}"
            );
        }
        for wrong in ["0", "65536", "port"] {
            assert_eq!(
                address("host", wrong),
                Err((Field::Port, "portInvalid")),
                "{wrong}"
            );
        }
        // A blank port is the daemon's default one.
        assert_eq!(address(" host ", " "), Ok("host:6767".into()));
        assert_eq!(address("[fd00::1]", "7000"), Ok("[fd00::1]:7000".into()));
        assert_eq!(address("fd00::1", ""), Ok("[fd00::1]:6767".into()));
        // A pasted `host:port` is taken as typed unless the port field says otherwise.
        assert_eq!(address("192.168.0.10:7000", ""), Ok("192.168.0.10:7000".into()));
        assert_eq!(address("host:7000", "7000"), Ok("host:7000".into()));
        assert_eq!(
            address("host:7000", "7001"),
            Err((Field::Port, "portConflict"))
        );
    }

    #[test]
    fn a_link_turned_off_is_shown_as_off_whatever_it_last_reported() {
        assert_eq!(
            link_state(&json!({"enabled": false, "status": "online"})),
            "disabled"
        );
        assert_eq!(link_state(&json!({"status": "connecting"})), "connecting");
        assert_eq!(link_state(&json!({"status": "future"})), "offline");
    }
}
