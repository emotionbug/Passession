use super::HostError;
use anyhow::Result;
#[cfg(not(target_arch = "wasm32"))]
use anyhow::ensure;
use psess_protocol::routing::parse_direct_websocket_url;
use url::Url;

#[derive(Clone)]
pub enum Endpoint {
    Socket {
        url: String,
        ipc: Option<String>,
    },
    Ssh {
        host: String,
        port: Option<u16>,
        daemon_port: u16,
    },
}
#[derive(Clone)]
pub struct Target {
    pub endpoint: Endpoint,
    pub password: Option<String>,
    pub server_public_key: Option<String>,
    pub description: String,
}
impl Target {
    #[cfg(target_arch = "wasm32")]
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if !is_websocket(input) {
            return Err(HostError::new(
                "BROWSER_UNSUPPORTED",
                "Only ws:// and wss:// endpoints are available in the browser",
            )
            .into());
        }
        Self::websocket(input)
            .map_err(|_| HostError::new("invalid_connection", "Invalid WebSocket endpoint").into())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn parse(input: &str) -> Result<Self> {
        Self::parse_inner(input.trim()).map_err(|_| {
            HostError::new(
                "invalid_connection",
                "Invalid host connection. Use host:port, ws(s)://, tcp://, unix://, pipe:// or ssh://.",
            )
            .into()
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn parse_inner(input: &str) -> Result<Self> {
        ensure!(!input.is_empty(), "empty connection");
        if input.starts_with("unix://")
            || input.starts_with("pipe://")
            || input.starts_with('/')
            || input.starts_with('~')
            || input.starts_with("\\\\.\\pipe\\")
        {
            let pipe = input.starts_with("pipe://") || input.starts_with("\\\\.\\pipe\\");
            let path = input
                .strip_prefix("unix://")
                .or_else(|| input.strip_prefix("pipe://"))
                .unwrap_or(input);
            ensure!(!path.is_empty() && path != "~", "empty socket");
            ensure!(
                !path.split('#').skip(1).any(|fragment| {
                    fragment.split_once('=').is_some_and(|(name, _)| {
                        name.eq_ignore_ascii_case("offer") || name.eq_ignore_ascii_case("connect")
                    })
                }),
                "invalid socket path"
            );
            return Ok(Self {
                endpoint: Endpoint::Socket {
                    url: "ws://localhost/ws".into(),
                    ipc: Some(path.into()),
                },
                password: None,
                server_public_key: None,
                description: format!("{}://{path}", if pipe { "pipe" } else { "unix" }),
            });
        }
        if input.starts_with("ssh://") {
            let url = Url::parse(input)?;
            ensure!(
                url.password().is_none()
                    && matches!(url.path(), "" | "/")
                    && url.fragment().is_none(),
                "invalid ssh"
            );
            let pairs: Vec<_> = url.query_pairs().collect();
            ensure!(
                pairs
                    .iter()
                    .all(|(k, _)| k == "daemonPort" || k == "password"),
                "unknown ssh option"
            );
            ensure!(
                ["daemonPort", "password"].iter().all(|key| pairs
                    .iter()
                    .filter(|(k, _)| k.as_ref() == *key)
                    .count()
                    <= 1),
                "duplicate ssh option"
            );
            let hostname = url
                .host_str()
                .ok_or_else(|| anyhow::anyhow!("missing host"))?;
            let username = percent_encoding::percent_decode_str(url.username()).decode_utf8()?;
            let bare = hostname.trim_start_matches('[').trim_end_matches(']');
            let host = if username.is_empty() {
                bare.to_owned()
            } else {
                format!("{username}@{bare}")
            };
            ensure!(
                !host.starts_with('-') && !host.chars().any(char::is_whitespace),
                "invalid ssh host"
            );
            let daemon_port = query(&url, "daemonPort")
                .map(|s| parse_daemon_port(&s))
                .transpose()?
                .unwrap_or(6767);
            ensure!(daemon_port != 0 && url.port() != Some(0), "invalid port");
            return Ok(Self {
                endpoint: Endpoint::Ssh {
                    host,
                    port: url.port(),
                    daemon_port,
                },
                password: query(&url, "password").filter(|s| !s.is_empty()),
                server_public_key: None,
                description: format!(
                    "ssh://{hostname}{} (daemon port {daemon_port})",
                    url.port().map(|p| format!(":{p}")).unwrap_or_default()
                ),
            });
        }
        if is_websocket(input) {
            return Self::websocket(input);
        }
        let (endpoint, tls, password) = if input.starts_with("tcp://") {
            let uri = psess_protocol::routing::parse_connection_uri(input)?;
            (uri.endpoint.authority(), uri.use_tls, uri.password)
        } else {
            (
                if input.bytes().all(|b| b.is_ascii_digit()) {
                    format!("127.0.0.1:{input}")
                } else {
                    input.into()
                },
                false,
                None,
            )
        };
        valid_endpoint(&endpoint)?;
        Ok(Self {
            endpoint: Endpoint::Socket {
                url: format!("{}://{endpoint}/ws", if tls { "wss" } else { "ws" }),
                ipc: None,
            },
            password,
            server_public_key: None,
            description: format!("tcp://{endpoint}"),
        })
    }
    fn websocket(input: &str) -> Result<Self> {
        let mut url = parse_direct_websocket_url(input)?;
        let password = query(&url, "password");
        if password.is_some() {
            let pairs: Vec<_> = url
                .query_pairs()
                .filter(|(k, _)| k != "password")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            url.set_query(None);
            if !pairs.is_empty() {
                url.query_pairs_mut().extend_pairs(pairs);
            }
        }
        if url.path() == "/" {
            url.set_path("/ws");
        }
        Ok(Self {
            description: url.origin().ascii_serialization(),
            endpoint: Endpoint::Socket {
                url: url.into(),
                ipc: None,
            },
            password,
            server_public_key: None,
        })
    }
}
fn is_websocket(input: &str) -> bool {
    input.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("ws") || scheme.eq_ignore_ascii_case("wss")
    })
}
fn query(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}
#[cfg(not(target_arch = "wasm32"))]
fn valid_endpoint(input: &str) -> Result<()> {
    let (host, port) = input
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("missing port"))?;
    ensure!(
        !port.is_empty()
            && port.len() <= 5
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>()? > 0,
        "invalid port"
    );
    if host.starts_with('[') {
        ensure!(
            host.ends_with(']')
                && host[1..host.len() - 1]
                    .parse::<std::net::Ipv6Addr>()
                    .is_ok(),
            "invalid ipv6"
        );
    } else {
        ensure!(
            !host.is_empty()
                && host
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| b.is_ascii_alphanumeric()
                        || b == b'_'
                        || (i > 0 && matches!(b, b'.' | b'-'))),
            "invalid host"
        );
    }
    Url::parse(&format!("http://{input}"))?;
    Ok(())
}
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn ssh_args(host: &str, port: Option<u16>, daemon_port: u16) -> Vec<String> {
    let mut args = vec![
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ExitOnForwardFailure=yes",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    if let Some(port) = port {
        args.extend(["-p".into(), port.to_string()]);
    }
    args.extend(["-W".into(), format!("127.0.0.1:{daemon_port}"), host.into()]);
    args
}
#[cfg(not(target_arch = "wasm32"))]
fn parse_daemon_port(value: &str) -> Result<u16> {
    let value = value.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let number = if let Some(digits) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u64::from_str_radix(digits, 16)? as f64
    } else if let Some(digits) = value
        .strip_prefix("0b")
        .or_else(|| value.strip_prefix("0B"))
    {
        u64::from_str_radix(digits, 2)? as f64
    } else if let Some(digits) = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
    {
        u64::from_str_radix(digits, 8)? as f64
    } else {
        value.parse::<f64>()?
    };
    ensure!(
        number.is_finite() && number.fract() == 0.0 && (1.0..=65535.0).contains(&number),
        "invalid daemon port"
    );
    Ok(number as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_removed_connection_formats_and_reserved_query_pairs() {
        for input in [
            "ReLaY://host:443/id?key=secret",
            "https://host/#oFfEr=secret",
            "https://host/#Connect=secret",
            "ws://host/ws#OFFER=secret",
            "wss://host/ws#connect=secret",
            "ws://host/ws?serverId=secret",
            "wSs://host/ws?%73erver%49D=secret",
            "ws://host/ws?role=client",
            "WSS://host/ws?role=viewer&r%6fle=%53erVer",
            "tcp://host:6767?%73erverId=secret",
            "unix:///tmp/daemon#offer=secret",
            "pipe://psess#CONNECT=secret",
        ] {
            let error = Target::parse(input).err().expect("invalid endpoint");
            assert!(!error.to_string().contains("secret"));
        }
    }

    #[test]
    fn direct_websockets_keep_custom_paths_and_unrelated_queries() {
        let target = Target::parse("WSS://host/daemon?role=viewer&mode=preview").unwrap();
        assert!(matches!(
            target.endpoint,
            Endpoint::Socket { url, ipc: None }
                if url == "wss://host/daemon?role=viewer&mode=preview"
        ));
        assert!(target.server_public_key.is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn direct_tcp_preserves_tls_ipv6_and_password() {
        let target = Target::parse("tcp://[::1]:6767?ssl=true&password=abc%2B123").unwrap();
        assert_eq!(target.password.as_deref(), Some("abc+123"));
        assert!(matches!(
            target.endpoint,
            Endpoint::Socket { url, ipc: None } if url == "wss://[::1]:6767/ws"
        ));
    }
}
