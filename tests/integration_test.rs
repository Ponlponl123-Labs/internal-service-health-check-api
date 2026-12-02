use internal_service_health_check_api::{
    config::RuntimeConfig,
    config::ServerSettings,
    health_check::{Protocol, RegistryConfig, ServiceEntry, ServiceRegistry},
    http::handle_connection,
    rate_limit::RateLimiter,
};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    time::Duration,
};

#[test]
fn end_to_end_http_and_rate_limit() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let target_port = target.local_addr().unwrap().port();

    let settings = ServerSettings {
        rate_limit_per_min: 60,
        rate_limit_burst: 3,
        ..Default::default()
    };

    let cfg = RuntimeConfig {
        settings,
        registry: ServiceRegistry::from_entries(
            vec![ServiceEntry::new(
                "DB".into(),
                "127.0.0.1".into(),
                target_port,
                Protocol::Tcp,
            )],
            RegistryConfig {
                timeout: Duration::from_millis(500),
                cache_ttl: Duration::from_millis(2000),
                dns_ttl: Duration::from_secs(30),
            },
        ),
    };
    let limiter = RateLimiter::new();

    let srv = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = srv.local_addr().unwrap();

    let send_req = |req: &[u8]| -> String {
        let mut client = TcpStream::connect(srv_addr).unwrap();
        let (accepted, _) = srv.accept().unwrap();
        client.write_all(req).unwrap();
        handle_connection(accepted, &cfg, &limiter);
        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        resp
    };

    let r1 = send_req(b"GET / HTTP/1.1\r\n\r\n");
    assert!(r1.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(r1.contains("X-Frame-Options: DENY"));

    let r2 = send_req(b"GET /db HTTP/1.1\r\n\r\n");
    assert!(r2.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(r2.ends_with("Service db is healthy"));

    let r3 = send_req(b"GET /unknown HTTP/1.1\r\n\r\n");
    assert!(r3.starts_with("HTTP/1.1 404 Not Found\r\n"));

    // 4th request exceeds burst=3 -> 429 Too Many Requests
    let r4 = send_req(b"GET /db HTTP/1.1\r\n\r\n");
    assert!(r4.starts_with("HTTP/1.1 429 Too Many Requests\r\n"));

    drop(target);
}

#[test]
fn config_manager_supports_live_reload_without_background_threads() {
    use internal_service_health_check_api::config::{apply_toml, ServerSettings};
    use std::collections::HashMap;

    let mut settings = ServerSettings::default();
    let mut services = HashMap::new();
    apply_toml(
        "[services.api]\nhost = \"127.0.0.1\"\nport = 8081\ntype = \"TCP\"\n",
        &mut settings,
        &mut services,
    )
    .unwrap();
    assert_eq!(services.len(), 1);
    assert!(apply_toml("[unknown_section]\nfoo = 1\n", &mut settings, &mut services).is_err());
}

#[test]
fn handles_multiple_requests_over_keepalive_connection() {
    use internal_service_health_check_api::{
        config::ConfigManager,
        http::handle_connection_keepalive,
    };
    use std::thread;

    let mgr = std::sync::Arc::new(ConfigManager::load());
    let limiter = std::sync::Arc::new(RateLimiter::new());
    let srv = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = srv.local_addr().unwrap();

    let mgr_c = std::sync::Arc::clone(&mgr);
    let lim_c = std::sync::Arc::clone(&limiter);
    let handle = thread::spawn(move || {
        let (accepted, _) = srv.accept().unwrap();
        handle_connection_keepalive(accepted, &mgr_c, &lim_c, None, || true);
    });

    let mut client = TcpStream::connect(srv_addr).unwrap();
    let mut buf = [0u8; 512];

    // Request 1 (keep-alive)
    client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let n1 = client.read(&mut buf).unwrap();
    let r1 = std::str::from_utf8(&buf[..n1]).unwrap();
    assert!(r1.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(r1.contains("Connection: keep-alive"));

    // Request 2 on the SAME socket (explicit close)
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let n2 = client.read(&mut buf).unwrap();
    let r2 = std::str::from_utf8(&buf[..n2]).unwrap();
    assert!(r2.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(r2.contains("Connection: close"));

    handle.join().unwrap();
}

#[test]
fn prometheus_metrics_and_http_status_passthrough() {
    use internal_service_health_check_api::{
        http::handle_connection_with_metrics,
        metrics::Metrics,
    };
    use std::thread;

    // Mock upstream HTTP service returning 204 No Content
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    thread::spawn(move || {
        if let Ok((mut s, _)) = upstream.accept() {
            let mut b = [0u8; 256];
            let _ = s.read(&mut b);
            let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        }
    });

    let settings = ServerSettings {
        metrics_enabled: true,
        rate_limit_per_min: 0,
        ..Default::default()
    };
    let cfg = RuntimeConfig {
        settings,
        registry: ServiceRegistry::from_entries(
            vec![ServiceEntry::with_options(
                "API".into(),
                "127.0.0.1".into(),
                upstream_port,
                Protocol::Http,
                Some("/ready".into()),
                true,
            )],
            RegistryConfig {
                timeout: Duration::from_millis(500),
                cache_ttl: Duration::from_secs(5),
                dns_ttl: Duration::from_secs(30),
            },
        ),
    };
    let limiter = RateLimiter::new();
    let metrics = Metrics::new();

    let srv = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = srv.local_addr().unwrap();

    let send = |req: &[u8]| -> String {
        let mut client = TcpStream::connect(srv_addr).unwrap();
        let (accepted, _) = srv.accept().unwrap();
        client.write_all(req).unwrap();
        handle_connection_with_metrics(accepted, &cfg, &limiter, Some(&metrics));
        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        resp
    };

    let r_api = send(b"GET /api HTTP/1.1\r\n\r\n");
    assert!(r_api.starts_with("HTTP/1.1 204 No Content\r\n"));

    let r_metrics = send(b"GET /metrics HTTP/1.1\r\n\r\n");
    assert!(r_metrics.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(r_metrics.contains("ishc_requests_healthy_total 1\n"));
    assert!(r_metrics.contains("ishc_probes_executed_total 1\n"));
}
