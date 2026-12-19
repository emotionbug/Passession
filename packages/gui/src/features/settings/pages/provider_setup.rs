//! Interactive setup for the provider in the open Settings sheet. The daemon
//! owns the helper; this view exchanges only typed steps and answers.

use std::time::Duration;

use psess_gui_core::CoreHandle;
use psess_url::Url;
use serde_json::{Value, json};

use super::providers::{provider_entry, refresh_sheet};
use crate::features::settings::host::HostView;
use crate::features::settings::i18n::{t, ta};
use crate::features::settings::rpc::{Env, handler, message};
use crate::features::settings::state::{Settings, SheetKind};
use crate::features::settings::ui::draw::Font;
use crate::features::settings::ui::field::FieldSpec;
use crate::features::settings::ui::kit::{Ctl, Ui, Variant, button};
use crate::features::settings::ui::overlay::SheetHead;

const REQUEST: &str = "provider_setup_request";
const RESPONSE: &str = "provider_setup_response";
const TIMEOUT: Option<Duration> = Some(Duration::from_secs(10));
const POLL_SECONDS: f64 = 0.75;

fn text(key: &str) -> String {
    t(&format!("settings.providers.setup.{key}"))
}

fn permitted(host: &HostView) -> bool {
    host.connected()
        && !host.routed
        && host.can_manage()
        && host.server_info["capabilities"]["provider_setup"] == true
}

pub(super) fn available(host: &HostView, provider: &Value) -> bool {
    permitted(host) && provider["enabled"] == true && provider["setupAvailable"] == true
}

#[derive(Clone)]
struct Target {
    core: CoreHandle,
    host: String,
    provider: String,
    generation: u64,
}

impl Target {
    fn current(&self, host: Option<&HostView>) -> bool {
        host.is_some_and(|h| h.connection_generation == self.generation && permitted(h))
    }

    fn cancel(&self, setup_id: &str) {
        // This id is scoped to the original connection. An expired id never
        // affects a later setup; no response needs to be rendered after dismissal.
        self.core.request_with_timeout(
            &self.host,
            message(
                REQUEST,
                json!({
                    "provider": self.provider, "operation": "cancel", "setupId": setup_id,
                }),
            ),
            RESPONSE,
            TIMEOUT,
        );
    }
}

pub(super) struct ProviderSetup {
    flow: u64,
    target: Target,
    setup_id: Option<String>,
    phase: Phase,
    qr: Option<Vec<Vec<bool>>>,
}

impl Drop for ProviderSetup {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl ProviderSetup {
    fn cancel(&mut self) {
        if let Some(id) = self.setup_id.take() {
            self.target.cancel(&id);
        }
    }

    fn fail(&mut self, error: String) {
        self.cancel();
        self.phase = Phase::Failed(error);
        self.qr = None;
    }

    pub(super) fn invalidate(&mut self, available: bool, host: Option<&HostView>) -> bool {
        if self.phase.terminal() || (available && self.target.current(host)) {
            return false;
        }
        self.fail(text("unavailable"));
        true
    }

    fn apply_step(&mut self, step: Option<Step>) -> bool {
        let Some(step) = step else { return false };
        if matches!(step.kind, Kind::Done { .. } | Kind::Error { .. }) {
            self.setup_id = None;
        }
        if matches!(&self.phase, Phase::Step(current) if *current == step) {
            return false;
        }
        self.qr = match &step.kind {
            Kind::Verify { url, .. } => crate::shell::sheets::qr_code::encode(url.as_str()).ok(),
            _ => None,
        };
        self.phase = Phase::Step(step);
        true
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Waiting,
    Step(Step),
    Failed(String),
}

impl Phase {
    fn poll_delay(&self) -> Option<f64> {
        if self.terminal() {
            return None;
        }
        match self {
            Self::Step(Step {
                kind: Kind::Select(_) | Kind::Input { .. },
                ..
            }) => Some(5.0),
            _ => Some(POLL_SECONDS),
        }
    }

