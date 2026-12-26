//! One in-flight registry for all windows. The daemon owns freshness and the
//! account cache; the client only joins identical projections of that cache.
use super::UiContext;
use psess_gui_core::CoreEvent;
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) enum UsageQuery<'a> {
    Host,
    Agent(&'a str),
    Reports(&'a [String]),
}

#[derive(Default)]
pub(crate) struct UsageRequests(Vec<Pending>);

struct Pending {
    host: String,
    query: Value,
    force: bool,
    id: String,
    streamed: Vec<Value>,
}

impl UsageRequests {
    pub(crate) fn observe(&mut self, event: &CoreEvent) {
        if self.0.is_empty() {
            return;
        }
        match event {
            CoreEvent::HostEvent { host_id, event }
                if event["type"] == "usage.list_reports.update" =>
            {
                let payload = &event["payload"];
                if let Some(pending) = self
                    .0
                    .iter_mut()
                    .find(|p| p.host == *host_id && payload["requestId"] == p.id)
                {
                    pending.streamed.push(payload["report"].clone());
                }
            }
            CoreEvent::Response { request_id, .. } => self.0.retain(|p| p.id != *request_id),
            CoreEvent::Connected { host_id, .. } | CoreEvent::Disconnected { host_id, .. } => {
                self.0.retain(|p| p.host != *host_id);
            }
            _ => {}
        }
    }
}

impl UiContext {
    /// A late joiner needs the prefix as well as the remaining wire events:
    /// the terminal response contains completeness, not the list of accounts.
    pub(crate) fn request_usage(
        &mut self,
        host: &str,
        scope: UsageQuery<'_>,
        force: bool,
        analytics: bool,
    ) -> (String, Vec<Value>) {
        let mut query = match scope {
            UsageQuery::Host => json!({}),
            UsageQuery::Agent(id) => json!({"agentId": id}),
            UsageQuery::Reports(ids) => json!({"reportIds": ids}),
        };
        if analytics {
            query["analytics"] = true.into();
        }
        if let Some(pending) = self
            .usage_requests
            .0
            .iter()
            .rev()
            .find(|p| p.host == host && p.query == query && (!force || p.force))
        {
            return (pending.id.clone(), pending.streamed.clone());
        }
        let mut message = query.clone();
        message["type"] = "usage.list_reports.request".into();
        message["requestId"] = uuid::Uuid::new_v4().to_string().into();
        message["forceRefresh"] = force.into();
        let id = self.core.request_with_timeout(
            host,
            message,
            "usage.list_reports.response",
            Some(Duration::from_secs(60)),
        );
        self.usage_requests.0.push(Pending {
            host: host.to_owned(),
            query,
            force,
            id: id.clone(),
            streamed: Vec::new(),
        });
        (id, Vec::new())
    }
}
