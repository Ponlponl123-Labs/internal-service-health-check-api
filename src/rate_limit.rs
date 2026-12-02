use std::{
    net::IpAddr,
    sync::Mutex,
    time::Instant,
};

// Fixed power-of-2 open-addressed table: 512 slots * 24 bytes = 12 KB max RAM, 0 HashMap overhead
const TABLE_SLOTS: usize = 512;
const SLOT_MASK: usize = TABLE_SLOTS - 1;

#[derive(Clone, Copy, Default)]
struct Bucket {
    ip_bits: u128,       // IPv4 mapped or IPv6 raw bits
    last_ms: u32,        // monotonic ms since limiter start (wraps every ~49 days, handled via wrapping_sub)
    tokens_milli: u32,   // fixed-point tokens * 1000 (no f64)
}

pub struct RateLimiter {
    started_at: Instant,
    table: Mutex<Option<Box<[Bucket; TABLE_SLOTS]>>>,
}

#[inline]
fn ip_to_u128(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(v4) => (u32::from(v4) as u128) | (1u128 << 127),
        IpAddr::V6(v6) => u128::from(v6) | 1, // ensure non-zero for occupied check
    }
}

#[inline]
fn hash_ip(v: u128) -> usize {
    let x = (v as u64) ^ ((v >> 64) as u64);
    (x.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 55) as usize & SLOT_MASK
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            table: Mutex::new(None), // 0 bytes allocated until rate limiting is actually used
        }
    }

    #[inline]
    pub fn allow(&self, ip: IpAddr, per_min: u32, burst: u32) -> bool {
        if per_min == 0 {
            return true;
        }
        let burst_milli = (burst.max(1) as u64).saturating_mul(1000).min(u32::MAX as u64) as u32;
        let now_ms = self.started_at.elapsed().as_millis() as u32;
        let key = ip_to_u128(ip);
        let idx = hash_ip(key);

        let mut guard = self.table.lock().unwrap_or_else(|e| e.into_inner());
        let slots = guard.get_or_insert_with(|| Box::new([Bucket::default(); TABLE_SLOTS]));

        // Linear probe up to 4 slots; evict slot on collision (bounded O(1) memory & time)
        let mut target = idx;
        for step in 0..4 {
            let i = (idx + step) & SLOT_MASK;
            let b = slots[i];
            if b.ip_bits == key || b.ip_bits == 0 {
                target = i;
                break;
            }
            if now_ms.wrapping_sub(b.last_ms) > 120_000 {
                target = i;
                break;
            }
        }

        let entry = &mut slots[target];
        if entry.ip_bits != key {
            entry.ip_bits = key;
            entry.tokens_milli = burst_milli;
            entry.last_ms = now_ms;
        } else {
            let elapsed_ms = now_ms.wrapping_sub(entry.last_ms) as u64;
            let added = elapsed_ms.saturating_mul(per_min as u64) / 60;
            entry.tokens_milli = (entry.tokens_milli as u64)
                .saturating_add(added)
                .min(burst_milli as u64) as u32;
            entry.last_ms = now_ms;
        }

        if entry.tokens_milli >= 1000 {
            entry.tokens_milli -= 1000;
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