    fn done(&self) -> bool {
        matches!(
            self,
            Self::Step(Step {
                kind: Kind::Done { .. },
                ..
            })
        )
    }

    fn terminal(&self) -> bool {
        self.done()
            || matches!(
                self,
                Self::Failed(_)
                    | Self::Step(Step {
                        kind: Kind::Error { .. },
                        ..
                    })
            )
    }

    fn answer(
        &mut self,
        step_id: &str,
        answer: Answer,
        read_input: impl FnOnce() -> String,
    ) -> Option<String> {
        let Self::Step(step) = self else { return None };
        if step.id != step_id {
            return None;
        }
        let value = match (&step.kind, answer) {
            (Kind::Select(options), Answer::Choice(value))
                if options.iter().any(|option| option.value == value) =>
            {
                value
            }
            (Kind::Input { .. }, Answer::Input) => read_input(),
            _ => return None,
        };
        *self = Self::Waiting;
        Some(value)
    }
}

#[derive(PartialEq, Eq)]
struct Step {
    id: String,
    label: String,
    kind: Kind,
}

#[derive(PartialEq, Eq)]
enum Kind {
    Select(Vec<Choice>),
    Input {
        masked: bool,
    },
    Verify {
        url: Url,
        code: Option<String>,
    },
    Done {
        refresh_needed: bool,
        detail: Option<&'static str>,
    },
    Error {
        detail: Option<&'static str>,
    },
}

#[derive(PartialEq, Eq)]
struct Choice {
    value: String,
    label: String,
}

fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.trim().is_empty())
}

fn verify_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn terminal_detail(reason: &Value, signed_in: bool) -> Option<&'static str> {
    Some(match (signed_in, reason.as_str()?) {
        (false, "invalid_account") => "reason.invalidAccount",
        (false, "invalid_start_url") => "reason.invalidStartUrl",
        (false, "invalid_region") => "reason.invalidRegion",
        (false, "access_denied") => "reason.accessDenied",
        (false, "expired") => "reason.expired",
        (false, "tls_error") => "reason.tlsError",
        (false, "network_error") => "reason.networkError",
        (false, "request_timeout") => "reason.requestTimeout",
        (false, "oidc_registration") => "reason.oidcRegistration",
        (false, "oidc_device") => "reason.oidcDevice",
        (false, "oidc_token") => "reason.oidcToken",
        (true, "no_profiles") => "reason.noProfiles",
        (true, "no_models") => "reason.noModels",
        (true, "refresh_failed") => "reason.refreshFailed",
        _ => return None,
    })
}

/// A null step is a successful, nonterminal response; missing or malformed is not.
fn decode_step(value: &Value) -> Option<Option<Step>> {
    if value.is_null() {
        return Some(None);
    }
    let id = nonempty(&value["id"])?.to_owned();
    let label = nonempty(&value["label"])?;
    let kind = match value["kind"].as_str()? {
        "select" => {
            let options = value["options"].as_array()?;
            if options.is_empty() {
                return None;
            }
            Kind::Select(
                options
                    .iter()
                    .map(|option| {
                        Some(Choice {
                            value: option["value"].as_str()?.to_owned(),
                            label: nonempty(&option["label"])?.to_owned(),
                        })
                    })
                    .collect::<Option<_>>()?,
            )
        }
        "input" => Kind::Input {
            masked: value["masked"].as_bool() != Some(false),
        },
        "verify" => Kind::Verify {
            url: verify_url(nonempty(&value["url"])?)?,
            code: nonempty(&value["code"]).map(str::to_owned),
        },
        "done" => Kind::Done {
            refresh_needed: value["refreshNeeded"] == true,
            detail: terminal_detail(&value["reason"], true),
        },
        "error" => Kind::Error {
            detail: terminal_detail(&value["reason"], false),
        },
        _ => return None,
    };
    // A terminal message only uses locally rendered text, never the helper label.
    let label = if matches!(kind, Kind::Done { .. } | Kind::Error { .. }) {
        String::new()
    } else {
        label.to_owned()
    };
    Some(Some(Step { id, label, kind }))
}

