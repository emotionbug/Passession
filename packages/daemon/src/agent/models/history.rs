//! Retained inspector turns and mission attempts are two views of the same work.
//! Prefer the board for mission identity, including attempts without a worker.
use super::{array, routing, text};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

const MAX_GROUPS: usize = 256;
const MAX_TURNS: usize = 24;
const MISSION: &str = "passession.mission-attempt";

fn counter(value: &Value) -> Option<u64> {
    value
        .as_f64()
        .filter(|v| (0.0..=9_007_199_254_740_991.).contains(v) && v.fract() == 0.)
        .map(|v| v as u64)
}

fn cost(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .filter(|v| (0.0..=1_000_000_000.).contains(v))
}

// Numeric evidence only. OMP emits both start and end notices for a retry.
// Never keep their free-form diagnostics or fallback credentials in a sample.
pub(in crate::agent) fn capture(turn: &mut Value, event: &Value) {
    if let Some(usd) = cost(&event["usage"]["totalCostUsd"]) {
        turn["costUsd"] = json!(usd);
    }
    let meta = &event["item"]["metadata"];
    if turn["endMs"].is_number() || meta["synthetic"] != true {
        return;
    }
    match text(meta, "source") {
        Some("omp_auto_retry_start") if meta["attempt"].is_number() => {
            turn["autoRetries"] = json!(
                turn["autoRetries"]
                    .as_u64()
                    .unwrap_or_default()
                    .saturating_add(1)
            );
        }
        Some("omp_retry_fallback_applied") => turn["mixedModels"] = json!(true),
        _ => {}
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Stats {
    samples: u64,
    completed: u64,
    failed: u64,
    retries: u64,
    time_samples: u64,
    ms: Option<u64>,
    token_samples: u64,
    tokens: Option<u64>,
    cost_samples: u64,
    usd: Option<f64>,
    retry_usd: Option<f64>,
}

#[derive(Default)]
struct Sample {
    ms: Option<u64>,
    tokens: Option<u64>,
    usd: Option<f64>,
    automatic: u64,
    retry: bool,
}

impl Stats {
    fn add(&mut self, outcome: &str, sample: &Sample) {
        self.samples += 1;
        match outcome {
            "completed" | "turn_completed" => self.completed += 1,
            "failed" | "turn_failed" => self.failed += 1,
            _ => {}
        }
        self.retries = self
            .retries
            .saturating_add(sample.automatic)
            .saturating_add(u64::from(sample.retry));
        if let Some(ms) = sample.ms {
            self.time_samples += 1;
            self.ms = Some(self.ms.unwrap_or_default().saturating_add(ms));
        }
        if let Some(tokens) = sample.tokens {
            self.token_samples += 1;
            self.tokens = Some(self.tokens.unwrap_or_default().saturating_add(tokens));
        }
        if let Some(usd) = sample.usd {
            self.cost_samples += 1;
            *self.usd.get_or_insert(0.) += usd;
            if sample.retry {
                *self.retry_usd.get_or_insert(0.) += usd;
            }
        }
    }
}

fn elapsed(start: &Value, end: &Value) -> Option<u64> {
    let duration = end.as_i64()?.checked_sub(start.as_i64()?)?;
    u64::try_from(duration).ok()
}

fn amount(input: &Value, output: &Value) -> Option<u64> {
    counter(input)?.checked_add(counter(output)?)
}

fn kind(labels: &Value) -> &'static str {
    if labels["passession.decision"].is_string() {
        return "decision";
    }
    match text(labels, "passession.team-role") {
        Some("review") => "review",
        Some("implement") => "implement",
        Some("lead") => "lead",
        Some("verify") => "verify",
        Some("explore") => "explore",
        _ => "session",
    }
}

#[derive(Default)]
struct Group {
    all: Stats,
    kinds: BTreeMap<&'static str, Stats>,
}

#[derive(Default)]
pub(super) struct History<'a> {
    groups: BTreeMap<(&'a str, Option<&'a str>), Group>,
    pub cards: Vec<Value>,
    pub partial: bool,
}

impl<'a> History<'a> {
    fn add(
        &mut self,
        provider: &'a str,
        model: Option<&'a str>,
        kind: &'static str,
        outcome: &str,
        sample: &Sample,
    ) {
        let group = self.groups.entry((provider, model)).or_default();
        group.all.add(outcome, sample);
        group.kinds.entry(kind).or_default().add(outcome, sample);
    }

    pub fn metrics(&self) -> Vec<Value> {
        let mut groups = self.groups.iter().collect::<Vec<_>>();
        groups.sort_by_key(|(_, group)| std::cmp::Reverse(group.all.samples));
        groups.into_iter().take(MAX_GROUPS).map(|((provider,model),group)| {
            json!({"provider":provider,"model":model,"stats":group.all,"kinds":group.kinds})
        }).collect()
    }

    pub fn estimate(&self, provider: &str, id: &str, kind: &str) -> (Option<u64>, Option<u64>) {
        let Some(group) = self.groups.get(&(provider, Some(id))) else {
            return (None, None);
        };
        let stats = group.kinds.get(kind).unwrap_or(&group.all);
        (
            stats
                .tokens
                .and_then(|n| n.checked_div(stats.token_samples)),
            stats.ms.and_then(|n| n.checked_div(stats.time_samples)),
        )
    }

