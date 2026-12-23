//! Host addresses and the small HTTP/1.1 client used for signaling.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

pub const HTTPS_PORT: u16 = 7443;
pub const DIRECT_PORT: u16 = 7442;
const MAX_BODY: u64 = 32 << 20;

/// Where a TailRemote host is reached. HTTPS over a tailnet, or HTTP with a token on a LAN/VPN.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Endpoint {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub token: String,
}

impl Endpoint {
    /// Accepts what people paste: a viewer URL (`?token=` or `/T/<token>`), `host:port` or a name.
    pub fn parse(input: &str) -> Option<Endpoint> {
        let s = input.trim();
        let (scheme, rest) = match s.split_once("://") {
            Some((p, r)) => (Some(p.to_ascii_lowercase()), r),
            None => (None, s),
        };
        if !matches!(scheme.as_deref(), None | Some("http") | Some("https")) {
            return None;
        }
        let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(cut);
        let (host, port) = split_authority(authority)?;
        let https = match scheme.as_deref() {
            Some(p) => p == "https",
            // Without a scheme: IP addresses and explicit ports are direct mode, names are tailnet.
            None if port == Some(HTTPS_PORT) => true,
            None => port.is_none() && host.parse::<IpAddr>().is_err() && !host.ends_with(".local"),
        };
        let port = port.unwrap_or(if https { HTTPS_PORT } else { DIRECT_PORT });
        Some(Endpoint { https, host, port, token: find_token(tail) })
    }

    /// Always names the port, so that `parse` gives the same endpoint back.
    pub fn url(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{}://{host}:{}", if self.https { "https" } else { "http" }, self.port)
    }

    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == if self.https { 443 } else { 80 } { host } else { format!("{host}:{}", self.port) }
    }

    pub fn origin(&self) -> String {
        format!("{}://{}", if self.https { "https" } else { "http" }, self.authority())
    }

    pub fn same_host(&self, other: &Endpoint) -> bool {
        self.host.eq_ignore_ascii_case(&other.host) && self.port == other.port
    }
}

fn split_authority(a: &str) -> Option<(String, Option<u16>)> {
    let valid = |h: &str| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || "-._:%".contains(c));
    let (host, port) = if let Some(rest) = a.strip_prefix('[') {
        let (h, p) = rest.split_once(']')?;
        (h, p.strip_prefix(':'))
    } else if a.matches(':').count() == 1 {
        let (h, p) = a.split_once(':')?;
        (h, Some(p))
    } else {
        (a, None)
    };
    let port = match port {
        Some(p) => Some(p.parse::<u16>().ok().filter(|p| *p > 0)?),
        None => None,
    };
    valid(host).then(|| (host.trim_end_matches('.').to_string(), port))
}

fn find_token(tail: &str) -> String {
    let token = if let Some((_, q)) = tail.split_once('?') {
        q.split(['&', '#']).find_map(|kv| kv.strip_prefix("token=")).unwrap_or("")
    } else {
        tail.strip_prefix("/T/").or_else(|| tail.strip_prefix("/t/")).unwrap_or("")
    };
    clean_token(token)
}

/// Tokens end up in a Cookie header, so only plain token characters are kept.
pub fn clean_token(t: &str) -> String {
    t.chars().filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c)).take(64).collect()
}

#[derive(Debug, Clone, Default)]
pub struct ApiError {
    /// HTTP status, or 0 when the host could not be reached.
    pub status: u16,
    pub code: String,
    pub message: String,
    pub auth: bool,
    /// Set when the host answered.
    pub connect_time: Duration,
}

impl ApiError {
    fn new(e: impl std::fmt::Display) -> Self {
        ApiError { message: e.to_string(), ..Default::default() }
    }

    fn io(e: std::io::Error) -> Self {
        use std::io::ErrorKind::*;
        ApiError::new(match e.kind() {
            ConnectionRefused => t!(
                "TailRemote does not seem to be running on that computer.",
                "TailRemote verkar inte vara igång på den datorn."
            ),
            TimedOut | WouldBlock | HostUnreachable => t!(
                "The computer did not answer. It may be off, asleep or not on your network.",
                "Datorn svarade inte. Den kan vara avstängd, i viloläge eller inte på ditt nätverk."
            ),
            NetworkUnreachable => t!("This computer has no network connection.", "Den här datorn saknar nätverk."),
            _ => return ApiError::new(e),
        })
    }
}

