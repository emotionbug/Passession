//! Direct and remote SSH connection forms. A connection is saved only after
//! `probe_host` answers hello.

use std::sync::Arc;

use makepad_widgets::*;
use psess_gui_core::{CoreError, inspect_host_config};
use psess_gui_platform::PermissionSettings;
use serde_json::{Map, Value};

use crate::common::paint::{Font, rect};
use crate::common::{error_message, json as j, tr, tr_args};
use crate::shell::sheets::{Field, FieldEvent, Sheet, SheetFlow, SheetOps, spinner};
use crate::shell::ui::{Ui, Variant};
use crate::shell::{PsessShell, platform};
use crate::theme::{ControlSize, MOBILE, argb, with_alpha};

/// The welcome screen opens a method directly. The add-host action offers a
/// choice only on desktops, where SSH is available.
pub fn open_flow(shell: &mut PsessShell, cx: &mut Cx, method: Option<&str>, config: Option<Value>) {
    let choose_method =
        config.is_none() && method.is_none() && !MOBILE && !cfg!(target_arch = "wasm32");
    let sheet: Box<dyn Sheet> = if choose_method {
        Box::new(MethodSheet)
    } else {
        Box::new(ConnectionSheet::new(
            config,
            method.unwrap_or("direct"),
            false,
        ))
    };
    shell.data.overlays.open_sheet(sheet);
    shell.invalidate_region(cx, crate::shell::ShellRegion::Overlays);
}

/// Original `getConnectionAuthFailureReason`: the host refused the (missing) password.
fn is_auth_failure(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("password")
        || lower.contains("unauthorized")
        || lower.contains("unauthorised")
        || lower.contains("authentication required")
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "401")
}

/// SSH authentication and host-key failures point at checking `ssh <target>` by hand.
fn ssh_failure_key(raw: &str) -> Option<&'static str> {
    let lower = raw.to_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if any(&[
        "host key",
        "known_hosts",
        "known hosts",
        "hostkey",
        "remote host identification",
    ]) {
        Some("hostConnection.remoteSsh.errors.hostKey")
    } else if any(&[
        "permission denied",
        "authentication",
        "publickey",
        "auth fail",
        "no supported authentication",
    ]) {
        Some("hostConnection.remoteSsh.errors.auth")
    } else {
        None
    }
}

fn ssh_failure_detail(raw: &str, target: &str) -> String {
    match ssh_failure_key(raw) {
        Some(key) => tr_args(key, &[("target", target)]),
        None if raw.is_empty() => tr("hostConnection.remoteSsh.errors.unknown"),
        None => tr("hostConnection.direct.errors.unableToConnect"),
    }
}

/// `message` plus the raw error under "Details" when it adds anything.
fn with_details(message: &str, raw: &str) -> String {
    if raw.is_empty() || raw == message {
        message.to_string()
    } else {
        format!(
            "{message}\n{}",
            tr_args("hostConnection.direct.errors.details", &[("detail", raw)])
        )
    }
}

/// Primary action row height.
const BUTTON_H: f64 = 40.0;

fn field_h(ui: &Ui) -> f64 {
    if ui.compact { 44.0 } else { 32.0 }
}

/// Muted label (medium for direct, normal for SSH) above an input; returns its height.
fn field_label(
    ui: &mut Ui,
    cx: &mut Cx2d,
    x: f64,
    y: f64,
    w: f64,
    text: &str,
    medium: bool,
) -> f64 {
    let spec = ui.spec(
        if medium { Font::Medium } else { Font::Regular },
        14.0,
        ui.p.muted,
    );
    let h = ui.painter.paragraph_height(cx, w, spec, text);
    ui.painter.paragraph(cx, dvec2(x, y), w, spec, text);
    h + 8.0
}

/// Destructive selectable error copy; returns its height.
#[allow(clippy::too_many_arguments)]
fn error_text(
    ui: &mut Ui,
    cx: &mut Cx2d,
    x: f64,
    y: f64,
    w: f64,
    text: &str,
    size: f64,
    color: Vec4,
) -> f64 {
    let spec = ui.spec(Font::Regular, size, color);
    let h = ui.painter.paragraph_height(cx, w, spec, text);
    ui.painter.paragraph(cx, dvec2(x, y), w, spec, text);
    h
}

/// Chevron + medium label disclosure row (`_toggle`); returns its height.
#[allow(clippy::too_many_arguments)]
fn toggle_row(
    ui: &mut Ui,
    cx: &mut Cx2d,
    x: f64,
    y: f64,
    id: &str,
    open: bool,
    label: &str,
    enabled: bool,
) -> f64 {
    let p = ui.p;
    let spec = ui.spec(Font::Medium, 14.0, p.foreground);
    let w = ui.measure(cx, spec, label) + 24.0;
    // Phone: a 44px touch row with the 28px chevron/label centred in it.
    let row_h = if ui.compact { 44.0 } else { 28.0 };
    let r = rect(x, y, w, row_h);
    ui.icon(
        cx,
        rect(x, y + (row_h - 16.0) * 0.5, 16.0, 16.0),
        if open {
            "chevron-down"
        } else {
            "chevron-right"
        },
        16.0,
        p.muted,
    );
    ui.text(cx, rect(x + 24.0, y, w - 24.0, row_h), spec, label);
    ui.control(
        cx,
        r,
        id,
        label,
        AccessibilityRole::Button,
        AccessibilityState {
            enabled,
            selected: open,
            ..AccessibilityState::default()
        },
    );
    row_h
}

