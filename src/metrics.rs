use std::{
    io::{Cursor, Write},
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

pub struct Metrics {
    started_at: Instant,
    pub requests_total: AtomicU64,
    pub requests_healthy: AtomicU64,
    pub requests_unhealthy: AtomicU64,
    pub requests_rate_limited: AtomicU64,
    pub requests_unauthorized: AtomicU64,
    pub probes_executed: AtomicU64,
    pub probes_cached: AtomicU64,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            requests_total: AtomicU64::new(0),
            requests_healthy: AtomicU64::new(0),
            requests_unhealthy: AtomicU64::new(0),
            requests_rate_limited: AtomicU64::new(0),
            requests_unauthorized: AtomicU64::new(0),
            probes_executed: AtomicU64::new(0),
            probes_cached: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn inc(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn render_prometheus(&self, services_configured: usize, out: &mut [u8]) -> Option<usize> {
        let mut cursor = Cursor::new(out);
        let uptime = self.started_at.elapsed().as_secs();
        let reqs = self.requests_total.load(Ordering::Relaxed);
        let ok = self.requests_healthy.load(Ordering::Relaxed);
        let fail = self.requests_unhealthy.load(Ordering::Relaxed);
        let rl = self.requests_rate_limited.load(Ordering::Relaxed);
        let unauth = self.requests_unauthorized.load(Ordering::Relaxed);
        let exec = self.probes_executed.load(Ordering::Relaxed);
        let cached = self.probes_cached.load(Ordering::Relaxed);

        write!(
            cursor,
            "# TYPE ishc_uptime_seconds gauge\n\
ishc_uptime_seconds {uptime}\n\
# TYPE ishc_services_configured gauge\n\
ishc_services_configured {services_configured}\n\
# TYPE ishc_requests_total counter\n\
ishc_requests_total {reqs}\n\
# TYPE ishc_requests_healthy_total counter\n\
ishc_requests_healthy_total {ok}\n\
# TYPE ishc_requests_unhealthy_total counter\n\
ishc_requests_unhealthy_total {fail}\n\
# TYPE ishc_requests_rate_limited_total counter\n\
ishc_requests_rate_limited_total {rl}\n\
# TYPE ishc_requests_unauthorized_total counter\n\
ishc_requests_unauthorized_total {unauth}\n\
# TYPE ishc_probes_executed_total counter\n\
ishc_probes_executed_total {exec}\n\
# TYPE ishc_probes_cached_total counter\n\
ishc_probes_cached_total {cached}\n"
        )
        .ok()?;

        Some(cursor.position() as usize)
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_prometheus_text() {
        let m = Metrics::new();
        Metrics::inc(&m.requests_total);
        Metrics::inc(&m.probes_cached);
        let mut buf = [0u8; 1024];
        let len = m.render_prometheus(3, &mut buf).unwrap();
        let text = std::str::from_utf8(&buf[..len]).unwrap();
        assert!(text.contains("ishc_services_configured 3\n"));
        assert!(text.contains("ishc_requests_total 1\n"));
        assert!(text.contains("ishc_probes_cached_total 1\n"));
    }
}