fn get_setup(s: &mut Settings, sheet: u64, flow: u64) -> Option<&mut ProviderSetup> {
    let Some(SheetKind::Provider(provider)) = s.sheet_mut(sheet) else {
        return None;
    };
    provider.setup.as_deref_mut().filter(|p| p.flow == flow)
}

pub(super) fn start(s: &mut Settings, env: &mut Env, sheet: u64) {
    if s.sheets.last().map(|s| s.id) != Some(sheet) {
        return;
    }
    let Some(SheetKind::Provider(p)) = s.sheet_mut(sheet) else {
        return;
    };
    if p.setup.is_some() {
        return;
    }
    let Some(host) = env.host(&p.host) else {
        return;
    };
    let provider = p.provider.clone();
    if !available(&host, provider_entry(s, &host.server_id, &provider)) {
        return;
    }
    let target = Target {
        core: env.ctx.core.clone(),
        host: host.server_id,
        provider,
        generation: host.connection_generation,
    };
    let flow = s.next_id();
    let Some(SheetKind::Provider(p)) = s.sheet_mut(sheet) else {
        return;
    };
    p.setup = Some(Box::new(ProviderSetup {
        flow,
        target: target.clone(),
        setup_id: None,
        phase: Phase::Waiting,
        qr: None,
    }));
    reset_step_view(s, env, sheet);
    request(s, env, sheet, flow, target, json!({"operation": "start"}));
}

fn request(
    s: &mut Settings,
    env: &mut Env,
    sheet: u64,
    flow: u64,
    target: Target,
    mut fields: Value,
) {
    let start = fields["operation"] == "start";
    fields["provider"] = target.provider.clone().into();
    let host = target.host.clone();
    // Read only the declared safe error string. The generic checked request
    // adapter can stringify a malformed payload as an error, including step data.
    s.request_streamed(
        env,
        &host,
        message(REQUEST, fields),
        RESPONSE,
        TIMEOUT,
        move |s, env, result| {
            let Some(p) = get_setup(s, sheet, flow).filter(|p| !p.phase.terminal()) else {
                // The sheet was dismissed before start yielded a cancelable id.
                if start
                    && let Ok(reply) = result
                    && reply["error"].is_null()
                    && let Some(id) = nonempty(&reply["setupId"])
                    && !matches!(reply["step"]["kind"].as_str(), Some("done" | "error"))
                {
                    target.cancel(id);
                }
                return;
            };
            let reply = match result {
                Ok(reply) => reply,
                Err(_) => return p.fail(text("requestFailed")),
            };
            if !reply["error"].is_null() {
                return p.fail(
                    nonempty(&reply["error"]).map_or_else(|| text("requestFailed"), str::to_owned),
                );
            }
            let Some(id) = nonempty(&reply["setupId"]) else {
                return p.fail(text("requestFailed"));
            };
            if start {
                p.setup_id = Some(id.to_owned());
            } else if p.setup_id.as_deref() != Some(id) {
                return p.fail(text("requestFailed"));
            }
            if !target.current(env.host(&target.host).as_ref()) {
                return p.fail(text("unavailable"));
            }
            let Some(step) = reply.get("step").and_then(decode_step) else {
                return p.fail(text("requestFailed"));
            };
            let changed = p.apply_step(step);
            let delay = p.phase.poll_delay();
            if changed {
                reset_step_view(s, env, sheet);
            }
            if let Some(delay) = delay {
                s.after(env, delay, move |s, env| poll(s, env, sheet, flow));
            }
        },
    );
}

