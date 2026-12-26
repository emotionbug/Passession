//! Panel-local demand for expanded tool bodies. Neither the replica nor its
//! immutable row snapshots ever own a fetched result.

use super::session::{ActionKind, ChatSession, Io, SessionKey};
use psess_gui_core::{RequestId, json_heap_bytes};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::rc::Rc;

const MAX_RECENT: usize = 16;
const MAX_BYTES: usize = 4 << 20;
const MAX_REQUESTS: usize = 4;

pub(super) fn deferred(item: &Value) -> bool {
    item["metadata"]["toolDetailDeferred"] == true
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Failure {
    Offline,
    Unsupported,
    Unavailable,
}

pub(super) enum Body {
    Loading,
    Failed(u64, Failure),
    Ready(Rc<Value>),
}

enum State {
    Queued,
    Pending(RequestId),
    Failed(Failure),
    Ready { entry: Rc<Value>, bytes: usize },
}

struct Slot {
    row: String,
    seq: i64,
    call: String,
    token: u64,
    inline: bool,
    sheet: bool,
    state: State,
}

impl Slot {
    fn matches(&self, source: &Value) -> bool {
        source["seqEnd"] == self.seq && source["item"]["callId"] == self.call
    }

    fn request(
        &self,
        s: &mut ChatSession,
        io: &mut Io,
        epoch: Option<&str>,
    ) -> Result<RequestId, Failure> {
        if !s.connected {
            return Err(Failure::Offline);
        }
        if !io.supports("lazyToolDetails") {
            return Err(Failure::Unsupported);
        }
        let Some(epoch) = epoch.filter(|e| Some(*e) == s.epoch.as_deref() && self.seq > 0) else {
            return Err(Failure::Unavailable);
        };
        let mut fields = json!({"epoch":epoch, "seq":self.seq, "callId":self.call});
        if let Some(child) = &s.key.subagent_id {
            fields["subagentId"] = Value::String(child.clone());
        }
        Ok(s.action(
            io,
            ActionKind::ToolDetail { token: self.token },
            "agent.timeline.tool_detail.request",
            "agent.timeline.tool_detail.response",
            fields,
        ))
    }

    fn accept(&self, key: &SessionKey, epoch: Option<&str>, mut body: Value) -> State {
        let item = &body["item"];
        let matches = body["agentId"] == key.agent_id
            && body["subagentId"].as_str() == key.subagent_id.as_deref()
            && epoch.is_some_and(|epoch| body["epoch"] == epoch)
            && body["seq"] == self.seq
            && body["callId"] == self.call
            && body["error"].is_null()
            && item["type"] == "tool_call"
            && item["callId"] == self.call
            && item["detail"].is_object()
            && !deferred(item);
        if !matches {
            return State::Failed(Failure::Unavailable);
        }
        // Image identity is tied to the Rc containing the image parts.
        let bytes = json_heap_bytes(item);
        let mut entry = Value::Null;
        entry["item"] = body["item"].take();
        State::Ready {
            entry: Rc::new(entry),
            bytes,
        }
    }
}

/// Scoped to one ChatTarget and epoch. Tokens outlive resets so an already
/// dispatched response cannot satisfy a new request for a reused sequence.
#[derive(Default)]
pub(super) struct ToolDetails {
    slots: VecDeque<Slot>,
    next_token: u64,
}

impl ToolDetails {
    pub(super) fn begin_row(&mut self, row: &str) {
        for slot in &mut self.slots {
            if slot.row == row {
                slot.inline = false;
            }
        }
    }

    pub(super) fn begin_sheet(&mut self) {
        for slot in &mut self.slots {
            slot.sheet = false;
        }
    }

    /// Only final paint records demand. Measurement, including the dry pass
    /// over an entire overview group, can read but must never start a fetch.
    pub(super) fn open(&mut self, source: &Value, row: &str, sheet: bool) {
        let mut slot = match self.slots.iter().position(|slot| slot.matches(source)) {
            Some(index) => self.slots.remove(index).unwrap(),
            None => Slot {
                row: row.to_owned(),
                seq: source["seqEnd"].as_i64().unwrap_or_default(),
                call: source["item"]["callId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                token: 0,
                inline: false,
                sheet: false,
                state: State::Queued,
            },
        };
        if slot.row != row {
            row.clone_into(&mut slot.row);
        }
        if sheet {
            slot.sheet = true;
        } else {
            slot.inline = true;
        }
        self.slots.push_front(slot);
    }

    pub(super) fn body(&self, source: &Value) -> Body {
        let Some(slot) = self.slots.iter().find(|slot| slot.matches(source)) else {
            return Body::Loading;
        };
        match &slot.state {
            State::Ready { entry, .. } => Body::Ready(entry.clone()),
            State::Failed(reason) => Body::Failed(slot.token, *reason),
            _ => Body::Loading,
        }
    }

    pub(super) fn retry(&mut self, token: u64) -> Option<&str> {
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| slot.token == token && matches!(slot.state, State::Failed(_)))?;
        slot.state = State::Queued;
        Some(&slot.row)
    }

    pub(super) fn complete(
        &mut self,
        token: u64,
        key: &SessionKey,
        epoch: Option<&str>,
        body: Option<Value>,
    ) -> Option<&str> {
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| slot.token == token && matches!(slot.state, State::Pending(_)))?;
        slot.state = match body {
            Some(body) => slot.accept(key, epoch, body),
            None => State::Failed(Failure::Unavailable),
        };
        Some(&slot.row)
    }

    pub(super) fn clear(&mut self, mut cancel: impl FnMut(&RequestId)) {
        for slot in self.slots.drain(..) {
            if let State::Pending(id) = slot.state {
                cancel(&id);
            }
        }
    }

    /// Retained paint need not run each frame. Keep its subscriptions until
    /// the owner repaints, leaves the portal, or closes its sheet. An oversized
    /// result is displayable, but never retained after the reader leaves it.
    pub(super) fn sweep(
        &mut self,
        sheet_open: bool,
        mounted: impl Fn(&str) -> bool,
        mut invalidate: impl FnMut(&str),
        mut cancel: impl FnMut(&RequestId),
    ) -> usize {
        let mut pending = 0;
        let mut queued = 0;
        let mut recent = 0;
        let mut bytes = 0;
        self.slots.retain_mut(|slot| {
            if slot.inline && !mounted(&slot.row) {
                slot.inline = false;
                invalidate(&slot.row);
            }
            slot.sheet &= sheet_open;
            if slot.inline || slot.sheet {
                pending += usize::from(matches!(slot.state, State::Pending(_)));
                queued += usize::from(matches!(slot.state, State::Queued));
                return true;
            }
            match &slot.state {
                State::Ready { bytes: size, .. }
                    if recent < MAX_RECENT && bytes + size <= MAX_BYTES =>
                {
                    recent += 1;
                    bytes += size;
                    true
                }
                State::Pending(id) => {
                    cancel(id);
                    false
                }
                _ => false,
            }
        });
        queued.min(MAX_REQUESTS.saturating_sub(pending))
    }

    pub(super) fn pump(
        &mut self,
        count: usize,
        s: &mut ChatSession,
        io: &mut Io,
        epoch: Option<&str>,
    ) -> Result<(), Failure> {
        for slot in self
            .slots
            .iter_mut()
            .filter(|slot| matches!(slot.state, State::Queued))
            .take(count)
        {
            self.next_token += 1;
            slot.token = self.next_token;
            slot.state = State::Pending(slot.request(s, io, epoch)?);
        }
        Ok(())
    }

    pub(super) fn reject_queued(&mut self, reason: Failure, mut invalidate: impl FnMut(&str)) {
        for slot in &mut self.slots {
            if matches!(slot.state, State::Queued) {
                self.next_token += 1;
                slot.token = self.next_token;
                slot.state = State::Failed(reason);
                invalidate(&slot.row);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_tool_cache_releases_old_bodies_and_never_retains_oversize_results() {
        let mut cache = ToolDetails::default();
        let source = |seq| json!({"seqEnd":seq, "item":{"callId":"same"}});
        let mut insert = |seq: usize, size: usize| {
            let row = source(seq);
            cache.open(&row, "row", true);
            let entry = Rc::new(json!({"item":{"detail":{"output":"x".repeat(size)}}}));
            let weak = Rc::downgrade(&entry);
            cache.slots[0].state = State::Ready {
                bytes: json_heap_bytes(&entry),
                entry,
            };
            cache.sweep(true, |_| false, |_| unreachable!(), |_| unreachable!());
            assert!(matches!(cache.body(&row), Body::Ready(_)));
            cache.sweep(false, |_| false, |_| unreachable!(), |_| unreachable!());
            weak
        };
        let first = insert(1, 16);
        for seq in 2..=MAX_RECENT {
            insert(seq, 16);
        }
        assert!(first.upgrade().is_some());
        let newest = insert(MAX_RECENT + 1, 16);
        assert!(first.upgrade().is_none());
        let oversize = insert(MAX_RECENT + 2, MAX_BYTES);
        assert!(oversize.upgrade().is_none());
        assert!(newest.upgrade().is_some());
        cache.clear(|_| unreachable!());
        assert!(newest.upgrade().is_none());
    }
}
