//! Small, dependency-free Prometheus text exporter for operational signals.
//!
//! Route labels come from Axum's matched route template, never the request
//! path, so recording/session identifiers cannot create high-cardinality
//! series or leak through the metrics endpoint.

use axum::{
    extract::{MatchedPath, Request},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sqlx::PgPool;
use std::{
    collections::BTreeMap,
    env,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const BUCKETS: [f64; 9] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0];
const LIVE_VIEW_SAMPLE_STALE_AFTER: Duration = Duration::from_secs(45);
const QUEUE_AGE_SAMPLE_STALE_AFTER: Duration = Duration::from_secs(45);

#[derive(Default)]
struct Histogram {
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

impl Histogram {
    fn observe(&mut self, value: f64) {
        self.count = self.count.saturating_add(1);
        self.sum += value;
        for (index, bound) in BUCKETS.iter().enumerate() {
            if value <= *bound {
                self.buckets[index] = self.buckets[index].saturating_add(1);
            }
        }
    }
}

#[derive(Default)]
struct Registry {
    requests: BTreeMap<(String, String, u16), u64>,
    request_duration: BTreeMap<(String, String), Histogram>,
    api_acquire_duration: Histogram,
    api_overload: u64,
    upload_confirmations: BTreeMap<&'static str, u64>,
    capture_coverage_events: BTreeMap<&'static str, u64>,
    live_publisher_grants: BTreeMap<&'static str, u64>,
    db_pool_size: u32,
    db_pool_idle: usize,
    db_pool_probe_duration: Histogram,
    db_pool_healthy: bool,
    outbox_delivery_age: Histogram,
    oldest_pending_upload_age_seconds: Option<f64>,
    oldest_pending_validation_age_seconds: Option<f64>,
    queue_age_sample_healthy: bool,
    queue_age_sample_at: Option<Instant>,
    active_live_view_leases: BTreeMap<&'static str, i64>,
    live_view_pending_removals: i64,
    live_view_lease_sample_healthy: bool,
    live_view_lease_sample_at: Option<Instant>,
    live_lease_grant_duration: BTreeMap<(&'static str, &'static str), Histogram>,
}

struct Metrics {
    registry: Mutex<Registry>,
    enabled: bool,
    bearer_token: Option<String>,
}

static METRICS: OnceLock<Metrics> = OnceLock::new();

fn global() -> &'static Metrics {
    METRICS.get_or_init(|| {
        let enabled = env::var("METRICS_ENABLED")
            .map(|value| value.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let bearer_token = env::var("METRICS_BEARER_TOKEN").ok();
        assert!(
            !enabled || bearer_token.as_ref().is_some_and(|token| token.len() >= 32),
            "METRICS_ENABLED=true requires METRICS_BEARER_TOKEN with at least 32 bytes"
        );
        Metrics {
            registry: Mutex::new(Registry::default()),
            enabled,
            bearer_token,
        }
    })
}

pub fn enabled() -> bool {
    global().enabled
}

/// Instrument HTTP requests with finite route-template labels.
pub async fn http_middleware(request: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = request.method().as_str().to_owned();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned())
        .unwrap_or_else(|| "unmatched".to_owned());
    let response = next.run(request).await;
    let status = response.status().as_u16();
    observe_request(&method, &route, status, started.elapsed().as_secs_f64());
    if status < 400 && route.contains("/evidence/") && route.ends_with("/complete") {
        increment_upload_confirmation("confirmed");
    }
    response
}

fn observe_request(method: &str, route: &str, status: u16, seconds: f64) {
    if let Ok(mut registry) = global().registry.lock() {
        let count = registry
            .requests
            .entry((method.to_owned(), route.to_owned(), status))
            .or_default();
        *count = count.saturating_add(1);
        registry
            .request_duration
            .entry((method.to_owned(), route.to_owned()))
            .or_default()
            .observe(seconds);
    }
}

pub fn observe_api_slot_wait(seconds: f64) {
    if let Ok(mut registry) = global().registry.lock() {
        registry.api_acquire_duration.observe(seconds);
    }
}

pub fn increment_api_overload() {
    if let Ok(mut registry) = global().registry.lock() {
        registry.api_overload = registry.api_overload.saturating_add(1);
    }
}

pub fn increment_upload_confirmation(result: &'static str) {
    if let Ok(mut registry) = global().registry.lock() {
        let count = registry.upload_confirmations.entry(result).or_default();
        *count = count.saturating_add(1);
    }
}

pub fn increment_capture_coverage_event(state: &'static str) {
    if let Ok(mut registry) = global().registry.lock() {
        let count = registry.capture_coverage_events.entry(state).or_default();
        *count = count.saturating_add(1);
    }
}

/// Normalize platform capture events to fixed metric labels. Event kinds and
/// payloads are participant supplied, so they must never become metric labels.
pub fn capture_coverage_state(kind: &str, payload: &serde_json::Value) -> Option<&'static str> {
    match kind {
        "capture.coverage_gap" => Some("gap"),
        "capture.source_unavailable" => Some("unavailable"),
        "capture.source_state" => match payload
            .get("coverageState")
            .and_then(|value| value.as_str())
        {
            Some("gap") => Some("gap"),
            Some("unavailable") => Some("unavailable"),
            _ => None,
        },
        _ => None,
    }
}

