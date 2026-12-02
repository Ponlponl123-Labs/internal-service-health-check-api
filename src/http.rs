use crate::{
    config::{ConfigManager, RuntimeConfig},
    health_check::is_valid_service_name,
    rate_limit::RateLimiter,
};
use std::{
    io::{Cursor, ErrorKind, Read, Write},
    net::{IpAddr, TcpStream},
    time::Duration,
};

const MAX_REQ_BYTES: usize = 2048;
const MAX_KEEPALIVE_REQS: usize = 256;
const IO_TIMEOUT: Duration = Duration::from_millis(1500);
const KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_millis(150);

const RESP_HELLO_CLOSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nHello World!";
const RESP_HELLO_KA: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\nHello World!";
const RESP_BAD_REQUEST: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 15\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nInvalid request";
const RESP_UNAUTHORIZED: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nUnauthorized";
const RESP_NOT_FOUND_CLOSE: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Length: 17\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nService not found";
const RESP_NOT_FOUND_KA: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Length: 17\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\nService not found";
const RESP_METHOD_NOT_ALLOWED: &[u8] = b"HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\nContent-Length: 18\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nMethod not allowed";
const RESP_TIMEOUT: &[u8] = b"HTTP/1.1 408 Request Timeout\r\nContent-Length: 15\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nRequest timeout";
const RESP_TOO_MANY: &[u8] = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 5\r\nContent-Length: 17\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nToo many requests";
const RESP_TOO_LARGE: &[u8] = b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 17\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nHeaders too large";

#[inline]
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[inline]
fn find_header_end(buf: &[u8]) -> Option<usize> {
    if buf.len() >= 4 {
        for i in 0..=buf.len() - 4 {
            if &buf[i..i + 4] == b"\r\n\r\n" {
                return Some(i + 4);
            }
        }
    }
    if buf.len() >= 2 {
        for i in 0..=buf.len() - 2 {
            if &buf[i..i + 2] == b"\n\n" {
                return Some(i + 2);
            }
        }
    }
    None
}

#[inline]
fn trim_ascii_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b == b' ' || b == b'\t' {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b == b' ' || b == b'\t' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

#[derive(Debug)]
pub enum ParseResult<'a> {
    Hello,
    Check(&'a str),
    BadRequest,
    Unauthorized,
    MethodNotAllowed,
}

pub fn extract_client_ip(headers: &[u8], peer_ip: Option<IpAddr>, trust_proxy: bool) -> Option<IpAddr> {
    if !trust_proxy {
        return peer_ip;
    }

    let mut x_real: Option<IpAddr> = None;
    let mut x_fwd: Option<IpAddr> = None;

    for line in headers.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let name = &line[..colon];
        let val = trim_ascii_ws(&line[colon + 1..]);

        if name.eq_ignore_ascii_case(b"cf-connecting-ip") {
            if let Ok(s) = std::str::from_utf8(val)
                && let Ok(ip) = s.parse::<IpAddr>()
            {
                return Some(ip);
            }
        } else if name.eq_ignore_ascii_case(b"x-real-ip") && x_real.is_none() {
            if let Ok(s) = std::str::from_utf8(val)
                && let Ok(ip) = s.parse::<IpAddr>()
            {
                x_real = Some(ip);
            }
        } else if name.eq_ignore_ascii_case(b"x-forwarded-for") && x_fwd.is_none() {
            let first = val.split(|&b| b == b',').next().unwrap_or(val);
            if let Ok(s) = std::str::from_utf8(trim_ascii_ws(first))
                && let Ok(ip) = s.parse::<IpAddr>()
            {
                x_fwd = Some(ip);
            }
        }
    }

    x_real.or(x_fwd).or(peer_ip)
}

fn wants_keep_alive(headers: &[u8], default_ka: bool) -> bool {
    for line in headers.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }
        if let Some(colon) = line.iter().position(|&b| b == b':')
            && line[..colon].eq_ignore_ascii_case(b"connection")
        {
            let val = trim_ascii_ws(&line[colon + 1..]);
            if val.eq_ignore_ascii_case(b"close") {
                return false;
            }
            if val.eq_ignore_ascii_case(b"keep-alive") {
                return true;
            }
        }
    }
    default_ka
}

fn has_valid_bearer(headers: &[u8], expected_token: &[u8]) -> bool {
    for line in headers.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            let name = &line[..colon];
            if name.eq_ignore_ascii_case(b"authorization") {
                let val = trim_ascii_ws(&line[colon + 1..]);
                if let Some(token) = val.strip_prefix(b"Bearer ") {
                    return constant_time_eq(trim_ascii_ws(token), expected_token);
                }
            }
        }
    }
    false
}

