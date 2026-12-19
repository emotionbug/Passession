//! Updates of provider tools such as OMP. The daemon runs the tool's own updater and keeps
//! the state (`provider_update_request`); this side reads it and reads it again while a check
//! or an update runs.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::View;
use crate::features::settings::host::HostView;
use crate::features::settings::i18n::{t, ta};
use crate::features::settings::json::{arr, str_of, str_or};
use crate::features::settings::rpc::{Env, ReqError, handler};
use crate::features::settings::state::{Settings, SheetKind};
use crate::features::settings::ui::draw::Icon;
use crate::features::settings::ui::kit::{BSize, Ctl, Ui, Variant, button, icon_button, row};

/// The daemon's state is read again this often while a check or an update runs.
const POLL_SECONDS: f64 = 1.0;
/// A result older than this is checked again when its page opens.
const STALE_HOURS: i64 = 6;

fn ut(key: &str) -> String {
    t(&format!("settingsNative.toolUpdate.{key}"))
}

fn uta(key: &str, args: &[(&str, &str)]) -> String {
    ta(&format!("settingsNative.toolUpdate.{key}"), args)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    Status,
    Check,
    Start,
}

impl Op {
    fn wire(self) -> &'static str {
        match self {
            Op::Status => "status",
            Op::Check => "check",
            Op::Start => "start",
        }
    }
}

#[derive(Default)]
pub struct ToolUpdate {
    /// The daemon's last answer; null before the first one.
    update: Value,
    /// Why the daemon refused the last request.
    error: Option<String>,
    pending: Option<Op>,
    /// The timer for the next read is armed.
    polling: bool,
    /// This connection already checked a stale result on its own.
    auto_checked: bool,
}

/// Per host, per provider.
pub type ToolUpdates = HashMap<String, HashMap<String, ToolUpdate>>;

pub fn reset(s: &mut Settings, host: &str) {
    s.tool_updates.remove(host);
}

/// Whether the daemon offers to update the tool behind this provider entry.
pub fn supported(host: &HostView, entry: &Value) -> bool {
    host.feature("providerUpdates") && entry["updateSupported"] == true
}

fn running(update: &Value) -> bool {
    matches!(str_of(update, "state"), "checking" | "updating")
}

/// A result the daemon should look up again before it is trusted.
fn stale(update: &Value, now: chrono::DateTime<chrono::Utc>) -> bool {
    match str_of(update, "state") {
        "checking" | "updating" => false,
        "unknown" => true,
        _ => update["checkedAt"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_none_or(|at| now.signed_duration_since(at) > chrono::Duration::hours(STALE_HOURS)),
    }
}

fn slot<'a>(s: &'a mut Settings, host: &str, provider: &str) -> &'a mut ToolUpdate {
    s.tool_updates
        .entry(host.to_string())
        .or_default()
        .entry(provider.to_string())
        .or_default()
}

fn state_of<'a>(s: &'a Settings, host: &str, provider: &str) -> Option<&'a ToolUpdate> {
    s.tool_updates.get(host)?.get(provider)
}

/// The version page lists every tool; a provider sheet shows its own.
fn shown(s: &Settings, host: &str, provider: &str) -> bool {
    (s.section.as_deref() == Some("host/version") && s.host.as_deref() == Some(host))
        || s.sheets.iter().any(|sheet| {
            matches!(&sheet.kind, SheetKind::Provider(p) if p.host == host && p.provider == provider)
        })
}

/// Reads every updatable tool of the host shown on the version page.
pub fn ensure(s: &mut Settings, env: &mut Env, host: &HostView) {
    if !host.connected() || !host.feature("providerUpdates") {
        return;
    }
    let providers: Vec<String> = super::daemon::data(s, &host.server_id)
        .map(|d| {
            d.providers
                .iter()
                .filter(|entry| entry["updateSupported"] == true)
                .map(|entry| str_of(entry, "provider").to_string())
                .collect()
        })
        .unwrap_or_default();
    for provider in providers {
        ensure_one(s, env, &host.server_id, &provider);
    }
}

/// Reads one tool's state once per connection, and picks a running job up again after its
/// page was away.
pub fn ensure_one(s: &mut Settings, env: &mut Env, host: &str, provider: &str) {
    let wanted = match state_of(s, host, provider) {
        None => true,
        Some(state) if state.pending.is_some() || state.polling => false,
        Some(state) => (state.update.is_null() && state.error.is_none()) || running(&state.update),
    };
    if wanted {
        send(s, env, host, provider, Op::Status);
    }
}

fn send(s: &mut Settings, env: &mut Env, host: &str, provider: &str, op: Op) {
    let state = slot(s, host, provider);
    if state.pending.is_some() {
        return;
    }
    state.pending = Some(op);
    let (host_id, provider_id) = (host.to_string(), provider.to_string());
    s.request(
        env,
        host,
        "provider_update_request",
        json!({"provider": provider, "operation": op.wire()}),
        "provider_update_response",
        move |s, env, result| answered(s, env, &host_id, &provider_id, op, result),
    );
}

