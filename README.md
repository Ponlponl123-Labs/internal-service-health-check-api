# internal-service-health-check-api

Ultra-lightweight, zero-dependency Rust health check API designed for low-power hardware (pfSense / small UPS) and high-throughput internal service monitoring behind HAProxy / Cloudflare.

## Features

- **Protocols**: `TCP`, `UDP`, `HTTP` (status `2xx`/`3xx`, custom `path`), `DNS` (UDP query + response check), `REDIS` (`PING` -> `+PONG`), `ICMP` (`PING`).
- **Power & CPU optimized**: Zero-alloc stack HTTP parser, 0% idle CPU (no background polling threads), result caching + singleflight coalescing, TTL DNS cache.
- **Live-reloaded TOML config**: Lazy `mtime` check on requests (`config.toml` / `ISHC_CONFIG_PATH`), safe against atomic editor saves.
- **L7 Security**: Bounded per-IP token-bucket rate limiter (`CF-Connecting-IP` > `X-Real-IP` > `X-Forwarded-For`), optional Bearer `api_token`, strict input validation, security headers.

## Configuration (`config.toml`)

Copy [config.example.toml](config.example.toml) to `config.toml`:

```toml
[server]
host = "127.0.0.1"
port = 8080
threads = 2
single_threaded = false
max_queue = 64
# api_token = "change-me"
trust_proxy = true
rate_limit_per_min = 60
rate_limit_burst = 15
reload_interval_ms = 5000

[health]
timeout_ms = 2000
cache_ttl_ms = 2000
dns_ttl_ms = 30000

[services.web]
host = "example.com"
port = 80
type = "TCP"
```

## Environment Variables (`ISHC_*`)

Env vars override `config.toml` at startup (service env vars are static; `config.toml` live-reloads):

```env
ISHC_CONFIG_PATH=config.toml
ISHC_HOST=0.0.0.0
ISHC_PORT=8080
ISHC_THREADS=2
ISHC_SINGLE_THREADED=false
ISHC_MAX_QUEUE=64
ISHC_API_TOKEN=
ISHC_TRUST_PROXY=false
ISHC_RATE_LIMIT_PER_MIN=60
ISHC_RATE_LIMIT_BURST=15
ISHC_CONFIG_RELOAD_INTERVAL_MS=5000
ISHC_HEALTH_TIMEOUT_MS=2000
ISHC_HEALTH_CACHE_TTL_MS=1000
ISHC_DNS_CACHE_TTL_MS=30000

# Service definitions via env
{SERVICE_NAME}_HEALTH_HOST=10.0.0.5
{SERVICE_NAME}_HEALTH_PORT=5432
{SERVICE_NAME}_HEALTH_TYPE=TCP # TCP, UDP, HTTP, DNS, REDIS, ICMP
{SERVICE_NAME}_HEALTH_PATH=/health # optional, for HTTP
```

## Prebuilt Binaries

GitHub Releases provide raw executable binaries directly (no archive extraction needed):
- **FreeBSD / pfSense (`amd64`)**: `internal-service-health-check-api-freebsd-amd64`
- **Linux (`amd64` / `arm64`, static musl)**: `internal-service-health-check-api-linux-amd64`, `internal-service-health-check-api-linux-arm64`
- **Windows (`amd64`)**: `internal-service-health-check-api-windows-amd64.exe`

## Benchmark

Run the built-in zero-dependency benchmark:

```bash
cargo bench
```

### Real-World Summary

| What it does | Speed | Requests / sec |
| --- | --- | ---: |
| **Full HTTP health check** (TCP connect + parse + respond, cached) | **0.21 ms** | **~4,816 req/s** *(1 thread)* |
| **Request parsing + Bearer auth + Cloudflare IP check** | **0.00011 ms** | **~9,055,961 req/s** |
| **Cached service status lookup** | **0.00004 ms** | **~24,796,237 req/s** |
| **Per-IP rate limiter check** | **0.00004 ms** | **~22,628,325 req/s** |
| **Idle CPU / background wakeups** | **0%** | — |

<details>
<summary>Raw <code>cargo bench</code> output</summary>

| Benchmark | Latency | Throughput |
| --- | ---: | ---: |
| `http::parse_request + auth` | 110.4 ns/op | 9,055,961 ops/s |
| `registry::get + cached check` | 40.3 ns/op | 24,796,237 ops/s |
| `rate_limit::allow (disabled)` | 0.2 ns/op | 4,887,585,533 ops/s |
| `rate_limit::allow (active)` | 44.2 ns/op | 22,628,325 ops/s |
| `e2e::loopback_tcp_http_cached` | 207.7 µs/op | 4,816 ops/s |

</details>

- **Minimal hardware**: Runs comfortably on **1 CPU core** and **< 10 MB RAM** (built for low-power pfSense boxes on a small UPS).
- **Test environment**: Windows, 13th Gen Intel Core i9-13900HX (24 cores / 32 threads), 31.7 GB RAM, single-threaded benchmark (`cargo bench`).

## Docker (GHCR)

> **Note:** The legacy Docker Hub image (`ponlponl123/internal-service-health-check-api`) is **deprecated**. Use GitHub Container Registry (`ghcr.io`) instead.

```yaml
services:
  internal-service-health-check-api:
    image: ghcr.io/ponlponl123-labs/internal-service-health-check-api:latest
    ports:
      - 8080:8080
    read_only: true
    cap_drop:
      - ALL
    security_opt:
      - no-new-privileges:true
    environment:
      - ISHC_SINGLE_THREADED=true

      - WEB_HEALTH_HOST=example.com
      - WEB_HEALTH_PORT=80
      - WEB_HEALTH_TYPE=TCP

      - DNS_HEALTH_HOST=1.1.1.1
      - DNS_HEALTH_PORT=53
      - DNS_HEALTH_TYPE=TCP
    restart: always
```
