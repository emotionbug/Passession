//! Same token exchange as expo-notifications `getExpoPushTokenAsync` (original
//! expo_push_client.dart). The daemon accepts Expo tokens, never the device's
//! FCM or APNs token.

use super::PushFailure;
use crate::{action::PlatformError, platform::Shared};
use psess_client::transport::http::{Bytes, Client, Method, StatusCode, header};
use psess_url::Url;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

pub(crate) const PROJECT_ID: &str = "0e7f65ce-0367-46c8-a238-2b65963d235a";
const INSTALLATION_KEY: &str = "mobile.expo.installationId";

pub(super) async fn issue(shared: &Arc<Shared>, device_token: &str) -> Result<String, PushFailure> {
    let installation = match shared.mobile.prefs.get_string(INSTALLATION_KEY) {
        Some(id) => id,
        None => {
            let id = uuid::Uuid::new_v4().hyphenated().to_string().to_lowercase();
            let prefs_shared = shared.clone();
            let saved_id = id.clone();
            tokio::task::spawn_blocking(move || {
                prefs_shared
                    .mobile
                    .prefs
                    .set_string(INSTALLATION_KEY, &saved_id)
            })
            .await
            .map_err(|e| PlatformError::native(e.to_string()))?
            .map_err(|_| {
                PlatformError::native("Could not save the push notification installation identity.")
            })?;
            id
        }
    };
    let environment = crate::native::push_environment()?;
    if environment != "development" && environment != "production" {
        let error = PlatformError::native("Cannot determine the signing profile APNs environment.");
        return Err(error.into());
    }
    let body = json!({
        "type": if cfg!(target_os = "ios") { "apns" } else { "fcm" },
        "deviceId": installation,
        "development": environment == "development",
        "appId": crate::paths::MOBILE_APP_ID,
        "deviceToken": device_token,
        "projectId": PROJECT_ID,
    });
    tokio::time::timeout(Duration::from_secs(30), exchange(body))
        .await
        .map_err(|_| unavailable())?
}

async fn exchange(body: Value) -> Result<String, PushFailure> {
    let client = Client::from_env(Duration::from_secs(20));
    let mut url = Url::parse("https://exp.host/--/api/v2/push/getExpoPushToken")
        .expect("valid Expo endpoint");
    let mut post = Some(Bytes::from(
        serde_json::to_vec(&body).map_err(|_| unavailable())?,
    ));
    let mut redirects = 0;
    let response = loop {
        let method = if post.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        let headers = [(header::ACCEPT, "*/*")].into_iter().chain(
            post.as_ref()
                .map(|_| (header::CONTENT_TYPE, "application/json")),
        );
        let response = client
            .send(method, &url, headers, post.clone())
            .await
            .map_err(|_| unavailable())?;
        match response.status().as_u16() {
            301..=303 => post = None,
            307 | 308 => {}
            _ => break response,
        }
        let Some(next) = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| url.join(location).ok())
        else {
            break response;
        };
        if redirects == 10 || next.scheme() != "https" {
            return Err(unavailable());
        }
        redirects += 1;
        url = next;
    };
    let status = response.status();
    if !status.is_success() {
        // Do not expose the response body: the upstream can echo device tokens.
        if retryable_status(status) {
            return Err(unavailable());
        }
        return Err(PlatformError::native(format!(
            "Expo rejected push registration (HTTP {}). Check the app’s EAS project and push credentials.",
            status.as_u16()
        ))
        .into());
    }
    let bytes = response.bytes(64 * 1024).await.map_err(|_| unavailable())?;
    let token = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| {
            v.get("data")?
                .get("expoPushToken")?
                .as_str()
                .map(str::to_owned)
        })
        .filter(|token| valid_token(token))
        .ok_or_else(|| PlatformError::native("Expo returned an invalid push token."))?;
    Ok(token)
}

fn unavailable() -> PushFailure {
    PushFailure::Transient(PlatformError::native(
        "Expo push registration is temporarily unavailable. Check your connection. Registration will retry.",
    ))
}

fn retryable_status(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
}

/// `^(ExponentPushToken|ExpoPushToken)\[[^\]]+\]$`
fn valid_token(token: &str) -> bool {
    let rest = token
        .strip_prefix("ExponentPushToken[")
        .or_else(|| token.strip_prefix("ExpoPushToken["));
    rest.and_then(|r| r.strip_suffix(']'))
        .is_some_and(|inner| !inner.is_empty() && !inner.contains(']'))
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_exchange_retries_service_failures_but_not_bad_credentials() {
        use super::StatusCode;
        assert!(super::retryable_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(super::retryable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(super::retryable_status(StatusCode::REQUEST_TIMEOUT));
        assert!(!super::retryable_status(StatusCode::UNAUTHORIZED));
        assert!(!super::retryable_status(StatusCode::BAD_REQUEST));
    }

    #[test]
    fn token_shape() {
        assert!(super::valid_token("ExponentPushToken[abc]"));
        assert!(super::valid_token("ExpoPushToken[x]"));
        assert!(!super::valid_token("ExpoPushToken[]"));
        assert!(!super::valid_token("ExpoPushToken[a]b]"));
    }
}
