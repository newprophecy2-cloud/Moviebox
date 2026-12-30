use std::env;

pub const DEFAULT_MB_CERT_SHA256: &str =
    "03d4b741632d136bc23e2de4c6adcdb7712f1980b619c183221801730bbd0410";
pub const MAX_BODY_BYTES: usize = 64 * 1024;
pub const REPLAY_WINDOW_MS: i64 = 120_000;

#[derive(Clone)]
pub struct AppConfig {
    pub port: u16,
    pub node_id: String,
    pub region_tag: String,
    pub version: String,
    pub relay_secret: String,
    pub upstream_secret_bytes: Option<Vec<u8>>,
    pub cert_sha256: String,
}

impl AppConfig {
    pub fn from_env() -> Self {
        let port = env::var("PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10000);
        let node_id = env::var("NODE_ID")
            .or_else(|_| env::var("RENDER_SERVICE_NAME"))
            .unwrap_or_else(|_| "pv-mb-rust-local".to_string());
        let region_tag = env::var("RELAY_REGION_TAG")
            .or_else(|_| env::var("RENDER_REGION"))
            .unwrap_or_else(|_| "singapore".to_string());
        let relay_secret = env::var("MB_RELAY_SECRET").unwrap_or_default().trim().to_string();
const DEFAULT_UPSTREAM_SECRET_BYTES: &[u8] =
    b"\xef\xa8\x91\x97\x4e\xec\xd3\x14\x8d\xf6\x3a\xa6\x11\x60\x2d\xef\xd1\x01\x25\x9b\xa5\x21\x02\x2c\x57\xae\x05\x66\xbd\x8e";

        let upstream_secret_bytes = env::var("MB_UPSTREAM_SECRET_HEX")
            .ok()
            .and_then(|raw| {
                let clean: String = raw
                    .trim()
                    .strip_prefix("hex:")
                    .unwrap_or(raw.trim())
                    .chars()
                    .filter(|c| c.is_ascii_hexdigit())
                    .collect();
                if clean.len() >= 32 && clean.len() % 2 == 0 {
                    hex::decode(clean).ok()
                } else {
                    None
                }
            })
            .or_else(|| Some(DEFAULT_UPSTREAM_SECRET_BYTES.to_vec()));
        let cert_sha256 = env::var("MB_CERT_SHA256")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_MB_CERT_SHA256.to_string());

        Self {
            port,
            node_id,
            region_tag,
            version: env!("CARGO_PKG_VERSION").to_string(),
            relay_secret,
            upstream_secret_bytes,
            cert_sha256,
        }
    }
}
