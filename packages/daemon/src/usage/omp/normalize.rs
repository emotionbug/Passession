use super::super::common::{hash_account_key, tone, unavailable, used_pct, window};
use super::native_provider;
use chrono::{DateTime, SecondsFormat};
use psess_protocol::providers::usage_window_duration_ms;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Usage {
    reports: Vec<Report>,
    #[serde(default)]
    accounts_without_usage: Vec<Credential>,
    #[serde(default)]
    disabled_credentials: Vec<Credential>,
    /// OAuth logins a provider refused under its organization's policy (`omp usage` 19.2+).
    #[serde(default)]
    org_policy_rejected_accounts: Vec<Rejected>,
    #[serde(default)]
    capacity: BTreeMap<String, Vec<Capacity>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Capacity {
    window: String,
    duration_ms: Option<u64>,
    meter: Option<String>,
    accounts: u64,
    remaining_accounts: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rejected {
    provider: String,
    #[serde(flatten)]
    identity: Identity,
    /// When OMP tries the login again, in Unix milliseconds.
    blocked_until_ms: Option<f64>,
}

#[derive(Deserialize)]
pub(super) struct Accounts {
    accounts: Vec<OAuthAccount>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Identity {
    email: Option<String>,
    account_id: Option<String>,
    project_id: Option<String>,
    enterprise_url: Option<String>,
    org_id: Option<String>,
    org_name: Option<String>,
}

impl Identity {
    fn key(&self, provider: &str) -> Option<String> {
        let scoped = matches!(provider, "anthropic" | "openai-codex");
        let email = self
            .email
            .as_deref()
            .and_then(nonempty)
            .map(|email| ("email", email));
        let account = self
            .account_id
            .as_deref()
            .and_then(nonempty)
            .map(|id| ("account", id));
        let project = self
            .project_id
            .as_deref()
            .and_then(nonempty)
            .map(|id| ("project", id));
        let base = if scoped {
            email.or(account)
        } else {
            account.or(email)
        }
        .or(project);
        let org = self.org_id.as_deref().and_then(nonempty);
        match (base, org) {
            (Some((kind, id)), Some(org)) if scoped => Some(format!(
                "{kind}:{}|org:{}",
                id.to_lowercase(),
                org.to_lowercase()
            )),
            (Some((kind, id)), _) => Some(format!("{kind}:{}", id.to_lowercase())),
            (None, Some(org)) => Some(format!("org:{}", org.to_lowercase())),
            (None, None) => None,
        }
    }

    fn label(&self) -> Option<String> {
        let enterprise = self
            .enterprise_url
            .as_deref()
            .and_then(|url| reqwest::Url::parse(url).ok());
        let base = [&self.email, &self.account_id, &self.project_id]
            .into_iter()
            .find_map(|value| value.as_deref().and_then(nonempty))
            .or_else(|| enterprise.as_ref().and_then(reqwest::Url::host_str));
        let org = self
            .org_name
            .as_deref()
            .and_then(nonempty)
            .or_else(|| self.org_id.as_deref().and_then(nonempty));
        label(base, org)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credential {
    provider: String,
    #[serde(rename = "type")]
    kind: String,
    id: Option<i64>,
    usage_auth_rejected: Option<u16>,
    #[serde(flatten)]
    identity: Identity,
}

impl Credential {
    fn auth_rejection(&self) -> Option<u16> {
        self.usage_auth_rejected
            .filter(|status| matches!(*status, 401 | 403))
    }

    fn label(&self) -> Option<String> {
        self.identity
            .label()
            .or_else(|| (self.kind == "api_key").then(|| "API key".into()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OAuthAccount {
    provider: String,
    identity_key: Option<String>,
    org_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    provider: String,
    fetched_at: Option<f64>,
    limits: Vec<Limit>,
    metadata: Option<Metadata>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    #[serde(flatten)]
    identity: Identity,
    // In a broker-backed store OMP negates IDs for logins that stay local.
    credential_id: Option<i64>,
    #[serde(default)]
    credential_ids: Vec<i64>,
    subscription_plan: Option<String>,
    plan_type: Option<String>,
}

#[derive(Deserialize)]
struct Limit {
    id: String,
    label: String,
    scope: LimitScope,
    window: Option<Window>,
    amount: Amount,
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LimitScope {
    #[serde(flatten)]
    identity: Identity,
    model_id: Option<String>,
    window_id: Option<String>,
}

impl Limit {
    fn duration_ms(&self) -> Option<u64> {
        let window = self.window.as_ref();
        window.and_then(|w| w.duration_ms).or_else(|| {
            [
                window.and_then(|w| w.id.as_deref()),
                self.scope.window_id.as_deref(),
                Some(self.id.as_str()),
            ]
            .into_iter()
            .flatten()
            .find_map(usage_window_duration_ms)
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    id: Option<String>,
    label: Option<String>,
    resets_at: Option<f64>,
    reset_label: Option<String>,
    duration_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Amount {
    used: Option<f64>,
    limit: Option<f64>,
    remaining: Option<f64>,
    used_fraction: Option<f64>,
    remaining_fraction: Option<f64>,
    unit: String,
}

impl Amount {
    fn percent(&self) -> Option<f64> {
        self.used_fraction
            .map(|used| used * 100.0)
            .or_else(|| used_pct(self.used, self.limit))
            .or_else(|| (self.unit == "percent").then_some(self.used).flatten())
            .or_else(|| {
                self.remaining_fraction
                    .map(|remaining| ((1.0 - remaining) * 100.0).max(0.0))
            })
            .filter(|value| value.is_finite())
    }
}

pub(super) fn no_quota(detail: &str) -> Value {
    unavailable(json!({"kind":"no_quota","detail":detail}))
}

const NO_QUOTA: &str = "OMP reported no usage for this account.";

fn nonempty(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()).then_some(text)
}

fn display_text(text: &str) -> String {
    text.replace(char::is_control, " ")
}

fn label(base: Option<&str>, org: Option<&str>) -> Option<String> {
    match (base, org) {
        (Some(base), Some(org)) if base != org => {
            Some(format!("{} · {}", display_text(base), display_text(org)))
        }
        (Some(text), _) | (_, Some(text)) => Some(display_text(text)),
        (None, None) => None,
    }
}

// OMP can share a meter name across periods (e.g. both omp pass limits).
// Match `omp usage`: qualify the meter unless the period is generic or already in its name.
fn window_title<'a>(meter: &'a str, window: Option<&Window>) -> Cow<'a, str> {
    let Some(period) = window.and_then(|w| w.label.as_deref()).and_then(nonempty) else {
        return Cow::Borrowed(meter);
    };
    if period.eq_ignore_ascii_case("quota window")
        || period.eq_ignore_ascii_case("allowance")
        || meter
            .as_bytes()
            .windows(period.len())
            .any(|part| part.eq_ignore_ascii_case(period.as_bytes()))
    {
        return Cow::Borrowed(meter);
    }
    Cow::Owned(format!("{meter} ({})", display_text(period)))
}

fn project_report(mut limits: Vec<Limit>, plan: Option<&str>) -> Value {
    limits.sort_by_key(|limit| limit.duration_ms().unwrap_or(u64::MAX));
    let mut windows = Vec::new();
    let mut balances = Vec::new();
    let mut details = Vec::new();
    let mut window_metadata = serde_json::Map::new();
    for limit in limits {
        let resets_at = limit
            .window
            .as_ref()
            .and_then(|window| window.resets_at)
            .and_then(|at| DateTime::from_timestamp_millis(at.trunc() as i64))
            .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true));
        let pct = limit.amount.percent();
        let tone = match limit.status.as_deref() {
            Some("exhausted") => "danger",
            Some("warning") => "warning",
            _ => tone(pct),
        };
        let id = display_text(&limit.id);
        let label = display_text(&limit.label);
        let duration = limit.duration_ms();
        let amount = limit.amount;
        let remaining = amount.remaining.or_else(|| {
            let (used, limit) = amount.used.zip(amount.limit)?;
            let remaining = (limit - used).max(0.0);
            remaining.is_finite().then_some(remaining)
        });
        if pct.is_some() || limit.window.is_some() {
            let source = limit.window.as_ref();
            windows.push(window(
                &id,
                &window_title(&label, source),
                None,
                pct,
                resets_at.as_deref(),
                windows.is_empty(),
                Some(tone),
            ));
            let retry_after = source.and_then(|w| w.id.as_deref()) == Some("retry-after");
            let rolling = source
                .and_then(|w| w.reset_label.as_deref())
                .is_some_and(|label| label != "resets");
            window_metadata.insert(
                id.clone(),
                json!({
                    "durationMs": duration,
                    "status": limit.status,
                    "retryAfter": retry_after,
                    "rolling": rolling,
                    "modelId": limit.scope.model_id.as_deref().map(display_text),
                    "projectId": limit.scope.identity.project_id.as_deref().map(display_text),
                }),
            );
        }
        if amount.used.is_none() && amount.limit.is_none() && remaining.is_none() {
            continue;
        }
        match amount.unit.as_str() {
            "usd" | "credits" | "requests" | "tokens" => balances.push(json!({
                "id": id, "label": label, "used": amount.used, "limit": amount.limit, "remaining": remaining,
                "unit": amount.unit, "resetsAt": resets_at, "tone": tone,
            })),
            "percent" => {}
            unit => {
                // The Passession balance schema has a closed unit enum. Keep
                // other OMP units visible without relabeling them as credits.
                let unit = match unit { "bytes" => " bytes", "minutes" => " min", _ => "" };
                let parts: Vec<_> = [("used", amount.used), ("limit", amount.limit), ("left", remaining)]
                    .into_iter().filter_map(|(label, value)| value.map(|value| format!("{value}{unit} {label}"))).collect();
                details.push(json!({"id":id,"label":label,"value":parts.join(" · "),"tone":tone}));
            }
        }
    }
    if windows.is_empty() && balances.is_empty() && details.is_empty() {
        return no_quota(NO_QUOTA);
    }
    let mut report =
        json!({"status":"available","windows":windows,"windowMetadata":window_metadata});
    if let Some(plan) = plan {
        report["planLabel"] = json!(display_text(plan));
    }
    if !balances.is_empty() {
        report["balances"] = json!(balances);
    }
    if !details.is_empty() {
        report["details"] = json!(details);
    }
    report
}

pub(super) struct Row {
    pub provider: String,
    pub label: String,
    pub report: Value,
    pub credentials: Vec<i64>,
    pub identity: Option<String>,
}

pub(super) type Rows = BTreeMap<String, Row>;

fn identity_hash(provider: &str, identity: &str) -> String {
    hash_account_key(&json!([provider, "identity", identity]).to_string())
}

pub(super) fn project(usage: Usage, accounts: Option<Accounts>, namespace: &str) -> Rows {
    let mut rows = Rows::new();
    let mut anonymous = HashMap::<String, usize>::new();
    let mut stored = HashSet::new();
    let mut inventory_counts = HashMap::<&str, usize>::new();
    let mut stored_anonymous = HashMap::<&str, usize>::new();
    let mut report_ids = HashMap::<String, HashSet<i64>>::new();
    let mut measured_providers = HashSet::new();
    if let Some(accounts) = accounts.as_ref() {
        for account in &accounts.accounts {
            *inventory_counts.entry(&account.provider).or_default() += 1;
            if let Some(identity) = account.identity_key.as_deref().and_then(nonempty) {
                stored.insert(identity_hash(&account.provider, &identity.to_lowercase()));
            } else {
                *stored_anonymous.entry(&account.provider).or_default() += 1;
            }
        }
    }
    let mut add = |provider: &str,
                   identity: Option<String>,
                   id: Option<i64>,
                   label: Option<String>,
                   mut report: Value| {
        let (key, label) = if let Some(identity) = &identity {
            let key = identity_hash(provider, identity);
            (key, label.unwrap_or_else(|| "Account".into()))
        } else {
            let ordinal = anonymous.entry(provider.to_owned()).or_default();
            *ordinal += 1;
            let key = if let Some(id) = id {
                json!([namespace, provider, "credential", id])
            } else {
                json!([namespace, provider, "ordinal", *ordinal])
            };
            (
                hash_account_key(&key.to_string()),
                label.unwrap_or_else(|| format!("Account {ordinal}")),
            )
        };
        let merged_ids = report
            .as_object_mut()
            .and_then(|report| report.remove("credentialIds"));
        let row = rows.entry(key).or_insert_with(|| Row {
            provider: provider.to_owned(),
            label,
            report,
            credentials: Vec::new(),
            identity,
        });
        for id in id.into_iter().chain(merged_ids.iter().flat_map(|ids| {
            ids.as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64)
        })) {
            if !row.credentials.contains(&id) {
                row.credentials.push(id);
            }
        }
    };
    // OMP sends no request through a login its provider refused under the organization's
    // policy until the block ends, so that outranks the login's quota: these rows go first.
    // Keep an unnamed rejected login as its own row rather than guessing which quota is its own.
    for rejected in usage
        .org_policy_rejected_accounts
        .into_iter()
        .filter(|row| native_provider(&row.provider))
    {
        let until = rejected
            .blocked_until_ms
            .and_then(|at| DateTime::from_timestamp_millis(at.trunc() as i64))
            .map(|at| {
                format!(
                    " OMP tries it again after {}.",
                    at.format("%Y-%m-%d %H:%M UTC")
                )
            })
            .unwrap_or_default();
        measured_providers.insert(rejected.provider.clone());
        let mut report = no_quota(&format!(
            "The provider rejected this login under its organization's policy, so OMP does not use it.{until}"
        ));
        report["authFailure"] = json!(true);
        add(
            &rejected.provider,
            rejected.identity.key(&rejected.provider),
            None,
            rejected.identity.label(),
            report,
        );
    }
    // OMP can retain the last good quota after an authorization failure.
    // For a matching identity, show the failure instead of that stale quota.
    for credential in usage
        .accounts_without_usage
        .iter()
        .filter(|credential| credential.auth_rejection().is_some())
        .chain(&usage.disabled_credentials)
        .filter(|credential| native_provider(&credential.provider))
    {
        let mut rejected = match credential.auth_rejection() {
            Some(status) => unavailable(json!({"kind":"rejected","status":status})),
            None => no_quota("This OMP login is disabled. Sign in again using /login in OMP."),
        };
        rejected["authFailure"] = json!(true);
        let cached = credential
            .id
            .and_then(|id| {
                usage.reports.iter().find(|report| {
                    report.provider == credential.provider
                        && report
                            .metadata
                            .as_ref()
                            .is_some_and(|meta| meta.credential_id == Some(id))
                })
            })
            .and_then(|report| report.metadata.as_ref());
        let identity = credential
            .identity
            .key(&credential.provider)
            .or_else(|| cached?.identity.key(&credential.provider));
        let label = credential.label().or_else(|| cached?.identity.label());
        measured_providers.insert(credential.provider.clone());
        add(
            &credential.provider,
            identity,
            credential.id,
            label,
            rejected,
        );
    }
    let mut candidates = HashMap::<String, usize>::new();
    for report in &usage.reports {
        *candidates.entry(report.provider.clone()).or_default() += 1;
    }
    for report in usage
        .reports
        .into_iter()
        .filter(|row| native_provider(&row.provider))
    {
        let meta = report.metadata.unwrap_or_default();
        let identity = meta.identity.key(&report.provider).or_else(|| {
            report
                .limits
                .iter()
                .find_map(|limit| limit.scope.identity.key(&report.provider))
        });
        // Tagged reports came from a stored OMP credential. For untagged
        // broker aggregates, use the OAuth inventory when available rather
        // than counting every matching env/runtime key as a stored account.
        if meta.credential_id.is_none()
            && accounts.is_some()
            && !identity
                .as_deref()
                .is_some_and(|identity| stored.contains(&identity_hash(&report.provider, identity)))
            && !(stored_anonymous.get(report.provider.as_str()) == Some(&1)
                && inventory_counts[report.provider.as_str()] == 1
                && candidates[&report.provider] == 1)
        {
            continue;
        }
        let label = meta.identity.label().or_else(|| {
            report
                .limits
                .iter()
                .find_map(|limit| limit.scope.identity.label())
        });
        let plan = meta
            .subscription_plan
            .as_deref()
            .and_then(nonempty)
            .or_else(|| meta.plan_type.as_deref().and_then(nonempty));
        let mut quota = project_report(report.limits, plan);
        if !meta.credential_ids.is_empty() {
            quota["credentialIds"] = json!(meta.credential_ids);
        }
        if let Some(at) = report
            .fetched_at
            .and_then(|at| DateTime::from_timestamp_millis(at.trunc() as i64))
        {
            quota["fetchedAt"] = json!(at.to_rfc3339_opts(SecondsFormat::Millis, true));
        }
        if let Some(id) = meta.credential_id {
            report_ids
                .entry(report.provider.clone())
                .or_default()
                .insert(id);
        }
        measured_providers.insert(report.provider.clone());
        add(&report.provider, identity, meta.credential_id, label, quota);
    }
    for credential in usage
        .accounts_without_usage
        .into_iter()
        .filter(|row| native_provider(&row.provider) && row.auth_rejection().is_none())
    {
        if credential.id.is_some_and(|id| {
            report_ids
                .get(&credential.provider)
                .is_some_and(|ids| ids.contains(&id))
        }) {
            continue;
        }
        measured_providers.insert(credential.provider.clone());
        add(
            &credential.provider,
            credential.identity.key(&credential.provider),
            credential.id,
            credential.label(),
            no_quota(NO_QUOTA),
        );
    }
    if let Some(accounts) = accounts {
        // The unscoped usage command deliberately omits providers without a
        // usage endpoint. Supplement it with the separate token-free OAuth list.
        let mut seen = HashMap::<String, usize>::new();
        for account in accounts
            .accounts
            .into_iter()
            .filter(|row| native_provider(&row.provider))
        {
            let identity = account.identity_key.as_deref().and_then(nonempty);
            let ordinal = seen.entry(account.provider.clone()).or_default();
            *ordinal += 1;
            let (key, base, org) = if let Some(identity) = identity {
                let (base, org) = identity
                    .split_once("|org:")
                    .map_or((identity, None), |(base, org)| (base, Some(org)));
                let label_base = base
                    .strip_prefix("email:")
                    .or_else(|| base.strip_prefix("account:"))
                    .or_else(|| base.strip_prefix("project:"))
                    .or_else(|| base.strip_prefix("org:"));
                let key = identity_hash(&account.provider, &identity.to_lowercase());
                (key, label_base, org)
            } else {
                // Do not double-count anonymous accounts when they might already
                // have a row. If only inventory knows about them, list them all.
                if measured_providers.contains(&account.provider) {
                    continue;
                }
                (
                    hash_account_key(
                        &json!([namespace, account.provider, "inventory", *ordinal]).to_string(),
                    ),
                    None,
                    None,
                )
            };
            let label = label(base, account.org_name.as_deref().and_then(nonempty).or(org))
                .unwrap_or_else(|| format!("OAuth account {ordinal}"));
            rows.entry(key).or_insert_with(|| Row {
                provider: account.provider.clone(),
                label,
                report: no_quota(NO_QUOTA),
                credentials: Vec::new(),
                identity: identity.map(str::to_lowercase),
            });
        }
    }
    for (provider, mut capacity) in usage.capacity {
        let Some(row) = rows
            .values_mut()
            .find(|row| row.provider == provider && row.report["status"] == "available")
        else {
            continue;
        };
        capacity.sort_by_key(|stat| stat.duration_ms.unwrap_or(u64::MAX));
        row.report["poolCapacity"] = Value::Array(
            capacity
                .into_iter()
                .take(12)
                .filter(|stat| stat.accounts > 0 && stat.remaining_accounts >= 0.0)
                .map(|stat| {
                    json!({
                        "window":display_text(&stat.window),
                        "meter":stat.meter.as_deref().map(display_text),
                        "accounts":stat.accounts,
                        "remainingAccounts":stat.remaining_accounts,
                    })
                })
                .collect(),
        );
    }
    rows
}
