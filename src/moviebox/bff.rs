use base64::{engine::general_purpose::STANDARD, Engine as _};
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use crate::config::AppConfig;
use crate::moviebox::normalize::is_placeholder_payload;

type HmacMd5 = Hmac<Md5>;

pub const MOBILE_BFF_HOSTS: [&str; 9] = [
    "https://api6.aoneroom.com",
    "https://api5.aoneroom.com",
    "https://api4.aoneroom.com",
    "https://api4sg.aoneroom.com",
    "https://api3.aoneroom.com",
    "https://api7.aoneroom.com",
    "https://api.inmoviebox.com",
    "https://api6sg.aoneroom.com",
    "https://api8.aoneroom.com",
];

pub const TV_BASE_URL: &str = "https://tv.aoneroom.com";
const SIGNATURE_BODY_MAX_BYTES: usize = 102_400;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    hex::encode(h.finalize())
}

pub fn sorted_query_string(raw_url: &str) -> String {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return String::new();
    };
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in parsed.query_pairs() {
        map.entry(k.into_owned()).or_default().push(v.into_owned());
    }
    let mut parts = Vec::new();
    for (k, vals) in map {
        for v in vals {
            parts.push(format!("{k}={v}"));
        }
    }
    parts.join("&")
}

pub fn build_canonical_string(
    method: &str,
    accept: &str,
    content_type: &str,
    full_url: &str,
    body: Option<&str>,
    ts: u64,
) -> String {
    let canonical_url = match url::Url::parse(full_url) {
        Ok(u) => {
            let q = sorted_query_string(full_url);
            if q.is_empty() {
                u.path().to_string()
            } else {
                format!("{}?{q}", u.path())
            }
        }
        Err(_) => full_url.to_string(),
    };
    let (body_len, body_hash) = match body {
        Some(b) => {
            let bytes = b.as_bytes();
            let slice = if bytes.len() > SIGNATURE_BODY_MAX_BYTES {
                &bytes[..SIGNATURE_BODY_MAX_BYTES]
            } else {
                bytes
            };
            (bytes.len().to_string(), md5_hex(slice))
        }
        None => (String::new(), String::new()),
    };
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}",
        method.to_uppercase(),
        accept,
        content_type,
        body_len,
        ts,
        body_hash,
        canonical_url
    )
}

pub struct BffClient {
    http: reqwest::Client,
    cfg: AppConfig,
    active_host_idx: AtomicUsize,
    cooldowns: RwLock<HashMap<String, Instant>>,
    visitor_token: RwLock<Option<(String, Instant)>>,
    tv_token: RwLock<Option<(String, Instant)>>,
}