/// iOS can block a direct connection until the user grants Local Network access.
fn local_network_warning(ui: &mut Ui, cx: &mut Cx2d, x: f64, y: f64, w: f64) -> f64 {
    let p = ui.p;
    let text = tr("systemPermissions.localNetwork.hint");
    let spec = ui.spec(Font::Regular, 14.0, p.muted);
    let tx = x + 16.0 + 14.0 + 12.0;
    let tw = w - (tx - x) - 16.0;
    let th = ui.painter.paragraph_height(cx, tw, spec, &text);
    let h = 12.0 + th.max(16.0) + 12.0;
    ui.painter.outline(
        cx,
        rect(x, y, w, h),
        Vec4::default(),
        with_alpha(p.warning, 0.5),
        1.0,
        16.0,
    );
    ui.icon(
        cx,
        rect(
            x + 16.0,
            y + 12.0 + (th.min(20.0) - 14.0).max(0.0) * 0.5,
            14.0,
            14.0,
        ),
        "triangle-alert",
        14.0,
        p.warning,
    );
    ui.painter
        .paragraph(cx, dvec2(tx, y + 12.0), tw, spec, &text);
    h
}

/// Original password visibility toggle: surface2 square, muted 18px eye glyph.
fn eye_button(
    ui: &mut Ui,
    cx: &mut Cx2d,
    r: Rect,
    id: &str,
    visible: bool,
    tooltip: &str,
    enabled: bool,
) {
    let p = ui.p;
    let border = if ui.is_hover(id) || ui.is_pressed(id) {
        p.border_accent
    } else {
        p.border
    };
    ui.painter.outline(
        cx,
        r,
        p.surface2,
        border,
        1.0,
        if ui.compact { 8.0 } else { 6.0 },
    );
    ui.icon(
        cx,
        rect(
            r.pos.x + (r.size.x - 18.0) * 0.5,
            r.pos.y + (r.size.y - 18.0) * 0.5,
            18.0,
            18.0,
        ),
        if visible { "eye-off" } else { "eye" },
        18.0,
        p.muted,
    );
    ui.control(
        cx,
        r,
        id,
        tooltip,
        AccessibilityRole::Button,
        AccessibilityState {
            enabled,
            selected: visible,
            ..AccessibilityState::default()
        },
    );
    if enabled {
        ui.tooltip(id, tooltip);
    }
}

/// Two expanded buttons 12 apart (Cancel / primary action); returns the height.
#[allow(clippy::too_many_arguments)]
fn button_pair(
    ui: &mut Ui,
    cx: &mut Cx2d,
    x: f64,
    y: f64,
    w: f64,
    cancel: &str,
    primary: &str,
    icon: Option<&str>,
    primary_variant: Variant,
    enabled: bool,
    gap: f64,
    size: ControlSize,
) -> f64 {
    let h = if size == ControlSize::Sm {
        32.0
    } else {
        BUTTON_H
    };
    let bw = (w - gap) * 0.5;
    ui.button(
        cx,
        rect(x, y, bw, h),
        "cancel",
        cancel,
        None,
        Variant::Secondary,
        size,
        enabled,
    );
    ui.button(
        cx,
        rect(x + bw + gap, y, bw, h),
        "primary",
        primary,
        icon,
        primary_variant,
        size,
        enabled,
    );
    h
}

// ---------------------------------------------------------------------------------------------
// Method picker

/// Desktop connection method picker.
struct MethodSheet;

