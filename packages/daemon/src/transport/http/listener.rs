use super::{Handler, Peer};
use crate::{state::AppState, transport::TransportService};
use anyhow::{Context, Result, bail};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Weak},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
enum Target {
    Tcp { host: String, port: u16 },
    Socket(PathBuf),
    Pipe(String),
}

fn parse(value: &str) -> Result<Target> {
    if let Some(path) = value.strip_prefix("pipe://") {
        return Ok(Target::Pipe(path.to_owned()));
    }
    if value.starts_with(r"\\.\pipe\") {
        return Ok(Target::Pipe(value.to_owned()));
    }
    if let Some(path) = value.strip_prefix("unix://") {
        return Ok(Target::Socket(path.into()));
    }
    if value.starts_with('/') || value.starts_with('~') {
        return Ok(Target::Socket(value.into()));
    }
    if value.as_bytes().get(1) == Some(&b':')
        && matches!(value.as_bytes().get(2), Some(b'\\' | b'/'))
    {
        bail!("Windows drive paths are not listen targets");
    }
    if value.trim().bytes().all(|c| c.is_ascii_digit()) && !value.trim().is_empty() {
        return Ok(Target::Tcp {
            host: "127.0.0.1".into(),
            port: value.trim().parse().context("Invalid listen port")?,
        });
    }
    let (host, port) = value.rsplit_once(':').context("Invalid listen string")?;
    Ok(Target::Tcp {
        host: if host.is_empty() {
            "127.0.0.1".into()
        } else {
            host.trim_matches(['[', ']']).to_owned()
        },
        port: port.parse().context("Invalid listen port")?,
    })
}

/// Inspect the configured target without resolving DNS or binding a listener.
pub(crate) fn direct_access_tcp(value: &str) -> Result<Option<(u16, bool)>> {
    Ok(match parse(value)? {
        Target::Tcp { host, port } => {
            let loopback = host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
                || host.parse::<std::net::IpAddr>().is_ok_and(|ip| {
                    ip.is_loopback()
                        || matches!(ip, std::net::IpAddr::V6(ip) if ip.to_ipv4_mapped().is_some_and(|ip| ip.is_loopback()))
                });
            Some((port, !loopback))
        }
        Target::Socket(_) | Target::Pipe(_) => None,
    })
}

enum Bound {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix {
        listener: tokio::net::UnixListener,
        ownership: SocketOwnership,
    },
    #[cfg(windows)]
    Pipe {
        listener: tokio::net::windows::named_pipe::NamedPipeServer,
        path: String,
    },
}

#[cfg(unix)]
struct SocketOwnership {
    path: PathBuf,
    device: u64,
    inode: u64,
}
#[cfg(unix)]
impl Drop for SocketOwnership {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path)
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
            && let Err(error) = std::fs::remove_file(&self.path)
        {
            tracing::warn!(%error, path = %self.path.display(), "Failed to remove owned HTTP socket");
        }
    }
}

async fn bind_target(target: Target, home: &std::path::Path) -> Result<(Bound, Value)> {
    match target {
        Target::Tcp { host, port } => {
            let listener = TcpListener::bind((host.as_str(), port)).await?;
            let port = listener.local_addr()?.port();
            Ok((
                Bound::Tcp(listener),
                json!({"type":"tcp", "host":host, "port":port}),
            ))
        }
        Target::Socket(path) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let path = if path == std::path::Path::new("~") {
                    home.to_path_buf()
                } else if let Ok(rest) = path.strip_prefix("~") {
                    home.join(rest)
                } else {
                    path
                };
                // Do not unlink an existing path: it may be another process's live listener.
                let listener = tokio::net::UnixListener::bind(&path)?;
                let metadata = tokio::fs::symlink_metadata(&path).await?;
                let ownership = SocketOwnership {
                    path: path.clone(),
                    device: metadata.dev(),
                    inode: metadata.ino(),
                };
                Ok((
                    Bound::Unix {
                        listener,
                        ownership,
                    },
                    json!({"type":"socket", "path":path}),
                ))
            }
            #[cfg(not(unix))]
            {
                let _ = (path, home);
                bail!("Unix sockets are unsupported on this platform")
            }
        }
        Target::Pipe(path) => {
            #[cfg(windows)]
            {
                let listener = tokio::net::windows::named_pipe::ServerOptions::new()
                    .first_pipe_instance(true)
                    .create(&path)?;
                let metadata = json!({"type":"pipe", "path":path});
                Ok((Bound::Pipe { listener, path }, metadata))
            }
            #[cfg(not(windows))]
            {
                let _ = path;
                bail!("Windows named pipes are unsupported on this platform")
            }
        }
    }
}