impl BffClient {
    pub fn new(http: reqwest::Client, cfg: AppConfig) -> Self {
        Self {
            http,
            cfg,
            active_host_idx: AtomicUsize::new(0),
            cooldowns: RwLock::new(HashMap::new()),
            visitor_token: RwLock::new(None),
            tv_token: RwLock::new(None),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.cfg.upstream_secret_bytes.is_some()
    }

    fn build_headers(
        &self,
        method: &str,
        full_url: &str,
        body: Option<&str>,
        auth_token: Option<&str>,
        is_tv: bool,
    ) -> reqwest::header::HeaderMap {
        let ts = now_ms();
        let ts_str = ts.to_string();
        let rev: String = ts_str.chars().rev().collect();
        let client_token = format!("{ts_str},{}", md5_hex(rev.as_bytes()));

        let sec = ts / 1000;
        let ms = ts % 1000;
        let rand_part = ts % 1000;
        let stamp = format!("{sec}{ms:03}000{rand_part}");
        let build_tag = format!("{stamp}.{}", md5_hex(format!("{}oneroom{stamp}", self.cfg.cert_sha256).as_bytes()));

        let is_eu = self.cfg.region_tag.to_lowercase().contains("eu")
            || self.cfg.region_tag.to_lowercase().contains("frankfurt");
        let (pkg, vc, ua, tz, region) = if is_tv {
            (
                "com.community.mbox.tv",
                50040023u64,
                "com.community.mbox.tv/50040023 (Linux; U; Android 13; en_US; SHIELD Android TV)",
                if is_eu { "Europe/Berlin" } else { "Asia/Singapore" },
                if is_eu { "DE" } else { "SG" },
            )
        } else {
            (
                "com.community.oneroom",
                50020142u64,
                "com.community.oneroom/50020142 (Linux; U; Android 13; en_US; 21121210G; Build/TQ2A.230405.003; Cronet/135.0.7012.3)",
                if is_eu { "Europe/Berlin" } else { "Asia/Singapore" },
                if is_eu { "DE" } else { "SG" },
            )
        };

        let client_info = json!({
            "package_name": pkg,
            "version_name": "4.0.05.1221.web_socialmedia",
            "version_code": vc,
            "os": "android",
            "os_version": "13",
            "install_ch": "web_socialmedia",
            "device_id": hex::encode(uuid::Uuid::new_v4().as_bytes()),
            "install_store": "web_socialmedia",
            "gaid": uuid::Uuid::new_v4().to_string(),
            "brand": "Redmi",
            "model": "21121210G",
            "system_language": "en",
            "net": "NETWORK_WIFI",
            "region": region,
            "timezone": tz,
            "sp_code": "",
            "X-Play-Mode": "2",
            "X-Client-Build": build_tag,
        })
        .to_string();

        let mut map = reqwest::header::HeaderMap::new();
        let _ = map.insert("Accept", "application/json".parse().unwrap());
        let _ = map.insert("Content-Type", "application/json".parse().unwrap());
        let _ = map.insert("User-Agent", ua.parse().unwrap());
        let _ = map.insert("x-client-token", client_token.parse().unwrap());
        let _ = map.insert("x-client-build", build_tag.parse().unwrap());
        let _ = map.insert("x-client-status", "0".parse().unwrap());
        let _ = map.insert("x-client-info", client_info.parse().unwrap());

        if let Some(tok) = auth_token.filter(|s| !s.is_empty()) {
            if let Ok(hv) = format!("Bearer {tok}").parse() {
                map.insert("Authorization", hv);
            }
        }
        if let Some(secret) = &self.cfg.upstream_secret_bytes {
            let canonical = build_canonical_string(method, "application/json", "application/json", full_url, body, ts);
            if let Ok(mut mac) = HmacMd5::new_from_slice(secret) {
                mac.update(canonical.as_bytes());
                let sig = STANDARD.encode(mac.finalize().into_bytes());
                if let Ok(hv) = format!("{ts}|2|{sig}").parse() {
                    map.insert("x-tr-signature", hv);
                }
            }
        }
        map
    }

    async fn is_cooled(&self, host: &str) -> bool {
        self.cooldowns
            .read()
            .await
            .get(host)
            .map(|until| *until > Instant::now())
            .unwrap_or(false)
    }

    async fn cooldown(&self, host: &str, secs: u64) {
        self.cooldowns
            .write()
            .await
            .insert(host.to_string(), Instant::now() + Duration::from_secs(secs));
    }

    async fn ensure_visitor_token(&self, force: bool) -> Result<String, String> {
        if !self.is_configured() {
            return Err("MB_UPSTREAM_SECRET_HEX not configured".to_string());
        }
        if !force {
            if let Some((tok, exp)) = self.visitor_token.read().await.as_ref() {
                if *exp > Instant::now() && !tok.is_empty() {
                    return Ok(tok.clone());
                }
            }
        }
        let start = self.active_host_idx.load(Ordering::Relaxed) % 7;
        for offset in 0..7 {
            let idx = (start + offset) % 7;
            let host = MOBILE_BFF_HOSTS[idx];
            if self.is_cooled(host).await {
                continue;
            }
            let full_url = format!("{host}/wefeed-mobile-bff/user-api/visitor-login");
            let headers = self.build_headers("POST", &full_url, Some("{}"), None, false);
            if let Ok(resp) = self
                .http
                .post(&full_url)
                .timeout(Duration::from_millis(3800))
                .headers(headers)
                .body("{}")
                .send()
                .await
            {
                if resp.status().as_u16() == 200 {
                    if let Ok(val) = resp.json::<Value>().await {
                        let tok = val
                            .pointer("/data/token")
                            .or_else(|| val.get("token"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if !tok.is_empty() {
                            self.active_host_idx.store(idx, Ordering::Relaxed);
                            *self.visitor_token.write().await = Some((tok.clone(), Instant::now() + Duration::from_secs(1200)));
                            return Ok(tok);
                        }
                    }
                } else {
                    self.cooldown(host, 45).await;
                }
            } else {
                self.cooldown(host, 45).await;
            }
        }
        Err("Mobile BFF visitor login unavailable".to_string())
    }

    pub async fn request_mobile_bff(&self, method: &str, path_and_query: &str, body: Option<&str>) -> Result<(u16, String), String> {
        let mut tok = self.ensure_visitor_token(false).await?;
        let mut refreshed = false;
        let start = self.active_host_idx.load(Ordering::Relaxed) % 7;

        for offset in 0..7 {
            let idx = (start + offset) % 7;
            let host = MOBILE_BFF_HOSTS[idx];
            if self.is_cooled(host).await {
                continue;
            }
            let full_url = format!("{host}{path_and_query}");
            for host_attempt in 0..2 {
                let headers = self.build_headers(method, &full_url, body, Some(&tok), false);
                let req = if method == "POST" {
                    self.http
                        .post(&full_url)
                        .timeout(Duration::from_millis(4500))
                        .headers(headers)
                        .body(body.unwrap_or("{}").to_string())
                } else {
                    self.http
                        .get(&full_url)
                        .timeout(Duration::from_millis(4500))
                        .headers(headers)
                };
                match req.send().await {
                    Ok(resp) => {
                        let st = resp.status().as_u16();
                        if st == 401 && !refreshed && host_attempt == 0 {
                            refreshed = true;
                            if let Ok(nt) = self.ensure_visitor_token(true).await {
                                tok = nt;
                                continue;
                            }
                            break;
                        }
                        if matches!(st, 403 | 406 | 407 | 429) || st >= 500 {
                            self.cooldown(host, if st == 429 { 60 } else { 30 }).await;
                            break;
                        }
                        let txt = resp.text().await.unwrap_or_default();
                        self.active_host_idx.store(idx, Ordering::Relaxed);
                        return Ok((st, txt));
                    }
                    Err(_) => {
                        self.cooldown(host, 30).await;
                        break;
                    }
                }
            }
        }
        Err("Mobile BFF hosts exhausted".to_string())
    }

    async fn ensure_tv_token(&self, force: bool) -> Option<String> {
        if !self.is_configured() {
            return None;
        }
        if !force {
            if let Some((tok, exp)) = self.tv_token.read().await.as_ref() {
                if *exp > Instant::now() && !tok.is_empty() {
                    return Some(tok.clone());
                }
            }
        }
        let full_url = format!("{TV_BASE_URL}/wefeed-tv-bff/user/visitor-login");
        let headers = self.build_headers("POST", &full_url, Some("{}"), None, true);
        let resp = self
            .http
            .post(&full_url)
            .timeout(Duration::from_millis(3500))
            .headers(headers)
            .body("{}")
            .send()
            .await
            .ok()?;
        if resp.status().as_u16() != 200 {
            return None;
        }
        let val: Value = resp.json().await.ok()?;
        let tok = val
            .pointer("/data/token")
            .or_else(|| val.get("token"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if tok.is_empty() {
            return None;
        }
        *self.tv_token.write().await = Some((tok.clone(), Instant::now() + Duration::from_secs(5400)));
        Some(tok)
    }

    pub async fn fetch_tv_streams(&self, subject_id: &str, se: &str, ep: &str) -> Vec<Value> {
        let Some(mut tok) = self.ensure_tv_token(false).await else {
            return Vec::new();
        };
        let full_url = format!("{TV_BASE_URL}/wefeed-tv-bff/subject/play-info/v2?subjectId={subject_id}&se={se}&ep={ep}");
        for attempt in 0..2 {
            let headers = self.build_headers("GET", &full_url, None, Some(&tok), true);
            if let Ok(resp) = self
                .http
                .get(&full_url)
                .timeout(Duration::from_millis(4000))
                .headers(headers)
                .send()
                .await
            {
                if resp.status().as_u16() == 401 && attempt == 0 {
                    if let Some(nt) = self.ensure_tv_token(true).await {
                        tok = nt;
                        continue;
                    }
                    return Vec::new();
                }
                if resp.status().as_u16() == 200 {
                    if let Ok(val) = resp.json::<Value>().await {
                        let list = val.pointer("/data/resources").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                        let mut out = Vec::new();
                        for f in list {
                            let u = f.get("url").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                            if !u.starts_with("http") || is_placeholder_payload(&u) {
                                continue;
                            }
                            let res_str = f
                                .get("resolution")
                                .and_then(|v| v.as_str().map(String::from).or_else(|| v.as_u64().map(|n| n.to_string())))
                                .unwrap_or_else(|| "720".to_string());
                            let res_num: u32 = res_str
                                .split(|c: char| !c.is_ascii_digit())
                                .find(|s| s.len() >= 3 && s.len() <= 4)
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(720);
                            out.push(json!({
                                "id": f.get("resourceId").or_else(|| f.get("id")).cloned().unwrap_or(json!(format!("tv_{subject_id}_{se}_{ep}_{res_num}"))),
                                "format": "MP4",
                                "resolutions": res_num.to_string(),
                                "size": f.get("size").cloned().unwrap_or(json!("0")),
                                "duration": f.get("duration").cloned().unwrap_or(json!(0)),
                                "codecName": f.get("codec").cloned().unwrap_or(json!("h264")),
                                "url": u,
                            }));
                        }
                        return out;
                    }
                }
            }
            break;
        }
        Vec::new()
    }
}
