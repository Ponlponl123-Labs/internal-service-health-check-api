use std::{
    cmp::Ordering,
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    process::{Command, Stdio},
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Udp,
    Http,
    Dns,
    Redis,
    Icmp,
}

impl Protocol {
    pub fn parse(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("TCP") {
            Some(Self::Tcp)
        } else if s.eq_ignore_ascii_case("UDP") {
            Some(Self::Udp)
        } else if s.eq_ignore_ascii_case("HTTP") {
            Some(Self::Http)
        } else if s.eq_ignore_ascii_case("DNS") {
            Some(Self::Dns)
        } else if s.eq_ignore_ascii_case("REDIS") {
            Some(Self::Redis)
        } else if s.eq_ignore_ascii_case("ICMP") || s.eq_ignore_ascii_case("PING") {
            Some(Self::Icmp)
        } else {
            None
        }
    }

    pub fn default_port(self) -> Option<u16> {
        match self {
            Self::Http => Some(80),
            Self::Dns => Some(53),
            Self::Redis => Some(6379),
            Self::Icmp => Some(0),
            Self::Tcp | Self::Udp => None,
        }
    }
}

#[derive(Debug)]
struct CachedDns {
    addr: SocketAddr,
    expires_at: Instant,
}

#[derive(Debug)]
enum TargetAddr {
    Static(SocketAddr),
    Dynamic {
        host: Box<str>,
        port: u16,
        cache: Mutex<Option<CachedDns>>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub healthy: bool,
    pub status_code: Option<u16>,
    pub cached: bool,
}

#[derive(Debug, Default)]
struct ProbeState {
    in_flight: bool,
    last: Option<(bool, Option<u16>, Instant)>,
}

#[derive(Debug)]
pub struct ServiceEntry {
    name: Box<str>,
    protocol: Protocol,
    passthrough_status: bool,
    path: Option<Box<str>>,
    target: TargetAddr,
    resp_ok_ka: Box<[u8]>,
    resp_ok_close: Box<[u8]>,
    resp_err_ka: Box<[u8]>,
    resp_err_close: Box<[u8]>,
    probe_lock: Mutex<ProbeState>,
    probe_cvar: Condvar,
}

pub struct ServiceRegistry {
    entries: Box<[ServiceEntry]>,
    timeout: Duration,
    cache_ttl: Duration,
    dns_ttl: Duration,
}

#[derive(Clone, Copy, Debug)]
pub struct RegistryConfig {
    pub timeout: Duration,
    pub cache_ttl: Duration,
    pub dns_ttl: Duration,
}

impl Default for RegistryConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(2000),
            cache_ttl: Duration::from_millis(1000),
            dns_ttl: Duration::from_millis(30_000),
        }
    }
}

pub fn is_valid_service_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_valid_host(host: &str) -> bool {
    let bytes = host.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 253
        && bytes.iter().all(|&b| !b.is_ascii_control() && !b.is_ascii_whitespace())
}

fn build_static_service_resp(service_name: &str, healthy: bool, keep_alive: bool) -> Box<[u8]> {
    let (status, suffix, body_len) = if healthy {
        ("200 OK", "is healthy", 19 + service_name.len())
    } else {
        (
            "503 Service Unavailable",
            "is not responding",
            26 + service_name.len(),
        )
    };
    let conn = if keep_alive { "keep-alive" } else { "close" };
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {body_len}\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: {conn}\r\n\r\nService {service_name} {suffix}"
    )
    .into_bytes()
    .into_boxed_slice()
}

impl ServiceEntry {
    pub fn new(name: String, host: String, port: u16, protocol: Protocol) -> Self {
        Self::with_options(name, host, port, protocol, None, false)
    }

    pub fn with_path(
        name: String,
        host: String,
        port: u16,
        protocol: Protocol,
        path: Option<String>,
    ) -> Self {
        Self::with_options(name, host, port, protocol, path, false)
    }

