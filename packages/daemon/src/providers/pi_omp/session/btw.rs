//! OMP answers a side question outside the main agent loop. Only the latest
//! turn of a topic is live; the full record also contains every earlier reply.
use super::{Inner, Result, Value, ensure, json};
use anyhow::Context;
use std::fmt::Write;

#[derive(Default)]
pub(super) struct Btw {
    running: Option<Box<Question>>,
    recent: Option<String>,
}

struct Question {
    id: String,
    index: usize,
    question: String,
    answer: String,
    dirty: bool,
}

fn latest(record: &Value) -> &Value {
    record["followUps"]
        .as_array()
        .and_then(|turns| turns.last())
        .unwrap_or(record)
}

impl Question {
    fn call_id(&self) -> String {
        format!("omp-btw:{}:{}", self.id, self.index)
    }

    fn event(&self, provider: &str, status: &str, error: Option<&str>) -> Value {
        json!({"type":"timeline","provider":provider,"item":{
            "type":"tool_call","callId":self.call_id(),
            "name":"BTW","status":status,"error":error,"daemonOwned":true,
            "metadata":{"synthetic":true,"outOfBand":true,"source":"omp_btw","recordId":self.id},
            "detail":{"type":"plain_text","icon":"sparkles","label":self.question,"text":self.answer}
        }})
    }
}

impl Btw {
    pub(super) fn running(&self) -> bool {
        self.running.is_some()
    }

    pub(super) fn pending(&self) -> bool {
        self.running.as_ref().is_some_and(|q| q.dirty)
    }

    pub(super) fn poll(&mut self, provider: &str) -> Option<Value> {
        let q = self.running.as_mut().filter(|q| q.dirty)?;
        q.dirty = false;
        Some(q.event(provider, "running", None))
    }

    fn cancel_command(&self, expected: &str) -> Result<Value> {
        let q = self
            .running
            .as_ref()
            .filter(|q| q.call_id() == expected)
            .context("That side question is no longer running")?;
        Ok(json!({"type":"btw_cancel","recordId":q.id}))
    }

    pub(super) fn interrupt(&mut self, provider: &str) -> Option<Value> {
        self.running
            .take()
            .map(|q| q.event(provider, "canceled", None))
    }

    /// Only the first pending delta needs to wake the shared mapper timer.
    pub(super) fn delta(&mut self, frame: &Value) -> bool {
        let Some(q) = self.running.as_mut() else {
            return false;
        };
        let Some(delta) = frame["delta"].as_str().filter(|s| !s.is_empty()) else {
            return false;
        };
        if frame["recordId"] != q.id {
            return false;
        }
        q.answer.push_str(delta);
        !std::mem::replace(&mut q.dirty, true)
    }

    pub(super) fn record(&mut self, provider: &str, record: &Value) -> Option<Value> {
        let id = record["id"].as_str()?;
        let index = record["followUps"].as_array().map_or(0, Vec::len);
        let turn = latest(record);
        let status = match turn["status"].as_str()? {
            "running" => {
                self.running = Some(Box::new(Question {
                    id: id.to_owned(),
                    index,
                    question: turn["question"].as_str()?.to_owned(),
                    answer: turn["answer"].as_str().unwrap_or_default().to_owned(),
                    dirty: false,
                }));
                return Some(self.running.as_ref()?.event(provider, "running", None));
            }
            "complete" => "completed",
            "cancelled" | "interrupted" => "canceled",
            "error" => "failed",
            _ => return None,
        };
        let mut q = self.running.take_if(|q| q.id == id && q.index == index)?;
        // The final snapshot can revise the streamed text. It wins immediately,
        // even when the last few deltas have not yet reached the display timer.
        if let Some(answer) = turn["answer"].as_str() {
            answer.clone_into(&mut q.answer);
        }
        let event = q.event(provider, status, turn["error"].as_str());
        self.recent = Some(q.id);
        Some(event)
    }
}

impl Inner {
    async fn btw_records(&self) -> Result<Vec<Value>> {
        let mut history = self
            .runtime()?
            .request(json!({"type":"get_btw_history"}))
            .await?;
        history
            .get_mut("records")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .context("OMP did not report side questions")
    }

    pub(super) async fn ask_btw(&self, args: &str, reply: bool) -> Result<()> {
        let _gate = self.lock_operation().await?;
        // OMP 19.8.3 defaults an omitted `inject` to the host setting. The
        // operator chooses what to send to the main agent, also on replies.
        let mut command = json!({"type":"btw","inject":false});
        let mut question = args;
        if reply {
            let id = if let Some(topic) = args.strip_prefix('@') {
                let (id, body) = topic
                    .split_once(char::is_whitespace)
                    .context("Usage: /btw-reply [@topic] <question>")?;
                ensure!(!id.is_empty(), "Missing /btw topic");
                question = body.trim_start();
                id.to_owned()
            } else {
                let recent = self.state.lock().unwrap().btw.recent.clone();
                match recent {
                    Some(id) => id,
                    // A resumed session hasn't seen a live record yet. OMP lists
                    // by creation time, not by the time of the last follow-up.
                    None => self
                        .btw_records()
                        .await?
                        .iter()
                        .max_by_key(|record| latest(record)["updatedAt"].as_u64())
                        .and_then(|record| record["id"].as_str())
                        .context("No side questions yet. Start one with /btw <question>.")?
                        .to_owned(),
                }
            };
            command["recordId"] = Value::String(id);
        }
        command["question"] = Value::String(question.to_owned());
        // The ACK follows the running record, not the entire model turn.
        self.runtime()?.request(command).await?;
        Ok(())
    }

