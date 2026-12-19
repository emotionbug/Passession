//! Shared HTTP/WebSocket streams. Only normal routes may use operating-system DNS.
use anyhow::{Result, anyhow, ensure};
use futures_util::future::{Either, select};
use psess_tailnet::Proxy;
use psess_url::Url;
use std::{
    io,
    net::SocketAddr,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpStream, lookup_host},
    time::{Instant, timeout},
};
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs, pki_types::ServerName},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{
        self, client::IntoClientRequest, handshake::client::Response, protocol::WebSocketConfig,
    },
};

pub(super) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

static TLS_CONFIG: LazyLock<Arc<ClientConfig>> = LazyLock::new(|| {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    tls_config(roots)
});

/// The bundled roots used by host connections, app updates and push registration.
/// In particular these do not require a Java trust manager on Android.
pub fn webpki_tls_config() -> ClientConfig {
    (**TLS_CONFIG).clone()
}

fn tls_config(roots: RootCertStore) -> Arc<ClientConfig> {
    Arc::new(
        ClientConfig::builder_with_provider(aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()
            .expect("AWS-LC supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// Connect a direct WebSocket without relying on rustls to infer a process-wide
/// provider from Cargo features. The HTTP stack can also enable ring.
pub async fn connect_websocket(
    request: impl IntoClientRequest,
    config: Option<WebSocketConfig>,
) -> tungstenite::Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response)> {
    connect_websocket_with_tls(request, config, || TLS_CONFIG.clone()).await
}

async fn connect_websocket_with_tls(
    request: impl IntoClientRequest,
    config: Option<WebSocketConfig>,
    tls: impl FnOnce() -> Arc<ClientConfig>,
) -> tungstenite::Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Response)> {
    let request = request.into_client_request()?;
    let connector = if request.uri().scheme_str() == Some("wss") {
        Connector::Rustls(tls())
    } else {
        Connector::Plain
    };
    connect_async_tls_with_config(request, config, false, Some(connector)).await
}

fn address(url: &Url) -> Result<(&str, u16)> {
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("Missing network hostname"))?;
    let host = host.trim_matches(['[', ']']);
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow!("Missing network port"))?;
    Ok((host, port))
}

pub(super) async fn connect(url: &Url, proxy: Option<&Proxy>) -> Result<Box<dyn Stream>> {
    let (host, port) = address(url)?;
    let tcp = match proxy {
        Some(proxy) => {
            ensure!(proxy.is_valid(), "Embedded Tailscale route expired");
            super::socks::dial(
                proxy.endpoint(),
                proxy.username(),
                proxy.password(),
                host,
                port,
            )
            .await?
        }
        None => TcpStream::connect((host, port)).await?,
    };
    tcp.set_nodelay(true)?;
    finish(url, tcp).await
}

pub(super) async fn connect_http(url: &Url, deadline: Instant) -> Result<Box<dyn Stream>> {
    let addresses = lookup_host(address(url)?).await?;
    let tcp = race_addresses(addresses, deadline, TcpStream::connect).await?;
    tcp.set_nodelay(true)?;
    finish(url, tcp).await
}