    fn session(&mut self, row: &'a Value, provider: &'a str, omp: bool) {
        let kind = kind(&row["labels"]);
        let turns = array(&row["inspectorSamples"]["turns"]);
        self.partial |= turns.len() >= MAX_TURNS || row["snapshotAvailability"].is_string();
        let mut previous = None;
        let mut previous_cost = None;
        for turn in &turns[turns.len().saturating_sub(MAX_TURNS)..] {
            let usage = &turn["usage"];
            let raw = amount(&usage["inputTokens"], &usage["outputTokens"]);
            let usd = cost(&turn["costUsd"]);
            let mut sample = Sample {
                ms: elapsed(&turn["startMs"], &turn["endMs"]),
                tokens: raw,
                usd,
                automatic: turn["autoRetries"].as_u64().unwrap_or_default(),
                retry: false,
            };
            if omp {
                // Session counters, not turn totals. A reset, a missing poll or
                // an unknown first baseline is not a zero-cost turn.
                let raw = raw.filter(|n| *n > 0);
                let usd = usd.filter(|usd| *usd > 0.);
                sample.tokens = raw
                    .zip(previous)
                    .and_then(|(n, base)| n.checked_sub(base))
                    .filter(|n| *n > 0);
                sample.usd = usd
                    .zip(previous_cost)
                    .and_then(|(n, base)| (n > base).then_some(n - base));
                previous = raw;
                previous_cost = usd;
            }
            let Some(outcome) = text(turn, "outcome") else {
                continue;
            };
            let model = text(turn, "model")
                .filter(|id| routing::valid_model(id) && turn["mixedModels"] != true);
            self.add(provider, model, kind, outcome, &sample);
        }
    }

    fn card(
        &mut self,
        task: &'a Value,
        workers: &HashMap<&str, &Value>,
        families: &HashMap<&str, &str>,
    ) {
        let mut stats = Stats::default();
        let attempts = array(&task["attempts"]);
        let tries = task["tries"].as_u64().unwrap_or_default();
        let omitted = tries.saturating_sub(attempts.len() as u64);
        self.partial |= omitted != 0;
        let mut runs = Vec::with_capacity(attempts.len());
        for (i, attempt) in attempts.iter().enumerate() {
            let ordinal = omitted + i as u64 + 1;
            let provider = text(attempt, "provider").unwrap_or_default();
            let turn = text(attempt, "agentId")
                .and_then(|id| workers.get(id))
                .filter(|row| {
                    row["workspaceId"] == task["workspaceId"]
                        && row["cwd"] == task["cwd"]
                        && row["provider"] == provider
                })
                .and_then(|row| {
                    array(&row["inspectorSamples"]["turns"])
                        .iter()
                        .find(|turn| turn["id"].is_string() && turn["id"] == attempt["turnId"])
                });
            let mixed = turn.is_some_and(|t| t["mixedModels"] == true);
            let reported = text(attempt, "reportedModel").filter(|id| routing::valid_model(id));
            let selected = text(attempt, "model").filter(|id| routing::valid_model(id));
            let model = reported.or(selected).filter(|_| !mixed);
            let omp = families.get(provider) == Some(&"omp");
            let sample = Sample {
                ms: elapsed(&attempt["startedAt"], &attempt["finishedAt"]),
                tokens: amount(&attempt["inputTokens"], &attempt["outputTokens"])
                    .filter(|n| !omp || *n > 0),
                usd: cost(&attempt["cost"]).filter(|usd| !omp || *usd > 0.),
                automatic: turn
                    .and_then(|t| t["autoRetries"].as_u64())
                    .unwrap_or_default(),
                retry: ordinal > 1,
            };
            let outcome = text(attempt, "outcome").unwrap_or_default();
            stats.add(outcome, &sample);
            self.add(provider, model, "mission", outcome, &sample);
            runs.push(json!({"ordinal":ordinal,"provider":provider,"model":model,"selected":selected,"reported":reported,"mixed":mixed,
                "startedAt":attempt["startedAt"],"outcome":outcome,"ms":sample.ms,"tokens":sample.tokens,"usd":sample.usd,"automatic":sample.automatic}));
        }
        self.cards.push(json!({"id":task["id"],"title":task["spec"]["title"],"lane":task["lane"],"provider":task["spec"]["provider"],"model":task["spec"]["model"],
            "stats":stats,"tries":tries,"omitted":omitted,"attempts":runs}));
    }
}

pub(super) fn collect<'a>(
    board: &'a Value,
    snapshots: &'a [Value],
    families: &HashMap<&str, &str>,
) -> History<'a> {
    let mut result = History::default();
    let mut workers = HashMap::new();
    let mut native = HashSet::new();
    let mut attempts = HashSet::new();
    for task in array(&board["tasks"]) {
        attempts.extend(
            array(&task["attempts"])
                .iter()
                .filter_map(|a| text(a, "agentId")),
        );
    }
    for row in snapshots {
        let (Some(id), Some(provider)) = (text(row, "id"), text(row, "provider")) else {
            continue;
        };
        if row["labels"][MISSION] == id {
            workers.insert(id, row);
            continue;
        }
        if attempts.contains(id) {
            continue;
        }
        let Some(&family) = families.get(provider) else {
            continue;
        };
        if !matches!(family, "omp" | "codex" | "claude") {
            continue;
        }
        if let Some(session) = text(&row["persistence"], "sessionId")
            && !native.insert((provider, session))
        {
            result.partial = true;
            continue;
        }
        result.session(row, provider, family == "omp");
    }
    for task in array(&board["tasks"]) {
        result.card(task, &workers, families);
    }
    result.partial |= result.groups.len() > MAX_GROUPS;
    result
}
