use crate::{
    health_check::{
        Protocol, RegistryConfig, ServiceEntry, ServiceRegistry, is_valid_host,
        is_valid_service_name,
    },
    rate_limit::DEFAULT_BUCKET_SIZE,
};
use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

const MAX_CONFIG_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug)]
pub struct ServerSettings {
    pub host: String,
    pub port: u16,
    pub threads: usize,
    pub single_threaded: bool,
    pub max_queue: usize,
    pub api_token: Option<Box<[u8]>>,
    pub trust_proxy: bool,
    pub rate_limit_per_min: u32,
    pub rate_limit_burst: u32,
    pub massive_rate_limit_bucket: bool,
    pub rate_limit_bucket_size: usize,
    pub metrics_enabled: bool,
    pub metrics_path: String,
    pub reload_interval: Duration,
    pub registry_config: RegistryConfig,
}

impl Default for ServerSettings {
    fn default() -> Self {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        Self {
            host: "0.0.0.0".to_string(),
            port: 8080,
            threads,
            single_threaded: false,
            max_queue: threads * 32,
            api_token: None,
            trust_proxy: false,
            rate_limit_per_min: 60,
            rate_limit_burst: 15,
            massive_rate_limit_bucket: false,
            rate_limit_bucket_size: DEFAULT_BUCKET_SIZE,
            metrics_enabled: false,
            metrics_path: "metrics".to_string(),
            reload_interval: Duration::from_millis(5000),
            registry_config: RegistryConfig::default(),
        }
    }
}

pub struct RuntimeConfig {
    pub settings: ServerSettings,
    pub registry: ServiceRegistry,
}

struct ReloadMeta {
    last_modified: Option<SystemTime>,
}

pub struct ConfigManager {
    config_path: Option<PathBuf>,
    env_vars: Vec<(String, String)>,
    state: RwLock<Arc<RuntimeConfig>>,
    started_at: Instant,
    next_check_ms: AtomicU64,
    meta: Mutex<ReloadMeta>,
}