pub struct HttpListener {
    daemon: Bound,
    service_proxy: Option<Bound>,
    handler: Arc<Handler>,
    cancel: CancellationToken,
}

pub async fn bind(
    app: Weak<AppState>,
    transport: Arc<TransportService>,
    cancel: CancellationToken,
) -> Result<HttpListener> {
    let config = transport.config_snapshot();
    let state = app.upgrade().context("Daemon shut down")?;
    let target = parse(
        config["listen"]
            .as_str()
            .context("Missing daemon listen configuration")?,
    )?;
    let (daemon, listen) = bind_target(target, &state.user_home).await?;
    let service_proxy = if let Some(proxy_listen) = config["serviceProxy"]["standaloneListen"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        let bound = match parse(proxy_listen) {
            Ok(target) => bind_target(target, &state.user_home).await,
            Err(error) => Err(error),
        };
        match bound {
            Ok((listener, _)) => Some(listener),
            Err(error) => {
                tracing::warn!(%error, "Standalone service proxy listener unavailable");
                None
            }
        }
    } else {
        None
    };
    let web_dir = std::env::var_os("PSESS_WEB_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| state.executable.parent().map(|parent| parent.join("web")));
    drop(state);
    Ok(HttpListener {
        daemon,
        service_proxy,
        handler: Arc::new(Handler {
            app,
            transport,
            listen,
            web_dir,
            shutdown: cancel.clone(),
        }),
        cancel,
    })
}

impl HttpListener {
    pub fn listen(&self) -> Value {
        self.handler.listen.clone()
    }
    pub fn local_http_endpoint(&self) -> Option<String> {
        let listen = &self.handler.listen;
        if listen["type"] != "tcp" {
            return None;
        }
        let host = match listen["host"].as_str()? {
            "0.0.0.0" => "127.0.0.1",
            "::" | "[::]" => "::1",
            host => host,
        };
        Some(format!(
            "http://{}:{}",
            super::policy::authority_host(host),
            listen["port"].as_u64()?
        ))
    }
    pub async fn start(self) -> Result<()> {
        let mut listeners = JoinSet::new();
        let daemon = listeners.spawn(accept(
            self.daemon,
            self.handler.clone(),
            false,
            self.cancel.clone(),
        ));
        if let Some(bound) = self.service_proxy {
            listeners.spawn(accept(bound, self.handler, true, self.cancel.clone()));
        }
        let mut result = Ok(());
        while let Some(joined) = listeners.join_next_with_id().await {
            let (id, outcome) = match joined {
                Ok(value) => value,
                Err(error) => (error.id(), Err(error.into())),
            };
            if id == daemon.id() {
                result = outcome;
                self.cancel.cancel();
            } else if let Err(error) = outcome {
                tracing::warn!(%error, "Standalone service proxy listener stopped");
            }
        }
        result
    }
}

enum Accepted {
    Tcp(tokio::net::TcpStream, std::net::IpAddr),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    #[cfg(windows)]
    Pipe(tokio::net::windows::named_pipe::NamedPipeServer),
}

impl Bound {
    async fn accept(&mut self) -> Result<Accepted> {
        match self {
            Bound::Tcp(listener) => {
                let (socket, peer) = listener.accept().await?;
                Ok(Accepted::Tcp(socket, peer.ip()))
            }
            #[cfg(unix)]
            Bound::Unix {
                listener,
                ownership,
            } => {
                let _ = ownership;
                Ok(Accepted::Unix(listener.accept().await?.0))
            }
            #[cfg(windows)]
            Bound::Pipe { listener, path } => {
                listener.connect().await?;
                let next = tokio::net::windows::named_pipe::ServerOptions::new().create(path)?;
                Ok(Accepted::Pipe(std::mem::replace(listener, next)))
            }
        }
    }
}

async fn accept(
    mut bound: Bound,
    handler: Arc<Handler>,
    proxy_only: bool,
    cancel: CancellationToken,
) -> Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {},
            result = bound.accept() => {
                match result? {
                    Accepted::Tcp(socket, ip) => { connections.spawn(serve(socket, Peer { ip: Some(ip), tcp: true }, handler.clone(), proxy_only, cancel.clone())); }
                    #[cfg(unix)]
                    Accepted::Unix(socket) => { connections.spawn(serve(socket, Peer { ip: None, tcp: false }, handler.clone(), proxy_only, cancel.clone())); }
                    #[cfg(windows)]
                    Accepted::Pipe(socket) => { connections.spawn(serve(socket, Peer { ip: None, tcp: false }, handler.clone(), proxy_only, cancel.clone())); }
                }
            }
        }
    }
    while connections.join_next().await.is_some() {}
    Ok(())
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    socket: S,
    peer: Peer,
    handler: Arc<Handler>,
    proxy_only: bool,
    cancel: CancellationToken,
) {
    let connection_cancel = cancel.child_token();
    let _guard = connection_cancel.clone().drop_guard();
    let request_cancel = connection_cancel.clone();
    let service = hyper::service::service_fn(move |request| {
        let handler = handler.clone();
        let cancel = request_cancel.clone();
        async move {
            Ok::<_, std::convert::Infallible>(
                handler.handle(request, peer, proxy_only, cancel).await,
            )
        }
    });
    let connection = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(socket), service)
        .with_upgrades();
    tokio::select! {
        _ = cancel.cancelled() => {},
        result = connection => if let Err(error) = result { tracing::debug!(%error, "HTTP connection closed"); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_native_targets_and_rejects_invalid_ports() {
        assert!(matches!(
            parse("[::1]:0").unwrap(),
            Target::Tcp { port: 0, .. }
        ));
        assert!(matches!(
            parse("6767").unwrap(),
            Target::Tcp { port: 6767, .. }
        ));
        assert!(matches!(
            parse("unix:///tmp/psess.sock").unwrap(),
            Target::Socket(_)
        ));
        assert!(matches!(parse(r"\\.\pipe\psess").unwrap(), Target::Pipe(_)));
        assert!(parse("localhost:65536").is_err());
        assert!(parse(r"C:\psess.sock").is_err());
    }
    #[tokio::test]
    async fn loopback_bind_reports_actual_ephemeral_port() {
        let (bound, metadata) = bind_target(
            parse("127.0.0.1:0").unwrap(),
            std::path::Path::new("/unused"),
        )
        .await
        .unwrap();
        let Bound::Tcp(listener) = bound else {
            panic!("expected TCP");
        };
        assert_ne!(metadata["port"], 0);
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap());
        let (client, accepted) = tokio::join!(client, listener.accept());
        assert!(client.is_ok());
        assert!(accepted.unwrap().1.ip().is_loopback());
    }
    #[tokio::test]
    async fn occupied_service_proxy_port_does_not_block_daemon_listener() {
        use http::{Request, StatusCode};
        use http_body_util::{BodyExt, Empty};
        use hyper::client::conn::http1;
        use std::time::Duration;

        async fn health(address: &str) -> StatusCode {
            tokio::time::timeout(Duration::from_secs(2), async {
                let stream = tokio::net::TcpStream::connect(address).await.unwrap();
                let (mut send, connection) = http1::handshake(TokioIo::new(stream)).await.unwrap();
                let connection = tokio::spawn(connection);
                let response = send
                    .send_request(
                        Request::get("/api/health")
                            .header("host", address)
                            .header("connection", "close")
                            .body(Empty::<bytes::Bytes>::new())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                response.into_body().collect().await.unwrap();
                connection.await.unwrap().unwrap();
                status
            })
            .await
            .expect("health response")
        }

        let root = tempfile::tempdir().unwrap();
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = occupied.local_addr().unwrap().to_string();
        for (home_name, proxy_address, available) in [
            ("available", "127.0.0.1:0", true),
            ("occupied", address.as_str(), false),
        ] {
            let home = root.path().join(home_name);
            tokio::fs::create_dir(&home).await.unwrap();
            tokio::fs::write(
                home.join("config.json"),
                serde_json::to_vec(&json!({"daemon":{"serviceProxy":{"listen":proxy_address}}}))
                    .unwrap(),
            )
            .await
            .unwrap();
            let app = AppState::new(home, root.path().into(), root.path().join("psess"));
            app.config
                .initialize_with_overrides(&json!({"listen":"127.0.0.1:0","relayEnabled":false}))
                .await
                .unwrap();
            app.transport.prepare().await.unwrap();
            let proxy = {
                let listener = app.transport.listener.lock().await;
                match listener.as_ref().unwrap().service_proxy.as_ref() {
                    Some(Bound::Tcp(proxy)) => Some(proxy.local_addr().unwrap().to_string()),
                    None => None,
                    #[allow(unreachable_patterns)]
                    Some(_) => panic!("expected TCP listener"),
                }
            };
            assert_eq!(proxy.is_some(), available);
            app.transport.start().await.unwrap();
            assert_eq!(
                health(&app.transport.listen_string().unwrap()).await,
                StatusCode::OK
            );
            if let Some(proxy) = proxy {
                assert_eq!(health(&proxy).await, StatusCode::NOT_FOUND);
            }
            app.transport.shutdown().await.unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_cleanup_does_not_unlink_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.sock");
        let (listener, _) = bind_target(Target::Socket(path.clone()), directory.path())
            .await
            .unwrap();
        assert!(
            bind_target(Target::Socket(path.clone()), directory.path())
                .await
                .is_err()
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "replacement").unwrap();
        drop(listener);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "replacement");
    }
}