pub struct Reply {
    pub body: Value,
    /// Local address the host was reached from.
    pub local_ip: IpAddr,
    pub connect_time: Duration,
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// Sends one request. Every request uses its own connection, which keeps this simple and is
/// plenty for the handful of calls a session makes.
pub fn api(
    ep: &Endpoint,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Reply, ApiError> {
    let deadline = Instant::now() + timeout;
    let addrs: Vec<_> = (ep.host.as_str(), ep.port)
        .to_socket_addrs()
        .map_err(|_| ApiError::new(t!("The computer's name could not be found.", "Datorns namn hittades inte.")))?
        .collect();
    let mut last = ApiError::new(t!("No address found.", "Ingen adress hittades."));
    let mut tcp = None;
    let started = Instant::now();
    for a in &addrs {
        let left = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(5));
        if left.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(a, left) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = ApiError::io(e),
        }
    }
    let Some(tcp) = tcp else { return Err(last) };
    let connect_time = started.elapsed();
    let local_ip = tcp.local_addr().map_err(ApiError::io)?.ip();
    let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100));
    let _ = tcp.set_read_timeout(Some(left));
    let _ = tcp.set_write_timeout(Some(left));
    let _ = tcp.set_nodelay(true);

    let mut stream: Box<dyn Stream> = if ep.https {
        use openssl::ssl::{SslConnector, SslMethod};
        let c = SslConnector::builder(SslMethod::tls_client()).map_err(ApiError::new)?.build();
        Box::new(c.connect(&ep.host, tcp).map_err(|e| {
            ApiError::new(format!("{}: {e}", t!("Secure connection failed", "Säker anslutning misslyckades")))
        })?)
    } else {
        Box::new(tcp)
    };

    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json\r\n",
        ep.authority()
    );
    if method != "GET" {
        head += &format!("Origin: {}\r\nContent-Length: {}\r\n", ep.origin(), payload.len());
    }
    if body.is_some() {
        head += "Content-Type: application/json\r\n";
    }
    if !ep.token.is_empty() {
        head += &format!("Cookie: tr_auth={}\r\n", ep.token);
    }
    head += "\r\n";
    head += &payload;
    stream.write_all(head.as_bytes()).map_err(ApiError::io)?;

    let mut raw = Vec::new();
    // Some servers close TLS without a close_notify; what was read is still judged below.
    let read = stream.take(MAX_BODY).read_to_end(&mut raw);
    let (status, data) = match parse_response(&raw) {
        Some(r) => r,
        None => {
            return Err(match read {
                Err(e) => ApiError::io(e),
                Ok(_) => ApiError::new(t!("Incomplete reply from the host.", "Ofullständigt svar från datorn.")),
            });
        }
    };
    let json: Option<Value> = if data.is_empty() { Some(Value::Null) } else { serde_json::from_slice(&data).ok() };
    if !(200..300).contains(&status) {
        let j = json.unwrap_or(Value::Null);
        let message = match j["error"].as_str().map(str::trim) {
            Some(m) if !m.is_empty() => m.to_string(),
            _ => format!("HTTP {status}"),
        };
        return Err(ApiError {
            status,
            code: j["code"].as_str().unwrap_or("").into(),
            message,
            auth: status == 401 || j["authRequired"].as_bool() == Some(true),
            connect_time,
        });
    }
    match json {
        Some(body) => Ok(Reply { body, local_ip, connect_time }),
        None => Err(ApiError {
            status,
            message: t!("This address does not run TailRemote.", "Den här adressen kör inte TailRemote.").into(),
            ..Default::default()
        }),
    }
}

/// Splits a complete HTTP/1.1 response into status and body. `None` if it was cut short.
fn parse_response(raw: &[u8]) -> Option<(u16, Vec<u8>)> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..end]).ok()?;
    let body = &raw[end + 4..];
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let mut length = None;
    let mut chunked = false;
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        if k.eq_ignore_ascii_case("content-length") {
            length = Some(v.trim().parse::<usize>().ok()?);
        } else if k.eq_ignore_ascii_case("transfer-encoding") {
            chunked = v.to_ascii_lowercase().contains("chunked");
        }
    }
    let body = if chunked {
        dechunk(body)?
    } else if let Some(n) = length {
        body.get(..n)?.to_vec()
    } else {
        body.to_vec()
    };
    Some((status, body))
}

fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&b[..eol]).ok()?;
        let n = usize::from_str_radix(line.split(';').next()?.trim(), 16).ok()?;
        b = &b[eol + 2..];
        if n == 0 {
            return Some(out);
        }
        out.extend_from_slice(b.get(..n)?);
        b = b.get(n.checked_add(2)?..)?;
    }
}

pub fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

/// Addresses of this machine that a host could send media to.
pub fn local_ips() -> Vec<IpAddr> {
    let mut out = Vec::new();
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut p = list;
        while !p.is_null() {
            let i = &*p;
            p = i.ifa_next;
            let up = i.ifa_flags & libc::IFF_UP as u32 != 0;
            let loopback = i.ifa_flags & libc::IFF_LOOPBACK as u32 != 0;
            if i.ifa_addr.is_null() || !up || loopback {
                continue;
            }
            match (*i.ifa_addr).sa_family as i32 {
                libc::AF_INET => {
                    let a = &*(i.ifa_addr as *const libc::sockaddr_in);
                    out.push(IpAddr::from(a.sin_addr.s_addr.to_ne_bytes()));
                }
                libc::AF_INET6 => {
                    let a = &*(i.ifa_addr as *const libc::sockaddr_in6);
                    let ip = std::net::Ipv6Addr::from(a.sin6_addr.s6_addr);
                    if ip.segments()[0] & 0xffc0 != 0xfe80 {
                        out.push(IpAddr::V6(ip));
                    }
                }
                _ => {}
            }
        }
        libc::freeifaddrs(list);
    }
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(s: &str) -> (bool, String, u16, String) {
        let e = Endpoint::parse(s).unwrap();
        (e.https, e.host, e.port, e.token)
    }

    #[test]
    fn parses_addresses() {
        assert_eq!(ep("https://mac.tail1.ts.net:7443"), (true, "mac.tail1.ts.net".into(), 7443, "".into()));
        assert_eq!(ep("mac.tail1.ts.net"), (true, "mac.tail1.ts.net".into(), 7443, "".into()));
        assert_eq!(ep("https://mac.tail1.ts.net/display/1").2, 7443);
        assert_eq!(ep(" 10.0.0.5 "), (false, "10.0.0.5".into(), 7442, "".into()));
        assert_eq!(ep("10.0.0.5:9000").2, 9000);
        assert_eq!(ep("http://10.0.0.5:7442/?token=AB12"), (false, "10.0.0.5".into(), 7442, "AB12".into()));
        assert_eq!(ep("http://10.0.0.5:7442/T/AB12").3, "AB12");
        assert_eq!(ep("[fd00::1]:7442"), (false, "fd00::1".into(), 7442, "".into()));
        assert_eq!(ep("fd00::1"), (false, "fd00::1".into(), 7442, "".into()));
        assert!(Endpoint::parse("").is_none());
        assert!(Endpoint::parse("hello world").is_none());
        assert!(Endpoint::parse("ftp://x").is_none());
        assert!(Endpoint::parse("host:99999").is_none());
    }

    #[test]
    fn origin_matches_host_header() {
        assert_eq!(Endpoint::parse("https://a.ts.net:443").unwrap().origin(), "https://a.ts.net");
        assert_eq!(Endpoint::parse("[fd00::1]:7442").unwrap().origin(), "http://[fd00::1]:7442");
    }

    #[test]
    fn urls_parse_back() {
        for s in ["https://a.ts.net:443", "http://a.local:80", "http://[fd00::1]:7442", "https://a.ts.net:7443"] {
            assert_eq!(Endpoint::parse(s).unwrap().url(), s);
        }
        assert_eq!(Endpoint::parse("https://a.ts.net").unwrap().port, HTTPS_PORT);
        assert_eq!(Endpoint::parse("http://10.0.0.5").unwrap().port, DIRECT_PORT);
    }

    #[test]
    fn token_cannot_inject_headers() {
        assert_eq!(ep("http://h:1/?token=a%0d%0aX;b").3, "a0d0aXb");
        assert_eq!(clean_token(" AB\r\nCookie: x "), "ABCookiex");
    }

    #[test]
    fn reads_responses() {
        let r = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}extra";
        assert_eq!(parse_response(r), Some((200, b"{}".to_vec())));
        let r = b"HTTP/1.1 404 X\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=1\r\nde\r\n0\r\n\r\n";
        assert_eq!(parse_response(r), Some((404, b"abcde".to_vec())));
        assert_eq!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}"), None);
        assert_eq!(parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\na"), None);
    }
}
