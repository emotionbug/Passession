//! Mission workers use fresh sessions. Ordinary OMP sessions instead report
//! cumulative counters; the first sample after a gap is only a baseline.
use super::*;
use crate::agent::routing;

#[derive(Default, Clone, Copy, Serialize)]
struct Metric {
    value: Option<f64>,
    count: usize,
}

impl Metric {
    fn include(&mut self, value: Option<f64>) {
        if let Some(value) = value {
            *self.value.get_or_insert(0.) += value;
            self.count += 1;
        }
    }

    fn average(&mut self) {
        if let Some(value) = &mut self.value {
            *value /= self.count as f64;
        }
    }

    fn complete(self, jobs: usize) -> Option<f64> {
        self.value.filter(|_| self.count == jobs)
    }

    fn remaining(&mut self, observed: Option<f64>) {
        self.value = self
            .value
            .zip(observed)
            .and_then(|(mean, used)| (mean > used).then_some(mean - used));
    }
}

#[derive(Default, Clone, Copy, Serialize)]
pub(super) struct Estimate {
    ms: Metric,
    input: Metric,
    output: Metric,
    usd: Metric,
}

impl Estimate {
    // In a wave, wall time is the longest parallel job, not the sum of its workers.
    pub(super) fn parallel(&mut self, worker: &Self) {
        if let Some(ms) = worker.ms.value {
            self.ms.value = Some(self.ms.value.unwrap_or_default().max(ms));
            self.ms.count += 1;
        }
        self.input.include(worker.input.value);
        self.output.include(worker.output.value);
        self.usd.include(worker.usd.value);
    }

    pub(super) fn append(&mut self, wave: &Self) {
        let add = |total: &mut Metric, next: Metric| {
            if let Some(value) = next.value {
                *total.value.get_or_insert(0.) += value;
                total.count += next.count;
            }
        };
        add(&mut self.ms, wave.ms);
        add(&mut self.input, wave.input);
        add(&mut self.output, wave.output);
        add(&mut self.usd, wave.usd);
    }

    pub(super) fn forecast(&self, jobs: usize) -> Value {
        let seconds = self.ms.complete(jobs).map(|ms| (ms / 1000.).ceil() as u64);
        let tokens = self
            .input
            .complete(jobs)
            .zip(self.output.complete(jobs))
            .map(|(i, o)| (i + o).round() as u64);
        json!({"seconds":seconds,"usd":self.usd.complete(jobs),"tokens":tokens})
    }

    fn observe(&mut self, start: Option<i64>, end: Option<i64>, sample: Usage) {
        self.ms.include(elapsed(start, end));
        self.input.include(sample.input);
        self.output.include(sample.output);
        self.usd.include(sample.usd);
    }
}

fn elapsed(start: Option<i64>, end: Option<i64>) -> Option<f64> {
    let ms = end?.checked_sub(start?)?;
    (ms >= 0).then_some(ms as f64)
}

fn tokens(value: Option<f64>) -> Option<f64> {
    value.filter(|n| (0.0..=9_007_199_254_740_991.).contains(n) && n.fract() == 0.)
}

fn usd(value: Option<f64>) -> Option<f64> {
    value.filter(|n| (0.0..=1_000_000_000.).contains(n))
}

#[derive(Default, Clone, Copy)]
struct Usage {
    input: Option<f64>,
    output: Option<f64>,
    usd: Option<f64>,
}

impl Usage {
    fn attempt(run: &Attempt, omp: bool) -> Self {
        let mut sample = Self {
            input: tokens(run.input_tokens),
            output: tokens(run.output_tokens),
            usd: usd(run.cost),
        };
        if omp {
            sample.discard_empty_poll();
        }
        sample
    }

    fn turn(turn: &Value) -> Self {
        Self {
            input: tokens(turn["usage"]["inputTokens"].as_f64()),
            output: tokens(turn["usage"]["outputTokens"].as_f64()),
            usd: usd(turn["costUsd"].as_f64()),
        }
    }

    fn discard_empty_poll(&mut self) {
        if self.input.unwrap_or_default() + self.output.unwrap_or_default() == 0. {
            self.input = None;
            self.output = None;
        }
        self.usd = self.usd.filter(|v| *v > 0.);
    }

    fn delta(self, previous: Self) -> Self {
        let mut change = Self::default();
        if let (Some(input), Some(output), Some(base_in), Some(base_out)) =
            (self.input, self.output, previous.input, previous.output)
            && input >= base_in
            && output >= base_out
        {
            change.input = Some(input - base_in);
            change.output = Some(output - base_out);
        }
        change.usd = self.usd.zip(previous.usd).map(|(now, before)| now - before);
        change.discard_empty_poll();
        change
    }
}

fn turns(row: &Value) -> &[Value] {
    row["inspectorSamples"]["turns"]
        .as_array()
        .map_or(&[], |v| &v[v.len().saturating_sub(24)..])
}

pub(super) struct History<'a> {
    models: HashMap<(&'a str, &'a str), Estimate>,
}

