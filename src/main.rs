use internal_service_health_check_api::{
    ThreadPool,
    config::ConfigManager,
    http::handle_connection,
    rate_limit::RateLimiter,
};
use std::{net::TcpListener, sync::Arc};

fn main() {
    let config_mgr = Arc::new(ConfigManager::load());
    let limiter = Arc::new(RateLimiter::new());
    let initial = config_mgr.current();

    let bind_addr = format!("{}:{}", initial.settings.host, initial.settings.port);
    let listener = TcpListener::bind(&bind_addr).expect("failed to bind TcpListener");
    let local_port = listener.local_addr().map(|a| a.port()).unwrap_or(initial.settings.port);

    println!(
        "Listening on {}:{} ({} services, single_threaded={})",
        initial.settings.host,
        local_port,
        initial.registry.len(),
        initial.settings.single_threaded
    );

    if initial.settings.single_threaded {
        for stream in listener.incoming().flatten() {
            let cfg = config_mgr.current();
            handle_connection(stream, &cfg, &limiter);
        }
    } else {
        let pool = ThreadPool::new(initial.settings.threads, initial.settings.max_queue);
        for stream in listener.incoming().flatten() {
            let mgr = Arc::clone(&config_mgr);
            let lim = Arc::clone(&limiter);
            let _ = pool.try_execute(move || {
                let cfg = mgr.current();
                handle_connection(stream, &cfg, &lim);
            });
        }
    }
}
