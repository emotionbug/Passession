//! Host-scoped OMP saved resets. Quota reports and agent sessions are not prerequisites.

use std::rc::Rc;

use serde_json::{Value, json};

use crate::features::settings::host::HostView;
use crate::features::settings::i18n::{t, ta, with_detail};
use crate::features::settings::model::forms::{FormSave, FormSheet, SettingField};
use crate::features::settings::pages::View;
use crate::features::settings::rpc::{Env, ReqError, handler};
use crate::features::settings::state::{Settings, SheetKind};
use crate::features::settings::ui::draw::Icon;
use crate::features::settings::ui::kit::{Ctl, Ui, Variant, button, row, small, switch};
use crate::features::settings::ui::overlay::{Menu, SheetHead, item};

fn text(key: &str) -> String {
    t(&format!("providerUsage.ompResets.{key}"))
}

#[derive(Clone, Copy)]
enum Field {
    FiveHours,
    Weekly,
    Fable,
    Minimum,
    Reserve,
    Expiry,
    Horizon,
}

const FIELDS: &[(&str, Field)] = &[
    ("codexResets.autoRedeem5h", Field::FiveHours),
    ("codexResets.autoRedeemWeekly", Field::Weekly),
    ("codexResets.minBlockedMinutes", Field::Minimum),
    ("codexResets.keepCredits", Field::Reserve),
    ("codexResets.expirySalvage", Field::Expiry),
    ("codexResets.salvageHorizonHours", Field::Horizon),
    ("claudeResets.autoRedeem5h", Field::FiveHours),
    ("claudeResets.autoRedeemWeekly", Field::Weekly),
    ("claudeResets.autoRedeemFable", Field::Fable),
    ("claudeResets.minBlockedMinutes", Field::Minimum),
    ("claudeResets.keepCredits", Field::Reserve),
    ("claudeResets.salvageHorizonHours", Field::Horizon),
];

impl Field {
    fn label(self) -> String {
        text(match self {
            Self::FiveHours => "fiveHours",
            Self::Weekly => "weekly",
            Self::Fable => "fable",
            Self::Minimum => "minimum",
            Self::Reserve => "reserve",
            Self::Expiry => "expiry",
            Self::Horizon => "horizon",
        })
    }

    fn hint(self, codex: bool) -> Option<String> {
        Some(text(match self {
            Self::FiveHours => return None,
            Self::Weekly if codex => "codexWeekly",
            Self::Weekly => "claudeWeekly",
            Self::Fable => "fableHint",
            Self::Minimum => "minimumHint",
            Self::Reserve if codex => "codexReserve",
            Self::Reserve => "claudeReserve",
            Self::Expiry => "expiryHint",
            Self::Horizon if codex => "codexHorizon",
            Self::Horizon => "claudeHorizon",
        }))
    }

    fn number(self, input: &str) -> Result<Value, ReqError> {
        let input = input.trim();
        if matches!(self, Self::Reserve) {
            return input
                .parse::<u32>()
                .ok()
                .filter(|n| *n <= i32::MAX as u32)
                .map(Value::from)
                .ok_or_else(|| ReqError::msg(text("integerError")));
        }
        input
            .parse::<f64>()
            .ok()
            .filter(|n| (0.0..=f64::from(i32::MAX)).contains(n))
            .map(Value::from)
            .ok_or_else(|| ReqError::msg(text("numberError")))
    }
}

struct Setting {
    key: &'static str,
    field: Field,
    value: Value,
    notice: Option<Notice>,
}

enum Notice {
    Failed(String),
    Reload(&'static str),
}

impl Setting {
    fn service(&self) -> &'static str {
        if self.key.starts_with("codexResets.") {
            "Codex"
        } else {
            "Claude"
        }
    }
}

struct Provider {
    id: String,
    error: Option<String>,
    settings: Vec<Setting>,
}

impl Provider {
    fn decode(mut row: Value) -> Option<Self> {
        let id = row["providerId"].as_str()?.to_owned();
        let error = row["error"].as_str().map(String::from);
        let values = row.get_mut("settings")?.as_object_mut()?;
        let settings = FIELDS
            .iter()
            .filter_map(|&(key, field)| {
                Some(Setting {
                    key,
                    field,
                    value: values.remove(key)?,
                    notice: None,
                })
            })
            .collect();
        Some(Self {
            id,
            error,
            settings,
        })
    }
}