async fn race_addresses<T, F: Future<Output = io::Result<T>>>(
    addresses: impl Iterator<Item = SocketAddr>,
    deadline: Instant,
    connect: impl Fn(SocketAddr) -> F,
) -> io::Result<T> {
    let mut addresses = addresses.peekable();
    let first = addresses
        .next()
        .ok_or_else(|| io::Error::other("No addresses for hostname"))?;
    if addresses.peek().is_none() {
        return connect(first).await;
    }
    let (preferred, fallback): (Vec<_>, Vec<_>) = std::iter::once(first)
        .chain(addresses)
        .partition(|addr| addr.is_ipv4() == first.is_ipv4());

    // Recalculate after each attempt so fast failures leave more time for later addresses.
    let connect = &connect;
    let family = |mut addresses: std::vec::IntoIter<SocketAddr>| async move {
        loop {
            let share = deadline.saturating_duration_since(Instant::now()) / addresses.len() as u32;
            let attempt = connect(addresses.next().unwrap());
            let result = match timeout(share, attempt).await {
                Ok(result) => result,
                Err(_) => Err(io::ErrorKind::TimedOut.into()),
            };
            if result.is_ok() || addresses.len() == 0 {
                return result;
            }
        }
    };

    let preferred = family(preferred.into_iter());
    if fallback.is_empty() {
        return preferred.await;
    }
    let fallback = family(fallback.into_iter());
    tokio::pin!(preferred, fallback);
    // Start the other family after 300 ms, or immediately if the preferred family failed.
    let (result, remaining) = match timeout(Duration::from_millis(300), &mut preferred).await {
        Ok(result) => (result, fallback),
        Err(_) => match select(preferred, fallback).await {
            Either::Left(pair) | Either::Right(pair) => pair,
        },
    };
    match result {
        Ok(stream) => Ok(stream),
        Err(_) => remaining.await,
    }
}

