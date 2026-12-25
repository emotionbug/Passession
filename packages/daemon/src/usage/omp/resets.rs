//! Profile-wide saved-reset policies. OMP alone owns both the config file and redemption.
use super::{MAX_OUTPUT, Standalone, USAGE_TIMEOUT, process};
use crate::{
    providers::registry::ProviderEntry,
    state::AppState,
    transport::{self, RequestContext},
};
use anyhow::Context;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

const UNAVAILABLE: &str = "The selected OMP provider is not enabled on this host.";
const INVALID: &str = "Invalid OMP saved reset setting or value.";
const UNCONFIRMED: &str = "OMP did not confirm this change. Reload the settings before retrying.";

// Apply the same allowlist in both directions. Never forward other config entries,
// setting metadata, raw command output or error messages from a provider.
fn supported(key: &str, value: &Value) -> bool {
    match key {
        "codexResets.autoRedeem5h"
        | "codexResets.autoRedeemWeekly"
        | "claudeResets.autoRedeem5h"
        | "claudeResets.autoRedeemWeekly"
        | "claudeResets.autoRedeemFable" => matches!(value.as_str(), Some("unset" | "yes" | "no")),
        "codexResets.expirySalvage" => value.is_boolean(),
        "codexResets.keepCredits" | "claudeResets.keepCredits" => value.is_u64(),
        "codexResets.minBlockedMinutes"
        | "claudeResets.minBlockedMinutes"
        | "codexResets.salvageHorizonHours"
        | "claudeResets.salvageHorizonHours" => {
            value.as_f64().is_some_and(|v| v.is_finite() && v >= 0.0)
        }
        _ => false,
    }
}

async fn config(
    app: &AppState,
    provider: &ProviderEntry,
    change: Option<(&str, &Value)>,
    cancel: CancellationToken,
) -> Result<Value, &'static str> {
    let mut env = app.config.environment();
    env.extend(provider.spec.env.clone());
    let Standalone {
        mut command,
        present,
        ..
    } = Standalone::new(&provider.spec.command, env, app.user_home.clone());
    if !present {
        return Err("The configured OMP command was not found.");
    }
    command.args.push("config".into());
    if let Some((key, value)) = change {
        let arg = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        command.args.extend(["set".into(), key.into(), arg]);
    } else {
        command.args.push("list".into());
    }
    command.args.push("--json".into());
    let error = if change.is_some() {
        UNCONFIRMED
    } else {
        "Cannot read OMP settings. Check that this provider supports `config list --json`."
    };
    let output = process::run(command, MAX_OUTPUT, USAGE_TIMEOUT, cancel)
        .await
        .map_err(|_| error)?;
    if output.status != 0 {
        return Err(error);
    }
    serde_json::from_slice(&output.stdout).map_err(|_| error)
}

fn enabled(provider: &ProviderEntry) -> bool {
    provider.enabled && provider.spec.family == "omp"
}

async fn list(app: &AppState, context: &RequestContext) -> Value {
    let entries = app.providers.entries().into_iter().filter(|p| enabled(p));
    let providers = stream::iter(entries)
        .map(|provider| async move {
            let result = config(app, &provider, None, context.cancellation()).await;
            let mut profile = json!({"providerId":provider.spec.id,"settings":{}});
            match result {
                Ok(Value::Object(entries)) => {
                    for (key, mut entry) in entries {
                        if supported(&key, &entry["value"]) {
                            profile["settings"][key] = entry["value"].take();
                        }
                    }
                }
                Ok(_) => profile["error"] = json!("OMP did not return a settings object."),
                Err(error) => profile["error"] = json!(error),
            }
            profile
        })
        .buffered(3)
        .collect::<Vec<_>>()
        .await;
    json!({"providers":providers})
}

async fn set(
    app: &AppState,
    context: &RequestContext,
    message: &Value,
) -> Result<Value, &'static str> {
    let key = message["key"].as_str().ok_or(INVALID)?;
    let value = &message["value"];
    if !supported(key, value) || value.as_f64().is_some_and(|v| v > f64::from(i32::MAX)) {
        return Err(INVALID);
    }
    // Providers can share a profile. Do not race two CLI read-modify-write cycles.
    let _writer = app
        .usage
        .inner
        .omp_settings_write
        .try_lock()
        .map_err(|_| "Another OMP settings change is in progress. Reload before retrying.")?;
    let id = message["providerId"].as_str().ok_or(UNAVAILABLE)?;
    let provider = app.providers.entry(id).map_err(|_| UNAVAILABLE)?;
    if !enabled(&provider) {
        return Err(UNAVAILABLE);
    }
    let saved = config(app, &provider, Some((key, value)), context.cancellation()).await?;
    let actual = &saved["value"];
    if saved["key"] != key
        || !supported(key, actual)
        || (actual != value && (!value.is_number() || actual.as_f64() != value.as_f64()))
    {
        return Err(UNCONFIRMED);
    }
    Ok(
        json!({"providerId":id,"key":key,"value":actual,"overridden":saved["overriddenBy"].is_string()}),
    )
}

pub(crate) async fn handle(
    app: &AppState,
    context: &RequestContext,
    message: &Value,
) -> anyhow::Result<()> {
    let request = transport::request_id(message).context("requestId is required")?;
    let kind = &message["type"];
    let denied = || {
        json!({"type":"rpc_error","payload":{"requestId":request,"requestType":kind,
        "code":"permission_denied","error":"OMP settings require a direct interactive owner connection."}})
    };
    if context.request().is_none() || !context.allows_interactive_owner_management() {
        return context.send(denied()).await;
    }
    let (response, result) = if kind == "usage.omp_resets.get.request" {
        (
            "usage.omp_resets.get.response",
            Ok(list(app, context).await),
        )
    } else {
        (
            "usage.omp_resets.set.response",
            set(app, context, message).await,
        )
    };
    if !context.allows_interactive_owner_management() {
        return context.send(denied()).await;
    }
    let reply = match result {
        Ok(mut payload) => {
            payload["requestId"] = json!(request);
            json!({"type":response,"payload":payload})
        }
        Err(error) => json!({"type":"rpc_error","payload":{"requestId":request,"requestType":kind,
            "code":"omp_reset_settings_failed","error":error}}),
    };
    context.send(reply).await
}
