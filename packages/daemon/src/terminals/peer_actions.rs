use super::{TerminalService, peer_command};
use crate::transport::RequestContext;
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::{
    path::{Component, Path, PathBuf},
    sync::atomic::Ordering,
};

const MAX_KEYS: usize = 16 * 1024;
const MAX_COMMAND: usize = 32 * 1024;
const PERFORM: &str = "terminal.peer.perform.request";
const REVIEW: &str = "terminal.peer.review.request";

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
    ensure!(
        origin.is_live(),
        "Terminal peer operation source disconnected"
    );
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
                    .map(|flag| {
                        flag.as_bool()
                            .ok_or_else(|| anyhow!("literal must be a boolean"))
                    })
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
                        timeout
                            .as_u64()
                            .filter(|n| (1..=120).contains(n))
                            .ok_or_else(|| {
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
    let fields = value
        .as_object()
        .ok_or_else(|| anyhow!("Expected an object"))?;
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
        .ok_or_else(|| {
            anyhow!("Invalid {field}: expected nonblank text of at most {max_bytes} bytes")
        })
}

/// Reject symlink aliases and parent traversal instead of changing the supplied
/// cwd. Windows' canonical path may add a verbatim prefix.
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
    ensure!(
        same,
        "Terminal peer cwd must be canonical (not a symlink alias)"
    );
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

    pub(super) async fn handle_peer_request(&self, context: &RequestContext) -> Result<()> {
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

    // COMPAT(peerTerminalReview): old CLIs list reviews; added in v0.13.61, remove after 2027-06-30
    fn review_peer(&self, context: &RequestContext, message: &Value) -> Result<Value> {
        only_fields(message, &["type", "requestId", "id", "decision"])?;
        require_operator(context)?;
        ensure!(
            !self.shutting_down.load(Ordering::Acquire),
            "Terminal service is shutting down"
        );
        match (message.get("id"), message.get("decision")) {
            (None, None) => Ok(json!({"pending":[]})),
            (Some(_), Some(_)) => bail!("Remote terminal requests no longer wait for review"),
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
                    ensure!(
                        !table.read_only.contains(terminal_id),
                        "Script terminals are read-only"
                    );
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
    #[cfg(unix)]
    use crate::transport::SourceConfig;
    #[cfg(unix)]
    use std::{
        collections::BTreeMap,
        sync::{Arc, RwLock, Weak},
    };
    #[cfg(unix)]
    use tokio_util::sync::CancellationToken;
    #[cfg(unix)]
    use uuid::Uuid;

    #[cfg(unix)]
    fn origin(action: Value, permissions: &[&str]) -> RequestContext {
        let (context, _) = RequestContext::attach_test_host_channel(SourceConfig {
            id: Uuid::new_v4().to_string(),
            session_id: Uuid::new_v4().to_string(),
            client_id: "fixture-client".into(),
            capabilities: json!({"owned_subscriptions":true}),
            principal: json!({"kind":"owner","id":"owner","sourceId":"trusted-fixture-actor"}),
            permissions: Arc::new(RwLock::new(
                permissions.iter().map(|p| (*p).to_owned()).collect(),
            )),
            routed: true,
            app_version: None,
            cancel: CancellationToken::new(),
        });
        context.for_request(json!({"type":PERFORM,"requestId":"origin-request","action":action}))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn routed_perform_kills_immediately_only_with_workspace_write() {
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
        let action = json!({"kind":"kill_terminal","terminalId":terminal.id});
        let denied = origin(action.clone(), &["workspace.read"]);
        let error = service.perform_peer(&denied).await.unwrap_err();
        assert!(error.to_string().contains("workspace.write"));
        assert!(!terminal.is_exited());
        assert!(service.get(&terminal.id).await.is_ok());

        let allowed = origin(action, &["workspace.write"]);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            service.perform_peer(&allowed),
        )
        .await
        .expect("A routed terminal operation must complete without review")
        .unwrap();
        assert_eq!(result, json!({"success":true}));
        assert!(terminal.is_exited());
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
        assert!(matches!(
            Action::parse(&action).unwrap(),
            Action::Send {
                keys: " ",
                literal: false,
                ..
            }
        ));
        let action = json!({"kind":"run_command","cwd":"/fixture","command":"  one\n two \n"});
        assert!(matches!(
            Action::parse(&action).unwrap(),
            Action::Run {
                command: "  one\n two \n",
                timeout_seconds: 30,
                ..
            }
        ));
    }
}
