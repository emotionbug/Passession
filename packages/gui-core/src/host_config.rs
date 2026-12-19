//! Flutter `HostConfig`: endpoint resolution on top of the SDK target parser, the local socket
//! identity used for credential selection, and hello authentication.
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

use psess_client::transport::target::{Endpoint, Target};
use serde_json::{Value, json};

use crate::CoreError;

pub(crate) struct ResolvedHost {
    pub target: Target,
    pub expected_server_id: Option<String>,
    pub ssh: bool,
    /// The config password, else the endpoint password.
    pub password: Option<String>,
}

pub(crate) fn text<'a>(config: &'a Value, key: &str) -> Option<&'a str> {
    config[key].as_str()
}

pub(crate) fn uses_tailnet(config: &Value) -> bool {
    config["networkMode"] == "tailnet"
}

/// Classifies an auxiliary resource against the host's normalized WebSocket authority.
/// This is the daemon-credential boundary; a tailnet hostname may use other HTTP ports.
pub(crate) fn http_route(config: &Value, resource: &str) -> Result<(bool, bool), CoreError> {
    let resource = url::Url::parse(resource).map_err(|_| invalid())?;
    if !matches!(resource.scheme(), "http" | "https")
        || !resource.username().is_empty()
        || resource.password().is_some()
        || resource.fragment().is_some()
        || resource.host_str().is_none()
    {
        return Err(CoreError::new(
            "HOST_HTTP_URL",
            "Resource URL must be HTTP(S) without credentials or a fragment",
            false,
        ));
    }
    let resolved = resolve(config)?;
    let Endpoint::Socket { url, ipc: None } = resolved.target.endpoint else {
        return Ok((false, false));
    };
    let endpoint = url::Url::parse(&url).map_err(|_| invalid())?;
    let same_host = endpoint.host_str() == resource.host_str();
    let same = same_host
        && endpoint.port_or_known_default() == resource.port_or_known_default()
        && matches!(
            (endpoint.scheme(), resource.scheme()),
            ("ws", "http") | ("wss", "https")
        );
    Ok((same, uses_tailnet(config) && same_host))
}

fn invalid() -> CoreError {
    // Parser errors can contain the endpoint, which can contain a password.
    CoreError::new(
        "invalid_connection",
        "Invalid host connection. Use host:port, ws(s)://, tcp://, unix://, pipe:// or ssh://.",
        false,
    )
}

