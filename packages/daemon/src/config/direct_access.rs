//! Offline, local-only transaction for direct access settings.
use super::{resolve, storage, transactions::set};
use anyhow::{Result, ensure};
use base64::Engine as _;
use psess_client::ClientError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::path::Path;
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
}

// An omitted password retains the current one; null must not look like omission.
fn present_password<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Zeroizing<String>>, D::Error> {
    String::deserialize(deserializer).map(|value| Some(Zeroizing::new(value)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
    mode: Mode,
    #[serde(default, deserialize_with = "present_password")]
    password: Option<Zeroizing<String>>,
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

pub(crate) fn parse(input: &[u8]) -> Result<Change> {
    let invalid = || ClientError::new("DIRECT_ACCESS_INPUT", "Invalid direct access change.");
    ensure!(input.len() as u64 <= MAX_REQUEST_BYTES, invalid());
    let change: Change = serde_json::from_slice(input).map_err(|_| invalid())?;
    if let Some(password) = &change.password {
        ensure!(
            !password.trim().is_empty() && password.len() <= 72 && !password.contains('\0'),
            ClientError::new(
                "DIRECT_ACCESS_INVALID_PASSWORD",
                "Enter a non-blank password of up to 72 UTF-8 bytes with no NUL characters."
            )
        );
    }
    Ok(change)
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

pub(crate) async fn configure(
    home: &Path,
    overrides: LaunchOverrides,
    change: Option<Change>,
    cancel: &CancellationToken,
) -> Result<Status> {
    let home = home.to_owned();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        let mut config = storage::read(&home, false, true).map_err(|_| {
            ClientError::new(
                "DIRECT_ACCESS_CONFIG",
                "Cannot read the daemon configuration.",
            )
        })?;
        let mut listen = resolve::daemon_listen(
            &config,
            overrides.listen.as_deref(),
            overrides.port.as_deref(),
        )
        .into_owned();
        let tcp = crate::transport::direct_access_tcp(&listen).map_err(|_| unsupported_listen())?;
        let mut network = tcp.map(|(_, network)| network);
        let mut password_saved = durable_password(&config);

        if let Some(Change { mode, password }) = change {
            ensure!(
                matches!(mode, Mode::Unchanged) || overrides.listen.is_none(),
                ClientError::new(
                    "DIRECT_ACCESS_LISTEN_OVERRIDDEN",
                    "The daemon launch overrides the listen address."
                )
            );
            ensure!(
                password.is_none() || !overrides.password,
                ClientError::new(
                    "DIRECT_ACCESS_PASSWORD_OVERRIDDEN",
                    "The daemon launch overrides the password."
                )
            );
            let new_listen = match mode {
                Mode::Unchanged => None,
                Mode::Local | Mode::Network => {
                    let (port, _) = tcp.ok_or_else(unsupported_listen)?;
                    let on_network = matches!(mode, Mode::Network);
                    ensure!(
                        !on_network || password_saved || password.is_some(),
                        ClientError::new(
                            "DIRECT_ACCESS_PASSWORD_REQUIRED",
                            "Set a daemon password before enabling network access."
                        )
                    );
                    let host = if on_network { "0.0.0.0" } else { "127.0.0.1" };
                    network = Some(on_network);
                    let address = format!("{host}:{port}");
                    (config.pointer("/daemon/listen").and_then(Value::as_str)
                        != Some(address.as_str()))
                    .then_some(address)
                }
            };
            let changed = new_listen.is_some() || password.is_some();
            if let Some(new_listen) = new_listen {
                set(&mut config, "daemon.listen", Some(&json!(&new_listen)));
                listen = new_listen;
            }
            if let Some(password) = password {
                let hash =
                    bcrypt::hash(password.as_bytes(), bcrypt::DEFAULT_COST).map_err(|_| {
                        ClientError::new("DIRECT_ACCESS_CONFIG", "Cannot hash the daemon password.")
                    })?;
                set(&mut config, "daemon.auth.password", Some(&json!(hash)));
                password_saved = true;
            }
            if changed {
                ensure!(
                    !cancel.is_cancelled(),
                    ClientError::new("DIRECT_ACCESS_CANCELLED", "Direct access change cancelled.")
                );
                storage::save(&home, &config).map_err(|_| {
                    ClientError::new(
                        "DIRECT_ACCESS_CONFIG",
                        "Cannot save the daemon configuration.",
                    )
                })?;
            }
        }

        Ok(Status {
            listen,
            network,
            password_set: overrides.password || password_saved,
            listen_overridden: overrides.listen.is_some(),
            password_overridden: overrides.password,
        })
    })
    .await?
}
