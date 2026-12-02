# internal-service-health-check-api

A tiny, zero-dependency Rust HTTP health-check proxy for monitoring **private internal services** (PostgreSQL, Redis, DNS, LAN hosts, internal APIs) from **external uptime monitors** (Uptime Kuma, Better Stack, Pingdom, Cloudflare) — **without exposing your database or internal network to the public internet**.

Built for **pfSense / FreeBSD**, **Kubernetes pods**, **Docker (`scratch`) containers**, low-power hardware on small UPS units, Linux, and Windows.

```text
External Monitor (Uptime Kuma / Pingdom / Cron)
        │  HTTPS  GET /postgres  (optional Bearer token)
        ▼
Cloudflare / HAProxy (pfSense)
        │  HTTP   127.0.0.1:8080
        ▼
internal-service-health-check-api  (~3.5 MB RAM, 0% idle CPU)
        ├── TCP   → 10.0.0.5:5432  (PostgreSQL)
        ├── REDIS → 10.0.0.6:6379  (PING → +PONG)
        ├── HTTP  → 10.0.0.7:8080/health
        ├── DNS   → 1.1.1.1:53
        └── ICMP  → 192.168.1.1
        │
        ▼
Returns only:  200 OK ("Service postgres is healthy")
           or  503 Service Unavailable ("Service postgres is not responding")
```

---

## Background: Why I Built This & Switched from Go

