use crate::{
    config::RuntimeConfig,
    health_check::is_valid_service_name,
    rate_limit::RateLimiter,
};
use std::{
    io::{Cursor, ErrorKind, Read, Write},
    net::{IpAddr, TcpStream},
    time::Duration,
};

const MAX_REQ_BYTES: usize = 2048;
const IO_TIMEOUT: Duration = Duration::from_millis(1500);

const RESP_HELLO: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nHello World!";
const RESP_BAD_REQUEST: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 15\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nInvalid request";
const RESP_UNAUTHORIZED: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nUnauthorized";
const RESP_NOT_FOUND: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Length: 17\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nService not found";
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
    let Some(line_end) = raw.iter().position(|&b| b == b'\n') else {
        return (ParseResult::BadRequest, &[]);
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
        return (ParseResult::BadRequest, headers);
    };

    if version != b"HTTP/1.1" && version != b"HTTP/1.0" && version != b"HTTP/2.0" {
        return (ParseResult::BadRequest, headers);
    }
    if method != b"GET" {
        return (ParseResult::MethodNotAllowed, headers);
    }

    if let Some(expected_token) = api_token
        && !has_valid_bearer(headers, expected_token)
    {
        return (ParseResult::Unauthorized, headers);
    }

    let Some(path_bytes) = target.strip_prefix(b"/") else {
        return (ParseResult::BadRequest, headers);
    };
    let Ok(path) = std::str::from_utf8(path_bytes) else {
        return (ParseResult::BadRequest, headers);
    };
    if path.is_empty() {
        return (ParseResult::Hello, headers);
    }
    if !is_valid_service_name(path) {
        return (ParseResult::BadRequest, headers);
    }
    (ParseResult::Check(path), headers)
}

#[inline]
fn write_response(stream: &mut TcpStream, bytes: &[u8]) {
    let _ = stream.write_all(bytes);
}

fn write_service_response(stream: &mut TcpStream, healthy: bool, service_name: &str) {
    let mut stack_buf = [0u8; 640];
    let (status, suffix, body_len) = if healthy {
        ("200 OK", "is healthy", 19 + service_name.len())
    } else {
        ("503 Service Unavailable", "is not responding", 26 + service_name.len())
    };
    let mut cursor = Cursor::new(&mut stack_buf[..]);
    let res = write!(
        cursor,
        "HTTP/1.1 {status}\r\nContent-Length: {body_len}\r\nContent-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nService {service_name} {suffix}"
    );
    if res.is_ok() {
        let len = cursor.position() as usize;
        write_response(stream, &stack_buf[..len]);
    }
}

pub fn handle_connection(mut stream: TcpStream, cfg: &RuntimeConfig, limiter: &RateLimiter) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let peer_ip = stream.peer_addr().ok().map(|a| a.ip());

    let mut buf = [0u8; MAX_REQ_BYTES];
    let mut filled = 0usize;

    let req_end = loop {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return;
                }
                if let Some(end) = find_header_end(&buf[..filled]) {
                    break end;
                }
                write_response(&mut stream, RESP_BAD_REQUEST);
                return;
            }
            Ok(n) => {
                filled += n;
                if let Some(end) = find_header_end(&buf[..filled]) {
                    break end;
                }
                if filled == buf.len() {
                    write_response(&mut stream, RESP_TOO_LARGE);
                    return;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                write_response(&mut stream, RESP_TIMEOUT);
                return;
            }
            Err(_) => return,
        }
    };

    let (parsed, headers) = parse_request(&buf[..req_end], cfg.settings.api_token.as_deref());

    if let Some(ip) = extract_client_ip(headers, peer_ip, cfg.settings.trust_proxy)
        && !limiter.allow(ip, cfg.settings.rate_limit_per_min, cfg.settings.rate_limit_burst)
    {
        write_response(&mut stream, RESP_TOO_MANY);
        return;
    }

    match parsed {
        ParseResult::Hello => write_response(&mut stream, RESP_HELLO),
        ParseResult::BadRequest => write_response(&mut stream, RESP_BAD_REQUEST),
        ParseResult::Unauthorized => write_response(&mut stream, RESP_UNAUTHORIZED),
        ParseResult::MethodNotAllowed => write_response(&mut stream, RESP_METHOD_NOT_ALLOWED),
        ParseResult::Check(service_name) => match cfg.registry.get(service_name) {
            Some(entry) => {
                let healthy = cfg.registry.check(entry);
                write_service_response(&mut stream, healthy, service_name);
            }
            None => write_response(&mut stream, RESP_NOT_FOUND),
        },
    }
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