enum Load {
    Loading,
    Failed(String),
    Ready(Vec<Provider>),
}

#[derive(Debug, PartialEq, Eq)]
enum Saved {
    Effective,
    Overridden,
}

// A reload opens a fresh sheet. Provider and field order never change within one sheet.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    sheet: u64,
    provider: usize,
    setting: usize,
}

pub struct ResetSheet {
    host: String,
    generation: u64,
    load: Load,
    pending: Option<Target>,
}

fn available(host: &HostView) -> bool {
    host.connected() && host.can_manage() && host.feature("ompResetSettings")
}

fn selected(s: &Settings, env: &Env) -> Option<HostView> {
    if s.section.as_deref() != Some("host/usage") {
        return None;
    }
    s.host
        .as_deref()
        .and_then(|id| env.host(id))
        .or_else(|| env.hosts().into_iter().next())
        .filter(available)
}

impl ResetSheet {
    fn current(&self, host: &HostView) -> bool {
        self.host == host.server_id
            && self.generation == host.connection_generation
            && available(host)
    }

    pub fn saving(&self) -> bool {
        self.pending.is_some()
    }

    fn begin(&mut self, target: Target, value: &Value) -> Option<Value> {
        let Load::Ready(providers) = &mut self.load else {
            return None;
        };
        let provider = &mut providers[target.provider];
        let setting = &mut provider.settings[target.setting];
        if self.pending.is_some() || matches!(setting.notice, Some(Notice::Reload(_))) {
            return None;
        }
        self.pending = Some(target);
        setting.notice = None;
        Some(json!({
            "type": "usage.omp_resets.set.request",
            "providerId": provider.id, "key": setting.key, "value": value,
        }))
    }

    fn finish(
        &mut self,
        target: Target,
        value: Value,
        result: Result<Value, ReqError>,
    ) -> Result<Saved, ReqError> {
        let Load::Ready(providers) = &mut self.load else {
            unreachable!()
        };
        self.pending = None;
        let provider = &mut providers[target.provider];
        let setting = &mut provider.settings[target.setting];
        let key = setting.key;
        let overridden = match result {
            Ok(reply)
                if reply["providerId"] == provider.id
                    && reply["key"] == key
                    && same(&reply["value"], &value) =>
            {
                reply["overridden"].as_bool()
            }
            Err(error) if !error.is_reconnect() => {
                let message = with_detail(&text("saveFailed"), &error.message);
                setting.notice = Some(Notice::Failed(message.clone()));
                return Err(ReqError::msg(message));
            }
            _ => None,
        };
        let outcome = match overridden {
            Some(false) => {
                setting.value = value;
                Ok(Saved::Effective)
            }
            Some(true) => {
                setting.notice = Some(Notice::Reload("overridden"));
                Ok(Saved::Overridden)
            }
            None => {
                let message = text("unconfirmed");
                setting.notice = Some(Notice::Failed(message.clone()));
                Err(ReqError::msg(message))
            }
        };
        // Custom commands can share a global profile. Don't offer a stale value as a new choice.
        for (index, other) in providers.iter_mut().enumerate() {
            if index != target.provider
                && let Some(row) = other.settings.iter_mut().find(|row| row.key == key)
            {
                row.notice = Some(Notice::Reload("shared"));
            }
        }
        outcome
    }
}

fn same(a: &Value, b: &Value) -> bool {
    a == b || (a.is_number() && a.as_f64() == b.as_f64())
}

fn editor<'a>(s: &'a mut Settings, id: u64, host: &HostView) -> Option<&'a mut ResetSheet> {
    match s.sheet_mut(id)? {
        SheetKind::OmpResets(p) if p.current(host) => Some(p),
        _ => None,
    }
}

