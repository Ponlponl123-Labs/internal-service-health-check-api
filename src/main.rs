use internal_service_health_check_api::{
    ThreadPool,
    config::ConfigManager,
    http::{handle_connection_keepalive, handle_connection_with_metrics, write_busy_response},
    metrics::Metrics,
    rate_limit::RateLimiter,
};
use std::{net::TcpListener, sync::Arc};

fn main() {
    let config_mgr = Arc::new(ConfigManager::load());
    let limiter = Arc::new(RateLimiter::new());
    let metrics = Arc::new(Metrics::new());
    let initial = config_mgr.current();

    let bind_addr = format!("{}:{}", initial.settings.host, initial.settings.port);
    let listener = TcpListener::bind(&bind_addr).expect("failed to bind TcpListener");
    let local_port = listener.local_addr().map(|a| a.port()).unwrap_or(initial.settings.port);

    println!(
        "Listening on {}:{} ({} services, single_threaded={}, metrics={})",
        initial.settings.host,
        local_port,
        initial.registry.len(),
        initial.settings.single_threaded,
        initial.settings.metrics_enabled
    );

    if initial.settings.single_threaded {
        for stream in listener.incoming().flatten() {
            let cfg = config_mgr.current();
            handle_connection_with_metrics(stream, &cfg, &limiter, Some(&metrics));
        }
    } else {
        let pool = Arc::new(ThreadPool::new(
            initial.settings.threads,
            initial.settings.max_queue,
        ));
        for stream in listener.incoming().flatten() {
            let mgr = Arc::clone(&config_mgr);
            let lim = Arc::clone(&limiter);
            let met = Arc::clone(&metrics);
            let pool_ref = Arc::clone(&pool);
            if let Err(stream) = pool.try_execute_with(stream, move |stream| {
                handle_connection_keepalive(stream, &mgr, &lim, Some(&met), || !pool_ref.has_pending());
            }) {
                write_busy_response(stream);
            }
        }
    }
}
