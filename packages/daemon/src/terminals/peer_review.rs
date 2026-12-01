use super::{TerminalService, peer_command};
use crate::transport::RequestContext;
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
    sync::{Mutex, atomic::Ordering},
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};
use uuid::Uuid;

const REVIEW_WINDOW: Duration = Duration::from_secs(120);
const MAX_PENDING: usize = 32;
const MAX_KEYS: usize = 16 * 1024;
const MAX_COMMAND: usize = 32 * 1024;
const PERFORM: &str = "terminal.peer.perform.request";
const REVIEW: &str = "terminal.peer.review.request";

#[derive(Clone, Copy, Debug)]
enum Decision {
    Approve,
    Deny,
}

struct Pending {
    // The request context owns the immutable wire message. Review and execution
    // both use that message, with no action data accepted from the reviewer.
    origin: RequestContext,
    deadline: Instant,
    decision: oneshot::Sender<Decision>,
}

impl Pending {
    fn available(&self, now: Instant) -> bool {
        now < self.deadline && !self.decision.is_closed() && require_origin(&self.origin).is_ok()
    }
}

#[derive(Default)]
struct QueueState {
    pending: BTreeMap<Uuid, Pending>,
    closed: bool,
}

#[derive(Default)]
pub(super) struct Queue(Mutex<QueueState>);

struct RemoveOnDrop<'a> {
    queue: &'a Queue,
    id: Uuid,
}

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        self.queue.0.lock().unwrap().pending.remove(&self.id);
    }
}

impl Queue {
    async fn wait(&self, origin: &RequestContext) -> Result<()> {
        let deadline = Instant::now() + REVIEW_WINDOW;
        let (decision, receiver) = oneshot::channel();
        let _remove = {
            let mut state = self.0.lock().unwrap();
            ensure!(!state.closed, "Terminal service is shutting down");
            require_origin(origin)?;
            perform_request(origin)?;
            let pending = &mut state.pending;
            ensure!(pending.len() < MAX_PENDING, "Too many pending terminal reviews");
            let id = loop {
                let id = Uuid::new_v4();
                if !pending.contains_key(&id) {
                    break id;
                }
            };
            pending.insert(
                id,
                Pending {
                    origin: origin.clone(),
                    deadline,
                    decision,
                },
            );
            RemoveOnDrop { queue: self, id }
        };
        let cancel = origin.cancellation();
        tokio::select! { biased;
            _ = cancel.cancelled() => bail!("Terminal review source disconnected"),
            decision = receiver => match decision {
                Ok(Decision::Approve) => require_origin(origin),
                Ok(Decision::Deny) => bail!("Destination operator denied the terminal request"),
                Err(_) => bail!("Terminal review closed without approval"),
            },
            _ = tokio::time::sleep_until(deadline) => bail!("Terminal review expired"),
        }
    }

    fn list(&self, reviewer: &RequestContext) -> Result<Value> {
        let state = self.0.lock().unwrap();
        require_operator(reviewer)?;
        ensure!(!state.closed, "Terminal service is shutting down");
        let now = Instant::now();
        let mut result = json!({"pending":[]});
        result["pending"] = Value::Array(
            state
                .pending
                .iter()
                .filter(|(_, pending)| pending.available(now))
                .map(|(id, pending)| {
                    json!({
                        "id": id,
                        "source": pending.origin.actor_source_id(),
                        "action": pending.origin.request().expect("queued perform request")["action"],
                    })
                })
                .collect(),
        );
        Ok(result)
    }

    fn decide(&self, reviewer: &RequestContext, id: Uuid, decision: Decision) -> Result<Value> {
        let mut state = self.0.lock().unwrap();
        require_operator(reviewer)?;
        ensure!(!state.closed, "Terminal service is shutting down");
        // Check origin authority and the deadline under the lock that consumes
        // the request, so two reviewers cannot both submit a decision.
        ensure!(
            state
                .pending
                .get(&id)
                .is_some_and(|pending| pending.available(Instant::now())),
            "Terminal review is no longer pending"
        );
        state
            .pending
            .remove(&id)
            .unwrap()
            .decision
            .send(decision)
            .map_err(|_| anyhow!("Terminal review is no longer pending"))?;
        Ok(json!({"accepted":true}))
    }