pub fn increment_live_publisher_grant(result: &'static str) {
    if let Ok(mut registry) = global().registry.lock() {
        let count = registry.live_publisher_grants.entry(result).or_default();
        *count = count.saturating_add(1);
    }
}

/// Record time spent issuing a live-view lease after the request's host
/// entitlement has been validated. Labels are restricted to fixed values.
pub fn observe_live_lease_grant(role: &'static str, result: &'static str, seconds: f64) {
    if !matches!(role, "viewer" | "publisher") || !matches!(result, "success" | "error") {
        return;
    }
    if let Ok(mut registry) = global().registry.lock() {
        registry
            .live_lease_grant_duration
            .entry((role, result))
            .or_default()
            .observe(seconds.max(0.0));
    }
}

pub fn observe_outbox_delivery_age(seconds: f64) {
    if let Ok(mut registry) = global().registry.lock() {
        registry.outbox_delivery_age.observe(seconds.max(0.0));
    }
}

fn update_live_view_lease_sample(registry: &mut Registry, sample: Result<(i64, i64, i64), ()>) {
    match sample {
        Ok((viewers, publishers, pending_removals)) => {
            registry
                .active_live_view_leases
                .insert("viewer", viewers.max(0));
            registry
                .active_live_view_leases
                .insert("publisher", publishers.max(0));
            registry.live_view_pending_removals = pending_removals.max(0);
            registry.live_view_lease_sample_healthy = true;
            registry.live_view_lease_sample_at = Some(Instant::now());
        }
        Err(()) => registry.live_view_lease_sample_healthy = false,
    }
}

fn live_view_lease_sample_age(registry: &Registry, now: Instant) -> Option<Duration> {
    registry
        .live_view_lease_sample_at
        .map(|sampled_at| now.saturating_duration_since(sampled_at))
}

fn live_view_lease_sample_is_healthy(registry: &Registry, now: Instant) -> bool {
    registry.live_view_lease_sample_healthy
        && live_view_lease_sample_age(registry, now)
            .is_some_and(|age| age <= LIVE_VIEW_SAMPLE_STALE_AFTER)
}

fn update_queue_age_sample(
    registry: &mut Registry,
    sample: Result<(Option<f64>, Option<f64>), ()>,
) {
    match sample {
        Ok((upload_age, validation_age)) => {
            registry.oldest_pending_upload_age_seconds = upload_age.map(|age| age.max(0.0));
            registry.oldest_pending_validation_age_seconds = validation_age.map(|age| age.max(0.0));
            registry.queue_age_sample_healthy = true;
            registry.queue_age_sample_at = Some(Instant::now());
        }
        Err(()) => registry.queue_age_sample_healthy = false,
    }
}