/// Authenticate the interactive app in hello, never as a bearer-only SDK connection.
/// Take the URL password even if the saved password supersedes it.
fn take_password(config: &Value, target: &mut Target) -> Option<String> {
    text(config, "password")
        .map(str::to_owned)
        .or(target.password.take())
        .filter(|password| !password.is_empty())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn resolve(config: &Value) -> Result<ResolvedHost, CoreError> {
    if !matches!(config.get("networkMode"), None | Some(Value::Null))
        && !matches!(text(config, "networkMode"), Some("normal" | "tailnet"))
    {
        return Err(CoreError::new(
            "invalid_connection",
            "Unknown host network mode",
            false,
        ));
    }
    let endpoint = text(config, "endpoint").unwrap_or_default().trim();
    let mut target = Target::parse(endpoint).map_err(|_| invalid())?;
    if uses_tailnet(config) && !matches!(&target.endpoint, Endpoint::Socket { ipc: None, .. }) {
        return Err(CoreError::new(
            "invalid_connection",
            "Embedded Tailscale requires a direct ws:// or wss:// host; IPC and SSH are not supported.",
            false,
        ));
    }
    let ssh = matches!(target.endpoint, Endpoint::Ssh { .. });
    let password = take_password(config, &mut target);
    Ok(ResolvedHost {
        target,
        expected_server_id: text(config, "expectedServerId").map(str::to_owned),
        ssh,
        password,
    })
}

#[cfg(any(test, target_arch = "wasm32"))]
fn websocket_endpoint(page: &str) -> Result<String, CoreError> {
    let page = url::Url::parse(page).map_err(|_| invalid())?;
    let scheme = match page.scheme() {
        "http" => "ws",
        "https" => "wss",
        _ => return Err(invalid()),
    };
    let mut endpoint =
        url::Url::parse(&page.origin().ascii_serialization()).map_err(|_| invalid())?;
    endpoint.set_scheme(scheme).map_err(|_| invalid())?;
    endpoint.set_path("/ws");
    Ok(endpoint.into())
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn browser_endpoint() -> Result<&'static str, CoreError> {
    static ENDPOINT: std::sync::LazyLock<Result<String, CoreError>> =
        std::sync::LazyLock::new(|| websocket_endpoint(&psess_browser::page_url()));
    ENDPOINT.as_deref().map_err(Clone::clone)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn resolve(config: &Value) -> Result<ResolvedHost, CoreError> {
    let unsupported = || {
        CoreError::new(
            "BROWSER_UNSUPPORTED",
            "Only the serving daemon's WebSocket endpoint is available in the browser",
            false,
        )
    };
    if (!config["networkMode"].is_null() && config["networkMode"] != "normal")
        || !config["localCredential"].is_null()
        || !config["localCredentialPath"].is_null()
    {
        return Err(unsupported());
    }
    let endpoint = text(config, "endpoint").unwrap_or_default();
    let mut target = Target::parse(endpoint).map_err(|_| unsupported())?;
    let Endpoint::Socket { url, ipc: None } = &target.endpoint else {
        return Err(unsupported());
    };
    if url != browser_endpoint()? {
        return Err(unsupported());
    }
    let password = take_password(config, &mut target);
    Ok(ResolvedHost {
        target,
        expected_server_id: text(config, "expectedServerId").map(str::to_owned),
        ssh: false,
        password,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    path.to_owned()
}

#[cfg(not(target_arch = "wasm32"))]
/// Flutter `identity(uri)`: the socket a non-SSH endpoint listens on. Loopback
/// hosts compare equal, Unix sockets and pipes by path.
pub(crate) fn socket_identity(endpoint: &str) -> Option<String> {
    let target = Target::parse(endpoint).ok()?;
    match &target.endpoint {
        Endpoint::Ssh { .. } => None,
        Endpoint::Socket {
            ipc: Some(path), ..
        } => {
            let scheme = if target.description.starts_with("pipe://") {
                "pipe"
            } else {
                "unix"
            };
            Some(format!("{scheme}:{}", expand_home(path)))
        }
        Endpoint::Socket { url, ipc: None } => {
            let url = url::Url::parse(url).ok()?;
            let host = url.host_str()?;
            let host = if matches!(
                host,
                "localhost" | "127.0.0.1" | "0.0.0.0" | "::1" | "::" | "[::1]" | "[::]"
            ) {
                "localhost"
            } else {
                host
            };
            Some(format!("{host}:{}", url.port_or_known_default()?))
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn valid_credential(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[cfg(not(target_arch = "wasm32"))]
/// Flutter `PsessClient._authentication`: a credential file is used only while the daemon that
/// owns it (its sibling `psess.pid`) listens on the selected socket.
pub(crate) async fn authentication(config: &Value, resolved: &ResolvedHost) -> Option<Value> {
    // Desktop discovery credentials never leave this device through an embedded node.
    if uses_tailnet(config) {
        return resolved
            .password
            .as_ref()
            .map(|password| json!({"kind":"password","password":password}));
    }
    let mut token = text(config, "localCredential").map(str::to_owned);
    if let Some(path) = text(config, "localCredentialPath")
        && !resolved.ssh
        && let Some(found) = credential_for(Path::new(path), config).await
    {
        token = Some(found);
    }
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        return Some(json!({"kind": "localCredential", "token": token}));
    }
    resolved
        .password
        .as_ref()
        .map(|password| json!({"kind": "password", "password": password}))
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn authentication(_config: &Value, resolved: &ResolvedHost) -> Option<Value> {
    resolved
        .password
        .as_ref()
        .map(|password| json!({"kind":"password","password":password}))
}

#[cfg(not(target_arch = "wasm32"))]
async fn credential_for(path: &Path, config: &Value) -> Option<String> {
    let lock_path: PathBuf = path.parent()?.join("psess.pid");
    let lock: Value = serde_json::from_slice(&tokio::fs::read(lock_path).await.ok()?).ok()?;
    let listening = socket_identity(lock["listen"].as_str()?)?;
    let selected = socket_identity(text(config, "endpoint")?)?;
    if listening != selected {
        return None;
    }
    let found = tokio::fs::read_to_string(path).await.ok()?;
    let found = found.trim();
    valid_credential(found).then(|| found.to_owned())
}

/// What the host dialog shows before saving a connection. Never contains the password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostConfigInfo {
    pub expected_server_id: Option<String>,
    /// `ws`, `wss`, `unix`, `pipe` or `ssh`.
    pub scheme: String,
    /// Host name, IPC path, or `user@host` for SSH.
    pub host: String,
    pub port: Option<u16>,
}

/// Resolves a Flutter `HostConfig` JSON (`endpoint`, optional `password`/`expectedServerId`)
/// exactly as a connection would. The error message is user-facing.
pub fn inspect_host_config(config: &Value) -> Result<HostConfigInfo, CoreError> {
    let resolved = resolve(config)?;
    let (scheme, host, port) = match &resolved.target.endpoint {
        Endpoint::Ssh { host, port, .. } => ("ssh".to_owned(), host.clone(), *port),
        Endpoint::Socket {
            ipc: Some(path), ..
        } => {
            let scheme = if resolved.target.description.starts_with("pipe://") {
                "pipe"
            } else {
                "unix"
            };
            (scheme.to_owned(), path.clone(), None)
        }
        Endpoint::Socket { url, ipc: None } => {
            let url = url::Url::parse(url).map_err(|_| invalid())?;
            (
                url.scheme().to_owned(),
                url.host_str().unwrap_or_default().to_owned(),
                url.port_or_known_default(),
            )
        }
    };
    Ok(HostConfigInfo {
        expected_server_id: resolved.expected_server_id,
        scheme,
        host,
        port,
    })
}

/// Flutter `probeConnectTimeout`.
pub(crate) fn probe_connect_timeout(config: &Value) -> std::time::Duration {
    match resolve(config) {
        Ok(resolved) if resolved.ssh => std::time::Duration::from_secs(15),
        _ => std::time::Duration::from_secs(6),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn browser_endpoint_uses_only_the_serving_origin() {
        assert_eq!(
            websocket_endpoint("https://[::1]:8443/ui/?password=secret#route").unwrap(),
            "wss://[::1]:8443/ws"
        );
        assert_eq!(
            websocket_endpoint("http://localhost:6767/").unwrap(),
            "ws://localhost:6767/ws"
        );
        assert!(websocket_endpoint("file:///app/index.html").is_err());
    }

    #[test]
    fn loopback_sockets_share_an_identity_but_ssh_has_none() {
        assert_eq!(
            socket_identity("127.0.0.1:6767"),
            socket_identity("ws://localhost:6767/ws")
        );
        assert_ne!(
            socket_identity("localhost:6767"),
            socket_identity("localhost:6768")
        );
        assert_eq!(socket_identity("ssh://box?daemonPort=6767"), None);
        assert_eq!(
            socket_identity("unix:///tmp/psess.sock").as_deref(),
            Some("unix:/tmp/psess.sock")
        );
    }

    #[test]
    fn config_password_overrides_the_endpoint_password() {
        let resolved =
            resolve(&json!({"endpoint":"tcp://host:1?password=url","password":"mine"})).unwrap();
        assert_eq!(resolved.password.as_deref(), Some("mine"));
        assert!(resolved.target.password.is_none());
        let resolved = resolve(&json!({"endpoint":"tcp://host:1?password=url"})).unwrap();
        assert_eq!(resolved.password.as_deref(), Some("url"));
        assert!(resolved.target.password.is_none());
    }

    #[test]
    fn unsupported_endpoints_never_select_local_credentials_or_http_authority() {
        for endpoint in [
            "relay://host/srv?key=old",
            "https://host/#offer=old",
            "ws://host/ws#connect=old",
            "wss://host/ws?serverId=srv&role=client",
            "ws://host/ws?serverId=srv",
            "wss://host/ws?password=secret&server%49d=srv",
            "ws://host/ws?role=client",
            "wss://host/ws?r%6fle=serv%65r",
            "tcp://host:443?serverId=srv",
            "not a host",
        ] {
            let config = json!({"endpoint": endpoint});
            assert_eq!(
                inspect_host_config(&config).unwrap_err().code,
                "invalid_connection"
            );
            assert_eq!(socket_identity(endpoint), None);
            assert!(http_route(&config, "https://host/image").is_err());
        }
    }

    #[test]
    fn tailnet_host_validation_rejects_other_transport_modes() {
        for endpoint in ["ssh://host", "unix:///tmp/daemon.sock", "pipe://daemon"] {
            assert!(resolve(&json!({"endpoint":endpoint,"networkMode":"tailnet"})).is_err());
        }
        assert!(resolve(&json!({"endpoint":"ws://host:6767/ws","networkMode":"tailnet"})).is_ok());
        assert!(
            resolve(&json!({"endpoint":"wss://host.example.ts.net/ws","networkMode":"tailnet"}))
                .is_ok()
        );
        assert!(resolve(&json!({"endpoint":"ws://host:6767/ws","networkMode":"typo"})).is_err());
        assert!(!uses_tailnet(&json!({"endpoint":"ws://host:6767/ws"})));
    }

    #[test]
    fn tailnet_http_separates_network_routing_from_credential_authority() {
        let config = json!({"endpoint":"wss://Peer.example.ts.net/ws","networkMode":"tailnet"});
        assert_eq!(
            http_route(&config, "https://peer.example.ts.net:443/image").unwrap(),
            (true, true)
        );
        assert_eq!(
            http_route(&config, "http://peer.example.ts.net/image").unwrap(),
            (false, true)
        );
        assert_eq!(
            http_route(&config, "https://peer.example.ts.net:444/image").unwrap(),
            (false, true)
        );
        assert_eq!(
            http_route(&config, "https://external.example/image").unwrap(),
            (false, false)
        );
        let normal = json!({"endpoint":"wss://peer.example.ts.net/ws"});
        assert_eq!(
            http_route(&normal, "https://peer.example.ts.net/image").unwrap(),
            (true, false)
        );
        assert_eq!(
            http_route(&config, "https://external.example/image").unwrap(),
            (false, false)
        );
        assert!(http_route(&config, "https://user:password@peer.example.ts.net/image").is_err());
    }

    #[tokio::test]
    async fn tailnet_does_not_export_local_daemon_credentials() {
        let config = json!({"endpoint":"ws://peer:6767/ws","networkMode":"tailnet","localCredential":"private-device-token"});
        let resolved = resolve(&config).unwrap();
        assert_eq!(authentication(&config, &resolved).await, None);
    }
}