pub fn sync(s: &mut Settings, env: &mut Env, v: &View) {
    let Some((index, p)) = s
        .sheets
        .iter()
        .enumerate()
        .find_map(|(i, sh)| match &sh.kind {
            SheetKind::OmpResets(p) => Some((i, p)),
            _ => None,
        })
    else {
        return;
    };
    if s.section.as_deref() == Some("host/usage") && v.active_host(s).is_some_and(|h| p.current(h))
    {
        return;
    }
    if p.saving() {
        env.toast(text("unconfirmed"), true);
    }
    if index + 1 == s.sheets.len() {
        s.menu = None;
    }
    // The numeric form or consent alert above this editor belongs to the old connection too.
    if let Some(child) = s.sheets.get(index + 1)
        && matches!(child.kind, SheetKind::Form(_) | SheetKind::Confirm(_))
    {
        s.close_sheet(env, child.id);
    }
    s.close_sheet(env, s.sheets[index].id);
}

pub fn entry(ui: &mut Ui, host: &HostView) {
    if !available(host) {
        return;
    }
    let id = host.server_id.clone();
    let generation = host.connection_generation;
    let open = handler(move |s, env| {
        if let Some(h) = selected(s, env)
            && h.server_id == id
            && h.connection_generation == generation
            && s.sheets.is_empty()
        {
            load(s, env, &h);
        }
    });
    ui.card_begin();
    ui.row(
        row(text("title"))
            .hint(text("entry"))
            .control(Ctl::Glyph(Icon::ChevronRight, 16.0, ui.pal.muted))
            .tap(format!("usage.{}.ompResets", host.server_id), open),
    );
    ui.card_end();
    ui.gap(12.0);
}

fn load(s: &mut Settings, env: &mut Env, host: &HostView) {
    let p = ResetSheet {
        host: host.server_id.clone(),
        generation: host.connection_generation,
        load: Load::Loading,
        pending: None,
    };
    let id = s.open_sheet(SheetKind::OmpResets(p), 560.0);
    s.request_on_connection(
        env,
        host,
        json!({"type": "usage.omp_resets.get.request"}),
        "usage.omp_resets.get.response",
        move |s, env, result| {
            let Some(host) = selected(s, env) else { return };
            let Some(p) = editor(s, id, &host) else {
                return;
            };
            p.load = match result {
                Ok(mut reply) => reply
                    .get_mut("providers")
                    .and_then(Value::as_array_mut)
                    .and_then(|rows| rows.drain(..).map(Provider::decode).collect())
                    .map_or_else(|| Load::Failed(text("loadFailed")), Load::Ready),
                Err(e) => Load::Failed(with_detail(&text("loadFailed"), &e.message)),
            };
        },
    );
}

pub fn head(id: u64, p: &ResetSheet) -> SheetHead {
    let mut head = SheetHead::new(text("title"));
    head.dismissible = !p.saving();
    let busy = p.saving() || matches!(p.load, Load::Loading);
    let reload = (!busy).then(|| {
        handler(move |s, env| {
            let Some(host) = selected(s, env) else { return };
            if let Some(p) = editor(s, id, &host)
                && !p.saving()
            {
                s.close_sheet(env, id);
                load(s, env, &host);
            }
        })
    });
    let label = if p.saving() {
        t("settingsNative.saving")
    } else {
        t("common.actions.reload")
    };
    head.header_actions.push(
        button(format!("sheet.{id}.reload"), label, reload)
            .variant(Variant::Ghost)
            .loading(busy)
            .ctl(),
    );
    head
}

pub fn body(ui: &mut Ui, id: u64, p: &ResetSheet) {
    let providers = match &p.load {
        Load::Loading => return ui.empty_card(&t("common.loading"), None, false),
        Load::Failed(error) => return ui.para(error, 14.0, ui.pal.danger),
        Load::Ready(rows) if rows.is_empty() => return ui.empty_card(&text("empty"), None, false),
        Load::Ready(rows) => rows,
    };
    ui.para(&text("scope"), 14.0, ui.pal.muted);
    ui.gap(8.0);
    ui.para(&text("choices"), 14.0, ui.pal.muted);
    for (index, provider) in providers.iter().enumerate() {
        ui.gap(20.0);
        let label = ta("providerUsage.ompResets.provider", &[("id", &provider.id)]);
        ui.para(&label, 14.0, ui.pal.foreground);
        if let Some(error) = &provider.error {
            ui.gap(8.0);
            ui.para(
                &with_detail(&text("loadFailed"), error),
                12.0,
                ui.pal.danger,
            );
            continue;
        }
        if provider.settings.is_empty() {
            ui.gap(8.0);
            ui.para(&text("unsupported"), 12.0, ui.pal.muted);
            continue;
        }
        for service in ["Codex", "Claude"] {
            let mut rows = provider
                .settings
                .iter()
                .enumerate()
                .filter(|(_, setting)| setting.service() == service)
                .peekable();
            if rows.peek().is_none() {
                continue;
            }
            ui.gap(12.0);
            ui.section_title(service, None, None);
            ui.card_begin();
            for (i, setting) in rows {
                let target = Target {
                    sheet: id,
                    provider: index,
                    setting: i,
                };
                let mut r =
                    row(setting.field.label()).hint_opt(setting.field.hint(service == "Codex"));
                if let Some(Notice::Reload(key)) = &setting.notice {
                    ui.row(r.error(Some(text(key))));
                    continue;
                }
                if let Some(Notice::Failed(message)) = &setting.notice {
                    r = r.error(Some(message.clone()));
                }
                let control = if p.pending == Some(target) {
                    Ctl::Spinner(16.0)
                } else {
                    control(target, setting, !p.saving())
                };
                ui.row(r.control(control).inline());
            }
            ui.card_end();
        }
    }
}