fn queue_age_sample_is_healthy(registry: &Registry, now: Instant) -> bool {
    registry.queue_age_sample_healthy
        && registry.queue_age_sample_at.is_some_and(|sampled_at| {
            now.saturating_duration_since(sampled_at) <= QUEUE_AGE_SAMPLE_STALE_AFTER
        })
}

/// Sample SQLx pool size/idle counts and a bounded acquisition health probe.
pub fn start_database_sampler(db: PgPool) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            interval.tick().await;
            let size = db.size();
            let idle = db.num_idle();
            let probe_started = Instant::now();
            let probe = tokio::time::timeout(Duration::from_secs(2), db.acquire()).await;
            let pool_healthy = matches!(probe, Ok(Ok(_)));
            drop(probe);
            let probe_seconds = probe_started.elapsed().as_secs_f64();
            let lease_sample = tokio::time::timeout(
                Duration::from_secs(2),
                sqlx::query_as::<_, (i64, i64, i64)>(
                    "SELECT count(*) FILTER (WHERE l.role='viewer' AND l.revoked_at IS NULL AND l.expires_at>now() AND s.status IN ('recording','uploading') AND s.recording_deadline>now()), count(*) FILTER (WHERE l.role='publisher' AND l.revoked_at IS NULL AND l.expires_at>now() AND s.status IN ('recording','uploading') AND s.recording_deadline>now() AND EXISTS(SELECT 1 FROM live_view_leases v WHERE v.session_id=l.session_id AND v.role='viewer' AND v.revoked_at IS NULL AND v.expires_at>now())), count(*) FILTER (WHERE l.revoked_at IS NOT NULL OR l.expires_at<=now() OR s.status NOT IN ('recording','uploading') OR s.recording_deadline<=now() OR (l.role='publisher' AND NOT EXISTS(SELECT 1 FROM live_view_leases v WHERE v.session_id=l.session_id AND v.role='viewer' AND v.revoked_at IS NULL AND v.expires_at>now()))) FROM live_view_leases l JOIN sessions s ON s.id=l.session_id WHERE l.removed_at IS NULL",
                )
                .fetch_one(&db),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(());
            let queue_age_sample = tokio::time::timeout(
                Duration::from_secs(2),
                sqlx::query_as::<_, (Option<f64>, Option<f64>)>(
                    "SELECT (SELECT EXTRACT(EPOCH FROM (now()-created_at))::float8 FROM evidence_objects WHERE state='uploading' ORDER BY created_at LIMIT 1), (SELECT EXTRACT(EPOCH FROM (now()-verified_at))::float8 FROM evidence_objects WHERE state='verified' AND media_validation_status='pending' ORDER BY verified_at LIMIT 1)",
                )
                .fetch_one(&db),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(());
            if let Ok(mut registry) = global().registry.lock() {
                registry.db_pool_size = size;
                registry.db_pool_idle = idle;
                registry.db_pool_probe_duration.observe(probe_seconds);
                registry.db_pool_healthy = pool_healthy;
                update_live_view_lease_sample(&mut registry, lease_sample);
                update_queue_age_sample(&mut registry, queue_age_sample);
            }
        }
    });
}

pub async fn endpoint(headers: HeaderMap) -> Response {
    let metrics = global();
    if !metrics.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(expected) = &metrics.bearer_token {
        let supplied = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_default();
        if !constant_time_equal(expected.as_bytes(), supplied.as_bytes()) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        render(),
    )
        .into_response()
}

