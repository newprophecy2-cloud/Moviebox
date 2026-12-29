use serde_json::Value;
use std::collections::HashSet;

pub const ALLOWED_BFF_PREFIXES: [&str; 2] = [
    "/wefeed-mobile-bff/tab-operating",
    "/wefeed-mobile-bff/subject-api/",
];

pub fn is_allowed_path(bff_path: &str) -> bool {
    !bff_path.is_empty()
        && !bff_path.contains("..")
        && !bff_path.contains('\\')
        && ALLOWED_BFF_PREFIXES.iter().any(|p| bff_path.starts_with(p))
}

pub fn is_placeholder_payload(raw_text: &str) -> bool {
    let lower = raw_text.to_lowercase();
    lower.contains("80da52722ee7de7a4303290af6783424")
        || lower.contains("1c7de0bd3393702d9191801f15f88f8d")
        || lower.contains("9a0461bc39da389663bf3dbb17091d3f")
        || lower.contains("b164fbfb4347792950bdfbfb563d39d9")
        || lower.contains("/notice.mp4")
        || (lower.contains("macdn.aoneroom.com") && lower.contains("/other/"))
}

pub fn has_expiring_signed_url(raw_text: &str, now_sec: u64) -> bool {
    for key in ["Expires=", "expires=", "exp="] {
        let mut search = raw_text;
        while let Some(idx) = search.find(key) {
            let prefix_ok = idx == 0 || matches!(search.as_bytes()[idx - 1], b'?' | b'&');
            let rest = &search[idx + key.len()..];
            if prefix_ok {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if digits.len() >= 9 && digits.len() <= 12 {
                    if let Ok(exp_sec) = digits.parse::<u64>() {
                        if exp_sec <= now_sec + 60 {
                            return true;
                        }
                    }
                }
            }
            search = rest;
        }
    }
    false
}

pub fn normalize_upstream_path(bff_path: &str, raw_query: &str) -> String {
    let q = raw_query.strip_prefix('?').unwrap_or(raw_query);
    if q.is_empty() {
        return bff_path.to_string();
    }

    if bff_path.contains("/subject-api/resource/v2") {
        let mut seen = HashSet::new();
        let mut pairs: Vec<(String, String)> = Vec::new();
        for part in q.split('&').filter(|s| !s.is_empty()) {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            if seen.insert(k.to_string()) {
                pairs.push((k.to_string(), v.to_string()));
            }
        }
        if !seen.contains("page") {
            pairs.push(("page".to_string(), "1".to_string()));
        }
        if !seen.contains("perPage") {
            pairs.push(("perPage".to_string(), "20".to_string()));
        }
        let qs = pairs
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        return format!("{bff_path}?{qs}");
    }

    if bff_path.contains("/subject-api/resource-position/v2") {
        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut has_fail_url = false;
        let mut origin_val: Option<String> = None;
        for part in q.split('&').filter(|s| !s.is_empty()) {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            if k == "origin" {
                if !v.is_empty() {
                    origin_val = Some(v.to_string());
                }
                continue;
            }
            if k == "failUrl" {
                has_fail_url = true;
            }
            pairs.push((k.to_string(), v.to_string()));
        }
        if !has_fail_url {
            if let Some(ov) = origin_val {
                pairs.push(("failUrl".to_string(), ov));
            }
        }
        let keys: HashSet<String> = pairs.iter().map(|(k, _)| k.clone()).collect();
        if !keys.contains("failCode") {
            pairs.push(("failCode".to_string(), "404".to_string()));
        }
        if !keys.contains("resourceNum") {
            pairs.push(("resourceNum".to_string(), "0".to_string()));
        }
        if !keys.contains("isVip") {
            pairs.push(("isVip".to_string(), "true".to_string()));
        }
        let qs = pairs
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        return format!("{bff_path}?{qs}");
    }

    format!("{bff_path}?{q}")
}

