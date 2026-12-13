use super::{Field, Value, j, json, lines, tr};

pub(super) struct Plan {
    pub focus: Field,
    pub provider: String,
    pub model: String,
    pub selecting: bool,
    pub request: Option<String>,
    pub data: Value,
    pub editing: Option<usize>,
}

impl Plan {
    pub(super) fn new() -> Self {
        Self {
            focus: Field::new("", &tr("missions.focus")).multiline(),
            provider: String::new(),
            model: String::new(),
            selecting: false,
            request: None,
            data: Value::Null,
            editing: None,
        }
    }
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
    let Some(cards) = plan["cards"].as_array_mut() else {
        return false;
    };
    let Some(id) = cards.get(index).and_then(|row| row["id"].as_u64()) else {
        return false;
    };
    if cards.len() == 1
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
    fn bulk_stop_does_not_target_previous_turn_during_retry() {
        let mut card = json!({"id":1,"wave":"new","lane":"backlog","attempts":[{"agentId":"old", "turnId":"stale"}]});
        assert!(control_target(&card)["workerId"].is_null());
        card["lane"] = json!("running");
        assert_eq!(control_target(&card)["expectedTurnId"], "stale");
    }
}