fn render() -> String {
    let Ok(registry) = global().registry.lock() else {
        return String::new();
    };
    let now = Instant::now();
    let mut output = String::new();
    output.push_str("# HELP proctoring_http_requests_total HTTP responses by matched route, method, and status.\n# TYPE proctoring_http_requests_total counter\n");
    for ((method, route, status), count) in &registry.requests {
        output.push_str(&format!(
            "proctoring_http_requests_total{{method=\"{}\",route=\"{}\",status=\"{}\"}} {}\n",
            escape(method),
            escape(route),
            status,
            count
        ));
    }
    output.push_str("# HELP proctoring_http_request_duration_seconds HTTP handler latency by matched route and method.\n# TYPE proctoring_http_request_duration_seconds histogram\n");
    for ((method, route), histogram) in &registry.request_duration {
        write_histogram(
            &mut output,
            "proctoring_http_request_duration_seconds",
            &[("method", method.as_str()), ("route", route.as_str())],
            histogram,
        );
    }
    output.push_str("# HELP proctoring_api_slot_acquire_duration_seconds Time waiting to acquire bounded API work capacity.\n# TYPE proctoring_api_slot_acquire_duration_seconds histogram\n");
    write_histogram(
        &mut output,
        "proctoring_api_slot_acquire_duration_seconds",
        &[],
        &registry.api_acquire_duration,
    );
    output.push_str(&format!("# HELP proctoring_api_overload_total Requests rejected because bounded API capacity was unavailable.\n# TYPE proctoring_api_overload_total counter\nproctoring_api_overload_total {}\n", registry.api_overload));
    output.push_str("# HELP proctoring_database_pool_connections SQLx pool connection gauges.\n# TYPE proctoring_database_pool_connections gauge\n");
    output.push_str(&format!("proctoring_database_pool_connections{{state=\"size\"}} {}\nproctoring_database_pool_connections{{state=\"idle\"}} {}\n", registry.db_pool_size, registry.db_pool_idle));
    output.push_str(&format!("# HELP proctoring_database_pool_healthy Whether a two-second periodic connection acquisition probe succeeded.\n# TYPE proctoring_database_pool_healthy gauge\nproctoring_database_pool_healthy {}\n", u8::from(registry.db_pool_healthy)));
    output.push_str("# HELP proctoring_database_pool_probe_duration_seconds Periodic SQLx pool connection acquisition probe latency.\n# TYPE proctoring_database_pool_probe_duration_seconds histogram\n");
    write_histogram(
        &mut output,
        "proctoring_database_pool_probe_duration_seconds",
        &[],
        &registry.db_pool_probe_duration,
    );
    output.push_str("# HELP proctoring_outbox_delivery_age_seconds Age of the oldest change-feed row returned in a page. This is not a global backlog metric.\n# TYPE proctoring_outbox_delivery_age_seconds histogram\n");
    write_histogram(
        &mut output,
        "proctoring_outbox_delivery_age_seconds",
        &[],
        &registry.outbox_delivery_age,
    );
    output.push_str("# HELP proctoring_evidence_oldest_pending_upload_age_seconds Age of the oldest registered object not yet confirmed in storage; -1 means none or no sample.\n# TYPE proctoring_evidence_oldest_pending_upload_age_seconds gauge\n");
    output.push_str(&format!(
        "proctoring_evidence_oldest_pending_upload_age_seconds {}\n",
        registry.oldest_pending_upload_age_seconds.unwrap_or(-1.0)
    ));
    output.push_str("# HELP proctoring_evidence_oldest_pending_validation_age_seconds Age of the oldest stored object awaiting media validation; -1 means none or no sample.\n# TYPE proctoring_evidence_oldest_pending_validation_age_seconds gauge\n");
    output.push_str(&format!(
        "proctoring_evidence_oldest_pending_validation_age_seconds {}\n",
        registry
            .oldest_pending_validation_age_seconds
            .unwrap_or(-1.0)
    ));
    output.push_str(&format!("# HELP proctoring_evidence_queue_age_sample_healthy Whether the evidence queue-age query succeeded within the last 45 seconds.\n# TYPE proctoring_evidence_queue_age_sample_healthy gauge\nproctoring_evidence_queue_age_sample_healthy {}\n", u8::from(queue_age_sample_is_healthy(&registry, now))));
    output.push_str("# HELP proctoring_live_view_leases Effective active leases for available recording sessions; publishers require an active viewer. This is not a count of connected LiveKit participants.\n# TYPE proctoring_live_view_leases gauge\n");
    for (role, count) in &registry.active_live_view_leases {
        output.push_str(&format!(
            "proctoring_live_view_leases{{role=\"{role}\"}} {count}\n"
        ));
    }
    output.push_str(&format!("# HELP proctoring_live_view_pending_removals Expired or revoked LiveKit participants awaiting removal reconciliation.\n# TYPE proctoring_live_view_pending_removals gauge\nproctoring_live_view_pending_removals {}\n", registry.live_view_pending_removals));
    let live_view_sample_age =
        live_view_lease_sample_age(&registry, now).map(|age| age.as_secs_f64());
    let live_view_sample_healthy = live_view_lease_sample_is_healthy(&registry, now);
    output.push_str(&format!("# HELP proctoring_live_view_lease_sample_healthy Whether the lease query succeeded within the last 45 seconds.\n# TYPE proctoring_live_view_lease_sample_healthy gauge\nproctoring_live_view_lease_sample_healthy {}\n", u8::from(live_view_sample_healthy)));
    output.push_str(&format!("# HELP proctoring_live_view_lease_sample_age_seconds Age of the most recent successful lease count query; -1 means no sample has succeeded.\n# TYPE proctoring_live_view_lease_sample_age_seconds gauge\nproctoring_live_view_lease_sample_age_seconds {}\n", live_view_sample_age.unwrap_or(-1.0)));
    output.push_str("# HELP proctoring_upload_confirmations_total Successfully confirmed evidence upload completion calls.\n# TYPE proctoring_upload_confirmations_total counter\n");
    for (result, count) in &registry.upload_confirmations {
        output.push_str(&format!(
            "proctoring_upload_confirmations_total{{result=\"{}\"}} {}\n",
            result, count
        ));
    }
    output.push_str("# HELP proctoring_capture_coverage_events_total Newly accepted capture gap or unavailable-source events reported by clients since process start.\n# TYPE proctoring_capture_coverage_events_total counter\n");
    for (state, count) in &registry.capture_coverage_events {
        output.push_str(&format!(
            "proctoring_capture_coverage_events_total{{state=\"{}\"}} {}\n",
            state, count
        ));
    }
    output.push_str("# HELP proctoring_live_publisher_grants_total Publisher lease grants returned by the live-view API.\n# TYPE proctoring_live_publisher_grants_total counter\n");
    for (result, count) in &registry.live_publisher_grants {
        output.push_str(&format!(
            "proctoring_live_publisher_grants_total{{result=\"{}\"}} {}\n",
            result, count
        ));
    }
    output.push_str("# HELP proctoring_live_lease_grant_duration_seconds Server-side lease grant latency after host entitlement validation; this does not include LiveKit connection or first video frame.\n# TYPE proctoring_live_lease_grant_duration_seconds histogram\n");
    for ((role, result), histogram) in &registry.live_lease_grant_duration {
        write_histogram(
            &mut output,
            "proctoring_live_lease_grant_duration_seconds",
            &[("role", role), ("result", result)],
            histogram,
        );
    }
    output
}