    pub fn with_options(
        name: String,
        host: String,
        port: u16,
        protocol: Protocol,
        path: Option<String>,
        passthrough_status: bool,
    ) -> Self {
        let lower_name = name.to_ascii_lowercase();
        let resp_ok_ka = build_static_service_resp(&lower_name, true, true);
        let resp_ok_close = build_static_service_resp(&lower_name, true, false);
        let resp_err_ka = build_static_service_resp(&lower_name, false, true);
        let resp_err_close = build_static_service_resp(&lower_name, false, false);

        let target = if let Ok(ip) = host.parse::<IpAddr>() {
            TargetAddr::Static(SocketAddr::new(ip, port))
        } else {
            TargetAddr::Dynamic {
                host: host.into_boxed_str(),
                port,
                cache: Mutex::new(None),
            }
        };
        let clean_path = if protocol == Protocol::Http {
            match path {
                Some(p) if p.starts_with('/') => Some(p.into_boxed_str()),
                Some(p) if !p.is_empty() => Some(format!("/{p}").into_boxed_str()),
                _ => None,
            }
        } else {
            None
        };
        Self {
            name: name.into_boxed_str(),
            protocol,
            passthrough_status: passthrough_status && protocol == Protocol::Http,
            path: clean_path,
            target,
            resp_ok_ka,
            resp_ok_close,
            resp_err_ka,
            resp_err_close,
            probe_lock: Mutex::new(ProbeState::default()),
            probe_cvar: Condvar::new(),
        }
    }

    #[inline]
    pub fn prebuilt_response(&self, healthy: bool, keep_alive: bool) -> &[u8] {
        match (healthy, keep_alive) {
            (true, true) => &self.resp_ok_ka,
            (true, false) => &self.resp_ok_close,
            (false, true) => &self.resp_err_ka,
            (false, false) => &self.resp_err_close,
        }
    }
}