fn poll(s: &mut Settings, env: &mut Env, sheet: u64, flow: u64) {
    let Some(p) = get_setup(s, sheet, flow) else {
        return;
    };
    let Some(setup_id) = p.setup_id.as_deref().filter(|_| !p.phase.terminal()) else {
        return;
    };
    if !p.target.current(env.host(&p.target.host).as_ref()) {
        return p.fail(text("unavailable"));
    }
    let fields = json!({"operation": "poll", "setupId": setup_id});
    let target = p.target.clone();
    request(s, env, sheet, flow, target, fields);
}

enum Answer {
    Choice(String),
    Input,
}

fn answer(s: &mut Settings, env: &mut Env, sheet: u64, flow: u64, step_id: &str, answer: Answer) {
    if s.sheets.last().map(|s| s.id) != Some(sheet) {
        return;
    }
    let next_flow = s.next_id();
    let Some(p) = get_setup(s, sheet, flow) else {
        return;
    };
    let Some(setup_id) = p.setup_id.as_deref() else {
        return;
    };
    if !p.target.current(env.host(&p.target.host).as_ref()) {
        return p.fail(text("unavailable"));
    }
    let Some(value) = p
        .phase
        .answer(step_id, answer, || env.fields.text(&input_id(sheet)))
    else {
        return;
    };
    let fields =
        json!({"operation": "answer", "setupId": setup_id, "stepId": step_id, "value": value});
    let target = p.target.clone();
    // A poll may already be in flight. Its old epoch must not restore the
    // step just answered or start another timer chain.
    p.flow = next_flow;
    reset_step_view(s, env, sheet);
    request(s, env, sheet, next_flow, target, fields);
}

fn open_verification(s: &mut Settings, env: &mut Env, sheet: u64, flow: u64, step_id: &str) {
    if s.sheets.last().map(|s| s.id) != Some(sheet) {
        return;
    }
    let Some(p) = get_setup(s, sheet, flow) else {
        return;
    };
    if !p.target.current(env.host(&p.target.host).as_ref()) {
        return p.fail(text("unavailable"));
    }
    if let Phase::Step(Step {
        id,
        kind: Kind::Verify { url, .. },
        ..
    }) = &p.phase
        && id == step_id
    {
        env.open_url(url.as_str());
    }
}

fn input_id(sheet: u64) -> String {
    format!("sheet.{sheet}.setup.input")
}

fn reset_step_view(s: &mut Settings, env: &mut Env, sheet: u64) {
    env.fields
        .forget_prefix(env.cx, &format!("sheet.{sheet}.setup."));
    if let Some(sheet) = s.sheets.iter_mut().find(|s| s.id == sheet) {
        sheet.scroll = 0.0;
    }
}

fn leave(s: &mut Settings, env: &mut Env, sheet: u64, flow: u64, refresh: bool) {
    if s.sheets.last().map(|s| s.id) != Some(sheet) {
        return;
    }
    let Some(SheetKind::Provider(p)) = s.sheet_mut(sheet) else {
        return;
    };
    let Some(setup) = p.setup.as_ref().filter(|p| p.flow == flow) else {
        return;
    };
    if refresh
        && (!setup.phase.done()
            || p.refreshing
            || !setup.target.current(env.host(&p.host).as_ref()))
    {
        return;
    }
    p.setup = None;
    reset_step_view(s, env, sheet);
    if refresh {
        refresh_sheet(s, env, sheet);
    }
}

pub(super) fn head(
    sheet: u64,
    p: &ProviderSetup,
    host: Option<&HostView>,
    can_refresh: bool,
) -> SheetHead {
    let mut head = SheetHead::new(text("title"));
    head.stack_compact = true;
    let flow = p.flow;
    head.actions.push(
        button(
            format!("sheet.{sheet}.setup.leave"),
            t(if p.phase.terminal() {
                "common.actions.close"
            } else {
                "common.actions.cancel"
            }),
            Some(handler(move |s, env| leave(s, env, sheet, flow, false))),
        )
        .variant(Variant::Secondary)
        .ctl(),
    );
    if p.phase.done() {
        head.actions.push(
            button(
                format!("sheet.{sheet}.setup.refresh"),
                text("refreshModels"),
                (can_refresh && p.target.current(host))
                    .then(|| handler(move |s, env| leave(s, env, sheet, flow, true))),
            )
            .variant(Variant::Primary)
            .ctl(),
        );
    }
    head
}