    pub(super) fn close(&self) {
        let mut state = self.0.lock().unwrap();
        state.closed = true;
        state.pending.clear();
    }
}

fn perform_request(context: &RequestContext) -> Result<&Value> {
    context
        .request()
        .filter(|request| request["type"] == PERFORM)
        .ok_or_else(|| anyhow!("Terminal peer operation has no owned perform request"))
}

fn require_origin(origin: &RequestContext) -> Result<()> {
    ensure!(
        origin.is_host_channel() && origin.is_routed(),
        "Terminal peer operations require a connected host route"
    );
    ensure!(origin.is_live(), "Terminal review source disconnected");
    ensure!(
        origin.allows("workspace.write"),
        "Terminal peer operations require workspace.write"
    );
    Ok(())
}

fn require_operator(context: &RequestContext) -> Result<()> {
    let permissions = context.source.permissions.read().unwrap();
    ensure!(
        context.is_live()
            && !context.is_routed()
            && !context.is_host_channel()
            && context.is_authenticated_owner()
            && context.principal()["kind"] == "owner"
            && permissions.contains("access.manage")
            && permissions.contains("workspace.write"),
        "Terminal review requires an authenticated destination owner with access.manage and workspace.write"
    );
    Ok(())
}

#[derive(Debug)]
enum Action<'a> {
    Create {
        cwd: &'a str,
        name: Option<&'a str>,
    },
    Send {
        terminal_id: &'a str,
        keys: &'a str,
        literal: bool,
    },
    Kill {
        terminal_id: &'a str,
    },
    Run {
        cwd: &'a str,
        command: &'a str,
        timeout_seconds: u64,
    },
}

impl<'a> Action<'a> {
    fn parse(value: &'a Value) -> Result<Self> {
        match value["kind"].as_str() {
            Some("create_terminal") => {
                only_fields(value, &["kind", "cwd", "name"])?;
                Ok(Self::Create {
                    cwd: required_text(value, "cwd", 4096)?,
                    name: value
                        .get("name")
                        .map(|name| text(name, "name", 256))
                        .transpose()?,
                })
            }
            Some("send_terminal_keys") => {
                only_fields(value, &["kind", "terminalId", "keys", "literal"])?;
                let keys = value["keys"]
                    .as_str()
                    .filter(|keys| !keys.is_empty() && keys.len() <= MAX_KEYS)
                    .ok_or_else(|| anyhow!("Invalid keys: expected 1 to {MAX_KEYS} bytes"))?;
                let literal = value
                    .get("literal")
                    .map(|flag| flag.as_bool().ok_or_else(|| anyhow!("literal must be a boolean")))
                    .transpose()?
                    .unwrap_or(false);
                Ok(Self::Send {
                    terminal_id: required_text(value, "terminalId", 256)?,
                    keys,
                    literal,
                })
            }
            Some("kill_terminal") => {
                only_fields(value, &["kind", "terminalId"])?;
                Ok(Self::Kill {
                    terminal_id: required_text(value, "terminalId", 256)?,
                })
            }
            Some("run_command") => {
                only_fields(value, &["kind", "cwd", "command", "timeoutSeconds"])?;
                let timeout_seconds = value
                    .get("timeoutSeconds")
                    .map(|timeout| {
                        timeout.as_u64().filter(|n| (1..=120).contains(n)).ok_or_else(|| {
                            anyhow!("timeoutSeconds must be an integer from 1 to 120")
                        })
                    })
                    .transpose()?
                    .unwrap_or(30);
                Ok(Self::Run {
                    cwd: required_text(value, "cwd", 4096)?,
                    command: required_text(value, "command", MAX_COMMAND)?,
                    timeout_seconds,
                })
            }
            _ => bail!("Unknown terminal peer action"),
        }
    }