fn cmp_ascii_case_insensitive(a: &str, b: &str) -> Ordering {
    for (&x, &y) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        let ord = x.to_ascii_uppercase().cmp(&y.to_ascii_uppercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

impl ServiceRegistry {
    pub fn from_entries(mut entries: Vec<ServiceEntry>, config: RegistryConfig) -> Self {
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));

        Self {
            entries: entries.into_boxed_slice(),
            timeout: config.timeout,
            cache_ttl: config.cache_ttl,
            dns_ttl: config.dns_ttl,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn get(&self, service_name: &str) -> Option<&ServiceEntry> {
        if !is_valid_service_name(service_name) {
            return None;
        }
        self.entries
            .binary_search_by(|entry| cmp_ascii_case_insensitive(&entry.name, service_name))
            .ok()
            .map(|idx| &self.entries[idx])
    }

    pub fn check(&self, entry: &ServiceEntry) -> bool {
        self.check_detailed(entry).healthy
    }

    pub fn check_detailed(&self, entry: &ServiceEntry) -> ProbeOutcome {
        // Fast path + stale-while-revalidate + singleflight coalescing
        {
            let mut state = entry.probe_lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if !self.cache_ttl.is_zero()
                    && let Some((healthy, status_code, checked_at)) = state.last
                    && checked_at.elapsed() < self.cache_ttl
                {
                    return ProbeOutcome {
                        healthy,
                        status_code,
                        cached: true,
                    };
                }
                if !state.in_flight {
                    state.in_flight = true;
                    break;
                }
                // Another worker is already refreshing; return recent result instead of stalling pool
                if !self.cache_ttl.is_zero()
                    && let Some((healthy, status_code, _)) = state.last
                {
                    return ProbeOutcome {
                        healthy,
                        status_code,
                        cached: true,
                    };
                }
                state = entry
                    .probe_cvar
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }

        let (healthy, status_code) = self.probe_uncached(entry);

        let mut state = entry.probe_lock.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = false;
        state.last = Some((healthy, status_code, Instant::now()));
        entry.probe_cvar.notify_all();
        ProbeOutcome {
            healthy,
            status_code,
            cached: false,
        }
    }

    fn probe_uncached(&self, entry: &ServiceEntry) -> (bool, Option<u16>) {
        let Some(addr) = self.resolve_target(&entry.target) else {
            return (false, None);
        };
        match entry.protocol {
            Protocol::Tcp => (TcpStream::connect_timeout(&addr, self.timeout).is_ok(), None),
            Protocol::Udp => (check_udp_health(addr, self.timeout), None),
            Protocol::Http => {
                let host_hdr = match &entry.target {
                    TargetAddr::Dynamic { host, .. } => Some(host.as_ref()),
                    TargetAddr::Static(_) => None,
                };
                let code = check_http_status(
                    addr,
                    host_hdr,
                    entry.path.as_deref().unwrap_or("/"),
                    self.timeout,
                );
                let healthy = matches!(code, Some(200..=399));
                let passthrough = if entry.passthrough_status { code } else { None };
                (healthy, passthrough)
            }
            Protocol::Dns => (check_dns_health(addr, self.timeout), None),
            Protocol::Redis => (check_redis_health(addr, self.timeout), None),
            Protocol::Icmp => (check_icmp_health(addr.ip(), self.timeout), None),
        }
    }

    fn resolve_target(&self, target: &TargetAddr) -> Option<SocketAddr> {
        match target {
            TargetAddr::Static(addr) => Some(*addr),
            TargetAddr::Dynamic { host, port, cache } => {
                let now = Instant::now();
                {
                    let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = guard.as_ref()
                        && now < entry.expires_at
                    {
                        return Some(entry.addr);
                    }
                }
                let resolved = (host.as_ref(), *port).to_socket_addrs().ok()?.next()?;
                let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(CachedDns {
                    addr: resolved,
                    expires_at: Instant::now() + self.dns_ttl,
                });
                Some(resolved)
            }
        }
    }
}

fn check_udp_health(addr: SocketAddr, timeout: Duration) -> bool {
    let bind_addr = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let Ok(socket) = UdpSocket::bind(bind_addr) else {
        return false;
    };
    if socket.set_read_timeout(Some(timeout)).is_err()
        || socket.set_write_timeout(Some(timeout)).is_err()
        || socket.connect(addr).is_err()
        || socket.send(&[1]).is_err()
    {
        return false;
    }
    let mut buf = [0u8; 1];
    socket.recv(&mut buf).is_ok()
}

fn check_http_status(addr: SocketAddr, host: Option<&str>, path: &str, timeout: Duration) -> Option<u16> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_nodelay(true);

    let mut req_buf = [0u8; 512];
    let mut cursor = std::io::Cursor::new(&mut req_buf[..]);
    match host {
        Some(h) => write!(
            cursor,
            "GET {path} HTTP/1.1\r\nHost: {h}\r\nUser-Agent: ishc/1.0\r\nConnection: close\r\n\r\n"
        ),
        None => write!(
            cursor,
            "GET {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: ishc/1.0\r\nConnection: close\r\n\r\n",
            addr.ip()
        ),
    }
    .ok()?;
    let req_len = cursor.position() as usize;
    stream.write_all(&req_buf[..req_len]).ok()?;

    let mut resp = [0u8; 32];
    let n = stream.read(&mut resp).ok()?;
    if n < 12 || !resp.starts_with(b"HTTP/1.") {
        return None;
    }
    let code_str = std::str::from_utf8(&resp[9..12]).ok()?;
    let code = code_str.parse::<u16>().ok()?;
    (100..=599).contains(&code).then_some(code)
}

fn check_dns_health(addr: SocketAddr, timeout: Duration) -> bool {
    // Minimal DNS query: ID=0x1337, RD=1, QDCOUNT=1, QNAME=".", QTYPE=NS(2), QCLASS=IN(1)
    const QUERY: [u8; 17] = [
        0x13, 0x37, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x02, 0x00, 0x01,
    ];
    let bind_addr = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let Ok(socket) = UdpSocket::bind(bind_addr) else {
        return false;
    };
    if socket.set_read_timeout(Some(timeout)).is_err()
        || socket.set_write_timeout(Some(timeout)).is_err()
        || socket.connect(addr).is_err()
        || socket.send(&QUERY).is_err()
    {
        return false;
    }
    let mut buf = [0u8; 64];
    match socket.recv(&mut buf) {
        Ok(n) if n >= 12 => buf[0] == 0x13 && buf[1] == 0x37 && (buf[2] & 0x80) != 0,
        _ => false,
    }
}

fn check_redis_health(addr: SocketAddr, timeout: Duration) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_nodelay(true);
    if stream.write_all(b"*1\r\n$4\r\nPING\r\n").is_err() {
        return false;
    }
    let mut buf = [0u8; 7];
    stream.read_exact(&mut buf).is_ok() && &buf == b"+PONG\r\n"
}