impl ConfigManager {
    pub fn load() -> Self {
        let config_path = env::var("ISHC_CONFIG_PATH")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let p = PathBuf::from("config.toml");
                p.exists().then_some(p)
            });

        let env_vars: Vec<(String, String)> = env::vars()
            .filter(|(k, _)| {
                k.starts_with("ISHC_")
                    || k.ends_with("_HEALTH_HOST")
                    || k.ends_with("_HEALTH_PORT")
                    || k.ends_with("_HEALTH_TYPE")
                    || k.ends_with("_HEALTH_PATH")
                    || k.ends_with("_HEALTH_PASSTHROUGH_STATUS")
            })
            .collect();
        let (runtime, last_modified) = Self::build_runtime(config_path.as_deref(), &env_vars)
            .unwrap_or_else(|e| {
                eprintln!("Config load warning ({e}); falling back to env/defaults");
                let (settings, entries) = parse_env_only(&env_vars);
                (
                    RuntimeConfig {
                        registry: ServiceRegistry::from_entries(entries, settings.registry_config),
                        settings,
                    },
                    None,
                )
            });

        let initial_interval = runtime.settings.reload_interval.as_millis() as u64;

        Self {
            config_path,
            env_vars,
            state: RwLock::new(Arc::new(runtime)),
            started_at: Instant::now(),
            next_check_ms: AtomicU64::new(initial_interval),
            meta: Mutex::new(ReloadMeta { last_modified }),
        }
    }

    #[inline]
    pub fn current(&self) -> Arc<RuntimeConfig> {
        if let Some(path) = &self.config_path {
            let next = self.next_check_ms.load(Ordering::Relaxed);
            if next != 0 {
                let now_ms = self.started_at.elapsed().as_millis() as u64;
                if now_ms >= next {
                    self.maybe_reload(path, now_ms);
                }
            }
        }
        Arc::clone(&self.state.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn maybe_reload(&self, path: &Path, now_ms: u64) {
        let Ok(mut meta) = self.meta.try_lock() else {
            return;
        };
        let interval_ms = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .settings
            .reload_interval
            .as_millis() as u64;
        if interval_ms == 0 {
            self.next_check_ms.store(0, Ordering::Relaxed);
            return;
        }
        self.next_check_ms
            .store(now_ms.saturating_add(interval_ms), Ordering::Relaxed);

        let Ok(fs_meta) = fs::metadata(path) else {
            return;
        };
        let modified = fs_meta.modified().ok();
        if modified == meta.last_modified {
            return;
        }

        match Self::build_runtime(Some(path), &self.env_vars) {
            Ok((new_runtime, new_mtime)) => {
                let new_interval = new_runtime.settings.reload_interval.as_millis() as u64;
                meta.last_modified = new_mtime;
                self.next_check_ms.store(
                    if new_interval == 0 {
                        0
                    } else {
                        now_ms.saturating_add(new_interval)
                    },
                    Ordering::Relaxed,
                );
                let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
                *guard = Arc::new(new_runtime);
                eprintln!(
                    "Reloaded config from {} ({} services)",
                    path.display(),
                    guard.registry.len()
                );
            }
            Err(e) => {
                meta.last_modified = modified;
                eprintln!("Config reload failed ({e}); keeping previous config");
            }
        }
    }

    fn build_runtime(
        path: Option<&Path>,
        env_vars: &[(String, String)],
    ) -> Result<(RuntimeConfig, Option<SystemTime>), String> {
        let (mut settings, mut svc_map) = parse_env_raw(env_vars);
        let mut mtime = None;

        if let Some(p) = path
            && p.exists()
        {
            let fs_meta = fs::metadata(p).map_err(|e| e.to_string())?;
            if fs_meta.len() > MAX_CONFIG_BYTES {
                return Err(format!("config exceeds {} bytes", MAX_CONFIG_BYTES));
            }
            mtime = fs_meta.modified().ok();
            let content = fs::read_to_string(p).map_err(|e| e.to_string())?;
            apply_toml(&content, &mut settings, &mut svc_map)?;
        }

        // Re-apply explicit env overrides for server/health settings if set
        apply_env_overrides(env_vars, &mut settings);

        let entries = build_entries(svc_map);
        let registry = ServiceRegistry::from_entries(entries, settings.registry_config);
        Ok((RuntimeConfig { settings, registry }, mtime))
    }
}

#[derive(Default)]
pub struct RawService {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub protocol: Option<Protocol>,
    pub path: Option<String>,
    pub passthrough_status: bool,
}

fn parse_env_only(env_vars: &[(String, String)]) -> (ServerSettings, Vec<ServiceEntry>) {
    let (settings, svc_map) = parse_env_raw(env_vars);
    (settings, build_entries(svc_map))
}

fn parse_env_raw(env_vars: &[(String, String)]) -> (ServerSettings, HashMap<String, RawService>) {
    let mut settings = ServerSettings::default();
    let mut map: HashMap<String, RawService> = HashMap::new();

    for (k, v) in env_vars {
        if let Some(prefix) = k.strip_suffix("_HEALTH_HOST") {
            if is_valid_service_name(prefix) && is_valid_host(v) {
                map.entry(prefix.to_ascii_uppercase()).or_default().host = Some(v.clone());
            }
        } else if let Some(prefix) = k.strip_suffix("_HEALTH_PORT") {
            if is_valid_service_name(prefix)
                && let Ok(port) = v.parse::<u16>()
                && port > 0
            {
                map.entry(prefix.to_ascii_uppercase()).or_default().port = Some(port);
            }
        } else if let Some(prefix) = k.strip_suffix("_HEALTH_TYPE")
            && is_valid_service_name(prefix)
        {
            if let Some(p) = Protocol::parse(v) {
                map.entry(prefix.to_ascii_uppercase()).or_default().protocol = Some(p);
            }
        } else if let Some(prefix) = k.strip_suffix("_HEALTH_PATH")
            && is_valid_service_name(prefix)
            && !v.is_empty()
        {
            map.entry(prefix.to_ascii_uppercase()).or_default().path = Some(v.clone());
        } else if let Some(prefix) = k.strip_suffix("_HEALTH_PASSTHROUGH_STATUS")
            && is_valid_service_name(prefix)
        {
            map.entry(prefix.to_ascii_uppercase())
                .or_default()
                .passthrough_status = v.eq_ignore_ascii_case("true") || v == "1";
        }
    }

    apply_env_overrides(env_vars, &mut settings);
    (settings, map)
}

fn apply_env_overrides(env_vars: &[(String, String)], s: &mut ServerSettings) {
    for (k, v) in env_vars {
        match k.as_str() {
            "ISHC_HOST" if !v.is_empty() => s.host = v.clone(),
            "ISHC_PORT" => {
                if let Ok(p) = v.parse::<u16>()
                    && p > 0
                {
                    s.port = p;
                }
            }
            "ISHC_THREADS" => {
                if let Ok(t) = v.parse::<usize>()
                    && t > 0
                {
                    s.threads = t;
                }
            }
            "ISHC_SINGLE_THREADED" => {
                s.single_threaded = v.eq_ignore_ascii_case("true") || v == "1";
            }
            "ISHC_MAX_QUEUE" => {
                if let Ok(q) = v.parse::<usize>()
                    && q > 0
                {
                    s.max_queue = q;
                }
            }
            "ISHC_API_TOKEN" if !v.is_empty() => {
                s.api_token = Some(v.as_bytes().to_vec().into_boxed_slice());
            }
            "ISHC_TRUST_PROXY" => {
                s.trust_proxy = v.eq_ignore_ascii_case("true") || v == "1";
            }
            "ISHC_RATE_LIMIT_PER_MIN" => {
                if let Ok(r) = v.parse::<u32>() {
                    s.rate_limit_per_min = r;
                }
            }
            "ISHC_RATE_LIMIT_BURST" => {
                if let Ok(b) = v.parse::<u32>() {
                    s.rate_limit_burst = b;
                }
            }
            "ISHC_MASSIVE_RATE_LIMIT_BUCKET" => {
                s.massive_rate_limit_bucket = v.eq_ignore_ascii_case("true") || v == "1";
            }
            "ISHC_RATE_LIMIT_BUCKET_SIZE" => {
                if let Ok(sz) = v.parse::<usize>()
                    && sz > 0
                {
                    s.rate_limit_bucket_size = sz;
                }
            }
            "ISHC_METRICS_ENABLED" => {
                s.metrics_enabled = v.eq_ignore_ascii_case("true") || v == "1";
            }
            "ISHC_METRICS_PATH" => {
                let clean = v.trim().trim_start_matches('/');
                if is_valid_service_name(clean) {
                    s.metrics_path = clean.to_string();
                }
            }
            "ISHC_CONFIG_RELOAD_INTERVAL_MS" => {
                if let Ok(ms) = v.parse::<u64>() {
                    s.reload_interval = Duration::from_millis(ms);
                }
            }
            "ISHC_HEALTH_TIMEOUT_MS" => {
                if let Ok(ms) = v.parse::<u64>() {
                    s.registry_config.timeout = Duration::from_millis(ms.clamp(100, 10_000));
                }
            }
            "ISHC_HEALTH_CACHE_TTL_MS" => {
                if let Ok(ms) = v.parse::<u64>() {
                    s.registry_config.cache_ttl = Duration::from_millis(ms.min(60_000));
                }
            }
            "ISHC_DNS_CACHE_TTL_MS" => {
                if let Ok(ms) = v.parse::<u64>() {
                    s.registry_config.dns_ttl = Duration::from_millis(ms.clamp(1000, 3_600_000));
                }
            }
            _ => {}
        }
    }
}

fn build_entries(map: HashMap<String, RawService>) -> Vec<ServiceEntry> {
    map.into_iter()
        .filter_map(|(name, raw)| {
            let host = raw.host?;
            let protocol = raw.protocol?;
            let port = raw.port.or_else(|| protocol.default_port())?;
            Some(ServiceEntry::with_options(
                name,
                host,
                port,
                protocol,
                raw.path,
                raw.passthrough_status,
            ))
        })
        .collect()
}

pub fn apply_toml(
    input: &str,
    settings: &mut ServerSettings,
    services: &mut HashMap<String, RawService>,
) -> Result<(), String> {
    enum Section {
        None,
        Server,
        Health,
        Service(String),
    }

    let mut section = Section::None;

    for (line_no, raw_line) in input.lines().enumerate() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec = line[1..line.len() - 1].trim();
            section = if sec == "server" {
                Section::Server
            } else if sec == "health" {
                Section::Health
            } else if let Some(svc) = sec.strip_prefix("services.") {
                if !is_valid_service_name(svc) {
                    return Err(format!("line {}: invalid service name '{svc}'", line_no + 1));
                }
                Section::Service(svc.to_ascii_uppercase())
            } else {
                return Err(format!("line {}: unknown section '[{sec}]'", line_no + 1));
            };
            continue;
        }

        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("line {}: expected key = value", line_no + 1));
        };
        let key = k.trim();
        let val = v.trim();

        match &section {
            Section::Server => match key {
                "host" => settings.host = parse_toml_str(val, line_no)?,
                "port" => settings.port = parse_toml_int(val, line_no)? as u16,
                "threads" => {
                    let t = parse_toml_int(val, line_no)? as usize;
                    if t > 0 {
                        settings.threads = t;
                    }
                }
                "single_threaded" => settings.single_threaded = parse_toml_bool(val, line_no)?,
                "max_queue" => {
                    let q = parse_toml_int(val, line_no)? as usize;
                    if q > 0 {
                        settings.max_queue = q;
                    }
                }
                "api_token" => {
                    let tok = parse_toml_str(val, line_no)?;
                    settings.api_token = (!tok.is_empty()).then(|| tok.into_bytes().into_boxed_slice());
                }
                "trust_proxy" => settings.trust_proxy = parse_toml_bool(val, line_no)?,
                "rate_limit_per_min" => settings.rate_limit_per_min = parse_toml_int(val, line_no)? as u32,
                "rate_limit_burst" => settings.rate_limit_burst = parse_toml_int(val, line_no)? as u32,
                "massive_rate_limit_bucket" => {
                    settings.massive_rate_limit_bucket = parse_toml_bool(val, line_no)?;
                }
                "rate_limit_bucket_size" => {
                    let sz = parse_toml_int(val, line_no)? as usize;
                    if sz > 0 {
                        settings.rate_limit_bucket_size = sz;
                    }
                }
                "metrics_enabled" => settings.metrics_enabled = parse_toml_bool(val, line_no)?,
                "metrics_path" => {
                    let p = parse_toml_str(val, line_no)?;
                    let clean = p.trim().trim_start_matches('/');
                    if !is_valid_service_name(clean) {
                        return Err(format!("line {}: invalid metrics_path '{p}'", line_no + 1));
                    }
                    settings.metrics_path = clean.to_string();
                }
                "reload_interval_ms" => {
                    settings.reload_interval = Duration::from_millis(parse_toml_int(val, line_no)?);
                }
                _ => {}
            },
            Section::Health => match key {
                "timeout_ms" => {
                    let ms = parse_toml_int(val, line_no)?.clamp(100, 10_000);
                    settings.registry_config.timeout = Duration::from_millis(ms);
                }
                "cache_ttl_ms" => {
                    let ms = parse_toml_int(val, line_no)?.min(60_000);
                    settings.registry_config.cache_ttl = Duration::from_millis(ms);
                }
                "dns_ttl_ms" => {
                    let ms = parse_toml_int(val, line_no)?.clamp(1000, 3_600_000);
                    settings.registry_config.dns_ttl = Duration::from_millis(ms);
                }
                _ => {}
            },
            Section::Service(name) => {
                let entry = services.entry(name.clone()).or_default();
                match key {
                    "host" => {
                        let h = parse_toml_str(val, line_no)?;
                        if !is_valid_host(&h) {
                            return Err(format!("line {}: invalid host", line_no + 1));
                        }
                        entry.host = Some(h);
                    }
                    "port" => {
                        let p = parse_toml_int(val, line_no)?;
                        if !(1..=65535).contains(&p) {
                            return Err(format!("line {}: invalid port", line_no + 1));
                        }
                        entry.port = Some(p as u16);
                    }
                    "type" => {
                        let t = parse_toml_str(val, line_no)?;
                        entry.protocol = Some(
                            Protocol::parse(&t)
                                .ok_or_else(|| format!("line {}: invalid type '{t}'", line_no + 1))?,
                        );
                    }
                    "path" => {
                        let p = parse_toml_str(val, line_no)?;
                        entry.path = Some(p);
                    }
                    "passthrough_status" => {
                        entry.passthrough_status = parse_toml_bool(val, line_no)?;
                    }
                    _ => {}
                }
            }
            Section::None => {
                return Err(format!("line {}: key outside section", line_no + 1));
            }
        }
    }

    Ok(())
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, b) in line.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_quotes => escaped = true,
            b'"' => in_quotes = !in_quotes,
            b'#' if !in_quotes => return &line[..i],
            _ => {}
        }
    }
    line
}

