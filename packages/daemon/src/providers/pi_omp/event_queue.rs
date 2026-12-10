use super::transport::Transport;
use crate::agent::event_stage::EventStage;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct State {
    stage: Option<EventStage>,
    // Includes the batch the pump has taken out of `stage` but not yet delivered.
    pumping: bool,
    failure: Option<String>,
}
struct Shared {
    state: Mutex<State>,
    changed: Notify,
    writers: AtomicUsize,
    direct: mpsc::WeakSender<Value>,
    consumer_gone: CancellationToken,
    runtime: Weak<Transport>,
}
pub(super) struct Sender(Arc<Shared>);
impl Clone for Sender {
    fn clone(&self) -> Self {
        self.0.writers.fetch_add(1, Ordering::Relaxed);
        Self(self.0.clone())
    }
}
impl Drop for Sender {
    fn drop(&mut self) {
        self.0.writers.fetch_sub(1, Ordering::AcqRel);
        self.0.changed.notify_one();
    }
}
impl Sender {
    pub(super) async fn send(&self, event: Value) -> Result<()> {
        if self.0.consumer_gone.is_cancelled() {
            bail!("Provider event consumer closed");
        }
        let mut state = self.0.state.lock().await;
        if let Some(error) = &state.failure {
            return Err(anyhow!(error.clone()));
        }
        let event = if state.pumping {
            event
        } else {
            let Some(output) = self.0.direct.upgrade() else {
                bail!("Provider event consumer closed");
            };
            match output.try_send(event) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    bail!("Provider event consumer closed")
                }
                Err(mpsc::error::TrySendError::Full(event)) => {
                    state.pumping = true;
                    self.0.changed.notify_one();
                    event
                }
            }
        };
        if let Err(error) = state
            .stage
            .get_or_insert_with(EventStage::default)
            .push(event)
            .await
        {
            let message = format!("Provider event spool failed: {error}");
            state.failure = Some(message.clone());
            drop(state);
            self.0.changed.notify_one();
            if let Some(runtime) = self.0.runtime.upgrade() {
                runtime.event_queue_failed(&message);
            }
            return Err(anyhow!(message));
        }
        Ok(())
    }
}

/// Only the delivery pump waits for the event consumer. The stdout reader can
/// continue resolving ACKs and host controls while ordinary events spill in FIFO
/// order using the same bounded-memory spool as admission staging.
///
/// Delivery has its own lifetime: transport cancellation stops the process but
/// never abandons accepted frames. The pump ends only after every writer (the
/// stdout reader and the exit waiter, whose process_exit is terminal) is gone
/// and the spool is drained, or after the consumer closes.
pub(super) fn channel(runtime: Weak<Transport>) -> (Sender, mpsc::Receiver<Value>) {
    // The spool, not another large frame-count-only queue, owns the backlog.
    let (output, receiver) = mpsc::channel(1);
    let shared = Arc::new(Shared {
        state: Mutex::new(State::default()),
        changed: Notify::new(),
        writers: AtomicUsize::new(1),
        direct: output.downgrade(),
        consumer_gone: CancellationToken::new(),
        runtime,
    });
    let delivery = shared.clone();
    tokio::spawn(async move {
        let _consumer = delivery.consumer_gone.clone().drop_guard();
        if let Err(error) = pump(&delivery, &output).await {
            let message = format!("Provider event delivery failed: {error}");
            if let Some(runtime) = delivery.runtime.upgrade() {
                runtime.event_queue_failed(&message);
            }
            // A terminal delivery error is not silently converted into an empty
            // history. Retain it until the consumer drains or closes.
            let _ = output
                .send(json!({"type":"process_exit","error":message}))
                .await;
        }
    });
    (Sender(shared), receiver)
}
async fn pump(shared: &Shared, output: &mpsc::Sender<Value>) -> Result<()> {
    loop {
        let changed = shared.changed.notified();
        let stage = {
            let mut state = shared.state.lock().await;
            if let Some(error) = &state.failure {
                return Err(anyhow!(error.clone()));
            }
            if let Some(stage) = state.stage.take() {
                Some(stage)
            } else {
                state.pumping = false;
                if shared.writers.load(Ordering::Acquire) == 0 {
                    return Ok(());
                }
                None
            }
        };
        let Some(stage) = stage else {
            tokio::select! { _ = output.closed() => return Ok(()), _ = changed => {} }
            continue;
        };
        let mut replay = stage.replay().await?;
        loop {
            let batch = replay.next_batch().await?;
            if batch.is_empty() {
                break;
            }
            for event in batch {
                if output.send(event).await.is_err() {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_events_cannot_overtake_a_batch_waiting_for_receiver_space() {
        let (tx, mut rx) = channel(Weak::new());
        for n in 0..3 {
            tx.send(json!(n)).await.unwrap();
        }
        tokio::task::yield_now().await;
        assert_eq!(rx.recv().await.unwrap(), 0);
        tx.send(json!(3)).await.unwrap();
        drop(tx);
        for n in 1..4 {
            assert_eq!(rx.recv().await.unwrap(), n);
        }
        assert!(rx.recv().await.is_none());
    }
}
