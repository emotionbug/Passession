//! Decoding for core-admitted auxiliary HTTP replies. Routing, authentication,
//! redirects, cancellation and wire size limits remain owned by gui-core.

use base64::Engine;
use serde_json::Value;

pub const IMAGE_MAX_BYTES: usize = 32 * 1024 * 1024;

pub const MAX_BASE64_BYTES: usize = IMAGE_MAX_BYTES.div_ceil(3) * 4;
pub const INVALID_IMAGE_BODY: &str = "Invalid HTTP image payload";

/// The response event is borrowed. Hand off only its bounded payload, never the
/// enclosing response or a second, decoded copy on the event thread.
pub struct ImageBody {
    encoded: String,
    mime: String,
}

impl ImageBody {
    pub fn decode(self) -> Result<(Vec<u8>, String), String> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(self.encoded)
            .map_err(|_| INVALID_IMAGE_BODY.to_owned())?;
        if bytes.len() > IMAGE_MAX_BYTES {
            return Err(INVALID_IMAGE_BODY.into());
        }
        Ok((bytes, self.mime))
    }
}

pub fn image_body(response: &Value) -> Result<ImageBody, String> {
    let payload = &response["payload"];
    let invalid = || super::tr("tailnet.invalidHttpResponse");
    let encoded = payload["bodyBase64"].as_str().ok_or_else(invalid)?;
    if encoded.len() > MAX_BASE64_BYTES {
        return Err(invalid());
    }
    Ok(ImageBody {
        encoded: encoded.to_owned(),
        mime: payload["contentType"].as_str().unwrap_or("").to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_only_the_correlated_http_payload() {
        let reply =
            serde_json::json!({"payload": {"bodyBase64": "aW1hZ2U=", "contentType": "image/png"}});
        assert_eq!(
            image_body(&reply).unwrap().decode().unwrap(),
            (b"image".to_vec(), "image/png".to_string())
        );
        assert!(image_body(&serde_json::json!({"bodyBase64": "aW1hZ2U="})).is_err());
        assert!(
            image_body(&serde_json::json!({"payload": {"bodyBase64": "!invalid"}}))
                .and_then(ImageBody::decode)
                .is_err()
        );
    }
}
