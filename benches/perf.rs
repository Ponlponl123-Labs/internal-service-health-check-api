use internal_service_health_check_api::{
    config::{RuntimeConfig, ServerSettings},
    health_check::{Protocol, RegistryConfig, ServiceEntry, ServiceRegistry},
    http::{extract_client_ip, handle_connection, parse_request},
    rate_limit::RateLimiter,
};
use std::{
    hint::black_box,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, TcpListener, TcpStream},
    time::{Duration, Instant},
};

fn bench_fn<F: FnMut()>(name: &str, iters: u64, mut f: F) {
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / iters as f64;
    let ops_per_sec = iters as f64 / elapsed.as_secs_f64();
    println!("{name:<36} {ns_per_op:>8.1} ns/op  {ops_per_sec:>12.0} ops/s");
}

fn main() {
    println!("=== internal-service-health-check-api benchmark ===");

    let raw_req = b"GET /db HTTP/1.1\r\nHost: health.local\r\nCF-Connecting-IP: 198.51.100.7\r\nAuthorization: Bearer secret123\r\n\r\n";
    let token = Some(b"secret123".as_slice());
    let peer = Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));

    bench_fn("http::parse_request + auth", 1_000_000, || {
        let (res, headers) = parse_request(black_box(raw_req), black_box(token));
        let ip = extract_client_ip(headers, peer, true);
        black_box((res, ip));
    });

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let reg = ServiceRegistry::from_entries(
        vec![ServiceEntry::new("DB".into(), "127.0.0.1".into(), port, Protocol::Tcp)],
        RegistryConfig {
            timeout: Duration::from_millis(500),
            cache_ttl: Duration::from_secs(60),
            dns_ttl: Duration::from_secs(60),
        },
    );
    bench_fn("registry::get + cached check", 1_000_000, || {
        let entry = reg.get(black_box("db")).unwrap();
        black_box(reg.check(entry));
    });

    let limiter = RateLimiter::new();
    let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));
    bench_fn("rate_limit::allow (disabled)", 1_000_000, || {
        black_box(limiter.allow(ip, 0, 0));
    });
    bench_fn("rate_limit::allow (active)", 500_000, || {
        black_box(limiter.allow(ip, 1_000_000_000, 1_000_000_000));
    });

    let cfg = RuntimeConfig {
        settings: ServerSettings {
            rate_limit_per_min: 0,
            ..Default::default()
        },
        registry: reg,
    };
    let srv = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = srv.local_addr().unwrap();
    let mut sink = [0u8; 512];

    bench_fn("e2e::loopback_tcp_http_cached", 2_000, || {
        let mut client = TcpStream::connect(srv_addr).unwrap();
        let (accepted, _) = srv.accept().unwrap();
        client.write_all(b"GET /db HTTP/1.1\r\n\r\n").unwrap();
        handle_connection(accepted, &cfg, &limiter);
        let n = client.read(&mut sink).unwrap();
        black_box(n);
    });

    drop(listener);
}