- **The Problem**: I needed external monitoring bots to check whether my internal databases and private LAN/cluster services were up — without opening database ports to the public internet, and while running on tight resources (Kubernetes pods, Docker containers, and a low-power pfSense box on a small UPS).
- **Why I Left Go**: This project originally started in Go ([internal-health-check-api](https://github.com/Ponlponl123-Labs/internal-health-check-api)) for Docker/Kubernetes, but after running for long periods without a reboot, it ran into recurring CPU spikes and unnecessary idle wakeups.
- **The Fix & Research**: Rebuilt from scratch in **zero-dependency Rust (`std`-only)** with no web framework and no garbage collector:
  - Stack-allocated HTTP parsing + adaptive HTTP/1.1 keep-alive (eliminates per-request heap allocs and TCP `TIME_WAIT` churn).
  - Fixed-size `12 KB` rate limiter + `64 KB` worker stacks + lazy `mtime` TOML live-reload (`0` background threads, `0%` idle CPU).
  - Result caching with stale-while-revalidate + TTL DNS cache so bursty external monitors don't hammer internal databases or drain UPS battery.

---

## Why Use This?

- **Zero DB exposure**: External monitors only hit a read-only HTTP status endpoint; internal ports stay strictly inside your LAN/VPN.
- **Ultra-lightweight**: **~3.5 MB RAM** on FreeBSD, **0% idle CPU** (no background polling threads), zero external crates, single static binary.
- **Built-in L7 Security**: Safe behind HAProxy/Cloudflare even without an external WAF — includes a fixed-memory per-IP rate limiter (`CF-Connecting-IP` / `X-Real-IP` / `X-Forwarded-For`), optional constant-time Bearer token auth, strict request limits, and security headers.
- **Live-reloaded config**: Edit `config.toml` and changes apply automatically on the next request (no restart needed).

---

## Quick Start

### Option 1: FreeBSD / pfSense (Recommended for low-power routers)

```sh
fetch https://github.com/Ponlponl123-Labs/internal-service-health-check-api/releases/latest/download/internal-service-health-check-api-freebsd-amd64
fetch https://github.com/Ponlponl123-Labs/internal-service-health-check-api/releases/latest/download/config.example.toml -o config.toml
chmod +x internal-service-health-check-api-freebsd-amd64
./internal-service-health-check-api-freebsd-amd64
```

Point your pfSense **HAProxy** backend to `127.0.0.1:8080` and set `trust_proxy = true` in `config.toml`.

### Option 2: Docker (GHCR)

> **Deprecated:** The legacy Docker Hub image (`ponlponl123/internal-service-health-check-api`) is deprecated. Use **GitHub Container Registry (`ghcr.io`)** instead.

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
      - ISHC_SINGLE_THREADED=false
      - ISHC_TRUST_PROXY=true
      # - ISHC_API_TOKEN=change-me

      - POSTGRES_HEALTH_HOST=10.0.0.5
      - POSTGRES_HEALTH_PORT=5432
      - POSTGRES_HEALTH_TYPE=TCP

      - DNS_HEALTH_HOST=1.1.1.1
      - DNS_HEALTH_PORT=53
      - DNS_HEALTH_TYPE=DNS
    restart: always
```

### Option 3: Linux / Windows Raw Binaries

Download directly from [GitHub Releases](https://github.com/Ponlponl123-Labs/internal-service-health-check-api/releases) (no extraction needed):
- **FreeBSD / pfSense (`amd64`)**: `internal-service-health-check-api-freebsd-amd64`
- **Linux (`amd64` / `arm64`, static musl)**: `internal-service-health-check-api-linux-amd64`, `internal-service-health-check-api-linux-arm64`
- **Windows (`amd64`)**: `internal-service-health-check-api-windows-amd64.exe`

---

## API Usage

| Endpoint | Healthy | Unhealthy / Error |
| --- | --- | --- |
| `GET /` | `200 OK` (`Hello World!`) | — |
| `GET /<service>` | `200 OK` (`Service <name> is healthy`) | `503 Service Unavailable` (`Service <name> is not responding`) |
| Unknown service | — | `404 Not Found` (`Service not found`) |
| Bad/missing token | — | `401 Unauthorized` |
| Rate limit hit | — | `429 Too Many Requests` (`Retry-After: 5`) |

```bash
# Without auth
curl -i http://127.0.0.1:8080/postgres

# With API token configured
curl -i -H "Authorization: Bearer your-secret-token" http://127.0.0.1:8080/postgres
```

---

## Supported Protocols

| Type | Default Port | How it checks health |
| --- | ---: | --- |
| `TCP` | *(required)* | Completes TCP handshake within `timeout_ms` |
| `UDP` | *(required)* | Sends UDP probe and waits for reply (IPv4 & IPv6) |
| `HTTP` | `80` | Sends `GET <path>` and checks for `2xx` or `3xx` status |
| `DNS` | `53` | Sends minimal UDP DNS query and validates response header |
| `REDIS` | `6379` | Sends RESP `PING` and verifies `+PONG` |
| `ICMP` / `PING` | *(none)* | Runs OS `ping` against resolved IP (no shell) |

---

## Configuration

### 1. `config.toml` (Live-Reloaded)

Copy [config.example.toml](config.example.toml) to `config.toml` (or set `ISHC_CONFIG_PATH`). Changes reload automatically on incoming requests without restarting:

```toml
[server]
host = "127.0.0.1"          # Bind localhost behind HAProxy on pfSense
port = 8080
threads = 2
single_threaded = false
max_queue = 64
# api_token = "long-random-secret"
trust_proxy = true          # Uses CF-Connecting-IP > X-Real-IP > X-Forwarded-For
rate_limit_per_min = 60     # 0 = disabled
rate_limit_burst = 15
reload_interval_ms = 5000   # 0 = disable live reload

[health]
timeout_ms = 2000           # Per-probe timeout
cache_ttl_ms = 2000         # Cache + stale-while-revalidate (0 = disabled)
dns_ttl_ms = 30000          # DNS cache TTL for hostname targets

[services.postgres]
host = "10.0.0.5"
port = 5432
type = "TCP"

[services.api]
host = "10.0.0.7"
port = 8080
type = "HTTP"
path = "/health"

[services.redis]
host = "10.0.0.6"
type = "REDIS"

[services.gateway]
host = "192.168.1.1"
type = "ICMP"
```

### 2. Environment Variables (`ISHC_*`)

Env vars override `config.toml` at startup (service env vars are static; `config.toml` live-reloads):

| Variable | Default | Description |
| --- | --- | --- |
| `ISHC_CONFIG_PATH` | `config.toml` | Path to TOML config file |
| `ISHC_HOST` / `ISHC_PORT` | `0.0.0.0` / `8080` | Listen address & port |
| `ISHC_THREADS` / `ISHC_SINGLE_THREADED` | CPU count / `false` | Worker threads or single-threaded mode |
| `ISHC_MAX_QUEUE` | `threads * 32` | Max queued connections before shedding load |
| `ISHC_API_TOKEN` | *(empty)* | Optional Bearer token for all endpoints |
| `ISHC_TRUST_PROXY` | `false` | Trust `CF-Connecting-IP` / `X-Real-IP` / `X-Forwarded-For` |
| `ISHC_RATE_LIMIT_PER_MIN` / `ISHC_RATE_LIMIT_BURST` | `60` / `15` | Per-IP rate limit (`0` disables) |
| `ISHC_CONFIG_RELOAD_INTERVAL_MS` | `5000` | Min interval between `config.toml` mtime checks |
| `ISHC_HEALTH_TIMEOUT_MS` | `2000` | Probe timeout (`100`–`10000` ms) |
| `ISHC_HEALTH_CACHE_TTL_MS` | `1000` | Result cache TTL (`0`–`60000` ms) |
| `ISHC_DNS_CACHE_TTL_MS` | `30000` | DNS cache TTL (`1000`–`3600000` ms) |
| `{NAME}_HEALTH_HOST` / `_PORT` / `_TYPE` / `_PATH` | — | Define services via env (e.g. `DB_HEALTH_HOST=10.0.0.5`) |

---

## Performance & Footprint

### Measured FreeBSD Runtime Footprint (`/usr/bin/time -l`)

| Metric | Idle | After 40,000 HTTP Requests |
| --- | --- | --- |
| **Memory (Max RSS)** | **3.5 MB** (`3,520 KB`) | **3.6 MB** (`3,612 KB`) |
| **User CPU Time** | **0.00 s** | **0.06 s** (~1.5 µs/req) |
| **Page Faults / Swaps** | **0 / 0** | **0 / 0** |

### Micro-Benchmark Summary (`cargo bench`)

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

- **Minimal hardware**: Runs comfortably on **1 CPU core** and **< 10 MB RAM** (ideal for low-power pfSense boxes on a small UPS).
- **Micro-benchmark environment**: Windows, 13th Gen Intel Core i9-13900HX (24 cores / 32 threads), 31.7 GB RAM, single-threaded (`cargo bench`).
- **Build from source**: `cargo build --release` (Rust 1.85+ / edition 2024, zero external dependencies).
