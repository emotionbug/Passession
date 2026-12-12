use anyhow::Result;
use serde_json::Value;
use std::sync::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::with_provider;
use crate::providers::api::{AgentSession, EventSink};

/// Closing a profile releases its sender even when a provider keeps a sink.
pub(super) struct EventBridge {
    cancel: CancellationToken,
    destination: Mutex<Option<EventSink>>,
}

impl EventBridge {
    pub(super) fn new(provider: &str, destination: EventSink) -> (Self, EventSink) {
        let sink = destination.for_provider(provider);
        let bridge = Self {
            cancel: sink.cancellation(),
            destination: Mutex::new(Some(destination)),
        };
        (bridge, sink)
    }

    pub(super) fn finish(&self) {
        self.cancel.cancel();
        self.destination.lock().unwrap().take();
    }
}

impl Drop for EventBridge {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn forward(
    provider: &str,
    destination: &EventSink,
    receiver: &mut mpsc::Receiver<Value>,
) -> Result<()> {
    while let Some(event) = receiver.recv().await {
        destination.emit(with_provider(event, provider)).await?;
    }
    Ok(())
}

pub(super) async fn stream_history(
    inner: &dyn AgentSession,
    provider: &str,
    destination: EventSink,
) -> Result<crate::providers::api::HistoryCoverage> {
    let cancel = destination.cancellation().child_token();
    let _cancel_on_exit = cancel.clone().drop_guard();
    let (sink, mut receiver) = EventSink::channel(256, cancel);
    // Join the producer and consumer in this future: success means the complete
    // history has reached its owner, including the final buffered events.
    let (coverage, _) = tokio::try_join!(
        inner.stream_history(sink),
        forward(provider, &destination, &mut receiver)
    )?;
    Ok(coverage)
}