fn write_histogram(
    output: &mut String,
    name: &str,
    labels: &[(&str, &str)],
    histogram: &Histogram,
) {
    for (index, bound) in BUCKETS.iter().enumerate() {
        append_histogram_sample(
            output,
            name,
            labels,
            &format!("{bound}"),
            histogram.buckets[index],
        );
    }
    append_histogram_sample(output, name, labels, "+Inf", histogram.count);
    output.push_str(&format!(
        "{name}_sum{{{}}} {}\n",
        labels_string(labels),
        histogram.sum
    ));
    output.push_str(&format!(
        "{name}_count{{{}}} {}\n",
        labels_string(labels),
        histogram.count
    ));
}

fn append_histogram_sample(
    output: &mut String,
    name: &str,
    labels: &[(&str, &str)],
    le: &str,
    value: u64,
) {
    let labels = labels_string(labels);
    let combined = if labels.is_empty() {
        format!("le=\"{le}\"")
    } else {
        format!("{labels},le=\"{le}\"")
    };
    output.push_str(&format!("{name}_bucket{{{combined}}} {value}\n"));
}

fn labels_string(labels: &[(&str, &str)]) -> String {
    labels
        .iter()
        .map(|(name, value)| format!("{name}=\"{}\"", escape(value)))
        .collect::<Vec<_>>()
        .join(",")
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('"', "\\\"")
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::{
        LIVE_VIEW_SAMPLE_STALE_AFTER, QUEUE_AGE_SAMPLE_STALE_AFTER, Registry,
        capture_coverage_state, live_view_lease_sample_is_healthy, queue_age_sample_is_healthy,
        update_live_view_lease_sample, update_queue_age_sample,
    };
    use serde_json::json;

    #[test]
    fn live_view_lease_sample_uses_only_bounded_roles_and_reports_staleness() {
        let mut registry = Registry::default();
        update_live_view_lease_sample(&mut registry, Ok((50, 1, 2)));
        assert_eq!(registry.active_live_view_leases.get("viewer"), Some(&50));
        assert_eq!(registry.active_live_view_leases.get("publisher"), Some(&1));
        assert_eq!(registry.live_view_pending_removals, 2);
        assert!(registry.live_view_lease_sample_healthy);
        assert!(live_view_lease_sample_is_healthy(
            &registry,
            std::time::Instant::now()
        ));

        update_live_view_lease_sample(&mut registry, Err(()));
        assert!(!registry.live_view_lease_sample_healthy);
        // Keep the last good counts visible, with the health gauge warning that
        // the values are stale instead of silently replacing them with zero.
        assert_eq!(registry.active_live_view_leases.get("viewer"), Some(&50));
        assert!(!live_view_lease_sample_is_healthy(
            &registry,
            std::time::Instant::now()
        ));
    }

    #[test]
    fn lease_sample_health_expires_when_sampler_stops_updating() {
        let mut registry = Registry::default();
        update_live_view_lease_sample(&mut registry, Ok((4, 1, 0)));
        let stale_at = std::time::Instant::now()
            .checked_sub(LIVE_VIEW_SAMPLE_STALE_AFTER + std::time::Duration::from_secs(1))
            .unwrap();
        registry.live_view_lease_sample_at = Some(stale_at);
        assert!(!live_view_lease_sample_is_healthy(
            &registry,
            std::time::Instant::now()
        ));
    }

    #[test]
    fn evidence_queue_age_sample_reports_upload_and_validation_separately() {
        let mut registry = Registry::default();
        update_queue_age_sample(&mut registry, Ok((Some(12.5), None)));
        assert_eq!(registry.oldest_pending_upload_age_seconds, Some(12.5));
        assert_eq!(registry.oldest_pending_validation_age_seconds, None);
        assert!(queue_age_sample_is_healthy(
            &registry,
            std::time::Instant::now()
        ));

        let stale_at = std::time::Instant::now()
            .checked_sub(QUEUE_AGE_SAMPLE_STALE_AFTER + std::time::Duration::from_secs(1))
            .unwrap();
        registry.queue_age_sample_at = Some(stale_at);
        assert!(!queue_age_sample_is_healthy(
            &registry,
            std::time::Instant::now()
        ));

        update_queue_age_sample(&mut registry, Err(()));
        assert!(!registry.queue_age_sample_healthy);
        assert_eq!(registry.oldest_pending_upload_age_seconds, Some(12.5));
    }

    #[test]
    fn capture_metrics_use_bounded_labels_for_all_platform_event_shapes() {
        assert_eq!(
            capture_coverage_state("capture.coverage_gap", &json!({})),
            Some("gap")
        );
        assert_eq!(
            capture_coverage_state("capture.source_unavailable", &json!({})),
            Some("unavailable")
        );
        assert_eq!(
            capture_coverage_state("capture.source_state", &json!({"coverageState":"gap"})),
            Some("gap")
        );
        assert_eq!(
            capture_coverage_state(
                "capture.source_state",
                &json!({"coverageState":"unavailable"})
            ),
            Some("unavailable")
        );
        assert_eq!(
            capture_coverage_state("capture.source_state", &json!({"coverageState":"other"})),
            None
        );
        assert_eq!(
            capture_coverage_state("participant.chosen.kind", &json!({"coverageState":"gap"})),
            None
        );
    }
}