impl Sheet for MethodSheet {
    fn title(&self) -> String {
        tr("hostConnection.connectionMethods.title")
    }

    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        _scope: &mut Scope,
        x: f64,
        y: f64,
        w: f64,
        interactive: bool,
    ) -> f64 {
        let p = ui.p;
        let start = y;
        let mut y = y;
        for (i, (id, icon, key)) in [
            ("direct", "link-2", "direct"),
            ("ssh", "terminal", "remoteSsh"),
        ]
        .into_iter()
        .enumerate()
        {
            let title = tr(&format!("hostConnection.connectionMethods.{key}.title"));
            let description = tr(&format!(
                "hostConnection.connectionMethods.{key}.description"
            ));
            if i > 0 {
                y += 16.0;
            }
            let title_spec = ui.spec(Font::Regular, 14.0, p.foreground);
            let desc_spec = ui.spec(Font::Regular, 14.0, p.muted);
            let tw = w - 32.0 - 18.0 - 16.0;
            let th = ui.painter.paragraph_height(cx, tw, title_spec, &title);
            let dh = ui.painter.paragraph_height(cx, tw, desc_spec, &description);
            let h = 16.0 + th + 4.0 + dh + 16.0;
            let r = rect(x, y, w, h);
            let hit = format!("method:{id}");
            let pressed = ui.is_pressed(&hit);
            ui.painter.outline(
                cx,
                r,
                if pressed { p.surface3 } else { p.surface2 },
                p.border,
                1.0,
                12.0,
            );
            ui.icon(
                cx,
                rect(x + 16.0, y + (h - 18.0) * 0.5, 18.0, 18.0),
                icon,
                18.0,
                p.foreground,
            );
            let tx = x + 16.0 + 18.0 + 16.0;
            ui.painter
                .paragraph(cx, dvec2(tx, y + 16.0), tw, title_spec, &title);
            ui.painter.paragraph(
                cx,
                dvec2(tx, y + 16.0 + th + 4.0),
                tw,
                desc_spec,
                &description,
            );
            if interactive {
                ui.control(
                    cx,
                    r,
                    &hit,
                    &title,
                    AccessibilityRole::ListItem,
                    AccessibilityState::default(),
                );
            }
            y += h;
        }
        y - start
    }

    fn click(&mut self, _cx: &mut Cx, id: &str, _ops: &mut SheetOps) -> SheetFlow {
        match id.strip_prefix("method:") {
            Some(method) => SheetFlow::Replace(Box::new(ConnectionSheet::new(None, method, true))),
            None => SheetFlow::Stay,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Connection forms

/// Actions deferred until the field event has finished.
#[derive(Clone, Copy, PartialEq)]
enum Pending {
    None,
    Save,
    ToggleAdvanced,
}

/// A saved connection opens in the advanced endpoint editor.
struct ConnectionSheet {
    id: String,
    original: Option<Value>,
    method: String,
    editing: bool,
    /// Opened from the method picker: Cancel returns to it.
    from_picker: bool,
    label: Field,
    password: Field,
    endpoint: Field,
    identity: Field,
    color: Field,
    ssh_target: Field,
    direct_host: Field,
    direct_port: Field,
    use_tls: bool,
    embedded_tailnet: bool,
    show_password: bool,
    advanced: bool,
    details: bool,
    busy: bool,
    error: Option<String>,
    /// iOS: the last direct failure looks like a missing Local Network permission.
    local_network_hint: bool,
    candidate: Option<Value>,
    pending: Pending,
    focus_port: bool,
    state: Arc<psess_gui_core::CoreState>,
}

impl ConnectionSheet {
    fn new(config: Option<Value>, method: &str, from_picker: bool) -> Self {
        let text = |key: &str| {
            config
                .as_ref()
                .map(|c| j::text(c, key).to_string())
                .unwrap_or_default()
        };
        let editing = !text("endpoint").is_empty();
        let id = config
            .as_ref()
            .map(|c| j::text(c, "id").to_string())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let optional = tr("hostConnection.direct.fields.optional");
        let password_hint = match method {
            "ssh" => tr("hostConnection.remoteSsh.fields.optional"),
            _ => optional.clone(),
        };
        let focus = |field: Field, focused: bool| if focused { field.autofocus() } else { field };
        Self {
            id,
            method: method.to_string(),
            editing,
            from_picker,
            label: Field::new(&text("label"), &optional),
            password: Field::new(&text("password"), &password_hint).password(),
            endpoint: Field::new(&text("endpoint"), "tcp://localhost:6767?ssl=true"),
            identity: Field::new(&text("expectedServerId"), &optional),
            color: Field::new(&text("color"), "#4488CC"),
            ssh_target: focus(Field::new("", "ssh://user@host"), method == "ssh"),
            direct_host: focus(Field::new("", "localhost"), method == "direct" && !editing),
            direct_port: Field::new("6767", "6767"),
            use_tls: false,
            embedded_tailnet: text("networkMode") == "tailnet",
            show_password: false,
            advanced: editing,
            details: config.is_some(),
            busy: false,
            error: None,
            local_network_hint: false,
            candidate: None,
            pending: Pending::None,
            focus_port: false,
            state: Arc::new(psess_gui_core::CoreState::default()),
            original: config,
        }
    }

    fn scope(&self) -> &'static str {
        match self.method.as_str() {
            "ssh" => "hostConnection.remoteSsh",
            _ => "hostConnection.direct",
        }
    }

    fn direct_uri(&self) -> String {
        let host = self.direct_host.text().trim().to_string();
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host
        };
        let port = self
            .direct_port
            .text()
            .trim()
            .parse::<u16>()
            .unwrap_or(6767);
        if self.embedded_tailnet {
            format!(
                "{}://{host}:{port}",
                if self.use_tls { "wss" } else { "ws" }
            )
        } else {
            format!(
                "tcp://{host}:{port}{}",
                if self.use_tls { "?ssl=true" } else { "" }
            )
        }
    }

    /// Validate the direct address or SSH target before probing it.
    fn resolve_endpoint(&self) -> Result<String, String> {
        match self.method.as_str() {
            "ssh" => {
                let raw = self.ssh_target.text().trim().to_string();
                if raw.is_empty() {
                    return Err(tr("hostConnection.remoteSsh.errors.targetRequired"));
                }
                let text = if raw.contains("://") {
                    raw
                } else {
                    format!("ssh://{raw}")
                };
                let invalid = || tr("hostConnection.remoteSsh.errors.invalidTarget");
                let uri = url::Url::parse(&text).map_err(|_| invalid())?;
                let host = uri.host_str().unwrap_or("");
                if uri.scheme() != "ssh"
                    || host.is_empty()
                    || host.starts_with('-')
                    || uri.fragment().is_some()
                    || uri.query_pairs().any(|(key, _)| key != "daemonPort")
                {
                    return Err(invalid());
                }
                Ok(uri.to_string())
            }
            _ => {
                if self.advanced {
                    let uri = self.endpoint.text().trim().to_string();
                    if uri.is_empty() {
                        return Err(tr("hostConnection.direct.errors.hostRequired"));
                    }
                    return Ok(uri);
                }
                if self.direct_host.text().trim().is_empty() {
                    return Err(tr("hostConnection.direct.errors.hostRequired"));
                }
                match self.direct_port.text().trim().parse::<u32>() {
                    Ok(port) if (1..=65535).contains(&port) => Ok(self.direct_uri()),
                    _ => Err(tr("hostConnection.direct.errors.invalidPort")),
                }
            }
        }
    }

    /// Original `handleToggleAdvanced`: the URI and the host/port/SSL draft convert both ways.
    fn toggle_advanced(&mut self, cx: &mut Cx) {
        if self.busy {
            return;
        }
        if !self.advanced {
            let port = self.direct_port.text().trim().parse::<u32>().ok();
            let valid = !self.direct_host.text().trim().is_empty()
                && port.is_some_and(|p| (1..=65535).contains(&p));
            let uri = if valid {
                self.direct_uri()
            } else {
                String::new()
            };
            self.endpoint.set_text(cx, &uri);
        } else {
            let input = self.endpoint.text().trim().to_string();
            let text = if input.contains("://") {
                input
            } else {
                format!("tcp://{input}")
            };
            if let Ok(uri) = url::Url::parse(&text)
                && matches!(uri.scheme(), "tcp" | "ws" | "wss")
                && uri.host_str().is_some_and(|h| !h.is_empty())
            {
                self.direct_host.set_text(
                    cx,
                    uri.host_str()
                        .unwrap_or("")
                        .trim_matches(|c| c == '[' || c == ']'),
                );
                self.direct_port
                    .set_text(cx, &uri.port().unwrap_or(6767).to_string());
                self.use_tls = uri.scheme() == "wss"
                    || uri.query_pairs().any(|(k, v)| k == "ssl" && v == "true");
                if let Some((_, password)) = uri.query_pairs().find(|(k, _)| k == "password") {
                    self.password.set_text(cx, &password);
                }
            }
        }
        self.error = None;
        self.advanced = !self.advanced;
    }

    fn without_password(endpoint: &str) -> String {
        let Ok(mut uri) = url::Url::parse(endpoint) else {
            return endpoint.to_string();
        };
        if !uri.query_pairs().any(|(k, _)| k == "password") {
            return endpoint.to_string();
        }
        let rest: Vec<(String, String)> = uri
            .query_pairs()
            .filter(|(k, _)| k != "password")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if rest.is_empty() {
            uri.set_query(None);
        } else {
            uri.query_pairs_mut().clear().extend_pairs(rest);
        }
        uri.to_string()
    }

    /// iOS asks for Local Network access on the first connection to a host on the LAN; once
    /// it is off, such a host just times out or is unreachable. A public IP address never
    /// needs it, and embedded Tailscale does not use the local network.
    fn local_network_failure(&self, endpoint: &str, raw: &str) -> bool {
        if !cfg!(target_os = "ios") || self.embedded_tailnet || self.method == "ssh" {
            return false;
        }
        let lower = raw.to_lowercase();
        let unreachable = [
            "timed out",
            "ehostunreach",
            "host is unreachable",
            "no route to host",
            "network is unreachable",
        ]
        .iter()
        .any(|w| lower.contains(w));
        let public = match url::Url::parse(endpoint)
            .ok()
            .as_ref()
            .and_then(url::Url::host)
        {
            Some(url::Host::Ipv4(ip)) => {
                !(ip.is_private() || ip.is_link_local() || ip.is_loopback())
            }
            Some(url::Host::Ipv6(ip)) => {
                !(ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local())
            }
            _ => false,
        };
        unreachable && !public
    }

    /// Original `buildConnectionFailureCopy` detail.
    fn direct_failure_detail(raw: &str) -> String {
        let lower = raw.to_lowercase();
        if is_auth_failure(raw) {
            return raw.to_string();
        }
        let key = if lower.contains("timed out") {
            "hostConnection.direct.errors.timedOut"
        } else if lower.contains("econnrefused")
            || lower.contains("connection refused")
            || lower.contains("err_connection_refused")
        {
            "hostConnection.direct.errors.refused"
        } else if lower.contains("unable to resolve host")
            || lower.contains("enotfound")
            || lower.contains("failed host lookup")
            || lower.contains("failed to lookup address")
        {
            "hostConnection.direct.errors.hostNotFound"
        } else if [
            "certificate",
            "certpathvalidator",
            "trust anchor",
            "handshake",
            "tls",
            "ssl",
        ]
        .iter()
        .any(|w| lower.contains(w))
        {
            "hostConnection.direct.errors.tlsError"
        } else if lower.contains("not found") {
            "hostConnection.direct.errors.hostNotFound"
        } else if [
            "ehostunreach",
            "host is unreachable",
            "no route to host",
            "network is unreachable",
        ]
        .iter()
        .any(|w| lower.contains(w))
        {
            "hostConnection.direct.errors.hostUnreachable"
        } else {
            "hostConnection.direct.errors.unableToConnect"
        };
        tr(key)
    }

    fn failure_message(&self, endpoint: &str, raw: &str) -> String {
        let raw = raw.trim();
        match self.method.as_str() {
            "ssh" => {
                let target = self
                    .ssh_target
                    .text()
                    .trim()
                    .trim_start_matches("ssh://")
                    .to_string();
                let detail = ssh_failure_detail(raw, &target);
                with_details(
                    &tr_args(
                        "hostConnection.remoteSsh.errors.failedToConnect",
                        &[("detail", &detail)],
                    ),
                    raw,
                )
            }
            _ => {
                let title = tr_args(
                    "hostConnection.direct.errors.failedToConnect",
                    &[("endpoint", &Self::without_password(endpoint))],
                );
                let detail = Self::direct_failure_detail(raw);
                if !raw.is_empty() && raw != detail {
                    format!(
                        "{title}\n{detail}\n{}",
                        tr_args("hostConnection.direct.errors.details", &[("detail", raw)])
                    )
                } else {
                    format!("{title}\n{detail}")
                }
            }
        }
    }

    fn save(&mut self, ops: &mut SheetOps) -> SheetFlow {
        if self.busy {
            return SheetFlow::Stay;
        }
        let endpoint = match self.resolve_endpoint() {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.error = Some(error);
                return SheetFlow::Stay;
            }
        };
        if self.embedded_tailnet {
            let supported = self.method == "direct"
                && url::Url::parse(&endpoint).is_ok_and(|url| {
                    matches!(url.scheme(), "ws" | "wss") && url.host_str().is_some()
                });
            if !supported {
                self.error = Some(tr("tailnet.hostUnsupported"));
                return SheetFlow::Stay;
            }
            if self.state["tailnet"]["enabled"].as_bool() != Some(true)
                || j::text(&self.state["tailnet"], "backendState") != "Running"
            {
                self.error = Some(tr("tailnet.hostNotReady"));
                return SheetFlow::Stay;
            }
        }
        let color = self.color.text().trim().to_string();
        let valid_color = color.is_empty()
            || (color.len() == 7
                && color.starts_with('#')
                && color[1..].chars().all(|c| c.is_ascii_hexdigit()));
        if !valid_color {
            self.error = Some(tr("hostConnection.hostDetails.invalidColor"));
            return SheetFlow::Stay;
        }
        self.error = None;
        let mut config = Map::new();
        config.insert("id".into(), Value::from(self.id.clone()));
        config.insert(
            "label".into(),
            Value::from(self.label.text().trim().to_string()),
        );
        config.insert(
            "networkMode".into(),
            Value::from(if self.embedded_tailnet {
                "tailnet"
            } else {
                "normal"
            }),
        );
        let password = self.password.text();
        if !password.is_empty() {
            config.insert("password".into(), Value::from(password));
        }
        if !self.embedded_tailnet
            && let Some(original) = &self.original
            && j::text(original, "networkMode") != "tailnet"
            && j::text(original, "endpoint") == endpoint
        {
            // A local credential belongs only to the same endpoint and network.
            for key in ["localCredential", "localCredentialPath"] {
                if let Some(value) = original.get(key).filter(|v| !v.is_null()) {
                    config.insert(key.into(), value.clone());
                }
            }
        }
        config.insert("endpoint".into(), Value::from(endpoint));
        let identity = self.identity.text().trim().to_string();
        if !identity.is_empty() {
            config.insert("expectedServerId".into(), Value::from(identity));
        }
        if !color.is_empty() {
            config.insert("color".into(), Value::from(color));
        }
        let config = Value::Object(config);
        if let Err(error) = inspect_host_config(&config) {
            self.error = Some(with_details(
                &tr("hostConnection.direct.errors.invalidConnection"),
                &error.message,
            ));
            return SheetFlow::Stay;
        }
        self.busy = true;
        let request = ops.core.probe_host(config.clone());
        self.candidate = Some(config);
        ops.track(request, "probe");
        SheetFlow::Stay
    }

    #[allow(clippy::too_many_arguments)]
    fn form_body(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        scope: &mut Scope,
        x: f64,
        y: f64,
        w: f64,
        interactive: bool,
    ) -> f64 {
        let p = ui.p;
        let start = y;
        let mut y = y;
        let fh = field_h(ui);
        let enabled = interactive && !self.busy;
        let error_color = p.danger;
        match self.method.as_str() {
            "ssh" => {
                y += field_label(
                    ui,
                    cx,
                    x,
                    y,
                    w,
                    &tr("hostConnection.remoteSsh.fields.target"),
                    false,
                );
                self.ssh_target.set_read_only(cx, self.busy);
                self.ssh_target.draw(cx, scope, rect(x, y, w, fh));
                y += fh;
                if let Some(error) = self.error.clone() {
                    y += 8.0 + error_text(ui, cx, x, y + 8.0, w, &error, 12.0, argb(0xfffca5a5));
                }
                y += 16.0;
                y += field_label(
                    ui,
                    cx,
                    x,
                    y,
                    w,
                    &tr("hostConnection.remoteSsh.fields.password"),
                    false,
                );
                self.password.set_read_only(cx, self.busy);
                self.password.set_password(cx, !self.show_password);
                self.password.draw(cx, scope, rect(x, y, w - fh - 8.0, fh));
                let tip = tr(&format!(
                    "hostConnection.remoteSsh.passwordVisibility.{}",
                    if self.show_password { "hide" } else { "show" }
                ));
                eye_button(
                    ui,
                    cx,
                    rect(x + w - fh, y, fh, fh),
                    "eye",
                    self.show_password,
                    &tip,
                    enabled,
                );
                y += fh;
            }
            _ => {
                // The browser has no embedded Tailscale node: only the normal network.
                if !cfg!(target_arch = "wasm32") {
                    y += field_label(ui, cx, x, y, w, &tr("tailnet.hostMode"), true);
                    for (id, key, selected) in [
                        ("network.normal", "tailnet.normal", !self.embedded_tailnet),
                        ("network.tailnet", "tailnet.embedded", self.embedded_tailnet),
                    ] {
                        ui.button(
                            cx,
                            rect(x, y, w, BUTTON_H),
                            id,
                            &tr(key),
                            selected.then_some("check"),
                            if selected {
                                Variant::Primary
                            } else {
                                Variant::Outline
                            },
                            ControlSize::Md,
                            enabled,
                        );
                        y += BUTTON_H + 8.0;
                    }
                    let hint = tr(if self.embedded_tailnet {
                        "tailnet.hostHint"
                    } else {
                        "tailnet.normalHint"
                    });
                    let spec = ui.spec(Font::Regular, 12.0, p.muted);
                    let h = ui.painter.paragraph_height(cx, w, spec, &hint);
                    ui.painter.paragraph(cx, dvec2(x, y), w, spec, &hint);
                    y += h + 16.0;
                }
                if !self.advanced || !self.editing {
                    let port_w = 112.0;
                    let host_w = w - port_w - 12.0;
                    let lh = field_label(
                        ui,
                        cx,
                        x,
                        y,
                        host_w,
                        &tr("hostConnection.direct.fields.host"),
                        true,
                    );
                    field_label(
                        ui,
                        cx,
                        x + host_w + 12.0,
                        y,
                        port_w,
                        &tr("hostConnection.direct.fields.port"),
                        true,
                    );
                    y += lh;
                    self.direct_host.set_read_only(cx, self.busy);
                    self.direct_port.set_read_only(cx, self.busy);
                    self.direct_host.draw(cx, scope, rect(x, y, host_w, fh));
                    self.direct_port
                        .draw(cx, scope, rect(x + host_w + 12.0, y, port_w, fh));
                    if std::mem::take(&mut self.focus_port) {
                        self.direct_port.focus(cx);
                    }
                    y += fh + 16.0;
                    // Use SSL checkbox: 22px, accent when checked.
                    let label = tr("hostConnection.direct.fields.useSsl");
                    let spec = ui.spec(Font::Medium, 14.0, p.muted);
                    let lw = ui.measure(cx, spec, &label);
                    let box_r = rect(x, y, 22.0, 22.0);
                    ui.painter.outline(
                        cx,
                        box_r,
                        if self.use_tls {
                            p.accent
                        } else {
                            Vec4::default()
                        },
                        if self.use_tls { p.accent } else { p.border },
                        1.0,
                        2.0,
                    );
                    if self.use_tls {
                        ui.icon(
                            cx,
                            rect(x + 4.0, y + 4.0, 14.0, 14.0),
                            "check",
                            14.0,
                            p.on_tertiary,
                        );
                    }
                    ui.text(cx, rect(x + 34.0, y, lw, 22.0), spec, &label);
                    ui.control(
                        cx,
                        rect(x, y, 34.0 + lw, 22.0),
                        "tls",
                        &label,
                        AccessibilityRole::Checkbox,
                        AccessibilityState {
                            enabled,
                            checked: self.use_tls,
                            ..AccessibilityState::default()
                        },
                    );
                    y += 22.0 + 16.0;
                }
                y += field_label(
                    ui,
                    cx,
                    x,
                    y,
                    w,
                    &tr("hostConnection.direct.fields.password"),
                    true,
                );
                self.password.set_read_only(cx, self.busy);
                self.password.set_password(cx, !self.show_password);
                self.password.draw(cx, scope, rect(x, y, w - fh - 8.0, fh));
                let tip = tr(&format!(
                    "hostConnection.direct.passwordVisibility.{}",
                    if self.show_password { "hide" } else { "show" }
                ));
                eye_button(
                    ui,
                    cx,
                    rect(x + w - fh, y, fh, fh),
                    "eye",
                    self.show_password,
                    &tip,
                    enabled,
                );
                y += fh + 16.0;
                let label = tr("hostConnection.direct.advanced.label");
                y += toggle_row(ui, cx, x, y, "advanced", self.advanced, &label, enabled);
                if self.advanced {
                    y += 8.0;
                    self.endpoint.set_read_only(cx, self.busy);
                    self.endpoint.draw(cx, scope, rect(x, y, w, fh));
                    y += fh;
                }
                if let Some(error) = self.error.clone() {
                    y += 8.0 + error_text(ui, cx, x, y + 8.0, w, &error, 14.0, error_color);
                    if self.local_network_hint {
                        y += 12.0;
                        y += local_network_warning(ui, cx, x, y, w);
                        y += 8.0;
                        let label = tr("systemPermissions.openSettings");
                        let bw = ui.button_width(cx, &label, None, ControlSize::Md);
                        // A phone-sized touch target (iOS only).
                        ui.button(
                            cx,
                            rect(x, y, bw, 44.0),
                            "localNetwork.settings",
                            &label,
                            None,
                            Variant::Outline,
                            ControlSize::Md,
                            interactive,
                        );
                        y += 44.0;
                    }
                }
            }
        }
        if self.editing {
            y += 16.0;
            y += toggle_row(
                ui,
                cx,
                x,
                y,
                "details",
                self.details,
                &tr("hostConnection.hostDetails.title"),
                interactive,
            );
            if self.details {
                let labels = [
                    tr("hostConnection.hostDetails.name"),
                    tr("hostConnection.hostDetails.expectedServerId"),
                    tr("hostConnection.hostDetails.badgeColor"),
                ];
                for (label, field) in [
                    (&labels[0], &mut self.label),
                    (&labels[1], &mut self.identity),
                    (&labels[2], &mut self.color),
                ] {
                    y += 8.0;
                    y += field_label(ui, cx, x, y, w, label, true);
                    field.set_read_only(cx, self.busy);
                    field.draw(cx, scope, rect(x, y, w, fh));
                    y += fh;
                }
            }
        }
        y - start
    }
}