fn check_icmp_health(ip: IpAddr, timeout: Duration) -> bool {
    let ip_str = ip.to_string();
    let ms = timeout.as_millis().clamp(200, 10_000).to_string();
    let secs = timeout.as_secs().max(1).to_string();

    let mut cmd = Command::new("ping");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    cmd.args(["-n", "1", "-w", &ms, &ip_str]);

    #[cfg(target_os = "freebsd")]
    cmd.args(["-c", "1", "-W", &ms, &ip_str]);

    #[cfg(not(any(target_os = "windows", target_os = "freebsd")))]
    cmd.args(["-c", "1", "-W", &secs, &ip_str]);

    let _ = (&ms, &secs);
    match cmd.status() {
        Ok(s) => s.success(),
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    eprintln!(
                        "Warning: 'ping' binary not found; ICMP health checks will fail (expected in scratch containers)"
                    );
                });
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn validates_service_names() {
        assert!(is_valid_service_name("web"));
        assert!(is_valid_service_name("API_V2-prod"));
        assert!(!is_valid_service_name(""));
        assert!(!is_valid_service_name("../etc/passwd"));
        assert!(!is_valid_service_name("svc?foo=1"));
        assert!(!is_valid_service_name(&"a".repeat(65)));
    }

    #[test]
    fn loads_and_looks_up_case_insensitively() {
        let entries = vec![ServiceEntry::new(
            "WEB".into(),
            "127.0.0.1".into(),
            8080,
            Protocol::Tcp,
        )];
        let reg = ServiceRegistry::from_entries(entries, RegistryConfig::default());
        assert_eq!(reg.len(), 1);
        assert!(reg.get("web").is_some());
        assert!(reg.get("WEB").is_some());
        assert!(reg.get("unknown").is_none());
    }

    #[test]
    fn checks_live_tcp_listener_and_caches() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let entries = vec![ServiceEntry::new(
            "LOCAL".into(),
            "127.0.0.1".into(),
            port,
            Protocol::Tcp,
        )];
        let reg = ServiceRegistry::from_entries(
            entries,
            RegistryConfig {
                timeout: Duration::from_millis(500),
                cache_ttl: Duration::from_millis(5000),
                dns_ttl: Duration::from_secs(30),
            },
        );
        let entry = reg.get("local").unwrap();
        assert!(reg.check(entry));
        // Drop listener; cached result should still be true within TTL
        drop(listener);
        assert!(reg.check(entry));
    }

    #[test]
    fn checks_http_and_redis_protocols() {
        use std::thread;

        // Mock HTTP 200 server
        let http_srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let http_port = http_srv.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut s, _)) = http_srv.accept() {
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            }
        });

        // Mock Redis +PONG server
        let redis_srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let redis_port = redis_srv.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut s, _)) = redis_srv.accept() {
                let mut buf = [0u8; 64];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"+PONG\r\n");
            }
        });

        let reg = ServiceRegistry::from_entries(
            vec![
                ServiceEntry::with_path(
                    "API".into(),
                    "127.0.0.1".into(),
                    http_port,
                    Protocol::Http,
                    Some("/health".into()),
                ),
                ServiceEntry::new("CACHE".into(), "127.0.0.1".into(), redis_port, Protocol::Redis),
            ],
            RegistryConfig {
                timeout: Duration::from_millis(500),
                cache_ttl: Duration::ZERO,
                dns_ttl: Duration::from_secs(30),
            },
        );
        assert!(reg.check(reg.get("api").unwrap()));
        assert!(reg.check(reg.get("cache").unwrap()));
    }
}