fn parse_toml_str(val: &str, line_no: usize) -> Result<String, String> {
    if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
        return Ok(val[1..val.len() - 1].to_string());
    }
    if !(val.len() >= 2 && val.starts_with('"') && val.ends_with('"')) {
        return Err(format!("line {}: expected quoted string", line_no + 1));
    }

    let inner = &val[1..val.len() - 1];
    if !inner.contains('\\') {
        return Ok(inner.to_string());
    }

    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(other) => {
                return Err(format!("line {}: unsupported escape '\\{other}'", line_no + 1));
            }
            None => {
                return Err(format!("line {}: trailing backslash in string", line_no + 1));
            }
        }
    }
    Ok(out)
}

fn parse_toml_int(val: &str, line_no: usize) -> Result<u64, String> {
    val.replace('_', "")
        .parse::<u64>()
        .map_err(|_| format!("line {}: expected integer", line_no + 1))
}

fn parse_toml_bool(val: &str, line_no: usize) -> Result<bool, String> {
    match val {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("line {}: expected bool", line_no + 1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_toml_config() {
        let toml = r#"
# pfSense config
[server]
host = "127.0.0.1"
port = 9090
trust_proxy = true
rate_limit_per_min = 120

[health]
timeout_ms = 1500
cache_ttl_ms = 2000

[services.postgres]
host = "10.0.0.5"
port = 5432
type = "TCP"
"#;
        let mut settings = ServerSettings::default();
        let mut services = HashMap::new();
        apply_toml(toml, &mut settings, &mut services).unwrap();

        assert_eq!(settings.host, "127.0.0.1");
        assert_eq!(settings.port, 9090);
        assert!(settings.trust_proxy);
        assert_eq!(settings.rate_limit_per_min, 120);
        assert_eq!(settings.registry_config.timeout, Duration::from_millis(1500));
        assert!(services.contains_key("POSTGRES"));
    }

    #[test]
    fn unescapes_double_quoted_toml_strings() {
        let toml = r#"
[server]
api_token = "tok\"en\\1"
host = 'C:\literal'
"#;
        let mut settings = ServerSettings::default();
        let mut services = HashMap::new();
        apply_toml(toml, &mut settings, &mut services).unwrap();
        assert_eq!(settings.api_token.as_deref(), Some(b"tok\"en\\1".as_slice()));
        assert_eq!(settings.host, r"C:\literal");
    }
}