fn control(target: Target, setting: &Setting, enabled: bool) -> Ctl {
    let key = format!("sheet.{}.{}.{}", target.sheet, target.provider, setting.key);
    match setting.field {
        Field::FiveHours | Field::Weekly | Field::Fable => {
            const MODES: [(&str, &str); 3] = [("unset", "ask"), ("yes", "yes"), ("no", "no")];
            let Some((current, label)) = MODES.into_iter().find(|(v, _)| setting.value == *v)
            else {
                return small(
                    text("loadFailed"),
                    crate::features::settings::ui::theme::palette().danger,
                );
            };
            let act = enabled.then(|| {
                handler(move |s, _| {
                    let Some((provider, setting)) = target.get(s) else {
                        return;
                    };
                    let title = format!(
                        "{provider} · {} · {}",
                        setting.service(),
                        setting.field.label()
                    );
                    let items = MODES
                        .into_iter()
                        .map(|(value, label)| {
                            let pick = handler(move |s, env| change(s, env, target, value.into()));
                            item(text(label), pick).selected(current == value)
                        })
                        .collect();
                    let menu = Menu::new(s, title, items).select();
                    s.open_menu(menu);
                })
            });
            Ctl::Dropdown {
                key,
                label: text(label),
                act,
                lead: None,
                max_w: 120.0,
            }
        }
        Field::Expiry => {
            let on = setting.value == true;
            let toggle =
                enabled.then(|| handler(move |s, env| change(s, env, target, (!on).into())));
            switch(key, on, toggle)
        }
        Field::Minimum | Field::Reserve | Field::Horizon => {
            let edit = enabled.then(|| handler(move |s, _| edit_number(s, target)));
            button(key, setting.value.to_string(), edit).ctl()
        }
    }
}

impl Target {
    fn get(self, s: &mut Settings) -> Option<(&str, &Setting)> {
        let SheetKind::OmpResets(p) = s.sheet_mut(self.sheet)? else {
            return None;
        };
        let Load::Ready(providers) = &p.load else {
            return None;
        };
        let provider = &providers[self.provider];
        let setting = &provider.settings[self.setting];
        if p.saving() || matches!(setting.notice, Some(Notice::Reload(_))) {
            return None;
        }
        Some((&provider.id, setting))
    }
}

fn ready_to_save(s: &mut Settings, target: Target, value: &Value) -> bool {
    let Some((provider, setting)) = target.get(s) else {
        return false;
    };
    if setting.value == *value {
        return false;
    }
    let message = if value.as_bool() == Some(true) {
        ta(
            "providerUsage.ompResets.confirmExpiry",
            &[("provider", provider)],
        )
    } else if value == "yes" {
        ta(
            "providerUsage.ompResets.confirm",
            &[
                ("provider", provider),
                ("service", setting.service()),
                ("setting", &setting.field.label()),
            ],
        )
    } else {
        return true;
    };
    let value = value.clone();
    s.confirm(
        text("confirmTitle"),
        message,
        text("enable"),
        true,
        handler(move |s, env| save(s, env, target, value.clone(), None)),
    );
    false
}

