use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use p256::{ecdh::EphemeralSecret, EncodedPoint, PublicKey};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use crate::moviebox::normalize::is_placeholder_payload;

type HmacSha256 = Hmac<Sha256>;

pub const H5_SEARCH_ORIGINS: [&str; 2] = ["https://movieboxhd.net", "https://h5-api.aoneroom.com"];
pub const H5_PLAY_ORIGINS: [&str; 2] = ["https://movieboxhd.net", "https://officialmoviebox.com"];

const MOBILE_UA: &str = "Mozilla/5.0 (Linux; Android 13) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Mobile Safari/537.36";
const DESKTOP_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36";

#[derive(Clone)]
pub struct H5PlaySession {
    pub mode: String,
    pub kid: String,
    pub site: String,
    pub expires_at_sec: u64,
    pub server_time_offset_ms: i64,
    pub aes_key: [u8; 32],
    pub sign_key: [u8; 32],
}

pub struct H5Client {
    http: reqwest::Client,
    region_tag: String,
    token_cache: RwLock<Option<(String, Instant)>>,
    detail_path_cache: RwLock<HashMap<String, (String, Instant)>>,
    sessions: RwLock<HashMap<String, H5PlaySession>>,
}

fn now_sec() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn len_prefixed(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(4 + b.len());
    out.extend_from_slice(&(b.len() as u32).to_be_bytes());
    out.extend_from_slice(b);
    out
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn random_b64url(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

impl H5Client {
    pub fn new(http: reqwest::Client, region_tag: String) -> Self {
        Self {
            http,
            region_tag,
            token_cache: RwLock::new(None),
            detail_path_cache: RwLock::new(HashMap::new()),
            sessions: RwLock::new(HashMap::new()),
        }
    }

    pub async fn has_cached_token(&self) -> bool {
        self.token_cache
            .read()
            .await
            .as_ref()
            .map(|(_, exp)| *exp > Instant::now())
            .unwrap_or(false)
    }

    pub async fn ensure_token(&self, force_refresh: bool) -> Result<String, String> {
        if !force_refresh {
            if let Some((tok, exp)) = self.token_cache.read().await.as_ref() {
                if *exp > Instant::now() && !tok.is_empty() {
                    return Ok(tok.clone());
                }
            }
        }

        for origin in H5_SEARCH_ORIGINS {
            let url = format!("{origin}/wefeed-h5api-bff/subject/trending?page=1&perPage=1");
            let resp = self
                .http
                .get(&url)
                .timeout(Duration::from_millis(4500))
                .header("Accept", "application/json")
                .header("Origin", origin)
                .header("Referer", format!("{origin}/"))
                .header("User-Agent", MOBILE_UA)
                .send()
                .await;
            if let Ok(r) = resp {
                if let Some(x_user) = r.headers().get("x-user").and_then(|v| v.to_str().ok()) {
                    if let Ok(v) = serde_json::from_str::<Value>(x_user.trim()) {
                        if let Some(tok) = v.get("token").and_then(|t| t.as_str()).map(str::trim) {
                            if !tok.is_empty() {
                                *self.token_cache.write().await = Some((
                                    tok.to_string(),
                                    Instant::now() + Duration::from_secs(900),
                                ));
                                return Ok(tok.to_string());
                            }
                        }
                    }
                }
            }
        }
        Err("Failed to obtain H5 visitor token".to_string())
    }

    async fn fetch_search_once(&self, h5_path: &str, body_payload: &str, tok: &str) -> Option<Value> {
        for origin in H5_SEARCH_ORIGINS {
            let url = format!("{origin}{h5_path}");
            let resp = self
                .http
                .post(&url)
                .timeout(Duration::from_millis(5500))
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .header("Origin", origin)
                .header("Referer", format!("{origin}/"))
                .header("Authorization", format!("Bearer {tok}"))
                .header("User-Agent", MOBILE_UA)
                .body(body_payload.to_string())
                .send()
                .await;
            if let Ok(r) = resp {
                let status = r.status().as_u16();
                if let Ok(val) = r.json::<Value>().await {
                    if status == 200 && val.get("code").and_then(|c| c.as_i64()) == Some(0) {
                        return Some(val);
                    }
                    if status == 400 || status == 401 {
                        return None;
                    }
                }
            }
        }
        None
    }

    pub async fn search(&self, bff_path: &str, body_text: &str) -> Result<String, String> {
        let is_suggest = bff_path.contains("search-suggest");
        let h5_path = if is_suggest {
            "/wefeed-h5api-bff/subject/search-suggest"
        } else {
            "/wefeed-h5api-bff/subject/search"
        };
        let req_val: Value = serde_json::from_str(body_text).unwrap_or_else(|_| json!({}));
        let req_subject_type = req_val.get("subjectType").and_then(|v| v.as_i64()).unwrap_or(0);
        let req_page = req_val.get("page").and_then(|v| v.as_i64()).unwrap_or(1);
        let should_merge_series = !is_suggest && req_subject_type == 0 && req_page == 1;

        for attempt in 0..2 {
            let tok = self.ensure_token(attempt > 0).await?;
            let mut series_req = req_val.clone();
            if let Some(obj) = series_req.as_object_mut() {
                obj.insert("subjectType".to_string(), json!(2));
            }
            let series_body = series_req.to_string();

            let (primary_opt, series_opt) = tokio::join!(
                self.fetch_search_once(h5_path, body_text, &tok),
                async {
                    if should_merge_series {
                        self.fetch_search_once(h5_path, &series_body, &tok).await
                    } else {
                        None
                    }
                }
            );

            if let Some(mut val) = primary_opt {
                if !is_suggest {
                    if let Some(data) = val.get_mut("data").and_then(|d| d.as_object_mut()) {
                        let mut items = data
                            .get("items")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let mut seen: HashSet<String> = items
                            .iter()
                            .filter_map(|it| it.get("subjectId").and_then(|v| v.as_str()).map(String::from))
                            .collect();
                        if let Some(s_val) = series_opt {
                            if let Some(s_items) = s_val.pointer("/data/items").and_then(|v| v.as_array()) {
                                for s_it in s_items {
                                    let sid = s_it
                                        .get("subjectId")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    if sid.is_empty() || seen.insert(sid) {
                                        items.push(s_it.clone());
                                    }
                                }
                            }
                        }
                        // Cache discovered detailPaths for ultra-fast subsequent play/v2
                        {
                            let mut dp_map = self.detail_path_cache.write().await;
                            let exp = Instant::now() + Duration::from_secs(600);
                            for it in &items {
                                if let (Some(sid), Some(dp)) = (
                                    it.get("subjectId").and_then(|v| v.as_str()),
                                    it.get("detailPath").and_then(|v| v.as_str()),
                                ) {
                                    if !sid.is_empty() && !dp.is_empty() {
                                        if dp_map.len() > 500 {
                                            dp_map.clear();
                                        }
                                        dp_map.insert(sid.to_string(), (dp.to_string(), exp));
                                    }
                                }
                            }
                        }
                        data.insert("items".to_string(), Value::Array(items.clone()));
                        if !data.contains_key("results") {
                            let results = if items.is_empty() {
                                json!([])
                            } else {
                                json!([{ "subjects": items }])
                            };
                            data.insert("results".to_string(), results);
                        }
                        if !data.contains_key("list") {
                            data.insert("list".to_string(), Value::Array(items));
                        }
                    }
                }
                return Ok(val.to_string());
            }
        }
        Err("H5 search exhausted".to_string())
    }

    pub async fn fetch_detail_raw(&self, subject_id: &str) -> Result<Value, String> {
        for attempt in 0..2 {
            let tok = self.ensure_token(attempt > 0).await?;
            for origin in H5_PLAY_ORIGINS {
                let url = format!("{origin}/wefeed-h5api-bff/detail?subjectId={subject_id}");
                if let Ok(resp) = self
                    .http
                    .get(&url)
                    .timeout(Duration::from_millis(4500))
                    .header("Accept", "application/json")
                    .header("Origin", origin)
                    .header("Referer", format!("{origin}/"))
                    .header("Authorization", format!("Bearer {tok}"))
                    .header("User-Agent", MOBILE_UA)
                    .send()
                    .await
                {
                    if resp.status().as_u16() == 200 {
                        if let Ok(val) = resp.json::<Value>().await {
                            if val.get("code").and_then(|c| c.as_i64()) == Some(0) {
                                if let Some(dp) = val.pointer("/data/subject/detailPath").and_then(|v| v.as_str()) {
                                    if !dp.is_empty() {
                                        self.detail_path_cache.write().await.insert(
                                            subject_id.to_string(),
                                            (dp.to_string(), Instant::now() + Duration::from_secs(600)),
                                        );
                                    }
                                }
                                return Ok(val);
                            }
                        }
                    }
                }
            }
        }
        Err("H5 detail unavailable".to_string())
    }

    pub async fn subject_get_via_h5(&self, subject_id: &str) -> Result<String, String> {
        let raw = self.fetch_detail_raw(subject_id).await?;
        let subject = raw.pointer("/data/subject").cloned().unwrap_or_else(|| json!({}));
        let seasons = raw
            .pointer("/data/resource/seasons")
            .or_else(|| raw.pointer("/data/seasons"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let mut data_obj = match subject {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        data_obj.insert("seasons".to_string(), seasons);
        Ok(json!({ "code": 0, "message": "ok", "data": Value::Object(data_obj) }).to_string())
    }

    pub async fn season_info_via_h5(&self, subject_id: &str) -> Result<String, String> {
        let raw = self.fetch_detail_raw(subject_id).await?;
        let seasons = raw
            .pointer("/data/resource/seasons")
            .or_else(|| raw.pointer("/data/seasons"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        Ok(json!({ "code": 0, "message": "ok", "data": { "seasons": seasons } }).to_string())
    }

    pub async fn tab_operating_via_h5(&self) -> Result<String, String> {
        for origin in H5_SEARCH_ORIGINS {
            let url = format!("{origin}/wefeed-h5api-bff/subject/trending?page=1&perPage=24");
            if let Ok(resp) = self
                .http
                .get(&url)
                .timeout(Duration::from_millis(4500))
                .header("Accept", "application/json")
                .header("Origin", origin)
                .header("Referer", format!("{origin}/"))
                .header("User-Agent", MOBILE_UA)
                .send()
                .await
            {
                if resp.status().as_u16() == 200 {
                    if let Ok(val) = resp.json::<Value>().await {
                        if val.get("code").and_then(|c| c.as_i64()) == Some(0) {
                            let subjects = val
                                .pointer("/data/subjectList")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            let anime: Vec<Value> = subjects
                                .iter()
                                .filter(|s| {
                                    let g = s.get("genre").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                                    let c = s.get("countryName").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                                    g.contains("anime") || (g.contains("animation") && c.contains("japan"))
                                })
                                .cloned()
                                .collect();
                            let kdrama: Vec<Value> = subjects
                                .iter()
                                .filter(|s| {
                                    let c = s.get("countryName").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                                    c.contains("korea")
                                })
                                .cloned()
                                .collect();
                            let mut groups = Vec::new();
                            if !anime.is_empty() {
                                groups.push(json!({ "title": "Trending Anime", "subjects": anime }));
                            }
                            if !kdrama.is_empty() {
                                groups.push(json!({ "title": "Popular K-Drama", "subjects": kdrama }));
                            }
                            groups.push(json!({ "title": "Trending Now", "subjects": subjects }));
                            return Ok(json!({ "code": 0, "message": "ok", "data": { "items": groups } }).to_string());
                        }
                    }
                }
            }
        }
        Err("H5 catalog unavailable".to_string())
    }

    async fn get_detail_path(&self, subject_id: &str) -> String {
        if let Some((dp, exp)) = self.detail_path_cache.read().await.get(subject_id) {
            if *exp > Instant::now() && !dp.is_empty() {
                return dp.clone();
            }
        }
        if let Ok(raw) = self.fetch_detail_raw(subject_id).await {
            if let Some(dp) = raw.pointer("/data/subject/detailPath").and_then(|v| v.as_str()) {
                return dp.to_string();
            }
        }
        String::new()
    }

    async fn ensure_play_session(&self, origin_base: &str, tok: &str, force_refresh: bool) -> Result<H5PlaySession, String> {
        let cur_sec = now_sec();
        if !force_refresh {
            if let Some(s) = self.sessions.read().await.get(origin_base) {
                if s.expires_at_sec > cur_sec + 15 {
                    return Ok(s.clone());
                }
            }
        }

        let secret = EphemeralSecret::random(&mut rand::thread_rng());
        let pub_point = EncodedPoint::from(secret.public_key());
        let raw_pub_b64 = URL_SAFE_NO_PAD.encode(pub_point.as_bytes());

        let sess_url = format!("{origin_base}/wefeed-h5api-bff/play/crypto/session");
        let resp = self
            .http
            .post(&sess_url)
            .timeout(Duration::from_millis(5000))
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("Origin", origin_base)
            .header("Referer", format!("{origin_base}/"))
            .header("Authorization", format!("Bearer {tok}"))
            .header("User-Agent", DESKTOP_UA)
            .json(&json!({ "v": 1, "client_public_key": raw_pub_b64 }))
            .send()
            .await
            .map_err(|e| e.to_string())?;

        let sj: Value = resp.json().await.map_err(|e| e.to_string())?;
        if sj.get("code").and_then(|c| c.as_i64()) != Some(0) {
            return Err(format!("H5 play session rejected: {}", sj.get("message").and_then(|v| v.as_str()).unwrap_or("err")));
        }

        if sj.get("mode").and_then(|v| v.as_str()) == Some("plaintext") {
            let s = H5PlaySession {
                mode: "plaintext".to_string(),
                kid: String::new(),
                site: origin_base.trim_start_matches("https://").to_string(),
                expires_at_sec: cur_sec + 300,
                server_time_offset_ms: 0,
                aes_key: [0u8; 32],
                sign_key: [0u8; 32],
            };
            self.sessions.write().await.insert(origin_base.to_string(), s.clone());
            return Ok(s);
        }

        let c = sj.get("crypto").ok_or_else(|| "Missing crypto block".to_string())?;
        let srv_pub_b64 = c.get("server_public_key").and_then(|v| v.as_str()).unwrap_or("");
        let salt_b64 = c.get("salt").and_then(|v| v.as_str()).unwrap_or("");
        let kid = c.get("kid").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let site = c.get("site").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let expires_at_sec = c.get("expires_at").and_then(|v| v.as_u64()).unwrap_or(cur_sec + 300);
        let server_time = c.get("server_time").and_then(|v| v.as_i64()).unwrap_or(cur_sec as i64);

        let srv_pub_bytes = URL_SAFE_NO_PAD.decode(srv_pub_b64).map_err(|e| e.to_string())?;
        let srv_pub = PublicKey::from_sec1_bytes(&srv_pub_bytes).map_err(|e| e.to_string())?;
        let shared = secret.diffie_hellman(&srv_pub);

        let salt = URL_SAFE_NO_PAD.decode(salt_b64).map_err(|e| e.to_string())?;
        let hk = Hkdf::<Sha256>::new(Some(&salt), shared.raw_secret_bytes().as_slice());

        let aes_info = json!(["wefeed-play", 1, &kid, &site]).to_string();
        let sign_info = json!(["wefeed-play-sign", 1, &kid, &site]).to_string();
        let mut aes_key = [0u8; 32];
        let mut sign_key = [0u8; 32];
        hk.expand(aes_info.as_bytes(), &mut aes_key).map_err(|_| "hkdf aes expand failed".to_string())?;
        hk.expand(sign_info.as_bytes(), &mut sign_key).map_err(|_| "hkdf sign expand failed".to_string())?;

        let sess = H5PlaySession {
            mode: "encrypted".to_string(),
            kid,
            site,
            expires_at_sec,
            server_time_offset_ms: server_time * 1000 - now_ms(),
            aes_key,
            sign_key,
        };
        self.sessions.write().await.insert(origin_base.to_string(), sess.clone());
        Ok(sess)
    }

    async fn play_via_origin(&self, origin_base: &str, subject_id: &str, se: &str, ep: &str, detail_path: &str) -> Option<Value> {
        let tz = if self.region_tag.to_lowercase().contains("eu") || self.region_tag.to_lowercase().contains("frankfurt") {
            "Europe/Berlin"
        } else {
            "Asia/Singapore"
        };

        for attempt in 0..2 {
            let tok = match self.ensure_token(attempt > 0).await {
                Ok(t) => t,
                Err(_) => continue,
            };
            let sess = match self.ensure_play_session(origin_base, &tok, attempt > 0).await {
                Ok(s) => s,
                Err(_) => continue,
            };

            let mut params: Vec<(&str, &str)> = vec![
                ("ep", ep),
                ("se", se),
                ("streamSignType", "1"),
                ("subjectId", subject_id),
            ];
            if !detail_path.is_empty() {
                params.push(("detailPath", detail_path));
            }
            params.sort_by(|a, b| a.0.cmp(b.0));

            let qs = params.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
            let play_url = format!("{origin_base}/wefeed-h5api-bff/subject/play/v2?{qs}");
            let detail_href = if detail_path.is_empty() {
                format!("{origin_base}/")
            } else {
                format!("{origin_base}/en/detail/{detail_path}")
            };

            let fp = URL_SAFE_NO_PAD.encode(
                json!({
                    "v": 1,
                    "d": {
                        "c": random_hex(16),
                        "g": "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero) (0x0000C0DE)), SwiftShader driver)",
                        "h": 8, "m": 8, "s": [1920, 1080],
                        "t": tz, "l": ["en-US", "en"],
                        "a": "124.04347527516074", "p": "Linux x86_64", "w": false
                    },
                    "url": detail_href,
                    "pId": "ssr-movieboxId"
                })
                .to_string()
                .as_bytes(),
            );

            let mut req_builder = self
                .http
                .get(&play_url)
                .timeout(Duration::from_millis(5500))
                .header("Accept", "application/json")
                .header("Origin", origin_base)
                .header("Referer", &detail_href)
                .header("User-Agent", DESKTOP_UA)
                .header("Authorization", format!("Bearer {tok}"))
                .header("X-Play-Fingerprint", &fp);

            let mut req_id = String::new();
            if sess.mode == "encrypted" {
                req_id = random_b64url(16);
                let ts = ((now_ms() + sess.server_time_offset_ms) / 1000).to_string();
                let mut msg = Vec::new();
                msg.extend_from_slice(b"wefeed-play-sign-v1");
                msg.extend_from_slice(&(params.len() as u32).to_be_bytes());
                for (k, v) in &params {
                    msg.extend_from_slice(&len_prefixed(k));
                    msg.extend_from_slice(&len_prefixed(v));
                }
                msg.extend_from_slice(&len_prefixed(&sess.kid));
                msg.extend_from_slice(&len_prefixed(&req_id));
                msg.extend_from_slice(&len_prefixed("1"));
                msg.extend_from_slice(&len_prefixed(&ts));

                if let Ok(mut mac) = <HmacSha256 as Mac>::new_from_slice(&sess.sign_key) {
                    mac.update(&msg);
                    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
                    req_builder = req_builder
                        .header("X-Play-Key-Id", &sess.kid)
                        .header("X-Play-Request-Id", &req_id)
                        .header("X-Play-Sign-Version", "1")
                        .header("X-Play-Timestamp", &ts)
                        .header("X-Play-Signature", &sig);
                }
            }

            if let Ok(resp) = req_builder.send().await {
                if let Ok(pj) = resp.json::<Value>().await {
                    if pj.get("code").and_then(|c| c.as_i64()) == Some(0) {
                        let mut data_obj = pj.get("data").cloned().unwrap_or_else(|| json!({}));
                        if sess.mode == "encrypted" {
                            if let (Some(ct_b64), Some(iv_b64)) = (
                                data_obj.get("ciphertext").and_then(|v| v.as_str()),
                                data_obj.get("iv").and_then(|v| v.as_str()),
                            ) {
                                if let (Ok(ct), Ok(iv)) = (URL_SAFE_NO_PAD.decode(ct_b64), URL_SAFE_NO_PAD.decode(iv_b64)) {
                                    if iv.len() == 12 {
                                        let cipher = Aes256Gcm::new_from_slice(&sess.aes_key).ok()?;
                                        let aad = json!([1, &sess.kid, &sess.site, &req_id]).to_string();
                                        let payload = Payload { msg: &ct, aad: aad.as_bytes() };
                                        if let Ok(pt) = cipher.decrypt(Nonce::from_slice(&iv), payload) {
                                            if let Ok(dec) = serde_json::from_slice::<Value>(&pt) {
                                                data_obj = dec;
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        let streams: Vec<Value> = data_obj
                            .get("streams")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|s| {
                                s.get("url")
                                    .and_then(|u| u.as_str())
                                    .map(|u| u.starts_with("http") && !is_placeholder_payload(u))
                                    .unwrap_or(false)
                            })
                            .collect();
                        if !streams.is_empty() {
                            data_obj["streams"] = Value::Array(streams);
                            return Some(data_obj);
                        }
                    }

                    let reason = pj.get("reason").and_then(|v| v.as_str()).unwrap_or("");
                    if attempt == 0 && matches!(reason, "KEY_MISSING" | "KEY_EXPIRED_OR_NOT_FOUND" | "IP_MISMATCH") {
                        continue;
                    }
                }
            }

            // Secondary H5 fallback: /wefeed-h5api-bff/subject/download
            let dl_url = if detail_path.is_empty() {
                format!("{origin_base}/wefeed-h5api-bff/subject/download?subjectId={subject_id}&se={se}&ep={ep}")
            } else {
                format!("{origin_base}/wefeed-h5api-bff/subject/download?subjectId={subject_id}&se={se}&ep={ep}&detailPath={detail_path}")
            };
            if let Ok(dr) = self
                .http
                .get(&dl_url)
                .timeout(Duration::from_millis(5000))
                .header("Accept", "application/json")
                .header("Origin", origin_base)
                .header("Referer", &detail_href)
                .header("Authorization", format!("Bearer {tok}"))
                .header("User-Agent", DESKTOP_UA)
                .send()
                .await
            {
                if let Ok(dj) = dr.json::<Value>().await {
                    if dj.get("code").and_then(|c| c.as_i64()) == Some(0) {
                        let dls: Vec<Value> = dj
                            .pointer("/data/downloads")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|d| {
                                d.get("url")
                                    .and_then(|u| u.as_str())
                                    .map(|u| u.starts_with("http") && !is_placeholder_payload(u))
                                    .unwrap_or(false)
                            })
                            .map(|d| {
                                json!({
                                    "id": d.get("id").cloned().unwrap_or(json!("")),
                                    "format": "MP4",
                                    "resolutions": d.get("resolution").cloned().unwrap_or(json!("720")),
                                    "size": d.get("size").cloned().unwrap_or(json!("0")),
                                    "duration": 0,
                                    "codecName": "h264",
                                    "url": d.get("url").cloned().unwrap_or(json!("")),
                                })
                            })
                            .collect();
                        if !dls.is_empty() {
                            return Some(json!({
                                "streams": dls,
                                "captions": dj.pointer("/data/captions").cloned().unwrap_or(json!([])),
                            }));
                        }
                    }
                }
            }
            break;
        }
        None
    }

    pub async fn play(&self, subject_id: &str, se: &str, ep: &str) -> Option<Value> {
        let dp = self.get_detail_path(subject_id).await;
        for origin in H5_PLAY_ORIGINS {
            if let Some(data_obj) = self.play_via_origin(origin, subject_id, se, ep, &dp).await {
                return Some(data_obj);
            }
        }
        None
    }

    pub async fn captions_via_h5(&self, subject_id: &str, resource_id: &str) -> Result<String, String> {
        let tok = self.ensure_token(false).await?;
        let dp = self.get_detail_path(subject_id).await;
        for origin in H5_SEARCH_ORIGINS {
            let mut url = format!(
                "{origin}/wefeed-h5api-bff/subject/caption?format=MP4&id={resource_id}&subjectId={subject_id}"
            );
            if !dp.is_empty() {
                url.push_str(&format!("&detailPath={dp}"));
            }
            if let Ok(resp) = self
                .http
                .get(&url)
                .timeout(Duration::from_millis(5000))
                .header("Accept", "application/json")
                .header("Origin", origin)
                .header("Referer", format!("{origin}/"))
                .header("Authorization", format!("Bearer {tok}"))
                .header("User-Agent", MOBILE_UA)
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<Value>().await {
                        if v.get("code").and_then(|c| c.as_i64()) == Some(0) {
                            let caps = v.pointer("/data/captions").cloned().unwrap_or_else(|| json!([]));
                            return Ok(json!({
                                "code": 0,
                                "message": "ok",
                                "data": { "captions": caps, "extCaptions": caps }
                            })
                            .to_string());
                        }
                    }
                }
            }
        }
        Ok(json!({ "code": 0, "message": "ok", "data": { "captions": [], "extCaptions": [] } }).to_string())
    }
}
