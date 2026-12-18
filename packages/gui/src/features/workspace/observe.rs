//! Owned daemon subscriptions (Flutter `PsessClient.observe` / `OwnedObservation`) over the
//! core's [`CoreHandle::observe`]: the first snapshot arrives as the observation's
//! `Response`; after a reconnect the core re-subscribes and delivers
//! `subscription.restored` (a fresh snapshot replaces the old one) or `subscription.error`;
//! every routed update carries the observation id in its top-level `observations` list.
//! Dropping an [`Observation`] releases it (`cancel_request`).

use psess_gui_core::{CoreEvent, CoreHandle, RequestId};
use serde_json::Value;

use super::rpc::{RpcError, message, payload, str_of};

/// One item of an observation stream.
#[derive(Debug)]
pub enum ObsEvent<'a> {
    /// The subscription snapshot (`subscriptionId`, snapshot fields). `restored` for every
    /// snapshot after a reconnect.
    Snapshot { payload: &'a Value, restored: bool },
    /// A routed subscription event message (`{type, payload}`).
    Event(&'a Value),
    /// The first start failed; the observation is over.
    Failed(RpcError),
    /// Re-subscribing after a reconnect failed (`subscription.error`).
    RestoreFailed(String),
}

pub struct Observation {
    core: CoreHandle,
    pub id: RequestId,
    pub host_id: String,
    over: bool,
}

impl Observation {
    pub fn start(
        core: &CoreHandle,
        host_id: &str,
        request_type: &str,
        response_type: &str,
        fields: Value,
    ) -> Self {
        let id = core.observe(host_id, message(request_type, fields), response_type);
        Self {
            core: core.clone(),
            id,
            host_id: host_id.to_owned(),
            over: false,
        }
    }

    pub fn receive<'a>(&mut self, event: &'a CoreEvent) -> Option<ObsEvent<'a>> {
        if !observation_ids(event).any(|id| id == self.id) {
            return None;
        }
        self.receive_addressed(event)
    }

    /// The caller selected this observation by id. Host updates still have to match
    /// the owner; the core's response ids are unique across hosts.
    pub(crate) fn receive_addressed<'a>(&mut self, event: &'a CoreEvent) -> Option<ObsEvent<'a>> {
        if self.over {
            return None;
        }
        match event {
            CoreEvent::Response { result, .. } => Some(match result {
                Ok(value) => ObsEvent::Snapshot {
                    payload: payload(value),
                    restored: false,
                },
                Err(error) => {
                    self.over = true;
                    ObsEvent::Failed(RpcError::from_core(error))
                }
            }),
            CoreEvent::HostEvent { host_id, event } if *host_id == self.host_id => {
                Some(match str_of(event, "type") {
                    "subscription.restored" => ObsEvent::Snapshot {
                        payload: payload(event),
                        restored: true,
                    },
                    "subscription.error" => {
                        ObsEvent::RestoreFailed(str_of(payload(event), "error").to_owned())
                    }
                    _ => ObsEvent::Event(event),
                })
            }
            _ => None,
        }
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        if !self.over {
            self.core.cancel_request(&self.id);
        }
    }
}

/// Restore notices may name the same stream in both the envelope and its payload.
pub(crate) fn observation_ids(event: &CoreEvent) -> impl Iterator<Item = &str> {
    let (ids, single): (&[Value], _) = match event {
        CoreEvent::Response { request_id, .. } => (&[], Some(request_id.as_str())),
        CoreEvent::HostEvent { event, .. } => (
            event
                .get("observations")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice),
            payload(event).get("observationId").and_then(Value::as_str),
        ),
        _ => (&[], None),
    };
    ids.iter()
        .filter_map(Value::as_str)
        .filter(move |id| Some(*id) != single)
        .chain(single)
}
