use super::{Field, Value, j, json, lines, tr};

pub(super) struct Plan {
    pub focus: Field,
    pub provider: String,
    pub model: String,
    pub selecting: bool,
    pub request: Option<String>,
    pub data: Value,
    pub editing: Option<usize>,
    pub revising: bool,
}

impl Plan {
    pub(super) fn stops(&self) -> &[Value] {
        j::array(&self.data["delta"], "stops")
    }

    pub(super) fn is_edit(&self, card: &Value) -> bool {
        self.revising
            && card["id"]
                .as_u64()
                .zip(self.data["nextId"].as_u64())
                .is_some_and(|(id, next)| id < next)
    }

    pub(super) fn new() -> Self {
        Self {
            focus: Field::new("", &tr("missions.focus")).multiline(),
            provider: String::new(),
            model: String::new(),
            selecting: false,
            request: None,
            data: Value::Null,
            editing: None,
            revising: false,
        }
    }
}

pub(super) fn needs_files(task: &Value) -> bool {
    task["lane"] == "blocked"
        && j::array(task, "attempts")
            .last()
            .is_some_and(|a| a["expansion"]["status"] == "pending")
}

pub(super) fn forecast(delta: &Value) -> Option<String> {
    let [before, after] = j::array(delta, "forecast") else {
        return None;
    };
    let change = |key: &str| Some(after[key].as_f64()? - before[key].as_f64()?);
    let seconds = change("seconds")
        .map(|d| format!("{d:+.0}"))
        .unwrap_or_else(|| "—".into());
    let tokens = change("tokens")
        .map(|d| format!("{d:+.0}"))
        .unwrap_or_else(|| "—".into());
    let cost = change("usd")
        .map(|d| format!("{d:+.3}"))
        .unwrap_or_else(|| "—".into());
    Some(super::tr_args(
        "missions.revisedForecast",
        &[("seconds", &seconds), ("tokens", &tokens), ("usd", &cost)],
    ))
}

pub(super) fn check_lines(text: &str) -> Value {
    Value::Array(
        text.lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Value::from)
            .collect(),
    )
}

pub(super) fn scope_text(spec: &Value) -> String {
    if j::array(spec, "scopes").is_empty() {
        tr("missions.readOnly")
    } else {
        format!("{}\n{}", tr("missions.scopes"), lines(spec, "scopes"))
    }
}

pub(super) fn control_target(task: &Value) -> Value {
    // A queued retry's last attempt belongs to an older wave. Never cancel it.
    let current = j::array(task, "attempts")
        .last()
        .filter(|_| task["lane"] == "running");
    json!({"id":task["id"], "wave":task["wave"], "workerId":current.map(|a| &a["agentId"]),
        "expectedTurnId":current.map(|a| &a["turnId"])})
}

// Preview IDs start at the board's next unused ID. Never drop a prerequisite or
// rebind it to a different card just because the user omitted a step.
pub(super) fn drop_card(plan: &mut Value, index: usize) -> bool {
    let revision = plan["delta"].is_object();
    let next = plan["nextId"].as_u64().unwrap_or_default();
    let Some(cards) = plan["cards"].as_array_mut() else {
        return false;
    };
    let Some(id) = cards.get(index).and_then(|row| row["id"].as_u64()) else {
        return false;
    };
    // Keeping the original card leaves its ID and all dependencies intact.
    if revision && id < next {
        cards.remove(index);
        plan["delta"]["forecast"] = Value::Null;
        return true;
    }
    if (!revision && cards.len() == 1)
        || cards.iter().any(|row| {
            j::array(&row["spec"], "depends")
                .iter()
                .any(|dep| *dep == id)
        })
    {
        return false;
    }
    cards.remove(index);
    for card in cards {
        if let Some(n) = card["id"].as_u64().filter(|n| *n > id) {
            card["id"] = json!(n - 1);
        }
        if let Some(deps) = card["spec"]["depends"].as_array_mut() {
            for dep in deps {
                if let Some(n) = dep.as_u64().filter(|n| *n > id) {
                    *dep = json!(n - 1);
                }
            }
        }
    }
    if revision {
        plan["delta"]["forecast"] = Value::Null;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_steps_do_not_rebind_existing_or_proposed_prerequisites() {
        let mut plan = json!({"cards":[
            {"id":11,"spec":{"depends":[]}},
            {"id":12,"spec":{"depends":[5]}},
            {"id":13,"spec":{"depends":[5,12]}}
        ]});
        assert!(!drop_card(&mut plan, 1));
        assert!(drop_card(&mut plan, 0));
        assert_eq!(plan["cards"][1]["spec"]["depends"], json!([5, 11]));
        assert_eq!(plan["cards"][0]["id"], 11);
    }

    #[test]
    fn retaining_an_original_card_does_not_renumber_future_work() {
        let mut plan = json!({"delta":{"stops":[]},"nextId":8,"cards":[{"id":3,"spec":{}},{"id":8,"spec":{"depends":[3]}}]});
        assert!(drop_card(&mut plan, 0));
        assert_eq!(plan["cards"], json!([{"id":8,"spec":{"depends":[3]}}]));
    }
    #[test]
    fn bulk_stop_does_not_target_previous_turn_during_retry() {
        let mut card = json!({"id":1,"wave":"new","lane":"backlog","attempts":[{"agentId":"old", "turnId":"stale"}]});
        assert!(control_target(&card)["workerId"].is_null());
        card["lane"] = json!("running");
        assert_eq!(control_target(&card)["expectedTurnId"], "stale");
    }
}
