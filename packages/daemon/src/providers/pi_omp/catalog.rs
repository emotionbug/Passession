use psess_protocol::providers::{ProviderMode, omp_definition, valid_omp_effort};
use serde_json::{Value, json};
use std::collections::HashMap;
pub fn capabilities(omp: bool, mcp: bool) -> Value {
    let mut result = json!({"supportsStreaming":true,"supportsSessionPersistence":true,"supportsSessionListing":true,"supportsDynamicModes":true,"supportsMcpServers":mcp,"supportsReasoningStream":true,"supportsToolInvocations":true,"supportsRewindConversation":true,"supportsRewindFiles":false,"supportsRewindBoth":false});
    if omp {
        result["supportsNativePaseoTools"] = json!(true);
        // `/btw` answers beside the turn; clients may give it a surface of its own.
        result["supportsSideQuestions"] = json!(true);
    }
    result
}
/// A destructive conversation rewind is only offered when canonical history can
/// replay its result from a persisted native session file. History-only and
/// unpersisted (`--no-session`) sessions cannot, so they do not advertise it.
pub fn session_capabilities(omp: bool, mcp: bool, replayable: bool) -> Value {
    let mut result = capabilities(omp, mcp);
    if !replayable {
        result["supportsRewindConversation"] = json!(false);
    }
    result
}
pub(super) fn modes(omp: bool) -> &'static [ProviderMode] {
    if omp { &omp_definition().modes } else { &[] }
}
// COMPAT(ompFastSupport): added in v0.13.81, remove after 2027-06-19 once the OMP floor is 19.8.3.
// Older OMP versions don't report support. Even an unsupported model can
// inherit an enabled preference, which the operator must be able to clear.
pub(super) fn can_set_fast(state: &Value, enabled: bool) -> bool {
    state["fastModeEnabled"].is_boolean()
        && state["fastModeActive"].is_boolean()
        && (!enabled || state["fastModeSupported"] != false)
}

pub fn features(state: &Value) -> Vec<Value> {
    let mut features = Vec::new();
    if can_set_fast(state, state["fastModeEnabled"] != true) {
        let mut feature = json!({"type":"toggle","id":"fast_mode","label":"Fast","icon":"zap","value":state["fastModeEnabled"]});
        if state["fastModeEnabled"] == true && state["fastModeActive"] != true {
            feature["description"] = json!("Fast is enabled but is not active for this model.");
            feature["tooltip"] = feature["description"].clone();
        } else if state["fastModeSupported"] == false {
            feature["tooltip"] = json!("This model uses Fast independently of the setting.");
        }
        features.push(feature);
    }
    if let Some(enabled) = state["planModeEnabled"].as_bool() {
        features.push(json!({"type":"toggle","id":"omp_plan_mode","label":"Plan mode","icon":"list-todo","value":enabled}));
    }
    features
}

const SESSION_FLAGS: &[&str] = &[
    "fastModeSupported",
    "fastModeActive",
    "extendedContextEnabled",
    "computerActive",
    "dictationAvailable",
    "advisorEnabled",
];

pub(super) fn session_changed(before: &Value, after: &Value) -> bool {
    SESSION_FLAGS
        .iter()
        .copied()
        .chain(["fastModeEnabled", "planModeEnabled", "advisors"])
        .any(|key| before[key] != after[key])
}

pub(super) fn add_session_info(info: &mut Value, state: &Value) {
    let mut status = Value::Null;
    for &key in SESSION_FLAGS {
        if let Some(value) = state[key].as_bool() {
            status[key] = Value::Bool(value);
        }
    }
    if let Some(advisors) = state["advisors"].as_array() {
        status["advisors"] = Value::Array(
            advisors
                .iter()
                .filter_map(|row| {
                    let mut advisor =
                        json!({"name":row["name"].as_str()?,"status":row["status"].as_str()?});
                    if let Some(id) = model_id(&row["model"]) {
                        advisor["model"] = Value::String(id);
                    }
                    Some(advisor)
                })
                .collect(),
        );
    }
    if !status.is_null() {
        info["extra"]["ompSession"] = status;
    }
}
pub fn model_id(model: &Value) -> Option<String> {
    Some(format!(
        "{}/{}",
        model["provider"].as_str()?,
        model["id"].as_str()?
    ))
}
// Pi has a fixed ladder and an optional per-level map. OMP publishes its
// own sliders: never cap them at the last level known to this build.
const PI_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(super) fn valid_thinking(level: &str, omp: bool) -> bool {
    if omp {
        valid_omp_effort(level)
    } else {
        PI_LEVELS.contains(&level)
    }
}

