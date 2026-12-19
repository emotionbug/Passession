use super::proxy::Proxies;
use crate::transport::network::{self, Stream};
use anyhow::{Result, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{
    HeaderMap, Method, Request, StatusCode,
    body::{Body, Incoming},
    client::conn::http1,
    header::{self, HeaderName},
};
use hyper_util::rt::TokioIo;
use psess_url::Url;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;

/// One HTTP/1.1 connection per request. Redirects are returned to the caller.
pub struct Client {
    proxies: Proxies,
    connect_timeout: Duration,
}

impl Client {
    pub fn from_env(connect_timeout: Duration) -> Self {
        Self {
            proxies: Proxies::read(|key| std::env::var_os(key)),
            connect_timeout,
        }
    }

    pub fn direct(connect_timeout: Duration) -> Self {
        Self {
            proxies: Proxies::default(),
            connect_timeout,
        }
    }

    pub async fn send<'a>(
        &self,
        method: Method,
        url: &Url,
        headers: impl IntoIterator<Item = (HeaderName, &'a str)>,
        body: Option<Bytes>,
    ) -> Result<Response> {
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none(),
            "Invalid HTTP URL"
        );
        let mut request = Request::builder()
            .method(method)
            .uri(url.path_and_query())
            .header(header::HOST, url.host_port())
            .header(header::CONNECTION, "close");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let mut request = request.body(body.unwrap_or_default())?;
        let deadline = Instant::now() + self.connect_timeout;
        let stream =
            tokio::time::timeout_at(deadline, self.connect(url, &mut request, deadline)).await??;
        exchange(stream, request).await
    }

    async fn connect(
        &self,
        url: &Url,
        request: &mut Request<Bytes>,
        deadline: Instant,
    ) -> Result<Box<dyn Stream>> {
        let proxy = self.proxies.for_url(url).map_err(anyhow::Error::msg)?;
        let endpoint = proxy.map_or(url, |proxy| &proxy.endpoint);
        let stream = network::connect_http(endpoint, deadline).await?;
        let Some(proxy) = proxy else {
            return Ok(stream);
        };
        if url.scheme() == "http" {
            *request.uri_mut() = url.as_str().parse()?;
            if let Some(auth) = &proxy.authorization {
                request
                    .headers_mut()
                    .insert(header::PROXY_AUTHORIZATION, auth.clone());
            }
            return Ok(stream);
        }

        // Only CONNECT goes to the proxy. TLS, Host and the origin-form request use the target.
        let authority = format!(
            "{}:{}",
            url.host_str().unwrap(),
            url.port_or_known_default().unwrap()
        );
        let mut tunnel = Request::builder()
            .method(Method::CONNECT)
            .uri(&authority)
            .header(header::HOST, authority);
        if let Some(auth) = &proxy.authorization {
            tunnel = tunnel.header(header::PROXY_AUTHORIZATION, auth);
        }
        if let Some(agent) = request.headers().get(header::USER_AGENT) {
            tunnel = tunnel.header(header::USER_AGENT, agent);
        }
        let mut response = exchange(stream, tunnel.body(Bytes::new())?).await?;
        ensure!(
            response.status().is_success(),
            "Proxy CONNECT returned HTTP {}",
            response.status()
        );
        let tunnel = hyper::upgrade::on(&mut response.inner).await?;
        network::finish(url, TokioIo::new(tunnel)).await
    }
}

pub(super) async fn exchange(stream: Box<dyn Stream>, request: Request<Bytes>) -> Result<Response> {
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    let connection = AbortOnDropHandle::new(tokio::spawn(connection.with_upgrades()));
    let inner = sender.send_request(request.map(Full::new)).await?;
    Ok(Response {
        inner,
        _connection: connection,
    })
}

pub struct Response {
    inner: hyper::Response<Incoming>,
    _connection: AbortOnDropHandle<hyper::Result<()>>,
}

impl Response {
    pub fn status(&self) -> StatusCode {
        self.inner.status()
    }

