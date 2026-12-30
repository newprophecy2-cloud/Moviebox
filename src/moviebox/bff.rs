use base64::{engine::general_purpose::STANDARD, Engine as _};
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, RwLock};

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
const TV_CACHE_TTL_SECS: u64 = 120;

#[derive(Clone)]
struct TvProfile {
    device_id: String,
    gaid: String,
    user_agent: String,
}

impl TvProfile {
    fn new() -> Self {
        Self {
            device_id: hex::encode(uuid::Uuid::new_v4().as_bytes()),
            gaid: uuid::Uuid::new_v4().to_string(),
            user_agent: "com.community.oneroom/50020142 (Linux; U; Android 13; en_US; Pixel 7; Build/TQ2A.230405.003; Cronet/135.0.7012.3)".to_string(),
        }
    }
}

fn parse_retry_after_secs(headers: &reqwest::header::HeaderMap, default_secs: u64) -> u64 {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|s| s.clamp(5, 300))
        .unwrap_or(default_secs)
}

fn earliest_url_expiry_sec(streams: &[Value]) -> Option<u64> {
    let mut min_exp: Option<u64> = None;
    for s in streams {
        let Some(raw_url) = s.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Ok(parsed) = url::Url::parse(raw_url) {
            for (k, v) in parsed.query_pairs() {
                if k == "t" {
                    if let Ok(ts) = v.parse::<u64>() {
                        min_exp = Some(match min_exp {
                            Some(cur) => cur.min(ts),
                            None => ts,
                        });
                    }
                }
            }
        }
    }
    min_exp
}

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
    tv_token_lock: Mutex<()>,
    tv_profile: TvProfile,
    tv_cache: RwLock<HashMap<String, (Vec<Value>, Instant)>>,
    tv_inflight: RwLock<HashMap<String, Arc<Notify>>>,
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
            tv_token_lock: Mutex::new(()),
            tv_profile: TvProfile::new(),
            tv_cache: RwLock::new(HashMap::new()),
            tv_inflight: RwLock::new(HashMap::new()),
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
        let build_tag = format!(
            "{stamp}.{}",
            md5_hex(format!("{}oneroom{stamp}", self.cfg.cert_sha256).as_bytes())
        );

        let is_eu = self.cfg.region_tag.to_lowercase().contains("eu")
            || self.cfg.region_tag.to_lowercase().contains("frankfurt");
        let (pkg, vc, ua, tz, region, dev_id, gaid, brand, model) = if is_tv {
            (
                "com.community.mbox.tv",
                50040023u64,
                self.tv_profile.user_agent.as_str(),
                if is_eu {
                    "Europe/Berlin"
                } else {
                    "Asia/Singapore"
                },
                if is_eu { "DE" } else { "SG" },
                self.tv_profile.device_id.clone(),
                self.tv_profile.gaid.clone(),
                "Google",
                "Pixel 7",
            )
        } else {
            (
                "com.community.oneroom",
                50020142u64,
                "com.community.oneroom/50020142 (Linux; U; Android 13; en_US; 21121210G; Build/TQ2A.230405.003; Cronet/135.0.7012.3)",
                if is_eu { "Europe/Berlin" } else { "Asia/Singapore" },
                if is_eu { "DE" } else { "SG" },
                hex::encode(uuid::Uuid::new_v4().as_bytes()),
                uuid::Uuid::new_v4().to_string(),
                "Redmi",
                "21121210G",
            )
        };

        let client_info = json!({
            "package_name": pkg,
            "version_name": "4.0.05.1221.web_socialmedia",
            "version_code": vc,
            "os": "android",
            "os_version": "13",
            "install_ch": "web_socialmedia",
            "device_id": dev_id,
            "install_store": "web_socialmedia",
            "gaid": gaid,
            "brand": brand,
            "model": model,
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
            let canonical = build_canonical_string(
                method,
                "application/json",
                "application/json",
                full_url,
                body,
                ts,
            );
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
                            *self.visitor_token.write().await =
                                Some((tok.clone(), Instant::now() + Duration::from_secs(1200)));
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

    pub async fn request_mobile_bff(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&str>,
    ) -> Result<(u16, String), String> {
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

    async fn tv_cache_get(&self, key: &str) -> Option<Vec<Value>> {
        let guard = self.tv_cache.read().await;
        if let Some((items, exp)) = guard.get(key) {
            if *exp > Instant::now() && !items.is_empty() {
                return Some(items.clone());
            }
        }
        None
    }

    async fn tv_cache_put(&self, key: String, items: Vec<Value>) {
        if items.is_empty() {
            return;
        }
        let now_u64 = now_ms() / 1000;
        let ttl_secs = match earliest_url_expiry_sec(&items) {
            Some(exp_u64) => {
                if exp_u64 <= now_u64 + 35 {
                    return;
                }
                TV_CACHE_TTL_SECS.min(exp_u64 - now_u64 - 30)
            }
            None => TV_CACHE_TTL_SECS,
        };
        if ttl_secs < 5 {
            return;
        }
        let mut guard = self.tv_cache.write().await;
        if guard.len() >= 1000 {
            let now = Instant::now();
            guard.retain(|_, (_, exp)| *exp > now);
            if guard.len() >= 1000 {
                guard.clear();
            }
        }
        guard.insert(key, (items, Instant::now() + Duration::from_secs(ttl_secs)));
    }

    async fn ensure_tv_token(&self, force: bool) -> Result<String, &'static str> {
        if !self.is_configured() {
            return Err("unconfigured");
        }
        if !force {
            if let Some((tok, exp)) = self.tv_token.read().await.as_ref() {
                if *exp > Instant::now() && !tok.is_empty() {
                    return Ok(tok.clone());
                }
            }
        }

        let _lock = self.tv_token_lock.lock().await;
        if !force {
            if let Some((tok, exp)) = self.tv_token.read().await.as_ref() {
                if *exp > Instant::now() && !tok.is_empty() {
                    return Ok(tok.clone());
                }
            }
        }
        if self.is_cooled(TV_BASE_URL).await {
            tracing::warn!(event = "tv_token_cooldown_skip", region = %self.cfg.region_tag);
            return Err("rate_limited");
        }

        let full_url = format!("{TV_BASE_URL}/wefeed-tv-bff/user/visitor-login");
        for attempt in 0..2 {
            let t0 = Instant::now();
            let headers = self.build_headers("POST", &full_url, Some("{}"), None, true);
            match self
                .http
                .post(&full_url)
                .timeout(Duration::from_millis(4500))
                .headers(headers)
                .body("{}")
                .send()
                .await
            {
                Ok(resp) => {
                    let st = resp.status().as_u16();
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    if st == 429 {
                        let secs = parse_retry_after_secs(resp.headers(), 60);
                        self.cooldown(TV_BASE_URL, secs).await;
                        tracing::warn!(
                            event = "tv_token_rate_limited",
                            status = st,
                            retry_after_secs = secs,
                            elapsed_ms
                        );
                        return Err("rate_limited");
                    }
                    if st >= 500 && attempt == 0 {
                        tracing::warn!(event = "tv_token_retry", status = st, elapsed_ms, attempt);
                        continue;
                    }
                    if st != 200 {
                        tracing::warn!(event = "tv_token_http_error", status = st, elapsed_ms);
                        return Err("auth_failed");
                    }
                    match resp.json::<Value>().await {
                        Ok(val) => {
                            let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
                            let tok = val
                                .pointer("/data/token")
                                .or_else(|| val.get("token"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if tok.is_empty() {
                                tracing::warn!(
                                    event = "tv_token_missing",
                                    upstream_code = code,
                                    elapsed_ms
                                );
                                return Err("auth_failed");
                            }
                            *self.tv_token.write().await =
                                Some((tok.clone(), Instant::now() + Duration::from_secs(5400)));
                            tracing::info!(event = "tv_token_ok", upstream_code = code, elapsed_ms);
                            return Ok(tok);
                        }
                        Err(_) => {
                            tracing::warn!(event = "tv_token_invalid_json", elapsed_ms);
                            return Err("invalid_json");
                        }
                    }
                }
                Err(e) => {
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    let is_timeout = e.is_timeout();
                    tracing::warn!(
                        event = "tv_token_network_error",
                        is_timeout,
                        elapsed_ms,
                        attempt
                    );
                    if attempt == 0 {
                        continue;
                    }
                    return Err(if is_timeout {
                        "timeout"
                    } else {
                        "network_error"
                    });
                }
            }
        }
        Err("auth_failed")
    }

    pub async fn fetch_tv_streams(&self, subject_id: &str, se: &str, ep: &str) -> Vec<Value> {
        let cache_key = format!("{subject_id}:{se}:{ep}:{}", self.cfg.region_tag);
        if let Some(hit) = self.tv_cache_get(&cache_key).await {
            tracing::info!(
                event = "tv_play_cache_hit",
                subject_id,
                se,
                ep,
                valid_count = hit.len()
            );
            return hit;
        }

        // Deduplicate concurrent identical in-flight requests
        loop {
            let existing = {
                let guard = self.tv_inflight.read().await;
                guard.get(&cache_key).cloned()
            };
            if let Some(notify) = existing {
                notify.notified().await;
                if let Some(hit) = self.tv_cache_get(&cache_key).await {
                    return hit;
                }
                break;
            }
            let notify = Arc::new(Notify::new());
            let mut guard = self.tv_inflight.write().await;
            if let Some(prev) = guard.get(&cache_key).cloned() {
                drop(guard);
                prev.notified().await;
                if let Some(hit) = self.tv_cache_get(&cache_key).await {
                    return hit;
                }
                break;
            }
            guard.insert(cache_key.clone(), notify.clone());
            drop(guard);

            let res = self.fetch_tv_streams_uncached(subject_id, se, ep).await;
            if !res.is_empty() {
                self.tv_cache_put(cache_key.clone(), res.clone()).await;
            }
            {
                let mut g = self.tv_inflight.write().await;
                g.remove(&cache_key);
            }
            notify.notify_waiters();
            return res;
        }

        self.fetch_tv_streams_uncached(subject_id, se, ep).await
    }

    async fn fetch_tv_streams_uncached(&self, subject_id: &str, se: &str, ep: &str) -> Vec<Value> {
        if self.is_cooled(TV_BASE_URL).await {
            tracing::warn!(event = "tv_play_cooldown_skip", subject_id, se, ep);
            return Vec::new();
        }
        let mut tok = match self.ensure_tv_token(false).await {
            Ok(t) => t,
            Err(kind) => {
                tracing::warn!(
                    event = "tv_play_no_token",
                    subject_id,
                    se,
                    ep,
                    error_kind = kind
                );
                return Vec::new();
            }
        };

        let full_url = format!("{TV_BASE_URL}/wefeed-tv-bff/subject/play-info/v2?subjectId={subject_id}&se={se}&ep={ep}");
        for attempt in 0..2 {
            let t0 = Instant::now();
            let headers = self.build_headers("GET", &full_url, None, Some(&tok), true);
            match self
                .http
                .get(&full_url)
                .timeout(Duration::from_millis(5000))
                .headers(headers)
                .send()
                .await
            {
                Ok(resp) => {
                    let st = resp.status().as_u16();
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    if st == 401 && attempt == 0 {
                        tracing::warn!(
                            event = "tv_play_auth_retry",
                            subject_id,
                            se,
                            ep,
                            status = st,
                            elapsed_ms
                        );
                        match self.ensure_tv_token(true).await {
                            Ok(nt) => {
                                tok = nt;
                                continue;
                            }
                            Err(kind) => {
                                tracing::warn!(
                                    event = "tv_play_reauth_failed",
                                    subject_id,
                                    se,
                                    ep,
                                    error_kind = kind
                                );
                                return Vec::new();
                            }
                        }
                    }
                    if st == 429 {
                        let secs = parse_retry_after_secs(resp.headers(), 60);
                        self.cooldown(TV_BASE_URL, secs).await;
                        tracing::warn!(
                            event = "tv_play_rate_limited",
                            subject_id,
                            se,
                            ep,
                            status = st,
                            retry_after_secs = secs,
                            elapsed_ms
                        );
                        return Vec::new();
                    }
                    if st >= 500 && attempt == 0 {
                        tracing::warn!(
                            event = "tv_play_5xx_retry",
                            subject_id,
                            se,
                            ep,
                            status = st,
                            elapsed_ms
                        );
                        continue;
                    }
                    if st != 200 {
                        tracing::warn!(
                            event = "tv_play_http_error",
                            subject_id,
                            se,
                            ep,
                            status = st,
                            elapsed_ms
                        );
                        return Vec::new();
                    }
                    match resp.json::<Value>().await {
                        Ok(val) => {
                            let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
                            let list = val
                                .pointer("/data/resources")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            let raw_count = list.len();
                            let mut out = Vec::new();
                            for f in list {
                                let u = f
                                    .get("url")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if !u.starts_with("http") || is_placeholder_payload(&u) {
                                    continue;
                                }
                                let res_str = f
                                    .get("resolution")
                                    .and_then(|v| {
                                        v.as_str()
                                            .map(String::from)
                                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                                    })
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
                            let valid_count = out.len();
                            if valid_count == 0 {
                                tracing::warn!(
                                    event = "tv_play_empty",
                                    subject_id,
                                    se,
                                    ep,
                                    status = st,
                                    upstream_code = code,
                                    raw_count,
                                    valid_count,
                                    elapsed_ms
                                );
                            } else {
                                tracing::info!(
                                    event = "tv_play_ok",
                                    subject_id,
                                    se,
                                    ep,
                                    status = st,
                                    upstream_code = code,
                                    raw_count,
                                    valid_count,
                                    elapsed_ms
                                );
                            }
                            return out;
                        }
                        Err(_) => {
                            tracing::warn!(
                                event = "tv_play_invalid_json",
                                subject_id,
                                se,
                                ep,
                                status = st,
                                elapsed_ms
                            );
                            return Vec::new();
                        }
                    }
                }
                Err(e) => {
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    let is_timeout = e.is_timeout();
                    tracing::warn!(
                        event = "tv_play_network_error",
                        subject_id,
                        se,
                        ep,
                        is_timeout,
                        elapsed_ms,
                        attempt
                    );
                    if attempt == 0 {
                        continue;
                    }
                    return Vec::new();
                }
            }
        }
        Vec::new()
    }
}