    fn cwd(&self) -> Option<&str> {
        match self {
            Self::Create { cwd, .. } | Self::Run { cwd, .. } => Some(cwd),
            _ => None,
        }
    }
}

fn only_fields(value: &Value, allowed: &[&str]) -> Result<()> {
    let fields = value.as_object().ok_or_else(|| anyhow!("Expected an object"))?;
    ensure!(
        fields.keys().all(|key| allowed.contains(&key.as_str())),
        "Unexpected terminal peer request field"
    );
    Ok(())
}

fn required_text<'a>(value: &'a Value, field: &str, max_bytes: usize) -> Result<&'a str> {
    text(&value[field], field, max_bytes)
}

fn text<'a>(value: &'a Value, field: &str, max_bytes: usize) -> Result<&'a str> {
    value
        .as_str()
        .filter(|text| text.len() <= max_bytes && !text.contains('\0') && !text.trim().is_empty())
        .ok_or_else(|| anyhow!("Invalid {field}: expected nonblank text of at most {max_bytes} bytes"))
}

/// Keep cwd exactly as reviewed, never follow a symlink or parent traversal to an
/// unreviewed location. Windows' canonical path may add a verbatim prefix.
pub(super) async fn canonical_cwd(cwd: &Path) -> Result<PathBuf> {
    ensure!(
        cwd.is_absolute() && !cwd.components().any(|part| part == Component::ParentDir),
        "Terminal peer cwd must be an absolute destination path without parent traversal"
    );
    let canonical = tokio::fs::canonicalize(cwd)
        .await
        .map_err(|_| anyhow!("Terminal peer cwd must be an existing destination directory"))?;
    #[cfg(windows)]
    let same = crate::projects::store::equivalent_paths(
        &cwd.to_string_lossy(),
        &canonical.to_string_lossy(),
    );
    #[cfg(not(windows))]
    let same = cwd == canonical.as_path();
    ensure!(same, "Terminal peer cwd must be canonical (not a symlink alias)");
    ensure!(
        tokio::fs::metadata(&canonical).await?.is_dir(),
        "Terminal peer cwd must be an existing destination directory"
    );
    Ok(canonical)
}

impl TerminalService {
    pub(super) fn ensure_peer_perform(&self, context: &RequestContext) -> Result<()> {
        require_origin(context)?;
        ensure!(
            !self.shutting_down.load(Ordering::Acquire),
            "Terminal service is shutting down"
        );
        Ok(())
    }

    pub(super) async fn handle_peer_review(&self, context: &RequestContext) -> Result<()> {
        let message = context
            .request()
            .ok_or_else(|| anyhow!("Terminal peer operation has no owned request"))?;
        let request_id = required_text(message, "requestId", 128)?;
        let (reply, result) = match message["type"].as_str() {
            Some(PERFORM) => (
                "terminal.peer.perform.response",
                self.perform_peer(context).await,
            ),
            Some(REVIEW) => (
                "terminal.peer.review.response",
                self.review_peer(context, message),
            ),
            _ => bail!("Unknown terminal peer request"),
        };
        if !context.is_live() {
            return Ok(());
        }
        let mut reply = json!({
            "type":reply,
            "payload":{"requestId":request_id,"result":null,"error":null}
        });
        match result {
            Ok(result) => reply["payload"]["result"] = result,
            Err(error) => reply["payload"]["error"] = Value::String(error.to_string()),
        }
        context.send(reply).await
    }

    fn review_peer(&self, context: &RequestContext, message: &Value) -> Result<Value> {
        only_fields(message, &["type", "requestId", "id", "decision"])?;
        match (message.get("id"), message.get("decision")) {
            (None, None) => self.peer_reviews.list(context),
            (Some(id), Some(decision)) => {
                let id = Uuid::parse_str(text(id, "id", 128)?)
                    .map_err(|_| anyhow!("Invalid terminal review ID"))?;
                let decision = match decision.as_str() {
                    Some("approve") => Decision::Approve,
                    Some("deny") => Decision::Deny,
                    _ => bail!("Terminal review decision must be approve or deny"),
                };
                self.peer_reviews.decide(context, id, decision)
            }
            _ => bail!("Terminal review ID and decision must be provided together"),
        }
    }

