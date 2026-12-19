use psess_relay::{Config, Relay, router};
use std::{env, ffi::OsString, net::SocketAddr, str::FromStr};

struct OptionValue(&'static str, &'static str, Option<OsString>);

impl OptionValue {
    fn resolve<T: FromStr>(
        self,
        env: &impl Fn(&str) -> Option<OsString>,
        default: T,
    ) -> Result<T, String> {
        let Self(name, key, value) = self;
        match value.or_else(|| env(key)) {
            Some(value) => value
                .to_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| format!("invalid value for {name} ({key})")),
            None => Ok(default),
        }
    }
}

fn parse(
    mut args: impl Iterator<Item = OsString>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<(SocketAddr, Config)>, String> {
    let mut options = [
        OptionValue("--listen", "PSESS_RELAY_LISTEN", None),
        OptionValue("--max-sessions", "PSESS_RELAY_MAX_SESSIONS", None),
        OptionValue("--max-sockets", "PSESS_RELAY_MAX_SOCKETS", None),
        OptionValue("--buffer-bytes", "PSESS_RELAY_BUFFER_BYTES", None),
    ];
    while let Some(arg) = args.next() {
        let arg = arg.to_str().ok_or("invalid option encoding")?;
        match arg {
            "--version" | "-V" => {
                println!("psess-relay {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--help" | "-h" => {
                println!(
                    "PSESS opaque WebSocket relay (TLS is terminated at ingress)\n\nUsage: psess-relay [OPTIONS]"
                );
                for OptionValue(name, key, _) in options {
                    println!("  {name} <VALUE>  [env: {key}]");
                }
                println!("  -h, --help\n  -V, --version");
                return Ok(None);
            }
            _ => {}
        }
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(n, v)| (n, Some(v)));
        let OptionValue(_, _, slot) = options
            .iter_mut()
            .find(|opt| opt.0 == name)
            .ok_or_else(|| format!("unknown option {name}"))?;
        if slot.is_some() {
            return Err(format!("duplicate option {name}"));
        }
        let value = inline
            .map(OsString::from)
            .or_else(|| args.next())
            .ok_or_else(|| format!("missing value for {name}"))?;
        *slot = Some(value);
    }
    let [listen, sessions, sockets, bytes] = options;
    let address = listen.resolve(&env, SocketAddr::from(([127, 0, 0, 1], 8080)))?;
    let defaults = Config::default();
    let config = Config {
        max_sessions: sessions.resolve(&env, defaults.max_sessions)?,
        max_sockets: sockets.resolve(&env, defaults.max_sockets)?,
        total_buffer_bytes: bytes.resolve(&env, defaults.total_buffer_bytes)?,
        ..defaults
    };
    Ok(Some((address, config)))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "psess_relay=info".into()),
        )
        .init();
    let Some((listen, config)) = parse(env::args_os().skip(1), |key| env::var_os(key))
        .unwrap_or_else(|error| {
            eprintln!("error: {error}\nRun psess-relay --help for usage.");
            std::process::exit(2);
        })
    else {
        return Ok(());
    };
    let relay = Relay::new(config)?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(address = %listener.local_addr()?, "relay listening");
    let shutdown = relay.clone();
    axum::serve(listener, router(relay))
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            {
                let mut terminate =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("install SIGTERM handler");
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
            shutdown.shutdown();
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_overrides_only_explicit_limits() {
        let (address, config) = parse(
            ["--listen=[::1]:9090", "--max-sessions", "27"]
                .into_iter()
                .map(Into::into),
            |key| match key {
                "PSESS_RELAY_MAX_SESSIONS" => Some("bad".into()),
                "PSESS_RELAY_MAX_SOCKETS" => Some("42".into()),
                _ => None,
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            address,
            SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 9090))
        );
        assert_eq!((config.max_sessions, config.max_sockets), (27, 42));
    }

    #[test]
    fn malformed_limits_are_not_silently_ignored() {
        for args in [
            &["--max-sockets=2", "--max-sockets=3"][..],
            &["--max-session=3"],
            &["--buffer-bytes"],
            &["--listen", "localhost:bad"],
        ] {
            assert!(parse(args.iter().map(OsString::from), |_| None).is_err());
        }
        assert!(
            parse(std::iter::empty(), |key| (key
                == "PSESS_RELAY_BUFFER_BYTES")
                .then(|| "invalid".into()))
            .is_err()
        );
    }
}
