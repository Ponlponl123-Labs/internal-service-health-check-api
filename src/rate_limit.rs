use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::Instant,
};

const MAX_TRACKED_IPS: usize = 4096;

struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

pub struct RateLimiter {
    buckets: Mutex<HashMap<IpAddr, Bucket>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            buckets: Mutex::new(HashMap::with_capacity(64)),
        }
    }

    #[inline]
    pub fn allow(&self, ip: IpAddr, per_min: u32, burst: u32) -> bool {
        if per_min == 0 {
            return true;
        }
        let burst = burst.max(1) as f64;
        let refill_per_sec = (per_min as f64) / 60.0;
        let now = Instant::now();

        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_TRACKED_IPS && !map.contains_key(&ip) {
            // Evict stale entries first to bound memory on potato hardware
            map.retain(|_, b| now.duration_since(b.last_refill).as_secs() < 120);
            if map.len() >= MAX_TRACKED_IPS {
                map.clear();
            }
        }

        let entry = map.entry(ip).or_insert(Bucket {
            tokens: burst,
            last_refill: now,
        });

        let elapsed = now.duration_since(entry.last_refill).as_secs_f64();
        entry.tokens = (entry.tokens + elapsed * refill_per_sec).min(burst);
        entry.last_refill = now;

        if entry.tokens >= 1.0 {
            entry.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn enforces_burst_and_allows_when_disabled() {
        let rl = RateLimiter::new();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        assert!(rl.allow(ip, 60, 2));
        assert!(rl.allow(ip, 60, 2));
        assert!(!rl.allow(ip, 60, 2));
        assert!(rl.allow(ip, 0, 0));
    }
}