fn answered(
    s: &mut Settings,
    env: &mut Env,
    host: &str,
    provider: &str,
    op: Op,
    result: Result<Value, ReqError>,
) {
    let state = slot(s, host, provider);
    state.pending = None;
    match result {
        Ok(response) => {
            state.update = response["update"].clone();
            state.error = None;
        }
        // A refused action leaves the last state on screen next to the reason.
        Err(error) => state.error = Some(refusal(&error)),
    }
    if running(&state.update) {
        poll(s, env, host, provider);
    } else if op == Op::Status
        && state.error.is_none()
        && !state.auto_checked
        && stale(&state.update, chrono::Utc::now())
    {
        state.auto_checked = true;
        send(s, env, host, provider, Op::Check);
    }
}

fn poll(s: &mut Settings, env: &mut Env, host: &str, provider: &str) {
    let state = slot(s, host, provider);
    if state.polling {
        return;
    }
    state.polling = true;
    let (host_id, provider_id) = (host.to_string(), provider.to_string());
    s.after(env, POLL_SECONDS, move |s, env| {
        slot(s, &host_id, &provider_id).polling = false;
        // Away from its page a job is left alone; `ensure_one` picks it up on return.
        if shown(s, &host_id, &provider_id)
            && env.host(&host_id).is_some_and(|host| host.connected())
        {
            send(s, env, &host_id, &provider_id, Op::Status);
        }
    });
}

/// Refusals with a stable code get the app's wording; the rest are shown as sent.
fn refusal(error: &ReqError) -> String {
    match error.code.as_str() {
        "permission_denied" => ut("noPermission"),
        "unsupported" => ut("unsupported"),
        "busy" => ut("busy"),
        _ => error.text(),
    }
}

/// What the row says about a tool, apart from a failure.
fn summary(update: &Value, loaded: bool) -> String {
    let installed = str_of(update, "installedVersion");
    let latest = str_of(update, "latestVersion");
    let detail = str_of(update, "detail").trim();
    let versioned = |known: &str, unknown: &str| {
        if installed.is_empty() {
            ut(unknown)
        } else {
            uta(known, &[("version", installed)])
        }
    };
    match str_of(update, "state") {
        "checking" => ut("checking"),
        "updating" if detail.is_empty() => ut("updating"),
        "updating" => detail.to_string(),
        "current" => versioned("current", "currentUnknown"),
        "available" if installed.is_empty() => uta("availableUnknown", &[("latest", latest)]),
        "available" => uta("available", &[("installed", installed), ("latest", latest)]),
        "updated" => {
            let text = versioned("updated", "updatedUnknown");
            match update["activeSessions"].as_u64().unwrap_or(0) {
                0 => text,
                count => format!(
                    "{text} {}",
                    uta("sessionsKeepOld", &[("count", &count.to_string())])
                ),
            }
        }
        "external" => {
            let text = if detail.is_empty() {
                ut("external")
            } else {
                detail.to_string()
            };
            if installed.is_empty() {
                text
            } else {
                format!("{} · {text}", uta("installed", &[("version", installed)]))
            }
        }
        "failed" | "unknown" => versioned("installed", "notChecked"),
        _ if loaded => String::new(),
        _ => t("common.loading"),
    }
}

/// The version page's list of the tools this daemon can update; nothing when there are none.
pub fn draw_section(ui: &mut Ui, s: &Settings, _v: &View, host: &HostView) {
    if !host.connected() || !host.feature("providerUpdates") {
        return;
    }
    let Some(data) = super::daemon::data(s, &host.server_id) else {
        return;
    };
    let entries: Vec<&Value> = data
        .providers
        .iter()
        .filter(|entry| entry["updateSupported"] == true)
        .collect();
    if entries.is_empty() {
        return;
    }
    let id = host.server_id.clone();
    let providers: Vec<String> = entries
        .iter()
        .map(|entry| str_of(entry, "provider").to_string())
        .collect();
    let busy = providers.iter().any(|provider| {
        state_of(s, &id, provider)
            .is_none_or(|state| state.pending.is_some() || running(&state.update))
    });
    let check_all = (!busy && host.can_manage()).then(|| {
        let id = id.clone();
        handler(move |s, env| {
            for provider in &providers {
                send(s, env, &id, provider, Op::Check);
            }
        })
    });
    ui.section_title(
        &ut("title"),
        Some((format!("toolUpdate.{id}.about"), ut("about"))),
        Some(
            icon_button(
                format!("toolUpdate.{id}.checkAll"),
                Icon::RotateCw,
                check_all,
            )
            .tipped(ut("checkAll")),
        ),
    );
    ui.card_begin();
    for entry in entries {
        let name = str_or(entry, "label", str_of(entry, "provider")).to_string();
        draw_row(ui, s, host, entry, name, &format!("toolUpdate.{id}"));
    }
    ui.card_end();
    ui.gap(24.0);
}