impl Sheet for ConnectionSheet {
    fn title(&self) -> String {
        if self.editing {
            tr("hostConnection.hostDetails.editConnection")
        } else {
            tr(&format!("{}.title", self.scope()))
        }
    }

    fn sync(&mut self, _shell: &PsessShell, state: &psess_gui_core::CoreState) {
        self.state = Arc::new(state.clone());
    }

    fn draw(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut Ui,
        scope: &mut Scope,
        x: f64,
        y: f64,
        w: f64,
        interactive: bool,
    ) -> f64 {
        let p = ui.p;
        let start = y;
        let mut y = y;
        let helper = tr(&format!("{}.helper", self.scope()));
        let spec = ui.spec(
            Font::Regular,
            if self.method == "ssh" { 12.0 } else { 14.0 },
            p.muted,
        );
        let h = ui.painter.paragraph_height(cx, w, spec, &helper);
        ui.painter.paragraph(cx, dvec2(x, y), w, spec, &helper);
        y += h + 16.0;
        y += self.form_body(cx, ui, scope, x, y, w, interactive);
        y += 16.0 + 8.0;
        let scope_key = self.scope();
        let primary = tr(&format!(
            "{scope_key}.actions.{}",
            if self.busy { "connecting" } else { "connect" }
        ));
        let icon = if self.method == "ssh" {
            "terminal"
        } else {
            "link-2"
        };
        y += button_pair(
            ui,
            cx,
            x,
            y,
            w,
            &tr(&format!("{scope_key}.actions.cancel")),
            &primary,
            Some(icon),
            Variant::Primary,
            interactive && !self.busy,
            12.0,
            ControlSize::Md,
        );
        if self.busy {
            spinner(
                ui,
                cx,
                rect(x + w - 24.0, y - BUTTON_H + 12.0, 16.0, 16.0),
                p.on_tertiary,
            );
        }
        y - start
    }