impl<'a> History<'a> {
    pub(super) fn collect(
        board: &'a Board,
        added: &'a [Task],
        snapshots: &'a [Value],
        workspace: &str,
        omp: &HashSet<&str>,
    ) -> Self {
        let mut models = HashMap::<_, Estimate>::new();
        let mut workers = HashMap::new();
        for task in board.tasks.iter().chain(added) {
            let model = task
                .attempts
                .last()
                .filter(|_| task.lane == Lane::Running)
                .and_then(|run| run.reported_model.as_deref())
                .unwrap_or(&task.spec.model);
            models
                .entry((task.spec.provider.as_str(), model))
                .or_default();
            for run in &task.attempts {
                workers.insert(run.agent_id.as_str(), None);
            }
        }
        let mut sessions = Vec::new();
        for row in snapshots {
            let Some(id) = text(row, "id") else { continue };
            if let Some(worker) = workers.get_mut(id) {
                *worker = Some(row);
            } else if row["workspaceId"] == workspace
                && row["internal"] != true
                && row["labels"][LABEL] != id
                && !turns(row).is_empty()
            {
                sessions.push(row);
            }
        }
        for task in &board.tasks {
            for run in task.attempts.iter().filter(|run| {
                run.outcome == Outcome::Completed
                    && !matches!(
                        run.expansion,
                        Some(
                            expansion::Record::Pending { .. }
                                | expansion::Record::Refused
                                | expansion::Record::Approved { .. }
                        )
                    )
            }) {
                let turn = workers[run.agent_id.as_str()]
                    .filter(|row| task.owns(row, &run.agent_id) && row["provider"] == run.provider)
                    .and_then(|row| {
                        turns(row).iter().find(|turn| {
                            turn["id"].is_string() && text(turn, "id") == run.turn_id.as_deref()
                        })
                    });
                if turn.is_some_and(|t| t["mixedModels"] == true) {
                    continue;
                }
                let model = run.reported_model.as_deref().unwrap_or(&run.model);
                if routing::valid_model(model)
                    && let Some(stats) = models.get_mut(&(run.provider.as_str(), model))
                {
                    let is_omp = omp.contains(run.provider.as_str());
                    let mut sample = Usage::attempt(run, is_omp);
                    // The usage poll can land after the board observed completion.
                    if let Some(turn) = turn {
                        let mut late = Usage::turn(turn);
                        if is_omp {
                            late.discard_empty_poll();
                        }
                        sample.input = sample.input.or(late.input);
                        sample.output = sample.output.or(late.output);
                        sample.usd = sample.usd.or(late.usd);
                    }
                    stats.observe(Some(run.started_at), run.finished_at, sample);
                }
            }
        }
        // A provider session can have several host records. Use the newest once.
        let recent = |a: &&Value, b: &&Value| {
            text(b, "lastActivityAt")
                .cmp(&text(a, "lastActivityAt"))
                .then_with(|| text(a, "id").cmp(&text(b, "id")))
        };
        if sessions.len() > 128 {
            sessions.select_nth_unstable_by(128, recent);
            sessions.truncate(128);
        }
        sessions.sort_unstable_by(recent);
        let mut seen = HashSet::new();
        for row in sessions {
            let Some(provider) = text(row, "provider") else {
                continue;
            };
            if let Some(session) = text(&row["persistence"], "sessionId")
                && !seen.insert((provider, session))
            {
                continue;
            }
            let mut previous = Usage::default();
            for turn in turns(row) {
                let mut sample = Usage::turn(turn);
                if omp.contains(provider) {
                    sample.discard_empty_poll();
                    let current = sample;
                    sample = current.delta(previous);
                    previous = current;
                }
                if turn["outcome"] != "turn_completed" || turn["mixedModels"] == true {
                    continue;
                }
                let Some(model) = text(turn, "model").filter(|m| routing::valid_model(m)) else {
                    continue;
                };
                if let Some(stats) = models.get_mut(&(provider, model)) {
                    stats.observe(turn["startMs"].as_i64(), turn["endMs"].as_i64(), sample);
                }
            }
        }
        for estimate in models.values_mut() {
            estimate.ms.average();
            estimate.input.average();
            estimate.output.average();
            estimate.usd.average();
        }
        Self { models }
    }

    pub(super) fn estimate(&self, task: &Task, omp: bool, now: i64) -> Estimate {
        let active = task.attempts.last().filter(|_| task.lane == Lane::Running);
        let model = active
            .and_then(|run| run.reported_model.as_deref())
            .unwrap_or(&task.spec.model);
        let mut estimate = self
            .models
            .get(&(task.spec.provider.as_str(), model))
            .copied()
            .unwrap_or_default();
        if let Some(run) = active {
            let usage = Usage::attempt(run, omp);
            estimate
                .ms
                .remaining(elapsed(Some(run.started_at), Some(now)));
            estimate.input.remaining(usage.input);
            estimate.output.remaining(usage.output);
            estimate.usd.remaining(usage.usd);
        }
        estimate
    }
}