/// One tool: what is installed, what the last check found, and the next step.
pub fn draw_row(
    ui: &mut Ui,
    s: &Settings,
    host: &HostView,
    entry: &Value,
    title: String,
    key: &str,
) {
    let provider = str_of(entry, "provider");
    let name = str_or(entry, "label", provider).to_string();
    let key = format!("{key}.{provider}");
    let state = state_of(s, &host.server_id, provider);
    let update = state.map_or(&Value::Null, |state| &state.update);
    let pending = state.and_then(|state| state.pending);
    let refused = state.and_then(|state| state.error.clone());
    let phase = str_of(update, "state");
    let manage = host.can_manage();
    let act = |op: Op| {
        let (host_id, provider_id) = (host.server_id.clone(), provider.to_string());
        handler(move |s, env| send(s, env, &host_id, &provider_id, op))
    };
    let busy = pending.is_some() || running(update);

    let failure = refused.or_else(|| {
        (phase == "failed").then(|| {
            let detail = str_of(update, "detail").trim();
            if detail.is_empty() {
                ut("failed")
            } else {
                detail.to_string()
            }
        })
    });
    let mut controls = Vec::new();
    let log: Vec<&str> = arr(update, "log")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if phase == "failed" && !log.is_empty() {
        let (title, text) = (uta("logTitle", &[("name", &name)]), log.join("\n"));
        let show = handler(move |s, _| {
            s.open_sheet(
                SheetKind::Report {
                    title: title.clone(),
                    text: text.clone(),
                },
                760.0,
            );
        });
        controls.push(
            button(format!("{key}.log"), ut("showLog"), Some(show))
                .variant(Variant::Ghost)
                .size(BSize::Sm)
                .ctl(),
        );
    }
    match phase {
        "available" | "updating" => {
            let sessions = update["activeSessions"].as_u64().unwrap_or(0);
            let start = (!busy && manage).then(|| {
                let (host_id, provider_id) = (host.server_id.clone(), provider.to_string());
                let name = name.clone();
                handler(move |s, env| {
                    if sessions == 0 {
                        send(s, env, &host_id, &provider_id, Op::Start);
                        return;
                    }
                    // Sessions that are running keep the program they started with.
                    let (host_id, provider_id) = (host_id.clone(), provider_id.clone());
                    let go = handler(move |s, env| send(s, env, &host_id, &provider_id, Op::Start));
                    s.confirm(
                        uta("confirmTitle", &[("name", &name)]),
                        uta(
                            "confirmSessions",
                            &[("name", &name), ("count", &sessions.to_string())],
                        ),
                        ut("update"),
                        false,
                        go,
                    );
                })
            });
            if phase == "available" {
                controls.push(
                    icon_button(
                        format!("{key}.recheck"),
                        Icon::RotateCw,
                        (!busy && manage).then(|| act(Op::Check)),
                    )
                    .tipped(ut("recheck")),
                );
            }
            controls.push(
                button(format!("{key}.update"), ut("update"), start)
                    .variant(Variant::Primary)
                    .loading(phase == "updating" || pending == Some(Op::Start))
                    .ctl(),
            );
        }
        _ => {
            let label = ut(if matches!(phase, "" | "unknown") {
                "check"
            } else {
                "recheck"
            });
            let loading =
                phase == "checking" || state.is_none() || matches!(pending, Some(Op::Check));
            controls.push(
                button(
                    format!("{key}.check"),
                    label,
                    (!busy && manage && state.is_some()).then(|| act(Op::Check)),
                )
                .variant(Variant::Outline)
                .loading(loading)
                .ctl(),
            );
        }
    }
    let hint = summary(update, state.is_some_and(|state| state.pending.is_none()));
    let mut line = row(title).error(failure).control(Ctl::Row(controls, 8.0));
    if !hint.is_empty() {
        line = line.hint(hint);
    }
    ui.row(line);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_is_checked_again_only_when_it_is_old_or_missing() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-05-01T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let at = |state: &str, checked: &str| json!({"state": state, "checkedAt": checked});
        assert!(stale(&json!({"state": "unknown"}), now));
        assert!(stale(&json!({"state": "current", "checkedAt": null}), now));
        assert!(stale(&at("current", "2026-05-01T05:59:00Z"), now));
        assert!(!stale(&at("current", "2026-05-01T06:01:00Z"), now));
        // 11:00 UTC written with an offset.
        assert!(!stale(&at("available", "2026-05-01T20:00:00+09:00"), now));
        // A job that is running is never restarted by opening the page.
        assert!(!stale(&json!({"state": "updating"}), now));
        assert!(!stale(&json!({"state": "checking"}), now));
    }
}