pub(super) async fn finish(url: &Url, stream: impl Stream + 'static) -> Result<Box<dyn Stream>> {
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("Missing TLS hostname"))?
        .trim_matches(['[', ']']);
    if matches!(url.scheme(), "https" | "wss") {
        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| anyhow!("Invalid TLS server name"))?;
        let tls = TlsConnector::from(TLS_CONFIG.clone())
            .connect(name, stream)
            .await?;
        Ok(Box::new(tls))
    } else {
        ensure!(
            matches!(url.scheme(), "http" | "ws"),
            "Unsupported network URL scheme"
        );
        Ok(Box::new(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_rustls::{
        LazyConfigAcceptor, TlsAcceptor,
        rustls::{
            ServerConfig,
            pki_types::{CertificateDer, PrivatePkcs8KeyDer},
            server::Acceptor,
        },
    };
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{
            Message,
            handshake::server::{Request, Response as ServerResponse},
        },
    };

    #[tokio::test(start_paused = true)]
    async fn stalled_address_leaves_time_for_same_and_other_family() {
        let stalled: SocketAddr = "[::1]:1234".parse().unwrap();
        for (next, delay) in [
            ("127.0.0.1:1234", Duration::from_millis(300)),
            ("[::2]:1234", Duration::from_secs(5)),
        ] {
            let next = next.parse().unwrap();
            let start = Instant::now();
            let result = race_addresses(
                [stalled, next].into_iter(),
                start + Duration::from_secs(10),
                |addr| async move {
                    if addr == stalled {
                        std::future::pending::<()>().await;
                    }
                    Ok(addr)
                },
            )
            .await
            .unwrap();
            assert_eq!(result, next);
            assert_eq!(start.elapsed(), delay);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failing_fallback_does_not_cancel_preferred_address() {
        let preferred: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let fallback = "[::1]:1234".parse().unwrap();
        let result = race_addresses(
            [preferred, fallback].into_iter(),
            Instant::now() + Duration::from_secs(2),
            |addr| async move {
                if addr == fallback {
                    return Err(io::ErrorKind::ConnectionRefused.into());
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok(addr)
            },
        )
        .await
        .unwrap();
        assert_eq!(result, preferred);
    }

    // Test-only self-signed certificates. The DNS certificate deliberately
    // excludes the loopback IP so the hostname mismatch exercises verification.
    const DNS: &[u8] = include_bytes!("../../tests/fixtures/dns.der");
    const IP: &[u8] = include_bytes!("../../tests/fixtures/ip.der");

    fn tls_server(der: &'static [u8]) -> (ServerConfig, CertificateDer<'static>) {
        let cert = CertificateDer::from(der);
        let key = include_bytes!("../../tests/fixtures/loopback-key.der");
        let config = ServerConfig::builder_with_provider(aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.clone()],
                PrivatePkcs8KeyDer::from(&key[..]).into(),
            )
            .unwrap();
        (config, cert)
    }

    #[tokio::test]
    async fn direct_wss_verifies_hostname_and_preserves_upgrade_and_binary_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let authority = format!("localhost:{}", endpoint.port());
        let (config, cert) = tls_server(DNS);
        let server = TlsAcceptor::from(Arc::new(config));
        let mut roots = RootCertStore::empty();
        roots.add(cert).unwrap();
        let tls = tls_config(roots);
        let path = "/daemon/ws?serverId=a%2Fb&v=2";
        let peer = async {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = server.accept(stream).await.unwrap();
            assert_eq!(stream.get_ref().1.server_name(), Some("localhost"));
            let upgrade = |request: &Request, mut response: ServerResponse| {
                assert_eq!(request.uri().path_and_query().unwrap().as_str(), path);
                assert_eq!(request.headers()["host"], authority.as_str());
                assert_eq!(request.headers()["authorization"], "Bearer local-test");
                assert_eq!(request.headers()["x-paseo-daemon-id"], "loopback");
                response
                    .headers_mut()
                    .insert("x-paseo-session-protocol", "1".parse().unwrap());
                Ok(response)
            };
            let mut socket = accept_hdr_async(stream, upgrade).await.unwrap();
            assert_eq!(
                socket.next().await.unwrap().unwrap(),
                Message::Binary(vec![0, 255, 1].into())
            );
            for payload in [vec![128, 0], vec![128, 0, 1]] {
                socket.send(Message::Binary(payload.into())).await.unwrap();
            }
            let (stream, _) = listener.accept().await.unwrap();
            assert!(server.accept(stream).await.is_err());
        };
        let client = async {
            let mut request = format!("wss://{authority}{path}")
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert("authorization", "Bearer local-test".parse().unwrap());
            request
                .headers_mut()
                .insert("x-paseo-daemon-id", "loopback".parse().unwrap());
            let limits = WebSocketConfig::default().max_message_size(Some(2));
            let (mut socket, response) =
                connect_websocket_with_tls(request, Some(limits), || tls.clone())
                    .await
                    .unwrap();
            assert_eq!(response.headers()["x-paseo-session-protocol"], "1");
            socket
                .send(Message::Binary(vec![0, 255, 1].into()))
                .await
                .unwrap();
            assert_eq!(
                socket.next().await.unwrap().unwrap(),
                Message::Binary(vec![128, 0].into())
            );
            assert!(matches!(
                socket.next().await.unwrap(),
                Err(tungstenite::Error::Capacity(_))
            ));

            // Same trusted certificate and listener, but the IP is not in its SAN.
            let result =
                connect_websocket_with_tls(format!("wss://{endpoint}{path}"), None, || tls).await;
            assert!(matches!(
                result,
                Err(tungstenite::Error::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData
            ));
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(peer, client) })
            .await
            .expect("loopback TLS WebSocket deadline");
    }

    #[tokio::test]
    async fn direct_wss_rejects_untrusted_certificate() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let (config, _) = tls_server(IP);
        let server = TlsAcceptor::from(Arc::new(config));
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            assert!(server.accept(stream).await.is_err());
        });
        let result = connect_websocket(format!("wss://{endpoint}/ws"), None).await;
        assert!(matches!(
            result,
            Err(tungstenite::Error::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData
        ));
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn tailnet_tls_keeps_original_sni_and_rejects_untrusted_certificate() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let (config, _) = tls_server(DNS);
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let hello = LazyConfigAcceptor::new(Acceptor::default(), stream)
                .await
                .unwrap();
            assert_eq!(
                hello.client_hello().server_name(),
                Some("daemon.example.invalid")
            );
            assert!(hello.into_stream(Arc::new(config)).await.is_err());
        });
        let stream = TcpStream::connect(endpoint).await.unwrap();
        let url = Url::parse("wss://daemon.example.invalid/ws").unwrap();
        assert!(finish(&url, stream).await.is_err());
        peer.await.unwrap();
    }
}