    async fn perform_peer(&self, context: &RequestContext) -> Result<Value> {
        self.ensure_peer_perform(context)?;
        let message = perform_request(context)?;
        only_fields(message, &["type", "requestId", "action"])?;
        let action = Action::parse(&message["action"])?;
        if let Some(cwd) = action.cwd() {
            canonical_cwd(Path::new(cwd)).await?;
        }
        self.peer_reviews.wait(context).await?;
        self.ensure_peer_perform(context)?;
        match action {
            Action::Create { cwd, name } => {
                let terminal = self
                    .create_request(&json!({"cwd":cwd,"name":name}), Some(context))
                    .await?;
                let info = terminal.info();
                Ok(json!({"id":info["id"],"name":info["name"],"cwd":info["cwd"]}))
            }
            Action::Send {
                terminal_id,
                keys,
                literal,
            } => {
                let terminal = {
                    let table = self.terminals.read().unwrap();
                    ensure!(!table.read_only.contains(terminal_id), "Script terminals are read-only");
                    table
                        .get(terminal_id)
                        .filter(|terminal| !terminal.is_exited())
                        .cloned()
                        .ok_or_else(|| anyhow!("Terminal not found or no longer running"))?
                };
                let keys = if literal {
                    std::borrow::Cow::Borrowed(keys)
                } else {
                    let preamble = terminal.replay_preamble().await?;
                    crate::mcp::encode_terminal_key(keys, &preamble)
                };
                self.ensure_peer_perform(context)?;
                terminal.input(keys.as_bytes()).await?;
                Ok(json!({"success":true}))
            }
            Action::Kill { terminal_id } => {
                self.kill_with_policy(terminal_id, false).await?;
                Ok(json!({"success":true}))
            }
            Action::Run {
                cwd,
                command,
                timeout_seconds,
            } => {
                let cwd = canonical_cwd(Path::new(cwd)).await?;
                self.ensure_peer_perform(context)?;
                peer_command::run(&cwd, command, timeout_seconds, context.cancellation()).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SourceConfig;
    use std::{
        collections::HashSet,
        sync::{Arc, RwLock, Weak},
        task::Poll,
    };
    use tokio_util::sync::CancellationToken;

    fn config(routed: bool, permissions: &[&str]) -> SourceConfig {
        SourceConfig {
            id: Uuid::new_v4().to_string(),
            session_id: Uuid::new_v4().to_string(),
            client_id: "fixture-client".into(),
            capabilities: json!({"owned_subscriptions":true}),
            principal: json!({"kind":"owner","id":"owner","sourceId":"trusted-fixture-actor"}),
            permissions: Arc::new(RwLock::new(
                permissions.iter().map(|p| (*p).to_owned()).collect::<HashSet<_>>(),
            )),
            routed,
            app_version: None,
            cancel: CancellationToken::new(),
        }
    }

    fn origin(action: Value) -> RequestContext {
        let (context, _) = RequestContext::attach_test_host_channel(config(true, &["workspace.write"]));
        context.for_request(json!({"type":PERFORM,"requestId":"origin-request","action":action}))
    }

    fn operator(permissions: &[&str]) -> RequestContext {
        RequestContext::attach_test_authenticated_owner(config(false, permissions)).0
    }

    fn review_id(queue: &Queue, operator: &RequestContext) -> Uuid {
        let list = queue.list(operator).unwrap();
        let pending = list["pending"].as_array().unwrap();
        assert_eq!(pending.len(), 1);
        Uuid::parse_str(pending[0]["id"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn only_a_direct_authenticated_operator_can_release_exact_immutable_action_once() {
        let queue = Queue::default();
        let action = json!({"kind":"run_command","cwd":"/fixture","command":"  printf '\\n'\n# trailing comment\n"});
        let origin = origin(action.clone());
        let no_access_management = operator(&["workspace.write"]);
        let no_workspace_write = operator(&["access.manage"]);
        let operator = operator(&["workspace.write", "access.manage"]);
        let (anonymous, _) = RequestContext::attach(config(false, &["workspace.write", "access.manage"]));
        let (routed, _) = RequestContext::attach_test_host_channel(config(true, &["workspace.write", "access.manage"]));
        let (spoofed_route, _) = RequestContext::attach(config(true, &["workspace.write"]));
        assert!(queue.wait(&spoofed_route).await.is_err());
        assert!(queue.wait(&operator).await.is_err());

        let mut work = Box::pin(queue.wait(&origin));
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        let id = review_id(&queue, &operator);
        assert_eq!(queue.list(&operator).unwrap(), json!({
            "pending":[{"id":id,"source":"trusted-fixture-actor","action":action}]
        }));
        for unauthorized in [&anonymous, &routed, &no_access_management, &no_workspace_write] {
            assert!(queue.list(unauthorized).is_err());
            assert!(queue.decide(unauthorized, id, Decision::Approve).is_err());
        }
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        assert_eq!(queue.decide(&operator, id, Decision::Approve).unwrap(), json!({"accepted":true}));
        assert!(queue.decide(&operator, id, Decision::Approve).is_err());
        assert_eq!(queue.list(&operator).unwrap(), json!({"pending":[]}));
        work.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn review_expires_at_exact_deadline_and_cleans_up() {
        let queue = Queue::default();
        let origin = origin(json!({"kind":"kill_terminal","terminalId":"fixture"}));
        let operator = operator(&["workspace.write", "access.manage"]);
        let mut work = Box::pin(queue.wait(&origin));
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        let id = review_id(&queue, &operator);
        tokio::time::advance(REVIEW_WINDOW).await;
        assert!(queue.decide(&operator, id, Decision::Approve).is_err());
        assert_eq!(work.await.unwrap_err().to_string(), "Terminal review expired");
        assert!(queue.0.lock().unwrap().pending.is_empty());
    }

    #[tokio::test]
    async fn pending_capacity_is_released_by_drop_and_shutdown_cannot_approve() {
        let queue = Queue::default();
        let action = json!({"kind":"kill_terminal","terminalId":"fixture"});
        let origins: Vec<_> = (0..=MAX_PENDING).map(|_| origin(action.clone())).collect();
        let mut waiting = Vec::new();
        for source in &origins[..MAX_PENDING] {
            let mut work = Box::pin(queue.wait(source));
            assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
            waiting.push(work);
        }
        let overflow = origins.last().unwrap();
        assert!(queue.wait(overflow).await.unwrap_err().to_string().contains("Too many"));
        drop(waiting.pop());
        let mut work = Box::pin(queue.wait(overflow));
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        queue.close();
        assert!(work.await.unwrap_err().to_string().contains("without approval"));
        assert!(queue.0.lock().unwrap().pending.is_empty());
    }

    #[tokio::test]
    async fn deny_disconnect_drop_and_revocation_cannot_release_the_action() {
        let queue = Queue::default();
        let operator = operator(&["workspace.write", "access.manage"]);
        let action = json!({"kind":"send_terminal_keys","terminalId":"fixture","keys":"Enter"});

        let request = origin(action.clone());
        let mut work = Box::pin(queue.wait(&request));
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        let id = review_id(&queue, &operator);
        assert_eq!(queue.decide(&operator, id, Decision::Deny).unwrap(), json!({"accepted":true}));
        assert!(work.await.unwrap_err().to_string().contains("denied"));

        let request = origin(action.clone());
        let mut work = Box::pin(queue.wait(&request));
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        let id = review_id(&queue, &operator);
        request.cancellation().cancel();
        assert!(queue.decide(&operator, id, Decision::Approve).is_err());
        assert!(work.await.unwrap_err().to_string().contains("disconnected"));

        let request = origin(action.clone());
        let mut work = Box::pin(queue.wait(&request));
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        let id = review_id(&queue, &operator);
        drop(work);
        assert!(queue.decide(&operator, id, Decision::Approve).is_err());

        let request = origin(action);
        let mut work = Box::pin(queue.wait(&request));
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        let id = review_id(&queue, &operator);
        queue.decide(&operator, id, Decision::Approve).unwrap();
        request.source.permissions.write().unwrap().clear();
        assert!(work.await.unwrap_err().to_string().contains("workspace.write"));
        assert!(queue.0.lock().unwrap().pending.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn perform_rejects_replay_after_deny_and_kills_only_after_approval() {
        use crate::terminals::{CreateTerminal, Terminal};

        let home = tempfile::tempdir().unwrap();
        let service = TerminalService::new(Weak::new());
        let terminal = Terminal::spawn(
            CreateTerminal {
                cwd: home.path().to_path_buf(),
                workspace_id: "fixture".into(),
                name: None,
                command: Some("/bin/sh".into()),
                args: vec![],
                env: BTreeMap::from([
                    ("HOME".into(), home.path().to_string_lossy().into_owned()),
                    ("PATH".into(), "/usr/bin:/bin".into()),
                ]),
                rows: 24,
                cols: 80,
            },
            "fixture-token".into(),
            service.changed.clone(),
        )
        .await
        .unwrap();
        service
            .terminals
            .write()
            .unwrap()
            .insert(terminal.id.clone(), terminal.clone());
        let operator = operator(&["workspace.write", "access.manage"]);
        let action = json!({"kind":"kill_terminal","terminalId":terminal.id});
        let first = origin(action.clone());
        let mut work = Box::pin(service.perform_peer(&first));
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        let first_id = review_id(&service.peer_reviews, &operator);
        service.peer_reviews.decide(&operator, first_id, Decision::Deny).unwrap();
        assert!(work.await.unwrap_err().to_string().contains("denied"));
        assert!(!terminal.is_exited());
        assert!(service.get(&terminal.id).await.is_ok());

        let second = origin(action);
        let mut work = Box::pin(service.perform_peer(&second));
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        let second_id = review_id(&service.peer_reviews, &operator);
        assert_ne!(second_id, first_id);
        assert!(service.peer_reviews.decide(&operator, first_id, Decision::Approve).is_err());
        assert!(matches!(futures_util::poll!(&mut work), Poll::Pending));
        service.peer_reviews.decide(&operator, second_id, Decision::Approve).unwrap();
        assert_eq!(work.await.unwrap(), json!({"success":true}));
        assert!(service.get(&terminal.id).await.is_err());
    }

    #[test]
    fn action_validation_has_no_extra_parameters_or_lossy_normalization() {
        for invalid in [
            json!({"kind":"create_terminal","cwd":"/fixture","command":"not allowed"}),
            json!({"kind":"create_terminal","cwd":"/fixture","env":{}}),
            json!({"kind":"create_terminal","cwd":"/fixture","name":null}),
            json!({"kind":"send_terminal_keys","terminalId":"fixture","keys":""}),
            json!({"kind":"send_terminal_keys","terminalId":"fixture","keys":"é".repeat(MAX_KEYS / 2 + 1)}),
            json!({"kind":"run_command","cwd":"/fixture","command":"\n \t"}),
            json!({"kind":"run_command","cwd":"/fixture","command":"hi\0bye"}),
            json!({"kind":"run_command","cwd":"/fixture","command":"x","timeoutSeconds":121}),
        ] {
            assert!(Action::parse(&invalid).is_err(), "{invalid}");
        }
        let action = json!({"kind":"send_terminal_keys","terminalId":"fixture","keys":" "});
        assert!(matches!(Action::parse(&action).unwrap(), Action::Send { keys: " ", literal: false, .. }));
        let action = json!({"kind":"run_command","cwd":"/fixture","command":"  one\n two \n"});
        assert!(matches!(Action::parse(&action).unwrap(), Action::Run { command: "  one\n two \n", timeout_seconds: 30, .. }));
    }
}
