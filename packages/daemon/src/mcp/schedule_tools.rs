use super::input_error;
use crate::state::AppState;
use anyhow::Result;
use chrono::{Duration, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::sync::Arc;

fn definition(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    let mut title = name.replace('_', " ");
    if let Some(first) = title.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    json!({"name":name,"title":title,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":true}})
}

fn create_definition(
    name: &str,
    description: &str,
    mut properties: Value,
    required: &[&str],
) -> Value {
    for key in ["prompt", "cron", "timezone"] {
        properties[key]["x-trim"] = json!(true);
    }
    let mut tool = definition(name, description, properties, required);
    tool["inputSchema"]["x-strip-unknown"] = json!(true);
    tool["inputSchema"]["additionalProperties"] = json!(false);
    tool
}

pub(crate) fn definitions(agent_scope: bool) -> Vec<Value> {
    let mut create = json!({
        "prompt":{"type":"string","minLength":1,"description":"Prompt to dispatch on each run."},
        "cron":{"type":"string","minLength":1,"description":"Five-field cron expression, e.g. */15 * * * *."},
        "timezone":{"type":"string","minLength":1,"description":"IANA time zone for cron, e.g. America/New_York. A new schedule defaults to UTC."},
        "name":{"type":"string","description":"Optional name. A matching name and target replace an existing non-completed entry, preserving its id."},
        "maxRuns":{"type":"integer","minimum":1,"description":"Stop after this many runs."},
        "expiresIn":{"type":"string","description":"Stop after a relative duration, e.g. 30m or 2h30m."}
    });
    if agent_scope {
        return vec![
            create_definition(
                "create_heartbeat",
                "Schedule a recurring prompt to this session, without starting another agent. Returns the heartbeat id and nextRunAt; save the id for delete_heartbeat.",
                create,
                &["prompt", "cron"],
            ),
            definition(
                "delete_heartbeat",
                "Delete a recurring prompt to this session. Pass the id returned by create_heartbeat; cannot delete other sessions' heartbeats.",
                json!({"id":{"type":"string","minLength":1}}),
                &["id"],
            ),
        ];
    }
    create["provider"] = json!({"type":"string","description":"Provider ID or provider/model pair, for example codex or codex/gpt-5.4."});
    create["cwd"] = json!({"type":"string","description":"Working directory for the new agent. Defaults to the daemon's working directory."});
    let mut out = vec![
        create_definition(
            "create_schedule",
            "Start a new agent on this daemon on each cron run. Returns the schedule id and nextRunAt; use inspect_schedule for the full record and history.",
            create,
            &["prompt", "cron", "provider"],
        ),
        definition(
            "list_schedules",
            "List compact summaries of new-agent schedules on this daemon. Use each row's detail reference for the full prompt, target configuration, and run history.",
            json!({}),
            &[],
        ),
        definition(
            "update_schedule",
            "Change an existing new-agent schedule by id. Omitted fields remain unchanged.",
            json!({
                "id":{"type":"string"},
                "cron":{"type":"string","description":"New cron expression."},
                "timezone":{"type":"string","x-trim":true,"minLength":1,"description":"IANA time zone for cron cadence; requires cron. For example: America/New_York."},
                "name":{"type":["string","null"],"description":"New name (null to clear)."},
                "prompt":{"type":"string","x-trim":true,"minLength":1,"description":"New prompt text."},
                "maxRuns":{"type":["integer","null"],"minimum":1,"description":"New max runs limit (null to clear)."},
                "provider":{"type":"string","x-trim":true,"minLength":1,"description":"New provider for new-agent target."},
                "model":{"type":["string","null"],"x-trim":true,"minLength":1,"description":"New model for new-agent target (null to clear)."},
                "mode":{"type":["string","null"],"x-trim":true,"minLength":1,"description":"New mode for new-agent target (null to clear)."},
                "cwd":{"type":"string","x-trim":true,"minLength":1,"description":"New cwd for new-agent target."},
                "expiresIn":{"type":"string","description":"New relative expiry duration, e.g. 30m or 2h30m."},
                "clearExpires":{"type":"boolean","description":"Clear any schedule expiry."}
            }),
            &["id"],
        ),
    ];
    for (name, description) in [
        (
            "inspect_schedule",
            "Read the full new-agent schedule, including its prompt, target configuration, and run history.",
        ),
        (
            "pause_schedule",
            "Pause upcoming runs of an active new-agent schedule.",
        ),
        (
            "resume_schedule",
            "Resume cron runs for a paused new-agent schedule.",
        ),
        (
            "delete_schedule",
            "Permanently delete a new-agent schedule.",
        ),
        (
            "schedule_logs",
            "Read recorded runs and their output or errors for a new-agent schedule.",
        ),
        (
            "run_schedule_once",
            "Start one run of a new-agent schedule now without changing its cron cadence.",
        ),
    ] {
        let schema = if name == "run_schedule_once" {
            json!({"id":{"type":"string","minLength":1}})
        } else {
            json!({"id":{"type":"string"}})
        };
        out.push(definition(name, description, schema, &["id"]));
    }
    out
}
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}
fn trimmed<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    text(v, key).map(str::trim).filter(|s| !s.is_empty())
}
fn provider_model(raw: &str) -> Result<(&str, Option<&str>)> {
    let raw = raw.trim();
    if let Some((p, m)) = raw.split_once('/') {
        if p.trim().is_empty() || m.trim().is_empty() {
            return Err(input_error(
                "provider must be <provider> or <provider>/<model>",
            ));
        }
        Ok((p.trim(), Some(m.trim())))
    } else {
        Ok((raw, None))
    }
}
fn duration_ms(raw: &str) -> Result<i64> {
    let s = raw.trim();
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s
            .parse::<i64>()
            .ok()
            .and_then(|v| v.checked_mul(1000))
            .ok_or_else(|| input_error("Invalid duration"));
    }
    let re = regex::Regex::new(r"(\d+)([smh])").expect("constant duration expression");
    let mut total = 0i64;
    let mut matched = false;
    for cap in re.captures_iter(s) {
        matched = true;
        let n = cap[1]
            .parse::<i64>()
            .map_err(|_| input_error("Invalid duration"))?;
        let factor = match &cap[2] {
            "s" => 1000,
            "m" => 60000,
            _ => 3600000,
        };
        total = total
            .checked_add(
                n.checked_mul(factor)
                    .ok_or_else(|| input_error("Invalid duration"))?,
            )
            .ok_or_else(|| input_error("Invalid duration"))?;
    }
    if !matched {
        return Err(input_error(format!(
            "Invalid duration format: {raw}. Use formats like: 5m, 30s, 1h, 2h30m"
        )));
    }
    Ok(total)
}
fn expires(raw: &str) -> Result<Value> {
    let date = Utc::now()
        .checked_add_signed(Duration::milliseconds(duration_ms(raw)?))
        .ok_or_else(|| input_error("Invalid duration"))?;
    Ok(json!(date.to_rfc3339_opts(SecondsFormat::Millis, true)))
}
fn cadence(input: &Value) -> Result<Option<Value>> {
    let cron = trimmed(input, "cron");
    let every = trimmed(input, "every");
    let timezone = trimmed(input, "timezone");
    if cron.is_some() && every.is_some() {
        return Err(input_error("Specify at most one of every or cron"));
    }
    if timezone.is_some() && cron.is_none() {
        return Err(input_error("timezone can only be used with cron"));
    }
    let expression = if let Some(c) = cron {
        Some(c.to_owned())
    } else if let Some(e) = every {
        let ms = duration_ms(e)?;
        let expr = if ms > 0 && ms % 60000 == 0 && ms <= 3600000 && 3600000 % ms == 0 {
            Some(if ms == 3600000 {
                "0 * * * *".into()
            } else {
                format!("*/{} * * * *", ms / 60000)
            })
        } else if ms > 0 && ms % 3600000 == 0 && ms <= 86400000 && 86400000 % ms == 0 {
            Some(if ms == 86400000 {
                "0 0 * * *".into()
            } else {
                format!("0 */{} * * *", ms / 3600000)
            })
        } else {
            None
        };
        Some(expr.ok_or_else(|| {
            input_error(format!(
                "{e} cannot be represented faithfully by five-field cron"
            ))
        })?)
    } else {
        None
    };
    let cadence = expression.map(|e| {
        let mut c = json!({"type":"cron","expression":e});
        if let Some(t) = timezone {
            c["timezone"] = json!(t);
        }
        c
    });
    if let Some(value) = &cadence {
        crate::automation::validate_cadence(value)
            .and_then(|_| crate::automation::next_run_at(value, Utc::now()).map(|_| ()))
            .map_err(|error| {
                let message = error.to_string();
                let path = if message.starts_with("Invalid cron time zone:") {
                    "timezone"
                } else {
                    "cron"
                };
                crate::providers::api::NativeToolInputError {
                    status: 400,
                    issues: Some(json!([{"code":"custom","path":[path],"message":message}])),
                    message,
                }
            })?;
    }
    Ok(cadence)
}
fn summary(mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.remove("runs");
    }
    value
}
fn list_summary(mut value: Value) -> Value {
    let runs = value["runs"].as_array();
    let run_count = runs.map_or(0, Vec::len);
    let completed_run_count = runs.map_or(0, |runs| {
        runs.iter().filter(|run| run["status"] != "running").count()
    });
    let detail = json!({"tool":"inspect_schedule","arguments":{"id":value["id"]}});
    if let Some(config) = value
        .pointer_mut("/target/config")
        .and_then(Value::as_object_mut)
    {
        config.retain(|key, _| {
            matches!(
                key.as_str(),
                "provider" | "model" | "cwd" | "modeId" | "isolation"
            )
        });
    }
    if let Some(obj) = value.as_object_mut() {
        obj.retain(|key, _| {
            matches!(
                key.as_str(),
                "id" | "name"
                    | "status"
                    | "cadence"
                    | "nextRunAt"
                    | "lastRunAt"
                    | "pausedAt"
                    | "expiresAt"
                    | "maxRuns"
                    | "target"
            )
        });
        obj.insert("runCount".into(), json!(run_count));
        obj.insert("completedRunCount".into(), json!(completed_run_count));
        obj.insert("detail".into(), detail);
    }
    value
}
fn result(value: Value) -> Value {
    json!({"content":[],"structuredContent":value})
}
fn schedule_error(error: anyhow::Error) -> anyhow::Error {
    if crate::automation::is_input_error(&error) {
        input_error(error.to_string())
    } else {
        error
    }
}
async fn require_target(app: &Arc<AppState>, id: &str, kind: &str) -> Result<Value> {
    let record = app.automation.inspect(id).await.map_err(schedule_error)?;
    if record.pointer("/target/type").and_then(Value::as_str) != Some(kind) {
        return Err(input_error(format!(
            "{} not found: {id}",
            if kind == "agent" {
                "Heartbeat"
            } else {
                "Schedule"
            }
        )));
    }
    Ok(record)
}
pub(crate) async fn execute(
    app: &Arc<AppState>,
    caller: Option<&str>,
    name: &str,
    input: Value,
) -> Result<Value> {
    if caller.is_some() != matches!(name, "create_heartbeat" | "delete_heartbeat") {
        return Err(input_error(format!("PSESS tool not found: {name}")));
    }
    if name == "list_schedules" {
        let schedules = app
            .automation
            .list()
            .await?
            .into_iter()
            .filter(|r| r.pointer("/target/type").and_then(Value::as_str) == Some("new-agent"))
            .map(list_summary)
            .collect::<Vec<_>>();
        return Ok(result(json!({"schedules":schedules})));
    }
    if matches!(name, "create_schedule" | "create_heartbeat") {
        let cadence = cadence(&input)?.ok_or_else(|| input_error("cron is required"))?;
        let mut create =
            json!({"prompt":text(&input,"prompt").unwrap_or("").trim(),"cadence":cadence});
        if create["prompt"] == "" {
            return Err(input_error("prompt is required"));
        }
        create["target"] = if let Some(id) = caller {
            app.agents
                .agent_snapshot(id)
                .await?
                .ok_or_else(|| input_error(format!("Calling agent {id} not found")))?;
            json!({"type":"agent","agentId":id})
        } else {
            let provider_input = trimmed(&input, "provider")
                .ok_or_else(|| input_error("provider is required when target is new-agent"))?;
            let (provider, model) = provider_model(provider_input)?;
            // expandUserPath: tilde expansion plus path.resolve against the daemon cwd.
            let cwd = if let Some(c) = trimmed(&input, "cwd") {
                super::workspace_tools::expand_path(app, c, None)?
            } else {
                std::env::current_dir()?
            };
            let mut config = json!({"provider":provider,"cwd":cwd});
            if let Some(m) = model {
                config["model"] = json!(m);
            }
            if let Some(v) = input.get("isolation") {
                config["isolation"] = v.clone();
            }
            json!({"type":"new-agent","config":config})
        };
        if let Some(n) = trimmed(&input, "name") {
            create["name"] = json!(n);
        }
        if let Some(v) = input.get("maxRuns") {
            create["maxRuns"] = v.clone();
        }
        if let Some(v) = text(&input, "expiresIn") {
            create["expiresAt"] = expires(v)?;
        }
        return Ok(result(summary(
            app.automation.create_or_replace(&create).await?,
        )));
    }
    let id = text(&input, "id").ok_or_else(|| input_error("id is required"))?;
    if let Some(caller) = caller {
        let record = require_target(app, id, "agent").await?;
        if record.pointer("/target/agentId").and_then(Value::as_str) != Some(caller) {
            return Err(input_error(format!(
                "Heartbeat {id} does not belong to caller {caller}"
            )));
        }
        app.automation.delete(id).await?;
        return Ok(result(json!({"success":true})));
    }
    let existing = require_target(app, id, "new-agent").await?;
    let value = match name {
        "inspect_schedule" => existing,
        "schedule_logs" => json!({"runs":app.automation.logs(id).await?}),
        "pause_schedule" => {
            app.automation.pause(id).await.map_err(schedule_error)?;
            json!({"success":true})
        }
        "resume_schedule" => {
            app.automation.resume(id).await.map_err(schedule_error)?;
            json!({"success":true})
        }
        "delete_schedule" => {
            app.automation.delete(id).await?;
            json!({"success":true})
        }
        "run_schedule_once" => app.automation.run_once(id).await.map_err(schedule_error)?,
        "update_schedule" => {
            let mut patch = json!({"id":id});
            for key in ["name", "prompt", "maxRuns"] {
                if let Some(v) = input.get(key) {
                    patch[key] = v.clone();
                }
            }
            if let Some(c) = cadence(&input)? {
                patch["cadence"] = c;
            }
            if input.get("expiresIn").is_some() && input["clearExpires"] == true {
                return Err(input_error(
                    "Specify at most one of expiresIn or clearExpires",
                ));
            }
            if let Some(v) = text(&input, "expiresIn") {
                patch["expiresAt"] = expires(v)?;
            } else if input["clearExpires"] == true {
                patch["expiresAt"] = Value::Null;
            }
            let mut config = json!({});
            if let Some(p) = trimmed(&input, "provider") {
                let (p, m) = provider_model(p)?;
                config["provider"] = json!(p);
                if let Some(m) = m {
                    if input.get("model") == Some(&Value::Null) {
                        return Err(input_error("provider specifies a model but model is null"));
                    }
                    if let Some(other) = text(&input, "model")
                        && other.trim() != m
                    {
                        return Err(input_error("Conflicting model values provided"));
                    }
                    config["model"] = json!(m);
                }
            }
            for (from, to) in [("model", "model"), ("mode", "modeId"), ("cwd", "cwd")] {
                if let Some(v) = input.get(from) {
                    config[to] = v.clone();
                }
            }
            if config.as_object().is_some_and(|v| !v.is_empty()) {
                patch["newAgentConfig"] = config;
            }
            app.automation.update(&patch).await?
        }
        _ => return Err(input_error(format!("PSESS tool not found: {name}"))),
    };
    Ok(result(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_and_heartbeats_have_distinct_catalogs() {
        let bound = definitions(true);
        assert_eq!(bound.len(), 2);
        assert_eq!(bound[0]["name"], "create_heartbeat");
        assert_eq!(bound[1]["name"], "delete_heartbeat");
        assert_eq!(
            bound[0]["inputSchema"]["required"],
            json!(["prompt", "cron"])
        );
        assert!(
            bound[0]["inputSchema"]["properties"]
                .get("agentId")
                .is_none()
        );
        assert!(
            bound[0]["inputSchema"]["properties"]
                .get("provider")
                .is_none()
        );

        let owner = definitions(false);
        let names = owner
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "create_schedule",
                "list_schedules",
                "update_schedule",
                "inspect_schedule",
                "pause_schedule",
                "resume_schedule",
                "delete_schedule",
                "schedule_logs",
                "run_schedule_once",
            ],
        );
        assert_eq!(
            owner[0]["inputSchema"]["required"],
            json!(["prompt", "cron", "provider"]),
        );
    }

    #[test]
    fn list_summaries_preserve_schedule_state_without_prompts_or_run_payloads() {
        let full = json!({
            "id":"abcd1234","name":"Nightly","status":"paused",
            "cadence":{"type":"cron","expression":"0 0 * * *","timezone":"UTC"},
            "nextRunAt":null,"lastRunAt":"2026-11-13T00:00:00Z",
            "pausedAt":"2026-11-13T01:00:00Z","expiresAt":null,"maxRuns":4,
            "prompt":"private prompt","createdAt":"yesterday","updatedAt":"today",
            "target":{"type":"new-agent","config":{
                "provider":"codex","model":"gpt-5.4","cwd":"/project","modeId":"default",
                "isolation":"local","systemPrompt":"private system","mcpServers":{"private":{}},
                "providerOptions":{"large":"payload"}
            }},
            "runs":[
                {"status":"running","output":"large"},
                {"status":"succeeded","output":"large"},
                {"status":"failed","error":"retained by inspect"}
            ]
        });
        let compact = list_summary(full.clone());
        for key in [
            "id",
            "name",
            "status",
            "cadence",
            "nextRunAt",
            "lastRunAt",
            "pausedAt",
            "expiresAt",
            "maxRuns",
        ] {
            assert_eq!(compact[key], full[key], "{key}");
        }
        assert_eq!(compact["runCount"], 3);
        assert_eq!(compact["completedRunCount"], 2);
        assert_eq!(
            compact["detail"],
            json!({
                "tool":"inspect_schedule","arguments":{"id":"abcd1234"}
            })
        );
        assert_eq!(
            compact["target"]["config"],
            json!({
                "provider":"codex","model":"gpt-5.4","cwd":"/project",
                "modeId":"default","isolation":"local"
            })
        );
        assert!(compact.get("prompt").is_none());
        assert!(compact.get("runs").is_none());
        // Creation still returns all configuration and the prompt, minus run history.
        let created = summary(full.clone());
        assert_eq!(created["prompt"], full["prompt"]);
        assert_eq!(created["target"], full["target"]);
        assert!(created.get("runs").is_none());
        assert_eq!(list_summary(json!({"id":"empty","runs":[]}))["runCount"], 0);
    }
    #[test]
    fn update_cadence_rejects_inconsistent_selectors() {
        assert!(cadence(&json!({"cron":"* * * * *","every":"1m"})).is_err());
        assert!(cadence(&json!({"timezone":"UTC"})).is_err());
    }
    #[test]
    fn provider_model_retains_model_slashes() {
        assert_eq!(
            provider_model("openrouter/vendor/model").unwrap(),
            ("openrouter", Some("vendor/model"))
        );
    }
}
