//! A single persisted transaction for direct owner RPCs and the offline CLI.
//! Neither path changes the running listener or authentication policy.
use super::{ConfigService, resolve, storage, transactions::set};
use crate::transport::{RequestContext, direct_access_tcp};
use base64::Engine as _;
use psess_client::ClientError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    path::Path,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

pub(crate) const MAX_REQUEST_BYTES: u64 = 4096;

#[derive(Default)]
pub(crate) struct LaunchOverrides {
    listen: Option<String>,
    port: Option<String>,
    password: bool,
}

impl LaunchOverrides {
    pub(crate) fn new(
        listen: Option<String>,
        port: Option<String>,
        password: Option<&str>,
    ) -> Self {
        Self {
            listen,
            port,
            password: resolve::nonempty(password).is_some(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Unchanged,
    Local,
    Network,
    Custom,
}

// An omitted password retains the current one; null must not look like omission.
fn present_string<'de, D: Deserializer<'de>, T: From<String>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    String::deserialize(deserializer).map(|value| Some(value.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
    mode: Mode,
    #[serde(default, deserialize_with = "present_string")]
    password: Option<Zeroizing<String>>,
    #[serde(default, deserialize_with = "present_string")]
    listen: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    listen: String,
    network: Option<bool>,
    password_set: bool,
    listen_overridden: bool,
    password_overridden: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RuntimeStatus {
    #[serde(flatten)]
    status: Status,
    restart_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    lan_address: Option<IpAddr>,
}

fn invalid_input() -> ClientError {
    ClientError::new("DIRECT_ACCESS_INPUT", "Invalid direct access change.")
}

fn validate(change: Change) -> Result<Change, ClientError> {
    if let Some(password) = &change.password
        && (password.trim().is_empty() || password.len() > 72 || password.contains('\0'))
    {
        return Err(ClientError::new(
            "DIRECT_ACCESS_INVALID_PASSWORD",
            "Enter a non-blank password of up to 72 UTF-8 bytes with no NUL characters.",
        ));
    }
    match (&change.mode, &change.listen) {
        (Mode::Custom, listen) => {
            let valid = listen
                .as_deref()
                .filter(|s| !s.contains('%'))
                .and_then(|s| s.parse::<SocketAddr>().ok())
                .is_some_and(|addr| addr.port() != 0);
            if !valid {
                return Err(ClientError::new(
                    "DIRECT_ACCESS_INVALID_LISTEN",
                    "Enter an IPv4 address or bracketed IPv6 address and a port from 1 to 65535.",
                ));
            }
        }
        (_, Some(_)) => return Err(invalid_input()),
        (_, None) => {}
    }
    Ok(change)
}

pub(crate) fn parse(input: &[u8]) -> Result<Change, ClientError> {
    if input.len() as u64 > MAX_REQUEST_BYTES {
        return Err(invalid_input());
    }
    validate(serde_json::from_slice(input).map_err(|_| invalid_input())?)
}

fn durable_password(config: &Value) -> bool {
    config["daemon"]["auth"]["password"]
        .as_str()
        .is_some_and(|hash| {
            // The persisted schema has already checked the layout and alphabet.
            // Match bcrypt's accepted cost range and base64 encoding without a KDF.
            let mut decoded = [0; 24];
            hash[4..6]
                .parse::<u32>()
                .is_ok_and(|cost| (4..=31).contains(&cost))
                && bcrypt::BASE_64
                    .decode_slice(&hash.as_bytes()[7..29], &mut decoded)
                    .is_ok_and(|n| n == 16)
                && bcrypt::BASE_64
                    .decode_slice(&hash.as_bytes()[29..], &mut decoded)
                    .is_ok_and(|n| n == 23)
        })
}

fn unsupported_listen() -> ClientError {
    ClientError::new(
        "DIRECT_ACCESS_UNSUPPORTED_LISTEN",
        "Direct access mode can only be changed for a TCP listener.",
    )
}

fn cancelled() -> ClientError {
    ClientError::new("DIRECT_ACCESS_CANCELLED", "Direct access change cancelled.")
}

fn unavailable() -> ClientError {
    ClientError::new(
        "DIRECT_ACCESS_CONFIG",
        "Cannot access the daemon configuration.",
    )
}

fn check_owner(context: &RequestContext) -> Result<(), ClientError> {
    if !context.is_live() {
        return Err(cancelled());
    }
    if context.request().is_none() || !context.allows_interactive_owner_management() {
        return Err(ClientError::new(
            "DIRECT_ACCESS_FORBIDDEN",
            "Direct access settings require a direct, authenticated app connection.",
        ));
    }
    Ok(())
}

// UDP connect selects a route without sending a packet. Use the listener's IP family.
fn lan_address(listen: &str) -> Option<IpAddr> {
    let host = listen.parse::<SocketAddr>().ok()?.ip();
    if !host.is_unspecified() {
        return None;
    }
    let socket = UdpSocket::bind((host, 0)).ok()?;
    let destination = if host.is_ipv4() {
        "192.0.2.1"
    } else {
        "2001:db8::1"
    };
    socket.connect((destination, 9)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

impl ConfigService {
    pub(super) async fn direct_access(
        &self,
        context: &RequestContext,
        change: Option<&Value>,
    ) -> Result<RuntimeStatus, ClientError> {
        check_owner(context)?;
        let change = change
            .map(|input| {
                // Reject non-object serde representations and bound copies from the
                // much larger session frame before deserializing the secret.
                let fields = input.as_object().ok_or_else(invalid_input)?;
                if fields.len() > 3
                    || fields.iter().any(|(key, value)| {
                        !matches!(key.as_str(), "mode" | "password" | "listen")
                            || value.as_str().is_none_or(|s| s.len() as u64 > MAX_REQUEST_BYTES)
                    })
                {
                    return Err(invalid_input());
                }
                validate(Change::deserialize(input).map_err(|_| invalid_input())?)
            })
            .transpose()?;
        let app = self.app.upgrade().ok_or_else(cancelled)?;
        let writer = self.writer.clone().lock_owned().await;
        let (overrides, running_listen, running_password) = {
            let current = self.current.read().map_err(|_| unavailable())?;
            let running = &current.as_ref().ok_or_else(unavailable)?.resolved;
            let cli = running
                .pointer("/configReload/cli/listen")
                .and_then(Value::as_str);
            let env = |key: &str| self.environment.get(key).map(String::as_str);
            let overrides = LaunchOverrides::new(
                cli.or_else(|| env("PSESS_LISTEN")).map(str::to_owned),
                self.environment.get("PORT").cloned(),
                env("PSESS_PASSWORD"),
            );
            let listen = running["listen"].as_str().ok_or_else(unavailable)?;
            let hash = running.pointer("/auth/password").and_then(Value::as_str);
            (overrides, listen.to_owned(), hash.map(str::to_owned))
        };
        let context = context.clone();
        tokio::task::spawn_blocking(move || {
            // The socket task can be aborted during bcrypt or disk I/O. Keep the
            // writer until the blocking transaction itself finishes.
            let _writer = writer;
            let check = || {
                if app.cancel.is_cancelled() {
                    return Err(cancelled());
                }
                check_owner(&context)
            };
            let (status, saved) = transact(&app.home, overrides, change, check)?;
            check()?;
            let saved_password = saved
                .pointer("/daemon/auth/password")
                .and_then(Value::as_str);
            let password_changed =
                !status.password_overridden && saved_password != running_password.as_deref();
            Ok(RuntimeStatus {
                restart_required: status.listen != running_listen || password_changed,
                lan_address: lan_address(&status.listen),
                status,
            })
        })
        .await
        .map_err(|_| unavailable())?
    }
}

pub(crate) async fn configure(
    home: &Path,
    overrides: LaunchOverrides,
    change: Option<Change>,
    cancel: &CancellationToken,
) -> Result<Status, ClientError> {
    let home = home.to_owned();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        let (status, _) = transact(&home, overrides, change, || {
            if cancel.is_cancelled() {
                Err(cancelled())
            } else {
                Ok(())
            }
        })?;
        Ok(status)
    })
    .await
    .map_err(|_| unavailable())?
}

fn transact(
    home: &Path,
    overrides: LaunchOverrides,
    change: Option<Change>,
    check: impl Fn() -> Result<(), ClientError>,
) -> Result<(Status, Value), ClientError> {
    check()?;
    let mut config = storage::read(home, false, true).map_err(|_| {
        ClientError::new("DIRECT_ACCESS_CONFIG", "Cannot read the daemon configuration.")
    })?;
    let mut listen = resolve::daemon_listen(
        &config,
        overrides.listen.as_deref(),
        overrides.port.as_deref(),
    )
    .into_owned();
    let tcp = direct_access_tcp(&listen).map_err(|_| unsupported_listen())?;
    let mut network = tcp.map(|(_, network)| network);
    let mut password_saved = durable_password(&config);

    if let Some(change) = change {
        if !matches!(change.mode, Mode::Unchanged) && overrides.listen.is_some() {
            return Err(ClientError::new(
                "DIRECT_ACCESS_LISTEN_OVERRIDDEN",
                "The daemon launch overrides the listen address.",
            ));
        }
        if change.password.is_some() && overrides.password {
            return Err(ClientError::new(
                "DIRECT_ACCESS_PASSWORD_OVERRIDDEN",
                "The daemon launch overrides the password.",
            ));
        }
        let mut changed = false;
        if !matches!(change.mode, Mode::Unchanged) {
            let (port, _) = tcp.ok_or_else(unsupported_listen)?;
            let (address, on_network) = if let Some(address) = change.listen {
                let (_, network) = direct_access_tcp(&address)
                    .map_err(|_| unsupported_listen())?
                    .ok_or_else(unsupported_listen)?;
                (address, network)
            } else {
                let network = matches!(change.mode, Mode::Network);
                let host = if network { "0.0.0.0" } else { "127.0.0.1" };
                (format!("{host}:{port}"), network)
            };
            if on_network && !password_saved && change.password.is_none() {
                return Err(ClientError::new(
                    "DIRECT_ACCESS_PASSWORD_REQUIRED",
                    "Set a daemon password before enabling network access.",
                ));
            }
            network = Some(on_network);
            if config.pointer("/daemon/listen").and_then(Value::as_str) != Some(address.as_str()) {
                set(&mut config, "daemon.listen", Some(&json!(&address)));
                listen = address;
                changed = true;
            }
        }
        if let Some(password) = change.password {
            let hash = bcrypt::hash(password.as_bytes(), bcrypt::DEFAULT_COST).map_err(|_| {
                ClientError::new("DIRECT_ACCESS_CONFIG", "Cannot hash the daemon password.")
            })?;
            set(&mut config, "daemon.auth.password", Some(&json!(hash)));
            password_saved = true;
            changed = true;
        }
        if changed {
            check()?;
            storage::save(home, &config).map_err(|_| {
                ClientError::new("DIRECT_ACCESS_CONFIG", "Cannot save the daemon configuration.")
            })?;
        }
    }

    let status = Status {
        listen,
        network,
        password_set: overrides.password || password_saved,
        listen_overridden: overrides.listen.is_some(),
        password_overridden: overrides.password,
    };
    Ok((status, config))
}