pub fn parse_request<'a>(raw: &'a [u8], api_token: Option<&[u8]>) -> (ParseResult<'a>, &'a [u8]) {
    let (res, headers, _) = parse_request_ex(raw, api_token);
    (res, headers)
}

fn parse_request_ex<'a>(raw: &'a [u8], api_token: Option<&[u8]>) -> (ParseResult<'a>, &'a [u8], bool) {
    let Some(line_end) = raw.iter().position(|&b| b == b'\n') else {
        return (ParseResult::BadRequest, &[], false);
    };
    let mut first_line = &raw[..line_end];
    if first_line.ends_with(b"\r") {
        first_line = &first_line[..first_line.len() - 1];
    }
    let headers = &raw[line_end + 1..];

    let mut parts = first_line.split(|&b| b == b' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return (ParseResult::BadRequest, headers, false);
    };

    let default_ka = if version == b"HTTP/1.1" || version == b"HTTP/2.0" {
        true
    } else if version == b"HTTP/1.0" {
        false
    } else {
        return (ParseResult::BadRequest, headers, false);
    };

    if method != b"GET" {
        return (ParseResult::MethodNotAllowed, headers, false);
    }

    if let Some(expected_token) = api_token
        && !has_valid_bearer(headers, expected_token)
    {
        return (ParseResult::Unauthorized, headers, false);
    }

    let Some(path_bytes) = target.strip_prefix(b"/") else {
        return (ParseResult::BadRequest, headers, false);
    };
    let Ok(path) = std::str::from_utf8(path_bytes) else {
        return (ParseResult::BadRequest, headers, false);
    };

    let keep_alive = wants_keep_alive(headers, default_ka);
    if path.is_empty() {
        return (ParseResult::Hello, headers, keep_alive);
    }
    if !is_valid_service_name(path) {
        return (ParseResult::BadRequest, headers, false);
    }
    (ParseResult::Check(path), headers, keep_alive)
}

#[inline]
fn write_response(stream: &mut TcpStream, bytes: &[u8]) -> bool {
    stream.write_all(bytes).is_ok()
}

fn write_service_response(stream: &mut TcpStream, healthy: bool, service_name: &str, keep_alive: bool) -> bool {
    let mut stack_buf = [0u8; 640];
    let (status, suffix, body_len) = if healthy {
        ("200 OK", "is healthy", 19 + service_name.len())
    } else {
        ("503 Service Unavailable", "is not responding", 26 + service_name.len())
    };
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut cursor = Cursor::new(&mut stack_buf[..]);
    let res = write!(
        cursor,
        "HTTP/1.1 {status}\r\nContent-Length: {body_len}\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: {conn}\r\n\r\nService {service_name} {suffix}"
    );
    if res.is_ok() {
        let len = cursor.position() as usize;
        write_response(stream, &stack_buf[..len])
    } else {
        false
    }
}

pub fn handle_connection(mut stream: TcpStream, cfg: &RuntimeConfig, limiter: &RateLimiter) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let peer_ip = if cfg.settings.rate_limit_per_min > 0 {
        stream.peer_addr().ok().map(|a| a.ip())
    } else {
        None
    };

    let mut buf = [0u8; MAX_REQ_BYTES];
    let mut filled = 0usize;
    let _ = handle_one_request(&mut stream, &mut buf, &mut filled, peer_ip, cfg, limiter, false, true);
}