pub(super) fn body(
    ui: &mut Ui,
    sheet: u64,
    p: &ProviderSetup,
    host: Option<&HostView>,
    provider_label: &str,
) {
    let host_label = host.map_or(p.target.host.as_str(), |h| h.label.as_str());
    ui.para(
        &ta(
            "settings.providers.setup.target",
            &[("provider", provider_label), ("host", host_label)],
        ),
        14.0,
        ui.pal.muted,
    );
    ui.gap(16.0);
    if !p.phase.terminal() && !p.target.current(host) {
        ui.para(&text("unavailable"), 14.0, ui.pal.danger);
        return;
    }
    let step = match &p.phase {
        Phase::Waiting => {
            ui.place(Ctl::Spinner(16.0));
            ui.gap(8.0);
            ui.para(&text("waiting"), 14.0, ui.pal.muted);
            return;
        }
        Phase::Failed(error) => {
            ui.para(error, 14.0, ui.pal.danger);
            return;
        }
        Phase::Step(step) => step,
    };
    let flow = p.flow;
    match step.kind {
        Kind::Error { .. } => ui.para(&text("failed"), 14.0, ui.pal.danger),
        Kind::Done { .. } => ui.para(&text("completeTitle"), 14.0, ui.pal.foreground),
        _ => ui.para(&step.label, 14.0, ui.pal.foreground),
    }
    ui.gap(12.0);
    match &step.kind {
        Kind::Select(choices) => {
            for (index, option) in choices.iter().enumerate() {
                let step_id = step.id.clone();
                let value = option.value.clone();
                ui.place(
                    button(
                        format!("sheet.{sheet}.setup.choice.{index}"),
                        option.label.clone(),
                        Some(handler(move |s, env| {
                            answer(s, env, sheet, flow, &step_id, Answer::Choice(value.clone()))
                        })),
                    )
                    .variant(Variant::Secondary)
                    .ctl(),
                );
                ui.gap(8.0);
            }
        }
        Kind::Input { masked } => {
            let step_id = step.id.clone();
            let submit =
                handler(move |s, env| answer(s, env, sheet, flow, &step_id, Answer::Input));
            ui.place(Ctl::Field {
                spec: FieldSpec::new(input_id(sheet), "")
                    .password(*masked)
                    .on_submit(submit.clone()),
                w: ui.w,
                h: 40.0,
            });
            ui.gap(12.0);
            ui.place(
                button(
                    format!("sheet.{sheet}.setup.continue"),
                    text("continue"),
                    Some(submit),
                )
                .variant(Variant::Primary)
                .ctl(),
            );
        }
        Kind::Verify { url, code } => {
            ui.para(
                &ta(
                    "settings.providers.setup.verifySite",
                    &[("site", url.host_str().unwrap_or_default())],
                ),
                14.0,
                ui.pal.muted,
            );
            if let Some(code) = code {
                ui.gap(8.0);
                ui.para(&text("code"), 14.0, ui.pal.muted);
                let h = ui.measure(Font::Code, 16.0, code, Some(ui.w)).y;
                ui.place(Ctl::Field {
                    spec: FieldSpec::selectable(
                        format!("sheet.{sheet}.setup.code"),
                        code,
                        Font::Code,
                        16.0,
                        ui.pal.foreground,
                    ),
                    w: ui.w,
                    h,
                });
                ui.gap(8.0);
            }
            let step_id = step.id.clone();
            ui.gap(8.0);
            ui.place(
                button(
                    format!("sheet.{sheet}.setup.verify"),
                    text("openVerification"),
                    Some(handler(move |s, env| {
                        open_verification(s, env, sheet, flow, &step_id)
                    })),
                )
                .variant(Variant::Primary)
                .ctl(),
            );
            ui.gap(12.0);
            let shown = p.qr.as_ref().is_some_and(|qr| ui.draw_qr(qr, url.as_str()));
            ui.gap(8.0);
            ui.para(
                &text(if shown { "scanQr" } else { "qrUnavailable" }),
                13.0,
                ui.pal.muted,
            );
            ui.gap(8.0);
            ui.para(&text("waitingForVerification"), 12.0, ui.pal.muted);
        }
        Kind::Done {
            refresh_needed,
            detail,
        } => ui.para(
            &text(detail.unwrap_or(if *refresh_needed {
                "refreshNeeded"
            } else {
                "complete"
            })),
            14.0,
            ui.pal.muted,
        ),
        Kind::Error { detail } => {
            if let Some(detail) = detail {
                ui.para(&text(detail), 14.0, ui.pal.muted);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phase(step: Value) -> Phase {
        Phase::Step(decode_step(&step).unwrap().unwrap())
    }

    #[test]
    fn provider_setup_visibility_requires_an_enabled_opted_in_provider_and_owner_connection() {
        use crate::features::settings::host;
        use psess_gui_core::CoreState;

        let admission =
            json!({"permissions":["daemon.manage"], "capabilities":{"provider_setup":true}});
        let mut connection = json!({
            "serverId": "workstation",
            "status": "connected",
            "connectionGeneration": 3,
            "serverInfo": admission,
        });
        let provider = json!({"enabled": true, "setupAvailable": true, "models": []});
        let view = |connection: &Value| {
            host::hosts(&CoreState::new(json!({"hosts": [connection]}))).remove(0)
        };
        assert!(available(&view(&connection), &provider));
        assert!(!available(&view(&connection), &json!({"enabled":true})));
        assert!(!available(
            &view(&connection),
            &json!({"enabled":false, "setupAvailable":true})
        ));
        connection["originServerId"] = "remote-host".into();
        assert!(!available(&view(&connection), &provider));
        connection["originServerId"] = Value::Null;
        connection["serverInfo"]["capabilities"] = json!({});
        assert!(!available(&view(&connection), &provider));
        connection["serverInfo"]["capabilities"]["provider_setup"] = true.into();
        connection["serverInfo"]["permissions"] = json!(["daemon.read"]);
        assert!(!available(&view(&connection), &provider));
        connection["serverInfo"]["permissions"] = json!(["daemon.manage"]);
        connection["status"] = "disconnected".into();
        assert!(!available(&view(&connection), &provider));
    }

    #[test]
    fn provider_setup_only_current_answerable_step_accepts_a_value() {
        let mut select = phase(
            json!({"id":"choice","kind":"select","label":"Choose", "options":[{"label":"A","value":"a"}]}),
        );
        assert_eq!(select.poll_delay(), Some(5.0));
        assert_eq!(
            select.answer("other", Answer::Choice("a".into()), || unreachable!()),
            None
        );
        assert_eq!(
            select.answer(
                "choice",
                Answer::Choice("unknown".into()),
                || unreachable!()
            ),
            None
        );
        assert_eq!(
            select
                .answer("choice", Answer::Choice("a".into()), || unreachable!())
                .as_deref(),
            Some("a")
        );
        assert_eq!(select.poll_delay(), Some(POLL_SECONDS));
        assert_eq!(
            select.answer("choice", Answer::Input, || unreachable!()),
            None
        );

        let mut input = phase(json!({"id":"input","kind":"input","label":"Enter"}));
        assert_eq!(
            input
                .answer("input", Answer::Input, || " ab ".into())
                .as_deref(),
            Some(" ab ")
        );
        assert_eq!(input.poll_delay(), Some(POLL_SECONDS));
    }

    #[test]
    fn provider_setup_verify_only_polls_and_accepts_https_without_credentials() {
        let mut verify = phase(
            json!({"id":"device","kind":"verify","label":"Verify","url":"https://example.com/device", "code":"ABCD"}),
        );
        assert_eq!(verify.poll_delay(), Some(POLL_SECONDS));
        assert_eq!(
            verify.answer("device", Answer::Input, || unreachable!()),
            None
        );
        for url in [
            "http://example.com",
            "javascript:alert(1)",
            "https://user:pass@example.com",
            "//example.com",
        ] {
            assert!(
                decode_step(&json!({"id":"device","kind":"verify","label":"Verify","url":url}))
                    .is_none()
            );
        }
    }

    #[test]
    fn provider_setup_done_and_error_are_terminal_and_partial_success_stays_done() {
        let done =
            phase(json!({"id":"ready","kind":"done","label":"Signed in","refreshNeeded":true}));
        assert!(done.done() && done.terminal() && done.poll_delay().is_none());
        assert!(matches!(
            done,
            Phase::Step(Step {
                kind: Kind::Done {
                    refresh_needed: true,
                    detail: None,
                },
                ..
            })
        ));
        let error = phase(json!({"id":"error","kind":"error","label":"Setup unsuccessful"}));
        assert!(error.terminal() && !error.done() && error.poll_delay().is_none());
        assert!(matches!(decode_step(&Value::Null), Some(None)));
        assert!(
            decode_step(&json!({"id":"bad","kind":"select","label":"Choose","options":[]}))
                .is_none()
        );
    }

    #[test]
    fn provider_setup_only_explicit_false_unmasks_an_input() {
        let mut input = json!({"id":"input","kind":"input","label":"Enter"});
        let masked = |input: &Value| {
            matches!(
                decode_step(input),
                Some(Some(Step {
                    kind: Kind::Input { masked: true },
                    ..
                }))
            )
        };
        assert!(masked(&input));
        for value in [
            Value::Null,
            json!(true),
            json!("false"),
            json!(0),
            json!({}),
        ] {
            input["masked"] = value;
            assert!(masked(&input));
        }
        input["masked"] = json!(false);
        assert!(matches!(
            decode_step(&input),
            Some(Some(Step {
                kind: Kind::Input { masked: false },
                ..
            }))
        ));
    }

    #[test]
    fn provider_setup_terminal_details_are_allowlisted_and_use_the_outcome() {
        for (reason, key) in [
            ("no_profiles", "reason.noProfiles"),
            ("no_models", "reason.noModels"),
            ("refresh_failed", "reason.refreshFailed"),
        ] {
            let Phase::Step(step) = phase(json!({
                "id":"done","kind":"done","label":"helper label","reason":reason,"refreshNeeded":true,
            })) else {
                unreachable!()
            };
            assert!(step.label.is_empty());
            assert!(
                matches!(step.kind, Kind::Done { refresh_needed: true, detail: Some(detail) } if detail == key)
            );
            assert_eq!(terminal_detail(&json!(reason), false), None);
        }
        let mut error =
            json!({"id":"error","kind":"error","label":"helper label","reason":"tls_error"});
        let Phase::Step(step) = phase(error.clone()) else {
            unreachable!()
        };
        assert!(step.label.is_empty());
        assert!(matches!(
            step.kind,
            Kind::Error {
                detail: Some("reason.tlsError")
            }
        ));
        for reason in [
            Value::Null,
            json!("secret text"),
            json!({"code":"tls_error"}),
        ] {
            error["reason"] = reason;
            assert!(matches!(
                phase(error.clone()),
                Phase::Step(Step {
                    kind: Kind::Error { detail: None },
                    ..
                })
            ));
        }
    }
}
