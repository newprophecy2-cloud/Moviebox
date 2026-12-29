use axum::http::HeaderMap;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::config::REPLAY_WINDOW_MS;

type HmacSha256 = Hmac<Sha256>;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn sign_relay_request(
    secret: &str,
    ts_str: &str,
    method: &str,
    path_and_query: &str,
    body_text: &str,
) -> Option<String> {
    if secret.is_empty() {
        return None;
    }
    let payload = format!("{ts_str}\n{}\n{path_and_query}\n{body_text}", method.to_uppercase());
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(payload.as_bytes());
    Some(hex::encode(mac.finalize().into_bytes()))
}

pub fn verify_relay_auth(
    headers: &HeaderMap,
    secret: &str,
    method: &str,
    path_and_query: &str,
    body_text: &str,
) -> bool {
    if secret.is_empty() {
        return false;
    }
    let ts_str = match headers.get("x-pv-relay-timestamp").and_then(|v| v.to_str().ok()) {
        Some(v) if !v.trim().is_empty() => v.trim(),
        _ => return false,
    };
    let sig_hex = match headers.get("x-pv-relay-signature").and_then(|v| v.to_str().ok()) {
        Some(v) if !v.trim().is_empty() => v.trim(),
        _ => return false,
    };
    let ts: i64 = match ts_str.parse() {
        Ok(n) => n,
        Err(_) => return false,
    };
    if (now_ms() - ts).abs() > REPLAY_WINDOW_MS {
        return false;
    }
    let Some(expected) = sign_relay_request(secret, ts_str, method, path_and_query, body_text) else {
        return false;
    };
    let a = sig_hex.as_bytes();
    let b = expected.as_bytes();
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn relay_hmac_auth_validates_and_rejects_tampering() {
        let ts = now_ms().to_string();
        let sig = sign_relay_request("dev-secret-123", &ts, "POST", "/wefeed-mobile-bff/subject-api/search/v2", r#"{"keyword":"solo"}"#).unwrap();
        let mut h = HeaderMap::new();
        h.insert("x-pv-relay-timestamp", HeaderValue::from_str(&ts).unwrap());
        h.insert("x-pv-relay-signature", HeaderValue::from_str(&sig).unwrap());
        assert!(verify_relay_auth(&h, "dev-secret-123", "POST", "/wefeed-mobile-bff/subject-api/search/v2", r#"{"keyword":"solo"}"#));
        assert!(!verify_relay_auth(&h, "wrong-secret", "POST", "/wefeed-mobile-bff/subject-api/search/v2", r#"{"keyword":"solo"}"#));
        assert!(!verify_relay_auth(&h, "dev-secret-123", "POST", "/wefeed-mobile-bff/subject-api/search/v2", r#"{"keyword":"other"}"#));
    }
}