pub fn normalize_tab_operating_payload(raw_body: &str, path_and_query: &str) -> String {
    let mut parsed: Value = match serde_json::from_str(raw_body) {
        Ok(v) => v,
        Err(_) => return raw_body.to_string(),
    };
    if parsed.get("code").and_then(|c| c.as_i64()) != Some(0) {
        return raw_body.to_string();
    }
    let items_key = if parsed.pointer("/data/items").and_then(|v| v.as_array()).is_some() {
        "items"
    } else if parsed.pointer("/data/_items").and_then(|v| v.as_array()).is_some() {
        "_items"
    } else {
        return raw_body.to_string();
    };

    let tab_id = path_and_query
        .split('?')
        .nth(1)
        .and_then(|q| {
            q.split('&')
                .filter_map(|p| p.split_once('='))
                .find(|(k, _)| *k == "tabId")
                .map(|(_, v)| v)
        })
        .unwrap_or("0");

    if tab_id == "0" || tab_id == "1" {
        if let Some(groups) = parsed
            .get_mut("data")
            .and_then(|d| d.get_mut(items_key))
            .and_then(|v| v.as_array())
            .cloned()
        {
            let mut banners = Vec::new();
            let mut anime = Vec::new();
            let mut kdrama = Vec::new();
            let mut other = Vec::new();
            for g in groups {
                let gt = g
                    .get("title")
                    .or_else(|| g.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let is_banner = g
                    .get("banner")
                    .and_then(|b| b.get("banners").or_else(|| b.get("items")))
                    .and_then(|v| v.as_array())
                    .is_some();
                if is_banner {
                    banners.push(g);
                } else if gt.contains("anime") {
                    anime.push(g);
                } else if gt.contains("k-drama") || gt.contains("kdrama") || gt.contains("korean") {
                    kdrama.push(g);
                } else {
                    other.push(g);
                }
            }
            let mut reordered = Vec::new();
            reordered.extend(banners);
            reordered.extend(anime);
            reordered.extend(kdrama);
            reordered.extend(other);
            if let Some(data_obj) = parsed.get_mut("data").and_then(|d| d.as_object_mut()) {
                data_obj.insert(items_key.to_string(), Value::Array(reordered));
            }
            return parsed.to_string();
        }
    }
    raw_body.to_string()
}

pub fn normalize_subject_payload(raw_body: &str) -> String {
    let mut parsed: Value = match serde_json::from_str(raw_body) {
        Ok(v) => v,
        Err(_) => return raw_body.to_string(),
    };
    let Some(data) = parsed.get_mut("data").and_then(|d| d.as_object_mut()) else {
        return raw_body.to_string();
    };
    let has_nested = data.get("subject").and_then(|s| s.as_object()).is_some();
    let raw_dubs = if has_nested {
        data.get("subject")
            .and_then(|s| s.get("dubs"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    } else {
        data.get("dubs").and_then(|v| v.as_array()).cloned().unwrap_or_default()
    };

    let mut audio_dubs = Vec::new();
    let mut subtitle_editions = Vec::new();
    for d in raw_dubs {
        let is_sub_type = d.get("type").and_then(|v| v.as_i64()) == Some(1);
        let lang = d
            .get("lanName")
            .or_else(|| d.get("language"))
            .or_else(|| d.get("lang"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        if is_sub_type || lang.contains("sub") {
            subtitle_editions.push(d);
        } else {
            audio_dubs.push(d);
        }
    }
    let audio_count = audio_dubs.len();
    let sub_count = subtitle_editions.len();
    if has_nested {
        if let Some(subj) = data.get_mut("subject").and_then(|s| s.as_object_mut()) {
            subj.insert("dubs".to_string(), Value::Array(audio_dubs));
            subj.insert("subtitleEditions".to_string(), Value::Array(subtitle_editions));
        }
    } else {
        data.insert("dubs".to_string(), Value::Array(audio_dubs));
        data.insert("subtitleEditions".to_string(), Value::Array(subtitle_editions));
    }
    data.entry("languageSummary".to_string()).or_insert_with(|| {
        serde_json::json!({
            "audioDubCount": audio_count,
            "subtitleCount": sub_count,
        })
    });
    parsed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_paths_and_placeholders() {
        assert!(is_allowed_path("/wefeed-mobile-bff/subject-api/search/v2"));
        assert!(!is_allowed_path("/wefeed-mobile-bff/../secret"));
        assert!(!is_allowed_path("/admin/test"));
        assert!(is_placeholder_payload("https://macdn.aoneroom.com/other/notice.mp4"));
        assert!(!is_placeholder_payload("https://cdn.example.com/1080p.mp4"));
    }

    #[test]
    fn normalizes_paths_and_tabs() {
        let p = normalize_upstream_path("/wefeed-mobile-bff/subject-api/resource/v2", "?subjectId=1&se=1&se=1&ep=2");
        assert_eq!(p, "/wefeed-mobile-bff/subject-api/resource/v2?subjectId=1&se=1&ep=2&page=1&perPage=20");
        let raw = r#"{"code":0,"data":{"items":[{"title":"Hot"},{"title":"Anime"},{"banner":{"items":[{}]}},{"title":"K-Drama"}]}}"#;
        let out = normalize_tab_operating_payload(raw, "/wefeed-mobile-bff/tab-operating?tabId=0");
        let v: Value = serde_json::from_str(&out).unwrap();
        let names: Vec<&str> = v["data"]["items"].as_array().unwrap().iter().map(|g| g["title"].as_str().unwrap_or("banner")).collect();
        assert_eq!(names, vec!["banner", "Anime", "K-Drama", "Hot"]);
    }
}