    fn click(&mut self, cx: &mut Cx, id: &str, ops: &mut SheetOps) -> SheetFlow {
        if self.busy && id != "dialog:close" {
            return SheetFlow::Stay;
        }
        match id {
            "primary" => return self.save(ops),
            "cancel" => {
                return if self.from_picker {
                    SheetFlow::Replace(Box::new(MethodSheet))
                } else {
                    SheetFlow::Close
                };
            }
            "tls" => self.use_tls = !self.use_tls,
            "network.normal" => {
                self.embedded_tailnet = false;
                self.error = None;
            }
            "network.tailnet" => {
                self.embedded_tailnet = true;
                self.error = None;
            }
            "eye" => self.show_password = !self.show_password,
            "advanced" => self.toggle_advanced(cx),
            "details" => self.details = !self.details,
            "localNetwork.settings" => {
                platform::open_permission_settings(PermissionSettings::App);
            }
            _ => {}
        }
        SheetFlow::Stay
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) -> SheetFlow {
        let fields: [(&mut Field, &str); 8] = [
            (&mut self.label, "label"),
            (&mut self.password, "password"),
            (&mut self.endpoint, "endpoint"),
            (&mut self.identity, "identity"),
            (&mut self.color, "color"),
            (&mut self.ssh_target, "ssh"),
            (&mut self.direct_host, "host"),
            (&mut self.direct_port, "port"),
        ];
        let mut changes = Vec::new();
        for (field, name) in fields {
            if let Some(change) = field.handle_event(cx, event, scope) {
                changes.push((name, change));
            }
        }
        for (name, change) in changes {
            match (name, change) {
                ("host", FieldEvent::Returned(_)) => self.focus_port = true,
                ("endpoint", FieldEvent::Returned(_))
                    if self.method == "direct" && !self.editing =>
                {
                    self.pending = Pending::ToggleAdvanced
                }
                ("label" | "identity" | "color", FieldEvent::Returned(_)) => {}
                (_, FieldEvent::Returned(_)) => self.pending = Pending::Save,
                _ => {}
            }
        }
        SheetFlow::Stay
    }