    pub(super) async fn stop_btw(&self, expected: Option<&str>) -> Result<bool> {
        // OMP checks the topic, not the follow-up index. Keep a new ask from
        // reusing that topic between the local call check and cancellation.
        let _gate = if expected.is_some() {
            Some(self.lock_operation().await?)
        } else {
            None
        };
        let command = match expected {
            Some(call) => self.state.lock().unwrap().btw.cancel_command(call)?,
            None => json!({"type":"btw_cancel"}),
        };
        let result = self.runtime()?.request(command).await?;
        let cancelled = result["cancelled"]
            .as_bool()
            .context("OMP did not confirm side question cancellation")?;
        ensure!(
            cancelled || expected.is_none(),
            "That side question is no longer running"
        );
        Ok(cancelled)
    }

    pub(super) async fn btw_history(&self, topic: Option<&str>) -> Result<String> {
        let _gate = self.lock_operation().await?;
        let records = self.btw_records().await?;
        if let Some(topic) = topic {
            let topic = topic.strip_prefix('@').unwrap_or(topic);
            let record = records
                .iter()
                .find(|r| r["id"] == topic)
                .context("Unknown /btw topic")?;
            let mut text = format!("BTW @{topic}");
            for turn in
                std::iter::once(record).chain(record["followUps"].as_array().into_iter().flatten())
            {
                write!(
                    text,
                    "\n\n{} · {}\n{}",
                    turn["question"].as_str().unwrap_or_default(),
                    turn["status"].as_str().unwrap_or_default(),
                    turn["answer"].as_str().unwrap_or_default()
                )?;
                if let Some(error) = turn["error"].as_str() {
                    write!(text, "\n{error}")?;
                }
            }
            return Ok(text);
        }
        if records.is_empty() {
            return Ok("No side questions yet. Start one with /btw <question>.".into());
        }
        let mut text =
            String::from("Side questions · /btw-history @topic · /btw-reply [@topic] <question>");
        for record in records {
            let id = record["id"].as_str().context("Missing /btw topic ID")?;
            let title = record["question"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default();
            write!(
                text,
                "\n@{id} · {} · {title}",
                latest(&record)["status"].as_str().unwrap_or_default()
            )?;
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_btw_stop_rejects_a_previous_answer_even_on_the_same_topic() {
        let mut side = Btw::default();
        let mut record = json!({"id":"a","question":"initial","status":"running"});
        let first = side.record("omp", &record).unwrap();
        record["status"] = json!("complete");
        side.record("omp", &record).unwrap();
        record["followUps"] = json!([{"question":"more?","status":"running"}]);
        let reply = side.record("omp", &record).unwrap();
        let current = reply["item"]["callId"].as_str().unwrap();
        assert!(
            side.cancel_command(first["item"]["callId"].as_str().unwrap())
                .is_err()
        );
        assert!(side.cancel_command("omp-btw:b:1").is_err());
        assert_eq!(
            side.cancel_command(current).unwrap(),
            json!({"type":"btw_cancel","recordId":"a"})
        );
        record["followUps"][0]["status"] = json!("cancelled");
        let stopped = side.record("omp", &record).unwrap();
        assert_eq!(stopped["item"]["callId"], current);
        assert_eq!(stopped["item"]["status"], "canceled");
        assert!(side.cancel_command(current).is_err());
    }

    #[test]
    fn omp_btw_terminal_replaces_buffered_text_without_reopening_a_previous_reply() {
        let mut side = Btw::default();
        let mut record = json!({"id":"a","question":"initial","answer":"old","status":"complete",
            "followUps":[{"question":"more?","status":"running","answer":""}]});
        let start = side.record("omp", &record).unwrap();
        assert_eq!(start["item"]["detail"]["label"], "more?");
        assert!(!side.delta(&json!({"recordId":"other","delta":"wrong"})));
        assert!(side.delta(&json!({"recordId":"a","delta":"part"})));
        assert!(!side.delta(&json!({"recordId":"a","delta":"ial"})));
        assert_eq!(
            side.poll("omp").unwrap()["item"]["detail"]["text"],
            "partial"
        );
        assert!(side.poll("omp").is_none());
        assert!(side.delta(&json!({"recordId":"a","delta":" draft"})));
        let mut stale = record.clone();
        stale["followUps"] = json!([]);
        assert!(side.record("omp", &stale).is_none());
        record["followUps"][0] =
            json!({"status":"error","answer":"revised","error":"model offline"});
        let done = side.record("omp", &record).unwrap();
        assert_eq!(done["item"]["callId"], start["item"]["callId"]);
        assert_eq!(done["item"]["detail"]["text"], "revised");
        assert_eq!(done["item"]["status"], "failed");
        assert_eq!(done["item"]["error"], "model offline");
        assert!(side.poll("omp").is_none());
        assert!(!side.delta(&json!({"recordId":"a","delta":"late"})));
        assert!(!side.running());
    }
}
