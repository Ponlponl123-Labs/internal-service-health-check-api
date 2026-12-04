use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::Instant,
};

pub const DEFAULT_BUCKET_SIZE: usize = 512;
const MIN_BUCKET_SIZE: usize = 16;
const MAX_FIXED_BUCKET_SIZE: usize = 65_536;
const MASSIVE_CLEANUP_THRESHOLD: usize = 65_536;

#[derive(Clone, Copy, Default)]
struct Bucket {
    ip: Option<IpAddr>,
    last_ms: u32,
    tokens_milli: u32,
}

#[derive(Clone, Copy)]
struct CompactBucket {
    last_ms: u32,
    tokens_milli: u32,
}

enum Store {
    Empty,
    Fixed(Box<[Bucket]>),
    Massive(HashMap<IpAddr, CompactBucket>),
}

pub struct RateLimiter {
    started_at: Instant,
    store: Mutex<Store>,
}

#[inline]
fn normalize_bucket_size(size: usize) -> usize {
    size.clamp(MIN_BUCKET_SIZE, MAX_FIXED_BUCKET_SIZE).next_power_of_two()
}

#[inline]
fn hash_ip(ip: IpAddr, mask: usize) -> usize {
    let v = match ip {
        IpAddr::V4(v4) => u32::from(v4) as u128,
        IpAddr::V6(v6) => u128::from(v6),
    };
    let x = (v as u64) ^ ((v >> 64) as u64);
    (x.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48) as usize & mask
}

#[inline]
fn refill_and_consume(
    last_ms: &mut u32,
    tokens_milli: &mut u32,
    now_ms: u32,
    per_min: u32,
    burst_milli: u32,
) -> bool {
    let elapsed_ms = now_ms.wrapping_sub(*last_ms) as u64;
    let added = elapsed_ms.saturating_mul(per_min as u64) / 60;
    *tokens_milli = (*tokens_milli as u64)
        .saturating_add(added)
        .min(burst_milli as u64) as u32;
    *last_ms = now_ms;

    if *tokens_milli >= 1000 {
        *tokens_milli -= 1000;
        true
    } else {
        false
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            store: Mutex::new(Store::Empty),
        }
    }

    #[inline]
    pub fn allow(&self, ip: IpAddr, per_min: u32, burst: u32) -> bool {
        self.allow_with_mode(ip, per_min, burst, false, DEFAULT_BUCKET_SIZE)
    }

    #[inline]
    pub fn allow_with_mode(
        &self,
        ip: IpAddr,
        per_min: u32,
        burst: u32,
        massive: bool,
        bucket_size: usize,
    ) -> bool {
        if per_min == 0 {
            return true;
        }
        let burst_milli = (burst.max(1) as u64).saturating_mul(1000).min(u32::MAX as u64) as u32;
        let now_ms = self.started_at.elapsed().as_millis() as u32;

        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());

        if massive {
            let map = match &mut *store {
                Store::Massive(m) => m,
                _ => {
                    *store = Store::Massive(HashMap::with_capacity(1024));
                    match &mut *store {
                        Store::Massive(m) => m,
                        _ => unreachable!(),
                    }
                }
            };

            if map.len() >= MASSIVE_CLEANUP_THRESHOLD && !map.contains_key(&ip) {
                map.retain(|_, b| now_ms.wrapping_sub(b.last_ms) <= 120_000);
            }

            let entry = map.entry(ip).or_insert(CompactBucket {
                last_ms: now_ms,
                tokens_milli: burst_milli,
            });
            refill_and_consume(&mut entry.last_ms, &mut entry.tokens_milli, now_ms, per_min, burst_milli)
        } else {
            let target_len = normalize_bucket_size(bucket_size);
            let slots = match &mut *store {
                Store::Fixed(s) if s.len() == target_len => s,
                _ => {
                    *store = Store::Fixed(vec![Bucket::default(); target_len].into_boxed_slice());
                    match &mut *store {
                        Store::Fixed(s) => s,
                        _ => unreachable!(),
                    }
                }
            };

            let mask = target_len - 1;
            let idx = hash_ip(ip, mask);
            let mut target = idx;
            for step in 0..4 {
                let i = (idx + step) & mask;
                let b = slots[i];
                if b.ip == Some(ip) || b.ip.is_none() || now_ms.wrapping_sub(b.last_ms) > 120_000 {
                    target = i;
                    break;
                }
            }

            let entry = &mut slots[target];
            if entry.ip != Some(ip) {
                entry.ip = Some(ip);
                entry.tokens_milli = burst_milli;
                entry.last_ms = now_ms;
            }
            refill_and_consume(&mut entry.last_ms, &mut entry.tokens_milli, now_ms, per_min, burst_milli)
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
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn enforces_burst_in_fixed_and_massive_modes() {
        let rl = RateLimiter::new();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        assert!(rl.allow_with_mode(ip, 60, 2, false, 64));
        assert!(rl.allow_with_mode(ip, 60, 2, false, 64));
        assert!(!rl.allow_with_mode(ip, 60, 2, false, 64));

        // Switch dynamically to massive HashMap mode
        assert!(rl.allow_with_mode(ip, 60, 2, true, 64));
        assert!(rl.allow_with_mode(ip, 60, 2, true, 64));
        assert!(!rl.allow_with_mode(ip, 60, 2, true, 64));

        assert!(rl.allow(ip, 0, 0));
    }

    #[test]
    fn separates_adjacent_ipv6_addresses() {
        let rl = RateLimiter::new();
        let ip0 = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
        let ip1 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        assert!(rl.allow_with_mode(ip0, 60, 1, false, 64));
        assert!(!rl.allow_with_mode(ip0, 60, 1, false, 64));
        assert!(rl.allow_with_mode(ip1, 60, 1, false, 64));

        assert!(rl.allow_with_mode(ip0, 60, 1, true, 64));
        assert!(!rl.allow_with_mode(ip0, 60, 1, true, 64));
        assert!(rl.allow_with_mode(ip1, 60, 1, true, 64));
    }
}