    fn after_event(&mut self, cx: &mut Cx, ops: &mut SheetOps) -> SheetFlow {
        match std::mem::replace(&mut self.pending, Pending::None) {
            Pending::Save => self.save(ops),
            Pending::ToggleAdvanced => {
                self.toggle_advanced(cx);
                SheetFlow::Stay
            }
            Pending::None => SheetFlow::Stay,
        }
    }

    fn on_response(
        &mut self,
        _cx: &mut Cx,
        tag: &str,
        result: &Result<Value, CoreError>,
        ops: &mut SheetOps,
    ) -> SheetFlow {
        if tag != "probe" {
            return SheetFlow::Stay;
        }
        self.busy = false;
        let Some(config) = self.candidate.take() else {
            return SheetFlow::Stay;
        };
        match result {
            Ok(_) => {
                // `updateHost` for a saved connection id, else `addHost`; the core decides.
                ops.core.connect_host(config);
                SheetFlow::Close
            }
            Err(error) => {
                let raw = error_message(error);
                let endpoint = j::text(&config, "endpoint");
                self.error = Some(self.failure_message(endpoint, &raw));
                self.local_network_hint = self.local_network_failure(endpoint, &raw);
                SheetFlow::Stay
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ssh_failure_key;

    #[test]
    fn ssh_failures_point_at_ssh() {
        assert_eq!(
            ssh_failure_key("Permission denied (publickey)."),
            Some("hostConnection.remoteSsh.errors.auth")
        );
        assert_eq!(
            ssh_failure_key("Host key verification failed."),
            Some("hostConnection.remoteSsh.errors.hostKey")
        );
        assert_eq!(ssh_failure_key("connection reset"), None);
    }

    #[test]
    fn existing_hosts_default_to_normal_and_tailnet_is_explicit() {
        let normal = super::ConnectionSheet::new(
            Some(serde_json::json!({"id": "host", "endpoint": "ws://host:6767"})),
            "direct",
            false,
        );
        assert!(!normal.embedded_tailnet);
        let embedded = super::ConnectionSheet::new(
            Some(
                serde_json::json!({"id": "host", "endpoint": "ws://host:6767", "networkMode": "tailnet"}),
            ),
            "direct",
            false,
        );
        assert!(embedded.embedded_tailnet);
        assert_eq!(embedded.resolve_endpoint().unwrap(), "ws://host:6767");
    }
}
