use super::{Alert, AppState, Kind, Store};
use anyhow::Result;
use chrono::Utc;
use reqwest::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::Duration};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Channel {
    Ntfy,
    Discord,
    Telegram,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Destinations {
    ntfy_topic: Option<String>,
    discord_webhook: Option<String>,
    telegram_token: Option<String>,
    telegram_chat: Option<i64>,
    pub(super) github_token: Option<String>,
}

pub(super) fn client() -> reqwest::Result<Client> {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(10))
        .user_agent("Passession-Signals")
        .build()
}

fn token(value: &str) -> bool {
    (20..=128).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn account(id: &str) -> bool {
    !id.starts_with('0') && id.bytes().all(|c| c.is_ascii_digit()) && id.parse::<u64>().is_ok()
}

impl Destinations {
    // A channel is provisioned on the host, never from a workspace file or client URL.
    pub(super) async fn read(app: &AppState) -> Self {
        let path = app.home.join("signals-destinations.json");
        let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
            return Self::default();
        };
        if !meta.is_file() || meta.len() > 8192 {
            return Self::default();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Self::default();
            }
        }
        let Ok(bytes) = tokio::fs::read(path).await else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    fn fingerprint(&self, channel: Channel) -> Option<String> {
        let mut digest = Sha256::new();
        match channel {
            Channel::Ntfy => {
                let topic = self.ntfy_topic.as_deref()?;
                if !token(topic) || topic.len() > 64 {
                    return None;
                }
                digest.update(topic);
            }
            Channel::Discord => {
                let url = self.discord_webhook.as_deref()?;
                let (id, secret) = url
                    .strip_prefix("https://discord.com/api/webhooks/")?
                    .split_once('/')?;
                if !account(id) || !token(secret) {
                    return None;
                }
                digest.update(url);
            }
            Channel::Telegram => {
                let bot = self.telegram_token.as_deref()?;
                let (id, secret) = bot.split_once(':')?;
                let chat = self.telegram_chat?;
                if !account(id) || !token(secret) || chat == 0 {
                    return None;
                }
                digest.update(bot);
                digest.update(chat.to_be_bytes());
            }
        }
        Some(hex::encode(&digest.finalize()[..12]))
    }

    pub(super) fn available(&self) -> BTreeMap<Channel, String> {
        [Channel::Ntfy, Channel::Discord, Channel::Telegram]
            .into_iter()
            .filter_map(|key| self.fingerprint(key).map(|value| (key, value)))
            .collect()
    }

    fn request(&self, client: &Client, channel: Channel, kind: Kind) -> RequestBuilder {
        let text = match kind {
            Kind::Finished => "Passession: session finished.",
            Kind::Error => "Passession: session failed.",
            Kind::Permission => "Passession: permission requested.",
            Kind::Issue => "Passession: new GitHub issue.",
            Kind::FailedCi => "Passession: GitHub Actions failed.",
            Kind::Comment => "Passession: new pull request comment.",
        };
        match channel {
            Channel::Ntfy => client.post("https://ntfy.sh/").json(&json!({
                "topic": self.ntfy_topic, "message": text,
            })),
            Channel::Discord => {
                client
                    .post(self.discord_webhook.as_deref().unwrap())
                    .json(&json!({
                        "content": text, "allowed_mentions": {"parse": []},
                    }))
            }
            Channel::Telegram => client
                .post(format!(
                    "https://api.telegram.org/bot{}/sendMessage",
                    self.telegram_token.as_deref().unwrap()
                ))
                .json(&json!({"chat_id": self.telegram_chat, "text": text})),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Receipt {
    at: i64,
    kind: Kind,
    status: Status,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Status {
    Unconfirmed,
    Sent,
    Suspended,
    Throttled,
}

fn due(at: i64, enabled: i64, last: i64, now: i64) -> bool {
    at > enabled && at > last && at <= now && now - at < 300_000 && now - last >= 60_000
}

pub(super) async fn deliver(app: &AppState, alert: Alert) -> Result<()> {
    let runtime = &app.agents.notifications.signals;
    let mut store = {
        let _guard = runtime.gate.lock().await;
        Store::load(app).await?
    };
    let Some(rule) = store.rules.remove(&alert.agent) else {
        return Ok(());
    };
    if rule.scope.workspace != alert.workspace
        || !rule.choices.notify.contains(&alert.kind)
        || alert.at <= rule.enabled
    {
        return Ok(());
    }
    let client = client()?;
    for (channel, approved) in rule.choices.channels {
        // A preceding channel may have taken a full HTTP timeout.
        if !rule.scope.active(app, &alert.agent).await? {
            break;
        }
        if alert.kind.github() {
            let Some(repo) = rule.choices.repository.as_deref() else {
                break;
            };
            if super::github::origin(app, &rule.scope.cwd).await.as_deref() != Some(repo) {
                break;
            }
        }
        let destinations = Destinations::read(app).await;
        let guard = runtime.gate.lock().await;
        let mut store = Store::load(app).await?;
        let Some(current) = store
            .rules
            .get_mut(&alert.agent)
            .filter(|r| r.revision == rule.revision)
        else {
            break;
        };
        let now = Utc::now().timestamp_millis();
        let last = store
            .last
            .entry(channel)
            .or_default()
            .entry(alert.kind)
            .or_default();
        let status = if destinations.fingerprint(channel).as_ref() != Some(&approved) {
            Status::Suspended
        } else if !due(alert.at, rule.enabled, *last, now) {
            Status::Throttled
        } else {
            *last = now;
            Status::Unconfirmed
        };
        let send = matches!(status, Status::Unconfirmed);
        current.delivery.insert(
            channel,
            Receipt {
                at: now,
                kind: alert.kind,
                status,
            },
        );
        // Reserve durably before POST. A timeout or restart cannot safely be retried.
        store.save(app).await?;
        drop(guard);
        if !send {
            continue;
        }
        let sent = destinations
            .request(&client, channel, alert.kind)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success());
        // Never expose a reqwest error, response body, or URL (may contain credentials).
        if sent {
            let _guard = runtime.gate.lock().await;
            let mut store = Store::load(app).await?;
            if let Some(receipt) = store
                .rules
                .get_mut(&alert.agent)
                .filter(|r| r.revision == rule.revision)
                .and_then(|r| r.delivery.get_mut(&channel))
            {
                receipt.status = Status::Sent;
                store.save(app).await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_redirectable_destinations_and_pin_approval_to_chat() {
        let mut config = Destinations {
            telegram_token: Some("42:abcdefghijklmnopqrstuvwxyz".into()),
            telegram_chat: Some(-100),
            ntfy_topic: Some("../../private/abcdefghijklmnopqrstuvwxyz".into()),
            ..Default::default()
        };
        let before = config.fingerprint(Channel::Telegram).unwrap();
        config.telegram_chat = Some(-101);
        assert_ne!(config.fingerprint(Channel::Telegram).unwrap(), before);
        assert!(config.fingerprint(Channel::Ntfy).is_none());
        for webhook in [
            "https://discord.com@localhost/api/webhooks/42/abcdefghijklmnopqrstuvwxyz",
            "https://discord.com/api/webhooks/42/abcdefghijklmnopqrstuvwxyz?thread_id=2",
            "https://discord.com/api/webhooks/42/abcdefghijklmnopqrst%2fother",
        ] {
            config.discord_webhook = Some(webhook.to_owned());
            assert!(config.fingerprint(Channel::Discord).is_none());
        }
        config.discord_webhook =
            Some("https://discord.com/api/webhooks/42/abcdefghijklmnopqrstuvwxyz".into());
        let metadata = serde_json::to_string(&config.available()).unwrap();
        assert!(!metadata.contains("abcdefghijklmnop") && !metadata.contains("https://"));
    }

    #[test]
    fn replay_and_backlog_do_not_escape_the_cooldown() {
        assert!(!due(100_000, 90_000, 100_000, 200_000));
        assert!(!due(120_000, 130_000, 100_000, 200_000));
        assert!(!due(120_000, 90_000, 100_000, 140_000));
        assert!(!due(120_000, 90_000, 100_000, 500_000));
        assert!(due(160_000, 90_000, 100_000, 160_000));
    }
}
