use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

const LATENCY_WINDOW: usize = 512;

pub struct NodeMetrics {
    started_at: Instant,
    pub total_requests: AtomicU64,
    pub error_requests: AtomicU64,
    pub in_flight: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    latencies_ms: Mutex<VecDeque<u64>>,
}

#[derive(Serialize)]
pub struct MetricsSnapshot {
    pub uptime_sec: u64,
    pub total_requests: u64,
    pub error_requests: u64,
    pub error_rate: f64,
    pub in_flight: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub p50_ms: u64,
    pub p90_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
    pub max_ms: u64,
}

impl NodeMetrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            total_requests: AtomicU64::new(0),
            error_requests: AtomicU64::new(0),
            in_flight: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            latencies_ms: Mutex::new(VecDeque::with_capacity(LATENCY_WINDOW)),
        }
    }

    pub fn record_request(&self, latency_ms: u64, is_error: bool) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        if is_error {
            self.error_requests.fetch_add(1, Ordering::Relaxed);
        }
        if let Ok(mut q) = self.latencies_ms.lock() {
            if q.len() >= LATENCY_WINDOW {
                q.pop_front();
            }
            q.push_back(latency_ms);
        }
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let total = self.total_requests.load(Ordering::Relaxed);
        let errs = self.error_requests.load(Ordering::Relaxed);
        let mut samples: Vec<u64> = self
            .latencies_ms
            .lock()
            .map(|q| q.iter().copied().collect())
            .unwrap_or_default();
        samples.sort_unstable();

        let pct = |p: f64| -> u64 {
            if samples.is_empty() {
                return 0;
            }
            let idx = ((samples.len() as f64 - 1.0) * p).round() as usize;
            samples[idx.min(samples.len() - 1)]
        };

        MetricsSnapshot {
            uptime_sec: self.started_at.elapsed().as_secs(),
            total_requests: total,
            error_requests: errs,
            error_rate: if total > 0 { errs as f64 / total as f64 } else { 0.0 },
            in_flight: self.in_flight.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            p50_ms: pct(0.50),
            p90_ms: pct(0.90),
            p95_ms: pct(0.95),
            p99_ms: pct(0.99),
            max_ms: samples.last().copied().unwrap_or(0),
        }
    }
}
