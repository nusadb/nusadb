//! Server metrics: in-process atomic counters + Prometheus text rendering.
//!
//! A [`Metrics`] is shared across connections via `Arc`. Counters use relaxed atomics — exact
//! ordering between independent counters does not matter for monitoring. The server binary scrapes
//! [`Metrics::render_prometheus`] over a small HTTP endpoint; OTLP push export is a later add-on
//! (it would pull in the `opentelemetry` stack).

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Server-wide counters (connections + queries). Cheap, lock-free, shared via `Arc`.
#[derive(Debug)]
pub struct Metrics {
    connections_total: AtomicU64,
    connections_active: AtomicU64,
    queries_total: AtomicU64,
    query_errors_total: AtomicU64,
    /// When the server started, in milliseconds since the Unix epoch.
    start_time_millis: u64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    /// A fresh zeroed metrics set for a server that starts now.
    #[must_use]
    pub fn new() -> Self {
        Self::started_at(SystemTime::now())
    }

    /// A fresh zeroed metrics set for a server that started at `start`.
    #[must_use]
    pub fn started_at(start: SystemTime) -> Self {
        let start_time_millis = start
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        Self {
            connections_total: AtomicU64::new(0),
            connections_active: AtomicU64::new(0),
            queries_total: AtomicU64::new(0),
            query_errors_total: AtomicU64::new(0),
            start_time_millis,
        }
    }

    /// When the server started, in milliseconds since the Unix epoch.
    #[must_use]
    pub const fn start_time_millis(&self) -> u64 {
        self.start_time_millis
    }

    /// Record an accepted connection (bumps the total and the active gauge).
    pub(crate) fn connection_opened(&self) {
        self.connections_total.fetch_add(1, Ordering::Relaxed);
        self.connections_active.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a closed connection (decrements the active gauge).
    pub(crate) fn connection_closed(&self) {
        self.connections_active.fetch_sub(1, Ordering::Relaxed);
    }

    /// Record a statement the server answered, over either protocol; `ok` is false when it answered
    /// with an error.
    pub(crate) fn query(&self, ok: bool) {
        self.queries_total.fetch_add(1, Ordering::Relaxed);
        if !ok {
            self.query_errors_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Total connections accepted since start.
    #[must_use]
    pub fn connections_total(&self) -> u64 {
        self.connections_total.load(Ordering::Relaxed)
    }

    /// Connections currently open.
    #[must_use]
    pub fn connections_active(&self) -> u64 {
        self.connections_active.load(Ordering::Relaxed)
    }

    /// Total statements executed since start, over the simple and the extended protocol.
    #[must_use]
    pub fn queries_total(&self) -> u64 {
        self.queries_total.load(Ordering::Relaxed)
    }

    /// Total statements that returned an error to the client.
    #[must_use]
    pub fn query_errors_total(&self) -> u64 {
        self.query_errors_total.load(Ordering::Relaxed)
    }

    /// Render every counter in the Prometheus text exposition format (v0.0.4).
    #[must_use]
    pub fn render_prometheus(&self) -> String {
        let mut out = String::with_capacity(512);
        let mut metric = |name: &str, kind: &str, help: &str, value: u64| {
            // Each write targets a String, so the formatting cannot fail.
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            let _ = writeln!(out, "{name} {value}");
        };
        metric(
            "nusadb_connections_total",
            "counter",
            "Total client connections accepted.",
            self.connections_total(),
        );
        metric(
            "nusadb_connections_active",
            "gauge",
            "Client connections currently open.",
            self.connections_active(),
        );
        metric(
            "nusadb_queries_total",
            "counter",
            "Total statements executed, over the simple and the extended protocol.",
            self.queries_total(),
        );
        metric(
            "nusadb_query_errors_total",
            "counter",
            "Total statements that returned an error to the client.",
            self.query_errors_total(),
        );
        let _ = writeln!(
            out,
            "# HELP nusadb_start_time_seconds When the server started, in seconds since the Unix \
             epoch."
        );
        let _ = writeln!(out, "# TYPE nusadb_start_time_seconds gauge");
        let _ = writeln!(
            out,
            "nusadb_start_time_seconds {}.{:03}",
            self.start_time_millis / 1000,
            self.start_time_millis % 1000
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Metrics;

    #[test]
    fn counters_track_connections_and_queries() {
        let m = Metrics::new();
        m.connection_opened();
        m.connection_opened();
        m.connection_closed();
        m.query(true);
        m.query(false);

        assert_eq!(m.connections_total(), 2);
        assert_eq!(m.connections_active(), 1);
        assert_eq!(m.queries_total(), 2);
        assert_eq!(m.query_errors_total(), 1);
    }

    #[test]
    fn prometheus_rendering_has_help_type_and_value_lines() {
        let m = Metrics::new();
        m.connection_opened();
        m.query(false);
        let text = m.render_prometheus();

        assert!(text.contains("# TYPE nusadb_connections_total counter"));
        assert!(text.contains("nusadb_connections_total 1"));
        assert!(text.contains("# TYPE nusadb_connections_active gauge"));
        assert!(text.contains("nusadb_connections_active 1"));
        assert!(text.contains("nusadb_queries_total 1"));
        assert!(text.contains("nusadb_query_errors_total 1"));
        assert!(text.contains("# TYPE nusadb_start_time_seconds gauge"));
        // Well-formed exposition: every line is a comment or `name value`.
        for line in text.lines() {
            assert!(
                line.starts_with('#') || line.split(' ').count() == 2,
                "malformed exposition line: {line:?}"
            );
        }
    }

    #[test]
    fn the_start_time_is_reported_in_seconds_to_the_millisecond() {
        let start = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_765_550_000_042);
        let m = Metrics::started_at(start);
        assert_eq!(m.start_time_millis(), 1_765_550_000_042);
        assert!(
            m.render_prometheus()
                .contains("\nnusadb_start_time_seconds 1765550000.042\n")
        );
    }
}