pub fn handle_connection_keepalive<F>(
    mut stream: TcpStream,
    config_mgr: &ConfigManager,
    limiter: &RateLimiter,
    allow_keepalive: F,
) where
    F: Fn() -> bool,
{
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_nodelay(true);

    let mut cfg = config_mgr.current();
    let mut peer_ip = if cfg.settings.rate_limit_per_min > 0 {
        stream.peer_addr().ok().map(|a| a.ip())
    } else {
        None
    };

    let mut buf = [0u8; MAX_REQ_BYTES];
    let mut filled = 0usize;
    let mut ka_timeout_set = false;

    for req_idx in 0..MAX_KEEPALIVE_REQS {
        if req_idx > 0 {
            if !ka_timeout_set {
                let _ = stream.set_read_timeout(Some(KEEPALIVE_IDLE_TIMEOUT));
                ka_timeout_set = true;
            }
            cfg = config_mgr.current();
            if peer_ip.is_none() && cfg.settings.rate_limit_per_min > 0 {
                peer_ip = stream.peer_addr().ok().map(|a| a.ip());
            }
        }

        let can_ka = (req_idx + 1 < MAX_KEEPALIVE_REQS) && allow_keepalive();
        if !handle_one_request(
            &mut stream,
            &mut buf,
            &mut filled,
            peer_ip,
            &cfg,
            limiter,
            can_ka,
            req_idx == 0,
        ) {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_one_request(
    stream: &mut TcpStream,
    buf: &mut [u8; MAX_REQ_BYTES],
    filled: &mut usize,
    peer_ip: Option<IpAddr>,
    cfg: &RuntimeConfig,
    limiter: &RateLimiter,
    allow_ka: bool,
    is_first: bool,
) -> bool {
    let req_end = loop {
        if let Some(end) = find_header_end(&buf[..*filled]) {
            break end;
        }
        if *filled == buf.len() {
            write_response(stream, RESP_TOO_LARGE);
            return false;
        }
        match stream.read(&mut buf[*filled..]) {
            Ok(0) => {
                if *filled > 0 {
                    write_response(stream, RESP_BAD_REQUEST);
                }
                return false;
            }
            Ok(n) => {
                *filled += n;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                if is_first && *filled > 0 {
                    write_response(stream, RESP_TIMEOUT);
                }
                return false;
            }
            Err(_) => return false,
        }
    };

    let (parsed, headers, req_wants_ka) =
        parse_request_ex(&buf[..req_end], cfg.settings.api_token.as_deref());
    let keep_alive = allow_ka && req_wants_ka;

    if cfg.settings.rate_limit_per_min > 0
        && let Some(ip) = extract_client_ip(headers, peer_ip, cfg.settings.trust_proxy)
        && !limiter.allow(ip, cfg.settings.rate_limit_per_min, cfg.settings.rate_limit_burst)
    {
        write_response(stream, RESP_TOO_MANY);
        return false;
    }

    let ok = match parsed {
        ParseResult::Hello => write_response(
            stream,
            if keep_alive { RESP_HELLO_KA } else { RESP_HELLO_CLOSE },
        ),
        ParseResult::BadRequest => {
            write_response(stream, RESP_BAD_REQUEST);
            return false;
        }
        ParseResult::Unauthorized => {
            write_response(stream, RESP_UNAUTHORIZED);
            return false;
        }
        ParseResult::MethodNotAllowed => {
            write_response(stream, RESP_METHOD_NOT_ALLOWED);
            return false;
        }
        ParseResult::Check(service_name) => match cfg.registry.get(service_name) {
            Some(entry) => {
                let healthy = cfg.registry.check(entry);
                write_service_response(stream, healthy, service_name, keep_alive)
            }
            None => write_response(
                stream,
                if keep_alive {
                    RESP_NOT_FOUND_KA
                } else {
                    RESP_NOT_FOUND_CLOSE
                },
            ),
        },
    };

    if !ok || !keep_alive {
        return false;
    }

    // Preserve any pipelined bytes for next iteration
    let rem = *filled - req_end;
    if rem > 0 {
        buf.copy_within(req_end..*filled, 0);
    }
    *filled = rem;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn parses_valid_and_invalid_requests() {
        let (r, _) = parse_request(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n", None);
        assert!(matches!(r, ParseResult::Hello));

        let (r, _) = parse_request(b"GET /web HTTP/1.1\r\n\r\n", None);
        assert!(matches!(r, ParseResult::Check("web")));

        let (r, _) = parse_request(b"POST /web HTTP/1.1\r\n\r\n", None);
        assert!(matches!(r, ParseResult::MethodNotAllowed));

        let (r, _) = parse_request(b"GET /../etc HTTP/1.1\r\n\r\n", None);
        assert!(matches!(r, ParseResult::BadRequest));
    }

    #[test]
    fn enforces_bearer_token_when_configured() {
        let token = Some(b"secret123".as_slice());
        assert!(matches!(
            parse_request(b"GET /web HTTP/1.1\r\n\r\n", token).0,
            ParseResult::Unauthorized
        ));
        assert!(matches!(
            parse_request(
                b"GET /web HTTP/1.1\r\nAuthorization: Bearer wrong\r\n\r\n",
                token
            ).0,
            ParseResult::Unauthorized
        ));
        assert!(matches!(
            parse_request(
                b"GET /web HTTP/1.1\r\nAuthorization: Bearer secret123\r\n\r\n",
                token
            ).0,
            ParseResult::Check("web")
        ));
    }

    #[test]
    fn extracts_proxy_ip_only_when_trusted() {
        let peer = Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
        let headers = b"X-Forwarded-For: 203.0.113.5, 10.0.0.1\r\nCF-Connecting-IP: 198.51.100.7\r\n\r\n";
        assert_eq!(extract_client_ip(headers, peer, false), peer);
        assert_eq!(
            extract_client_ip(headers, peer, true),
            Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)))
        );
    }
}
