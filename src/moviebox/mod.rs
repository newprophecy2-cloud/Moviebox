pub mod bff;
pub mod h5;
pub mod normalize;

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use crate::config::AppConfig;
use crate::moviebox::bff::BffClient;
use crate::moviebox::h5::H5Client;
use crate::moviebox::normalize::{
    has_expiring_signed_url, is_placeholder_payload, normalize_subject_payload,
    normalize_tab_operating_payload, normalize_upstream_path,
};

struct CacheEntry {
    body: String,
    expires_at: Instant,
}

pub struct MovieBoxService {
    pub h5: H5Client,
    pub bff: BffClient,
    cache: RwLock<HashMap<String, CacheEntry>>,
}

fn now_sec() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl MovieBoxService {
    pub fn new(http: reqwest::Client, cfg: AppConfig) -> Self {
        let h5 = H5Client::new(http.clone(), cfg.region_tag.clone());
        let bff = BffClient::new(http, cfg);
        Self {
            h5,
            bff,
            cache: RwLock::new(HashMap::new()),
        }
    }

    async fn cache_get(&self, key: &str) -> Option<String> {
        let guard = self.cache.read().await;
        if let Some(entry) = guard.get(key) {
            if entry.expires_at > Instant::now() {
                return Some(entry.body.clone());
            }
        }
        None
    }

    async fn cache_put(&self, key: String, body: String, ttl_secs: u64) {
        if ttl_secs == 0 {
            return;
        }
        let mut guard = self.cache.write().await;
        if guard.len() >= 1000 {
            let now = Instant::now();
            guard.retain(|_, v| v.expires_at > now);
            if guard.len() >= 1000 {
                guard.clear();
            }
        }
        guard.insert(
            key,
            CacheEntry {
                body,
                expires_at: Instant::now() + Duration::from_secs(ttl_secs),
            },
        );
    }

    pub async fn handle_bff_request(
        &self,
        method: &str,
        bff_path: &str,
        raw_query: &str,
        body_text: &str,
    ) -> Result<(u16, String, bool, &'static str, usize), (u16, String)> {
        let effective_pq = normalize_upstream_path(bff_path, raw_query);
        let query_map: HashMap<String, String> =
            url::form_urlencoded::parse(effective_pq.split('?').nth(1).unwrap_or("").as_bytes())
                .into_owned()
                .collect();

        let is_search = method == "POST"
            && (bff_path.ends_with("/subject-api/search/v2")
                || bff_path.ends_with("/subject-api/search")
                || bff_path.ends_with("/subject-api/search-suggest"));

        let is_play = bff_path == "/wefeed-mobile-bff/subject-api/play-info/v2"
            || bff_path == "/wefeed-mobile-bff/subject-api/play-info";
        let is_resource = bff_path == "/wefeed-mobile-bff/subject-api/resource/v2"
            || bff_path == "/wefeed-mobile-bff/subject-api/resource";
        let is_subject_get = bff_path.ends_with("/subject-api/get");
        let is_season_info = bff_path.contains("/subject-api/season-info");
        let is_tab_operating = bff_path.contains("/tab-operating");
        let never_cache =
            bff_path.contains("resource-position") || bff_path.contains("get-ext-captions");

        let cache_key = if is_search {
            format!("POST:{bff_path}:{body_text}")
        } else {
            format!("GET:{effective_pq}")
        };

        if !never_cache && (method == "GET" || is_search) {
            if let Some(hit) = self.cache_get(&cache_key).await {
                return Ok((200, hit, true, "node-cache", 0));
            }
        }

        // 1. Search / Search-Suggest -> H5 primary, Mobile BFF fallback
        if is_search {
            let (raw, src) = match self.h5.search(bff_path, body_text).await {
                Ok(b) => (b, "h5-search"),
                Err(h5_err) => match self
                    .bff
                    .request_mobile_bff("POST", &effective_pq, Some(body_text))
                    .await
                {
                    Ok((200, b)) => (b, "mobile-bff"),
                    Ok((st, b)) => return Ok((st, b, false, "mobile-bff", 0)),
                    Err(_) => return Err((503, format!("Search unavailable: {h5_err}"))),
                },
            };
            self.cache_put(cache_key, raw.clone(), 180).await;
            return Ok((200, raw, false, src, 0));
        }

        // 2. Play / Resource -> Parallel TV BFF + H5 Encrypted Play -> Mobile BFF fallback
        if is_play || is_resource {
            let subject_id = query_map
                .get("subjectId")
                .map(String::as_str)
                .unwrap_or("")
                .trim();
            let se = query_map.get("se").map(String::as_str).unwrap_or("0");
            let ep = query_map.get("ep").map(String::as_str).unwrap_or("0");
            if subject_id.is_empty() {
                return Err((400, "Missing subjectId".to_string()));
            }

            let (tv_streams, h5_opt) = tokio::join!(
                self.bff.fetch_tv_streams(subject_id, se, ep),
                self.h5.play(subject_id, se, ep),
            );

            let mut merged_streams: Vec<Value> = Vec::new();
            let mut seen_bases = HashSet::new();
            for s in tv_streams {
                let u = s.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let base = u.split('?').next().unwrap_or("").to_string();
                if !base.is_empty() && seen_bases.insert(base) {
                    merged_streams.push(s);
                }
            }
            let has_tv = !merged_streams.is_empty();
            let tv_count = merged_streams.len();
            let mut captions = json!([]);
            if let Some(h5_data) = h5_opt {
                if let Some(c) = h5_data.get("captions") {
                    captions = c.clone();
                }
                if let Some(arr) = h5_data.get("streams").and_then(|v| v.as_array()) {
                    for s in arr {
                        let u = s.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                        let base = u.split('?').next().unwrap_or("").to_string();
                        if u.is_empty() || !seen_bases.insert(base) {
                            continue;
                        }
                        if has_tv && u.to_lowercase().contains("bcdnxw") {
                            continue;
                        }
                        merged_streams.push(s.clone());
                    }
                }
            }

            let (raw, src) = if !merged_streams.is_empty() {
                let body = if is_resource {
                    let list: Vec<Value> = merged_streams
                        .into_iter()
                        .map(|s| {
                            json!({
                                "resourceId": s.get("id").cloned().unwrap_or(json!("")),
                                "resourceLink": s.get("url").cloned().unwrap_or(json!("")),
                                "resolution": s.get("resolutions").cloned().unwrap_or(json!("720")),
                                "size": s.get("size").cloned().unwrap_or(json!("0")),
                                "codecName": s.get("codecName").cloned().unwrap_or(json!("h264")),
                            })
                        })
                        .collect();
                    json!({ "code": 0, "message": "ok", "data": { "list": list } }).to_string()
                } else {
                    json!({ "code": 0, "message": "ok", "data": { "streams": merged_streams, "captions": captions } }).to_string()
                };
                (body, if has_tv { "tv-bff" } else { "h5-play" })
            } else {
                match self
                    .bff
                    .request_mobile_bff("GET", &effective_pq, None)
                    .await
                {
                    Ok((200, b)) => (b, "mobile-bff"),
                    Ok((st, b)) => return Ok((st, b, false, "mobile-bff", 0)),
                    Err(_) => return Err((503, "No playable streams available".to_string())),
                }
            };

            if !is_placeholder_payload(&raw) && !has_expiring_signed_url(&raw, now_sec()) {
                self.cache_put(cache_key, raw.clone(), 120).await;
            }
            return Ok((200, raw, false, src, tv_count));
        }

        let is_captions =
            bff_path.contains("get-ext-captions") || bff_path.ends_with("/subject-api/caption");

        // 3. Details / Season-Info / Tab-Operating / Captions -> Mobile BFF if configured, else H5 native fallback
        let (raw, src) = if self.bff.is_configured() {
            match self
                .bff
                .request_mobile_bff(
                    method,
                    &effective_pq,
                    if method == "POST" {
                        Some(body_text)
                    } else {
                        None
                    },
                )
                .await
            {
                Ok((200, b)) => (b, "mobile-bff"),
                Ok((st, b)) if st != 403 && st != 406 && st != 407 && st < 500 => {
                    return Ok((st, b, false, "mobile-bff", 0))
                }
                _ => {
                    self.fallback_catalog_via_h5(
                        is_subject_get,
                        is_season_info,
                        is_tab_operating,
                        is_captions,
                        &query_map,
                    )
                    .await?
                }
            }
        } else {
            self.fallback_catalog_via_h5(
                is_subject_get,
                is_season_info,
                is_tab_operating,
                is_captions,
                &query_map,
            )
            .await?
        };

        let processed = if is_tab_operating {
            normalize_tab_operating_payload(&raw, &effective_pq)
        } else if is_subject_get {
            normalize_subject_payload(&raw)
        } else {
            raw
        };

        if !never_cache && method == "GET" {
            self.cache_put(cache_key, processed.clone(), 300).await;
        }
        Ok((200, processed, false, src, 0))
    }

    async fn fallback_catalog_via_h5(
        &self,
        is_subject_get: bool,
        is_season_info: bool,
        is_tab_operating: bool,
        is_captions: bool,
        query_map: &HashMap<String, String>,
    ) -> Result<(String, &'static str), (u16, String)> {
        if is_subject_get {
            let sid = query_map
                .get("subjectId")
                .map(String::as_str)
                .unwrap_or("")
                .trim();
            if sid.is_empty() || !sid.chars().all(|c| c.is_ascii_digit()) {
                return Err((400, "Invalid or missing subjectId".to_string()));
            }
            return self
                .h5
                .subject_get_via_h5(sid)
                .await
                .map(|b| (b, "h5-detail"))
                .map_err(|e| (404, e));
        }
        if is_season_info {
            let sid = query_map
                .get("subjectId")
                .map(String::as_str)
                .unwrap_or("")
                .trim();
            if sid.is_empty() || !sid.chars().all(|c| c.is_ascii_digit()) {
                return Err((400, "Invalid or missing subjectId".to_string()));
            }
            return self
                .h5
                .season_info_via_h5(sid)
                .await
                .map(|b| (b, "h5-season"))
                .map_err(|e| (404, e));
        }
        if is_captions {
            let sid = query_map
                .get("subjectId")
                .map(String::as_str)
                .unwrap_or("")
                .trim();
            let rid = query_map.get("id").map(String::as_str).unwrap_or("").trim();
            if sid.is_empty() || !sid.chars().all(|c| c.is_ascii_digit()) {
                return Err((400, "Invalid or missing subjectId".to_string()));
            }
            return self
                .h5
                .captions_via_h5(sid, rid)
                .await
                .map(|b| (b, "h5-captions"))
                .map_err(|e| (503, e));
        }
        if is_tab_operating {
            return self
                .h5
                .tab_operating_via_h5()
                .await
                .map(|b| (b, "h5-trending"))
                .map_err(|e| (503, e));
        }
        Err((
            503,
            "Upstream Mobile BFF not configured for this endpoint".to_string(),
        ))
    }
}