pub(super) fn thinking_options<'a>(
    levels: impl Iterator<Item = &'a str>,
    default: Option<&str>,
) -> Vec<Value> {
    let mut options = Vec::new();
    for id in levels.filter(|id| valid_omp_effort(id)) {
        if options.iter().any(|row: &Value| row["id"] == id) {
            continue;
        }
        let mut label = id.replace(['-', '_'], " ");
        label[..1].make_ascii_uppercase();
        let mut option = json!({"id":id,"label":label});
        if Some(id) == default {
            option["isDefault"] = json!(true);
        }
        options.push(option);
    }
    options
}

pub(super) async fn omp_models(
    runtime: &super::transport::Transport,
    provider: &str,
    models: &[Value],
    probe: bool,
) -> anyhow::Result<Vec<Value>> {
    let mut picker = if models.iter().any(|m| m["reasoning"] == true) {
        runtime
            .request(json!({"type":"get_model_picker","limit":models.len()}))
            .await?
    } else {
        Value::Null
    };
    fn key(model: &Value) -> Option<(&str, &str)> {
        Some((model["provider"].as_str()?, model["id"].as_str()?))
    }
    if !probe {
        // A live account refresh updates the workspace catalog, not other
        // agents' defaults. The slider value is projected from this session.
        for row in picker["rows"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
        {
            row.remove("current");
            row.remove("thinkingLevel");
        }
    }
    let sliders: HashMap<_, _> = picker["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| Some((key(row)?, row)))
        .collect();
    Ok(models
        .iter()
        .filter_map(|m| {
            let row = sliders.get(&key(m)?).copied();
            Some(model(m, provider, true, row))
        })
        .collect())
}

// OMP's scalar rates date from catalog construction. A cached model may
// already have crossed a price change when the picker reads it.
fn omp_list_cost(cost: &Value) -> &Value {
    let Some(rates) = cost["timeBased"]["effectiveRates"].as_array() else {
        return cost;
    };
    let now = chrono::Utc::now().timestamp_millis();
    rates
        .iter()
        .filter_map(|rate| Some((rate["effectiveFrom"].as_i64()?, rate)))
        .filter(|(from, _)| *from <= now)
        .max_by_key(|(from, _)| *from)
        .map_or(cost, |(_, rate)| rate)
}

pub(super) fn model(model: &Value, provider: &str, omp: bool, slider: Option<&Value>) -> Value {
    let native = model["provider"].as_str().unwrap_or("");
    let id = model["id"].as_str().unwrap_or("");
    let name = model["name"]
        .as_str()
        .unwrap_or(id)
        .rsplit('/')
        .find(|v| !v.is_empty())
        .unwrap_or(id);
    let label = name
        .replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let label = label
        .split_once(": ")
        .map_or(label.as_str(), |(_, label)| label)
        .trim();
    let mut result = json!({"provider":provider,"id":format!("{native}/{id}"),"label":label,"description":format!("{native}/{id}"),"metadata":{"provider":native,"modelId":id}});
    if omp {
        // get_available_models carries the resolved catalog facts, even for models
        // missing from get_model_picker. Its overContext flag is session-specific.
        if let Some(window) = model["contextWindow"].as_u64().filter(|n| *n > 0) {
            result["contextWindowMaxTokens"] = window.into();
        }
        let metadata = &mut result["metadata"];
        if model["remoteCompaction"]["enabled"] == true {
            metadata["ompRemoteCompaction"] = true.into();
        }
        if model["pricingStatus"] == "included" {
            metadata["ompIncludedInPlan"] = true.into();
            // A nonzero card here is a reference price, never session spend.
            // Project only the two displayed legs, not the native model or endpoints.
            let cost = omp_list_cost(&model["cost"]);
            if let (Some(input), Some(output)) = (cost["input"].as_f64(), cost["output"].as_f64())
                && input >= 0.0
                && output >= 0.0
                && (input > 0.0 || output > 0.0)
            {
                metadata["ompListPriceUsdPerMillion"] = json!({"input":input,"output":output});
            }
        }
        if slider.is_some_and(|row| row["current"] == true) {
            result["isDefault"] = json!(true);
        }
    }
    if model["reasoning"] != true {
        return result;
    }
    if omp {
        let thinking = &model["thinking"];
        let default = slider
            .and_then(|row| row["thinkingLevel"].as_str())
            .or_else(|| thinking["defaultLevel"].as_str());
        let options = if let Some(row) = slider {
            // A disabled slider has no `thinking`, not a default ladder.
            thinking_options(
                row["thinking"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
                default,
            )
        } else if let Some(efforts) = thinking["efforts"].as_array().filter(|v| !v.is_empty()) {
            // A scoped picker can omit a model. Only expose the efforts
            // actually declared for it until the live selector list arrives.
            thinking_options(efforts.iter().filter_map(Value::as_str), default)
        } else {
            return result;
        };
        if let Some(selected) = options.iter().find(|o| o["isDefault"] == true) {
            result["defaultThinkingOptionId"] = selected["id"].clone();
        }
        if !options.is_empty() {
            result["thinkingOptions"] = Value::Array(options);
        }
        return result;
    }
    let supported: Vec<&str> = PI_LEVELS
        .into_iter()
        .filter(|level| {
            let mapped = model["thinkingLevelMap"].get(*level);
            mapped != Some(&Value::Null) && (!matches!(*level, "xhigh" | "max") || mapped.is_some())
        })
        .collect();
    let default = supported
        .iter()
        .copied()
        .find(|v| matches!(*v, "medium" | "high" | "xhigh" | "max"))
        .or_else(|| supported.last().copied())
        .unwrap_or("off");
    result["thinkingOptions"] = json!(
        supported
            .into_iter()
            .map(|level| {
                let (label, description) = match level {
                    "off" => ("Off", "No extra reasoning"),
                    "minimal" => ("Minimal", "Light reasoning"),
                    "low" => ("Low", "Faster reasoning"),
                    "medium" => ("Medium", "Balanced reasoning"),
                    "high" => ("High", "Deeper reasoning"),
                    "xhigh" => ("XHigh", "Very deep reasoning"),
                    _ => ("Max", "Extreme reasoning"),
                };
                let mut option = json!({"id":level,"label":label,"description":description});
                if level == default {
                    option["isDefault"] = json!(true);
                }
                option
            })
            .collect::<Vec<_>>()
    );
    result["defaultThinkingOptionId"] = json!(default);
    result
}

fn todo_hint(command: &Value) -> String {
    // Passession supplies edit; expand/collapse only control OMP's terminal HUD.
    let mut hint = String::from("[edit [phase.task new text]");
    if let Some(verbs) = command["subcommands"].as_array().filter(|v| !v.is_empty()) {
        for verb in verbs {
            if let Some(name) = verb["name"].as_str()
                && !matches!(name, "" | "edit" | "expand" | "collapse" | "help" | "?")
            {
                hint.push('|');
                hint.push_str(name);
            }
        }
    } else if let Some(native) = command["input"]["hint"].as_str().filter(|s| !s.is_empty()) {
        hint.push('|');
        hint.push_str(native);
    }
    hint.push_str("|help]");
    hint
}

pub fn commands(native: &[Value], omp: bool) -> Vec<Value> {
    let mut result = vec![
        json!({"name":"compact","description":"Manually compact the session context","argumentHint":"[instructions]","kind":"command"}),
        json!({"name":"autocompact","description":"Toggle automatic context compaction","argumentHint":"[on|off|toggle]","kind":"command"}),
    ];
    if omp {
        result.extend([json!({"name":"steer","description":"Steer the active OMP turn","argumentHint":"<message>","kind":"command"}),json!({"name":"follow-up","description":"Queue a follow-up message for OMP","argumentHint":"<message>","kind":"command"})]);
        result.extend(super::session::omp_controls::COMMANDS.iter().map(|(name, description, hint)| {
            json!({"name":name,"description":description,"argumentHint":hint,"kind":"command"})
        }));
    }
    for command in native {
        let Some(name) = command["name"].as_str() else {
            continue;
        };
        if omp
            && (super::session::omp_controls::identity_block(name, "").is_some()
                || matches!(name, "compact-cancel" | "pause" | "resume")
                || (command["source"] != "builtin"
                    && super::session::omp_controls::reload_name(name).is_some())
                || super::session::omp_controls::COMMANDS
                    .iter()
                    .any(|(command, _, _)| *command == name))
        {
            continue;
        }
        let existing = result.iter().position(|v| v["name"] == name);
        let todo;
        let hint = if omp && name == "todo" && command["source"] == "builtin" {
            todo = todo_hint(command);
            Some(todo.as_str())
        } else if omp {
            command.pointer("/input/hint").and_then(Value::as_str)
        } else {
            None
        }
        .or_else(|| existing.and_then(|i| result[i]["argumentHint"].as_str()))
        .unwrap_or("");
        let mapped = json!({"name":name,"description":command["description"].as_str().or(command["source"].as_str()).unwrap_or("command"),"argumentHint":hint,"kind":if command["source"]=="skill" {"skill"} else {"command"}});
        if let Some(index) = existing {
            result[index] = mapped;
        } else {
            result.push(mapped);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_support_limits_enabling_not_disabling_or_legacy_models() {
        let mut state = json!({"fastModeEnabled":false,"fastModeActive":false});
        assert!(can_set_fast(&state, true));
        assert_eq!(features(&state)[0]["id"], "fast_mode");
        state["fastModeSupported"] = json!(false);
        for active in [false, true] {
            state["fastModeActive"] = json!(active);
            state["fastModeEnabled"] = json!(false);
            assert!(!can_set_fast(&state, true));
            assert!(features(&state).is_empty());
            state["fastModeEnabled"] = json!(true);
            assert!(can_set_fast(&state, false));
            assert_eq!(features(&state)[0]["value"], true);
            assert!(features(&state)[0]["tooltip"].is_string());
        }
    }

    #[test]
    fn session_status_exposes_only_attached_advisor_models_and_known_fields() {
        let state = json!({"advisorEnabled":true, "computerActive":false, "dictationAvailable":true,
            "extendedContextEnabled":true, "advisors":[
                {"name":"review","status":"quota_exhausted","model":{"provider":"p","id":"m","headers":"private"}},
                {"name":"second","status":"no_model","configuration":"private"}]});
        let mut info = json!({});
        add_session_info(&mut info, &json!({}));
        assert!(info.get("extra").is_none());
        add_session_info(&mut info, &state);
        assert_eq!(
            info["extra"]["ompSession"],
            json!({"advisorEnabled":true,
            "computerActive":false,"dictationAvailable":true,"extendedContextEnabled":true,
            "advisors":[{"name":"review","status":"quota_exhausted","model":"p/m"},
                {"name":"second","status":"no_model"}]})
        );
    }

    #[test]
    fn only_omp_offers_side_questions_including_for_history_only_sessions() {
        assert_eq!(capabilities(true, true)["supportsSideQuestions"], true);
        assert_eq!(
            session_capabilities(true, true, false)["supportsSideQuestions"],
            true
        );
        assert!(
            capabilities(false, false)
                .get("supportsSideQuestions")
                .is_none()
        );
    }

    #[test]
    fn todo_hints_follow_the_runtime_without_advertising_terminal_controls() {
        let hints = |command| {
            commands(&[command], true)
                .into_iter()
                .find(|c| c["name"] == "todo")
                .unwrap()["argumentHint"]
                .clone()
        };
        assert_eq!(
            hints(json!({"name":"todo","source":"builtin","subcommands":[
                {"name":"edit"},{"name":"expand"},{"name":"copy"},{"name":"import"},
                {"name":"collapse"},{"name":"archive"},{"name":"help"}
            ]})),
            "[edit [phase.task new text]|copy|import|archive|help]"
        );
        assert_eq!(
            hints(json!({"name":"todo","source":"builtin","input":{"hint":"<verb>"}})),
            "[edit [phase.task new text]|<verb>|help]"
        );
        assert_eq!(
            hints(json!({"name":"todo","source":"extension","input":{"hint":"<list>"}})),
            "<list>"
        );
    }

    #[test]
    fn omp_plan_facts_use_the_available_model_without_exposing_native_configuration() {
        let native = json!({
            "id":"vendor/one","provider":"gateway","reasoning":false,
            "pricingStatus":"included","cost":{"input":0.15,"output":0.6,"cacheRead":0.003,"cacheWrite":0},
            "contextWindow":1_048_576,"maxContextWindow":2_000_000,"maxTokens":8192,
            "headers":{"Authorization":"private"},"remoteCompaction":{"enabled":true,"endpoint":"private"}
        });
        let entry = model(&native, "custom", true, None);
        assert_eq!(entry["id"], "gateway/vendor/one");
        assert_eq!(entry["contextWindowMaxTokens"], 1_048_576);
        assert_eq!(
            entry["metadata"],
            json!({
                "provider":"gateway","modelId":"vendor/one","ompIncludedInPlan":true,
                "ompListPriceUsdPerMillion":{"input":0.15,"output":0.6},"ompRemoteCompaction":true
            })
        );
        assert!(!entry.to_string().contains("private"));
        let pi = model(&native, "pi", false, None);
        assert_eq!(
            pi["metadata"],
            json!({"provider":"gateway","modelId":"vendor/one"})
        );
        assert!(pi.get("contextWindowMaxTokens").is_none());
    }

    #[test]
    fn omp_plan_prices_use_the_latest_due_card_not_the_cached_or_future_rates() {
        let mut native = json!({
            "id":"one","provider":"gateway","pricingStatus":"included",
            "cost":{"input":1,"output":2,"timeBased":{"effectiveRates":[
                {"effectiveFrom":2,"input":3,"output":6},
                {"effectiveFrom":8_640_000_000_000_000_i64,"input":4,"output":8},
                {"effectiveFrom":1,"input":2,"output":4}
            ]}}
        });
        let entry = model(&native, "omp", true, None);
        assert_eq!(
            entry["metadata"]["ompListPriceUsdPerMillion"],
            json!({"input":3.0,"output":6.0})
        );
        native["cost"]["timeBased"]["effectiveRates"][0] =
            json!({"effectiveFrom":2,"input":0,"output":0});
        let entry = model(&native, "omp", true, None);
        assert!(entry["metadata"].get("ompListPriceUsdPerMillion").is_none());
    }

    #[test]
    fn omp_plan_inclusion_is_explicit_and_independent_of_a_valid_rate_card() {
        let mut native = json!({"id":"one","provider":"gateway","cost":{"input":2,"output":10},
            "remoteCompaction":{"enabled":false},"contextWindow":0});
        let entry = model(&native, "omp", true, Some(&json!({"overContext":true})));
        assert_eq!(
            entry["metadata"],
            json!({"provider":"gateway","modelId":"one"})
        );
        assert!(entry.get("contextWindowMaxTokens").is_none());

        native["pricingStatus"] = json!("included");
        for cost in [
            Value::Null,
            json!({"input":0,"output":0}),
            json!({"input":1}),
            json!({"input":-1,"output":10}),
            json!({"input":"2","output":10}),
        ] {
            native["cost"] = cost;
            let entry = model(&native, "omp", true, None);
            assert_eq!(entry["metadata"]["ompIncludedInPlan"], true);
            assert!(entry["metadata"].get("ompListPriceUsdPerMillion").is_none());
        }
    }

    #[test]
    fn omp_scoped_out_models_use_only_their_declared_efforts_and_default() {
        let entry = model(
            &json!({
                "id":"one","provider":"local","reasoning":true,
                "thinking":{"mode":"effort","efforts":["low","high"],"defaultLevel":"high"}
            }),
            "omp",
            true,
            None,
        );
        let options = entry["thinkingOptions"].as_array().unwrap();
        assert_eq!(
            options
                .iter()
                .map(|o| o["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["low", "high"]
        );
        assert_eq!(entry["defaultThinkingOptionId"], "high");
    }

    #[test]
    fn omp_slider_owns_the_order_and_default_even_for_new_efforts() {
        let native = json!({"id":"one","provider":"local","reasoning":true,
            "thinking":{"efforts":["low","high"],"defaultLevel":"high"}});
        let slider = json!({"thinking":["auto","off","persistent","deep-focus","off","--bad",""],
            "thinkingLevel":"deep-focus","current":true});
        let entry = model(&native, "custom", true, Some(&slider));
        let ids: Vec<_> = entry["thinkingOptions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| option["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["auto", "off", "persistent", "deep-focus"]);
        assert_eq!(entry["defaultThinkingOptionId"], "deep-focus");
        assert_eq!(entry["thinkingOptions"][3]["label"], "Deep focus");
        assert!(
            model(&native, "custom", true, Some(&json!({})))
                .get("thinkingOptions")
                .is_none()
        );
    }
}
