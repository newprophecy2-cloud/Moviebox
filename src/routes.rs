use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{atomic::Ordering, Arc};
use std::time::{Duration, Instant};

use crate::auth::verify_relay_auth;
use crate::config::{AppConfig, MAX_BODY_BYTES};
use crate::metrics::NodeMetrics;
use crate::moviebox::normalize::is_allowed_path;
use crate::moviebox::MovieBoxService;

pub struct AppState {
    pub cfg: AppConfig,
    pub metrics: NodeMetrics,
    pub mb: MovieBoxService,
    pub http: reqwest::Client,
}

fn json_err(status: StatusCode, code: &str, msg: &str) -> Response {
    (
        status,
        Json(json!({
            "ok": false,
            "code": code,
            "error": msg,
        })),
    )
        .into_response()
}

pub async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let snap = state.metrics.snapshot();
    Json(json!({
        "ok": true,
        "service": state.cfg.node_id,
        "region": state.cfg.region_tag,
        "version": state.cfg.version,
        "runtime": "rust-axum-tokio",
        "uptimeSec": snap.uptime_sec,
        "inFlight": snap.in_flight,
        "totalRequests": snap.total_requests,
        "errorRate": snap.error_rate,
        "p50Ms": snap.p50_ms,
        "p95Ms": snap.p95_ms,
        "h5Warm": state.mb.h5.has_cached_token().await,
        "bffConfigured": state.mb.bff.is_configured(),
        "relayAuthConfigured": !state.cfg.relay_secret.is_empty(),
    }))
}

pub async fn internal_metrics_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !verify_relay_auth(
        &headers,
        &state.cfg.relay_secret,
        "GET",
        "/internal/metrics",
        "",
    ) {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Invalid relay signature",
        );
    }
    let snap = state.metrics.snapshot();
    Json(json!({
        "ok": true,
        "nodeId": state.cfg.node_id,
        "region": state.cfg.region_tag,
        "version": state.cfg.version,
        "metrics": snap,
    }))
    .into_response()
}

pub async fn internal_ping_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let t0 = Instant::now();
    if !verify_relay_auth(
        &headers,
        &state.cfg.relay_secret,
        "GET",
        "/relay/internal/ping",
        "",
    ) {
        return json_err(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Invalid relay signature",
        );
    }
    let snap = state.metrics.snapshot();
    let rust_us = t0.elapsed().as_micros() as u64;
    let mut resp = Json(json!({
        "ok": true,
        "pong": true,
        "nodeId": state.cfg.node_id,
        "region": state.cfg.region_tag,
        "version": state.cfg.version,
        "rustProcessingUs": rust_us,
        "inFlight": snap.in_flight,
    }))
    .into_response();
    let _ = resp.headers_mut().insert(
        "x-relay-region",
        HeaderValue::from_str(&state.cfg.region_tag)
            .unwrap_or_else(|_| HeaderValue::from_static("unknown")),
    );
    resp
}

pub async fn relay_mb_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    Path(tail): Path<String>,
    Query(query_pairs): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let t0 = Instant::now();
    state.metrics.in_flight.fetch_add(1, Ordering::Relaxed);

    if method != Method::GET && method != Method::POST {
        state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
        return json_err(
            StatusCode::METHOD_NOT_ALLOWED,
            "METHOD_NOT_ALLOWED",
            "Only GET and POST allowed",
        );
    }
    if body_bytes.len() > MAX_BODY_BYTES {
        state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
        return json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "PAYLOAD_TOO_LARGE",
            "Request body exceeds 64KB",
        );
    }

    let bff_path = format!("/{}", tail.trim_start_matches('/'));
    if !is_allowed_path(&bff_path) {
        state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
        return json_err(
            StatusCode::FORBIDDEN,
            "FORBIDDEN_PATH",
            "Unsupported catalog endpoint",
        );
    }

    let raw_query = if query_pairs.is_empty() {
        String::new()
    } else {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &query_pairs {
            ser.append_pair(k, v);
        }
        format!("?{}", ser.finish())
    };
    let path_and_query = format!("{bff_path}{raw_query}");
    let body_text = String::from_utf8_lossy(&body_bytes).to_string();

    if !verify_relay_auth(
        &headers,
        &state.cfg.relay_secret,
        method.as_str(),
        &path_and_query,
        &body_text,
    ) {
        state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
        state
            .metrics
            .record_request(t0.elapsed().as_millis() as u64, true);
        return json_err(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Invalid relay signature",
        );
    }

    let eff_body = if method == Method::POST && body_text.trim().is_empty() {
        "{}".to_string()
    } else {
        body_text
    };

    let result = state
        .mb
        .handle_bff_request(method.as_str(), &bff_path, &raw_query, &eff_body)
        .await;

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);

    match result {
        Ok((status_u16, resp_body, cache_hit, upstream_src, tv_count)) => {
            if cache_hit {
                state.metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
            } else {
                state.metrics.cache_misses.fetch_add(1, Ordering::Relaxed);
            }
            let is_err = status_u16 >= 500;
            state.metrics.record_request(elapsed_ms, is_err);

            let status = StatusCode::from_u16(status_u16).unwrap_or(StatusCode::OK);
            let mut resp = (status, resp_body).into_response();
            let h = resp.headers_mut();
            h.insert("content-type", HeaderValue::from_static("application/json"));
            h.insert(
                "x-relay-cache",
                HeaderValue::from_static(if cache_hit { "HIT" } else { "MISS" }),
            );
            h.insert("x-relay-source", HeaderValue::from_static(upstream_src));
            if let Ok(v) = HeaderValue::from_str(&tv_count.to_string()) {
                h.insert("x-relay-tv-count", v);
            }
            if let Ok(v) = HeaderValue::from_str(&state.cfg.region_tag) {
                h.insert("x-relay-region", v);
            }
            if let Ok(v) = HeaderValue::from_str(&state.cfg.node_id) {
                h.insert("x-relay-node", v);
            }
            if let Ok(v) = HeaderValue::from_str(&elapsed_ms.to_string()) {
                h.insert("x-relay-latency-ms", v);
            }
            resp
        }
        Err((status_u16, msg)) => {
            state.metrics.record_request(elapsed_ms, true);
            let status =
                StatusCode::from_u16(status_u16).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
            let mut resp = json_err(status, "UPSTREAM_UNAVAILABLE", &msg);
            if let Ok(v) = HeaderValue::from_str(&state.cfg.node_id) {
                resp.headers_mut().insert("x-relay-node", v);
            }
            resp
        }
    }
}