    pub fn headers(&self) -> &HeaderMap {
        self.inner.headers()
    }

    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        while let Some(frame) = self.inner.body_mut().frame().await {
            if let Ok(data) = frame?.into_data() {
                return Ok(Some(data));
            }
        }
        Ok(None)
    }

    pub async fn bytes(mut self, max_bytes: usize) -> Result<Vec<u8>> {
        let declared = self.inner.body().size_hint().exact().unwrap_or(0);
        ensure!(
            declared <= max_bytes as u64,
            "Resource exceeds the byte limit"
        );
        let mut bytes = Vec::with_capacity(declared as usize);
        while let Some(chunk) = self.chunk().await? {
            ensure!(
                chunk.len() <= max_bytes - bytes.len(),
                "Resource exceeds the byte limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
    };
    use tokio_rustls::{LazyConfigAcceptor, rustls::server::Acceptor};

    async fn fixture() -> (Client, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://user:pass@{}", listener.local_addr().unwrap());
        let client = Client {
            proxies: Proxies::read(|name| match name {
                "ALL_PROXY" => Some(proxy.as_str().into()),
                "NO_PROXY" => Some("127.0.0.0/8".into()),
                _ => None,
            }),
            connect_timeout: Duration::from_secs(5),
        };
        (client, listener)
    }

    async fn accept(listener: TcpListener) -> (BufReader<TcpStream>, String) {
        let mut socket = BufReader::new(listener.accept().await.unwrap().0);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
        }
        (socket, headers)
    }

    #[tokio::test]
    async fn forward_proxy_preserves_post_and_bounds_chunked_response() {
        let (client, listener) = fixture().await;
        let server = tokio::spawn(async move {
            let (mut socket, headers) = accept(listener).await;
            assert!(headers.starts_with("POST http://service.invalid/a?b=c HTTP/1.1\r\n"));
            assert!(headers.contains("host: service.invalid\r\n"));
            assert!(headers.contains("proxy-authorization: Basic dXNlcjpwYXNz\r\n"));
            let mut body = [0; 2];
            socket.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"{}");
            socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n").await.unwrap();
        });
        let url = Url::parse("http://service.invalid/a?b=c#local").unwrap();
        let response = client
            .send(Method::POST, &url, [], Some(Bytes::from_static(b"{}")))
            .await
            .unwrap();
        assert_eq!(
            response.bytes(3).await.unwrap_err().to_string(),
            "Resource exceeds the byte limit"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_keeps_origin_headers_private_and_uses_target_sni() {
        let (client, listener) = fixture().await;
        let server = tokio::spawn(async move {
            let (mut socket, headers) = accept(listener).await;
            assert!(headers.starts_with("CONNECT service.invalid:443 HTTP/1.1\r\n"));
            assert!(headers.contains("host: service.invalid:443\r\n"));
            assert!(headers.contains("proxy-authorization: Basic dXNlcjpwYXNz\r\n"));
            assert!(!headers.contains("secret"));
            socket
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            let hello = LazyConfigAcceptor::new(Acceptor::default(), socket)
                .await
                .unwrap();
            assert_eq!(hello.client_hello().server_name(), Some("service.invalid"));
        });
        let url = Url::parse("https://service.invalid/secret").unwrap();
        assert!(
            client
                .send(
                    Method::GET,
                    &url,
                    [(header::AUTHORIZATION, "Bearer secret")],
                    None
                )
                .await
                .is_err()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn proxy_exclusion_uses_origin_form_without_proxy_credentials() {
        let (client, listener) = fixture().await;
        let url = Url::parse(&format!("http://{}/a?b=c", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, headers) = accept(listener).await;
            assert!(headers.starts_with("GET /a?b=c HTTP/1.1\r\n"));
            assert!(!headers.contains("proxy-authorization"));
            socket
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let response = client.send(Method::GET, &url, [], None).await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], "/next");
        server.await.unwrap();
    }
}