fn change(s: &mut Settings, env: &mut Env, target: Target, value: Value) {
    if ready_to_save(s, target, &value) {
        save(s, env, target, value, None);
    }
}

fn edit_number(s: &mut Settings, target: Target) {
    let Some((provider, setting)) = target.get(s) else {
        return;
    };
    let title = format!("{provider} · {}", setting.service());
    let field = setting.field;
    let current = setting.value.clone();
    let input = SettingField::text("number", field.label(), current.to_string()).required();
    let submit: FormSave = Rc::new(move |s, env, form, values| {
        match field.number(values["number"].as_str().unwrap_or_default()) {
            Ok(value) if same(&current, &value) => s.form_done(env, form, Ok(())),
            Ok(value) => save(s, env, target, value, Some(form)),
            Err(error) => s.form_done(env, form, Err(error)),
        }
    });
    let id = s.next_id();
    let form = FormSheet::new(id, title, vec![input], submit);
    s.push_sheet(id, SheetKind::Form(form), 420.0);
}

fn save(s: &mut Settings, env: &mut Env, target: Target, value: Value, form: Option<u64>) {
    let Some(host) = selected(s, env) else { return };
    let Some(p) = editor(s, target.sheet, &host) else {
        return;
    };
    let Some(request) = p.begin(target, &value) else {
        return;
    };
    s.request_on_connection(
        env,
        &host,
        request,
        "usage.omp_resets.set.response",
        move |s, env, result| {
            let Some(host) = selected(s, env) else { return };
            let Some(p) = editor(s, target.sheet, &host) else {
                return;
            };
            let outcome = p.finish(target, value, result);
            match outcome {
                Ok(Saved::Effective) => env.toast(text("saved"), false),
                Ok(Saved::Overridden) => env.toast(text("overridden"), true),
                Err(_) => {}
            }
            if let Some(id) = form {
                s.form_done(env, id, outcome.map(|_| ()));
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::settings::host::{Status, hosts};
    use psess_gui_core::CoreState;

    fn host() -> HostView {
        hosts(&CoreState::new(json!({"hosts": [{
            "serverId": "workstation", "status": "connected", "connectionGeneration": 3,
            "serverInfo": {
                "permissions": ["daemon.manage"],
                "features": {"ompResetSettings": true}
            }
        }]})))
        .remove(0)
    }

    fn open(s: &mut Settings) -> Target {
        let profile = |id| {
            Provider::decode(json!({
                "providerId": id,
                "settings": {
                    "codexResets.expirySalvage": false,
                    "claudeResets.autoRedeemFable": "unset",
                    "claudeResets.keepCredits": 3,
                    "claudeResets.expirySalvage": true
                }
            }))
            .unwrap()
        };
        let panel = ResetSheet {
            host: "workstation".into(),
            generation: 3,
            load: Load::Ready(vec![profile("omp-work"), profile("omp-personal")]),
            pending: None,
        };
        Target {
            sheet: s.open_sheet(SheetKind::OmpResets(panel), 560.0),
            provider: 1,
            setting: 1,
        }
    }

    #[test]
    fn omp_reset_numbers_exclude_fractional_reserves_and_nonfinite_or_out_of_range_times() {
        for invalid in ["", "-1", "NaN", "inf", "1e999", "2147483648"] {
            assert!(Field::Minimum.number(invalid).is_err());
            assert!(Field::Reserve.number(invalid).is_err());
        }
        assert!(Field::Reserve.number("1.5").is_err());
        assert_eq!(Field::Reserve.number("0").unwrap(), 0);
        assert_eq!(Field::Reserve.number("2147483647").unwrap(), i32::MAX);
        assert_eq!(Field::Horizon.number(" 0.25 ").unwrap(), 0.25);
        assert!(same(&Field::Minimum.number("60.0").unwrap(), &json!(60)));
    }

    #[test]
    fn omp_reset_automatic_spending_and_expiry_use_need_confirmation_before_any_write() {
        let mut s = Settings::default();
        let fable = open(&mut s);
        assert!(!ready_to_save(&mut s, fable, &json!("unset")));
        assert!(ready_to_save(&mut s, fable, &json!("no")));
        for (target, next) in [
            (fable, json!("yes")),
            (
                Target {
                    setting: 0,
                    ..fable
                },
                json!(true),
            ),
        ] {
            assert!(!ready_to_save(&mut s, target, &next));
            let SheetKind::Confirm(prompt) = s.sheets.pop().unwrap().kind else {
                panic!("no consent prompt")
            };
            assert!(prompt.message.contains("omp-personal"));
            assert_ne!(target.get(&mut s).unwrap().1.value, next);
        }
    }

    #[test]
    fn omp_reset_edits_expire_on_host_change_reconnect_permission_loss_and_reopen() {
        let mut s = Settings::default();
        let target = open(&mut s);
        let mut h = host();
        assert!(editor(&mut s, target.sheet, &h).is_some());
        h.server_id = "other".into();
        assert!(editor(&mut s, target.sheet, &h).is_none());
        h.server_id = "workstation".into();
        h.status = Status::Disconnected;
        assert!(editor(&mut s, target.sheet, &h).is_none());
        h.status = Status::Connected;
        h.connection_generation += 1;
        assert!(editor(&mut s, target.sheet, &h).is_none());
        h.connection_generation -= 1;
        h.server_info["permissions"] = json!(["daemon.read"]);
        assert!(editor(&mut s, target.sheet, &h).is_none());
        h.server_info["permissions"] = json!(["daemon.manage"]);
        h.server_info["features"]["ompResetSettings"] = false.into();
        assert!(editor(&mut s, target.sheet, &h).is_none());
        s.sheets.clear();
        let fresh = open(&mut s);
        assert!(editor(&mut s, target.sheet, &host()).is_none());
        assert!(editor(&mut s, fresh.sheet, &host()).is_some());
    }

    #[test]
    fn omp_reset_single_flight_preserves_effective_values_on_failure_and_override() {
        let mut s = Settings::default();
        let target = open(&mut s);
        let p = editor(&mut s, target.sheet, &host()).unwrap();
        let other = Target {
            provider: 0,
            ..target
        };
        let value = json!("no");
        let request = p.begin(target, &value).unwrap();
        assert_eq!(request["providerId"], "omp-personal");
        assert_eq!(request["key"], "claudeResets.autoRedeemFable");
        assert!(p.begin(other, &value).is_none());
        assert!(
            p.finish(target, value.clone(), Err(ReqError::msg("denied")))
                .is_err()
        );
        let Load::Ready(rows) = &p.load else { panic!() };
        assert_eq!(rows[1].settings.len(), 3);
        assert_eq!(rows[1].settings[1].value, "unset");
        assert!(matches!(
            rows[1].settings[1].notice,
            Some(Notice::Failed(_))
        ));

        p.begin(target, &value).unwrap();
        let reply = json!({
            "providerId": "omp-personal", "key": "claudeResets.autoRedeemFable",
            "value": "no", "overridden": true
        });
        assert_eq!(
            p.finish(target, value.clone(), Ok(reply)).unwrap(),
            Saved::Overridden
        );
        let Load::Ready(rows) = &p.load else { panic!() };
        assert_eq!(rows[1].settings[1].value, "unset");
        assert!(matches!(
            rows[1].settings[1].notice,
            Some(Notice::Reload("overridden"))
        ));
        assert!(p.begin(other, &value).is_none());
    }

    #[test]
    fn omp_reset_update_needs_a_matching_reply_and_changes_only_one_key() {
        let mut s = Settings::default();
        let target = open(&mut s);
        let p = editor(&mut s, target.sheet, &host()).unwrap();
        let value = json!("no");
        let mut reply = json!({
            "providerId": "omp-work", "key": "claudeResets.autoRedeemFable",
            "value": "no", "overridden": false
        });
        p.begin(target, &value).unwrap();
        assert!(p.finish(target, value.clone(), Ok(reply.clone())).is_err());
        let Load::Ready(rows) = &p.load else { panic!() };
        assert_eq!(rows[1].settings[1].value, "unset");
        reply["providerId"] = json!("omp-personal");
        p.begin(target, &value).unwrap();
        assert_eq!(
            p.finish(target, value, Ok(reply)).unwrap(),
            Saved::Effective
        );
        let Load::Ready(rows) = &p.load else { panic!() };
        assert_eq!(rows[1].settings[1].value, "no");
        assert_eq!(rows[1].settings[2].value, 3);
        assert_eq!(rows[0].settings[1].value, "unset");
    }
}