pub async fn query_map_unused_guard(_m: HashMap<String, String>) {}

#[derive(Deserialize)]
pub struct RelayStreamReq {
    pub url: String,
    #[serde(default)]
    pub referer: String,
    #[serde(default)]
    pub cookie: String,
    #[serde(default)]
    pub method: String,
}

fn is_safe_stream_url(raw: &str) -> Option<reqwest::Url> {
    let parsed = reqwest::Url::parse(raw.trim()).ok()?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".local") || host.ends_with(".internal") {
        return None;
    }
    if let Ok(ip) = host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<IpAddr>()
    {
        match ip {
            IpAddr::V4(v4) => {
                if v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_multicast()
                {
                    return None;
                }
            }
            IpAddr::V6(v6) => {
                if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                    return None;
                }
            }
        }
    }
    Some(parsed)
}

pub async fn relay_stream_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let t0 = Instant::now();
    state.metrics.in_flight.fetch_add(1, Ordering::Relaxed);

    if body_bytes.len() > MAX_BODY_BYTES {
        state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
        return json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "PAYLOAD_TOO_LARGE",
            "Request body exceeds 64KB",
        );
    }

    let body_text = String::from_utf8_lossy(&body_bytes).to_string();
    if !verify_relay_auth(
        &headers,
        &state.cfg.relay_secret,
        "POST",
        "/relay/stream",
        &body_text,
    ) {
        state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
        state
            .metrics
            .record_request(t0.elapsed().as_millis() as u64, true);
        return json_err(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Invalid relay signature",
        );
    }

    let payload: RelayStreamReq = match serde_json::from_str(&body_text) {
        Ok(p) => p,
        Err(_) => {
            state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
            return json_err(
                StatusCode::BAD_REQUEST,
                "INVALID_JSON",
                "Invalid JSON payload",
            );
        }
    };

    let target_url = match is_safe_stream_url(&payload.url) {
        Some(u) => u,
        None => {
            state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
            return json_err(
                StatusCode::BAD_REQUEST,
                "INVALID_STREAM_URL",
                "Invalid or forbidden stream URL",
            );
        }
    };

    let is_head = payload.method.eq_ignore_ascii_case("HEAD");
    let req_method = if is_head {
        reqwest::Method::HEAD
    } else {
        reqwest::Method::GET
    };
    let mut up_req = state
        .http
        .request(req_method, target_url.clone())
        .timeout(Duration::from_secs(20));

    if let Some(range) = headers.get("range").and_then(|v| v.to_str().ok()) {
        up_req = up_req.header("Range", range);
    }
    if !payload.referer.trim().is_empty() {
        up_req = up_req.header("Referer", payload.referer.trim());
    }
    if !payload.cookie.trim().is_empty() {
        up_req = up_req.header("Cookie", payload.cookie.trim());
    }
    let use_okhttp = payload.referer.trim().is_empty() || payload.url.contains("bcdn");
    let ua = if use_okhttp {
        "okhttp/4.12.0"
    } else {
        "Mozilla/5.0 (Linux; Android 13; Pixel 7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Mobile Safari/537.36"
    };
    up_req = up_req.header("User-Agent", ua);

    let up_res = match up_req.send().await {
        Ok(r) => r,
        Err(e) => {
            state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
            state
                .metrics
                .record_request(t0.elapsed().as_millis() as u64, true);
            return json_err(
                StatusCode::BAD_GATEWAY,
                "UPSTREAM_UNREACHABLE",
                &format!("Stream upstream failed: {e}"),
            );
        }
    };

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    state.metrics.in_flight.fetch_sub(1, Ordering::Relaxed);
    let up_status =
        StatusCode::from_u16(up_res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    state
        .metrics
        .record_request(elapsed_ms, up_status.is_server_error());

    let mut out_headers = HeaderMap::new();
    for h_name in [
        "content-type",
        "content-length",
        "content-range",
        "accept-ranges",
        "retry-after",
    ] {
        if let Some(val) = up_res.headers().get(h_name) {
            if let Ok(hn) = axum::http::header::HeaderName::from_bytes(h_name.as_bytes()) {
                out_headers.insert(hn, val.clone());
            }
        }
    }
    if let Ok(v) = HeaderValue::from_str(&state.cfg.region_tag) {
        out_headers.insert("x-relay-region", v);
    }
    if let Ok(v) = HeaderValue::from_str(&state.cfg.node_id) {
        out_headers.insert("x-relay-node", v);
    }

    let body = if is_head {
        Body::empty()
    } else {
        Body::from_stream(up_res.bytes_stream())
    };

    (up_status, out_headers, body).into_response()
}
