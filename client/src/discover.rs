//! Finds TailRemote hosts: tailnet peers through the `tailscale` CLI and direct-mode hosts
//! through multicast DNS on the local network.

use crate::net::{self, Endpoint, HTTPS_PORT, api};
use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub ep: Endpoint,
    pub name: String,
    pub os: String,
    pub online: bool,
    pub latency_ms: Option<u32>,
    pub route: Route,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Route {
    #[default]
    Unknown,
    Direct,
    Relay,
    Lan,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Tailnet {
    #[default]
    Unknown,
    Missing,
    Stopped,
    Running,
}

pub struct Scan {
    pub tailnet: Tailnet,
    /// Every host that answered, plus the known ones that did not.
    pub devices: Vec<Device>,
}

/// Runs one scan, blocking for up to about three seconds.
pub fn scan(known: Vec<Device>) -> Scan {
    let lan = thread::spawn(|| mdns(Duration::from_millis(1200)));
    let (tailnet, mut candidates) = tailscale();
    for d in lan.join().unwrap_or_default() {
        if !candidates.iter().any(|c| c.ep.same_host(&d.ep)) {
            candidates.push(d);
        }
    }
    for k in known {
        if let Some(c) = candidates.iter_mut().find(|c| c.ep.same_host(&k.ep)) {
            if c.ep.token.is_empty() {
                c.ep.token = k.ep.token;
            }
        } else {
            candidates.push(Device { online: false, latency_ms: None, route: k.route, ..k });
        }
    }
    let (tx, rx) = mpsc::channel();
    for (i, mut d) in candidates.into_iter().enumerate() {
        let tx = tx.clone();
        thread::spawn(move || {
            let found = probe(&mut d);
            let _ = tx.send((i, found, d));
        });
    }
    drop(tx);
    let mut found: Vec<_> = rx.into_iter().filter(|(_, found, _)| *found).collect();
    found.sort_by_key(|(i, ..)| *i);
    Scan { tailnet, devices: found.into_iter().map(|(.., d)| d).collect() }
}

/// Asks a candidate whether it runs TailRemote. Tailnet peers that do not are left out, while
/// recent and announced ones stay in the list as offline.
fn probe(d: &mut Device) -> bool {
    let is_peer = d.online && d.route != Route::Lan;
    // Without the token: if it is outdated, trying it again and again would lock this computer out.
    let ep = Endpoint { token: String::new(), ..d.ep.clone() };
    match api(&ep, "GET", "/api/device", None, Duration::from_millis(2500)) {
        Ok(r) => {
            let ours = r.body["service"].as_str() == Some("tailremote");
            d.online = ours;
            d.latency_ms = Some(r.connect_time.as_millis() as u32);
            if let Some(n) = r.body["name"].as_str().filter(|n| ours && !n.is_empty()) {
                d.name = n.into();
            }
            ours || !is_peer
        }
        // Direct mode hides everything behind the token, but it does answer.
        Err(e) if e.auth => {
            d.online = true;
            d.latency_ms = Some(e.connect_time.as_millis() as u32);
            true
        }
        Err(_) => {
            d.online = false;
            !is_peer
        }
    }
}

fn tailscale() -> (Tailnet, Vec<Device>) {
    let out = Command::new("tailscale").args(["status", "--json"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
    let Ok(out) = out else { return (Tailnet::Missing, vec![]) };
    parse_tailscale(&serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
}

fn parse_tailscale(v: &Value) -> (Tailnet, Vec<Device>) {
    if v["BackendState"].as_str() != Some("Running") {
        return (Tailnet::Stopped, vec![]);
    }
    let mut out: Vec<Device> = v["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter_map(|p| {
            let s = |k: &str| p[k].as_str().unwrap_or("");
            let os = s("OS").to_ascii_lowercase();
            let host = s("DNSName").trim_end_matches('.');
            if p["Online"].as_bool() != Some(true) || host.is_empty() || matches!(&*os, "ios" | "android" | "tvos") {
                return None;
            }
            let route = match (s("CurAddr").is_empty(), s("Relay").is_empty()) {
                (false, _) => Route::Direct,
                (true, false) => Route::Relay,
                _ => Route::Unknown,
            };
            Some(Device {
                ep: Endpoint { https: true, host: host.into(), port: HTTPS_PORT, token: String::new() },
                name: host.split('.').next().unwrap_or(host).into(),
                os,
                online: true,
                latency_ms: None,
                route,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    (Tailnet::Running, out)
}

// ---- multicast DNS ----

const SERVICE: &str = "_tailremote._tcp.local";
const PTR: u16 = 12;
const TXT: u16 = 16;
const SRV: u16 = 33;

fn mdns(wait: Duration) -> Vec<Device> {
    let own = net::local_ips();
    let socks: Vec<UdpSocket> = own
        .iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) => {
                // Asking from an ordinary port makes hosts reply straight to this socket.
                let s = UdpSocket::bind((*v4, 0)).ok()?;
                s.set_read_timeout(Some(Duration::from_millis(20))).ok()?;
                s.send_to(&query(), (Ipv4Addr::new(224, 0, 0, 251), 5353)).ok()?;
                Some(s)
            }
            IpAddr::V6(_) => None,
        })
        .collect();
    let end = Instant::now() + wait;
    let half = Instant::now() + wait / 3;
    let mut asked_again = false;
    let mut out: Vec<Device> = vec![];
    let mut buf = [0u8; 4096];
    while !socks.is_empty() && Instant::now() < end {
        if !asked_again && Instant::now() > half {
            asked_again = true;
            for s in &socks {
                let _ = s.send_to(&query(), (Ipv4Addr::new(224, 0, 0, 251), 5353));
            }
        }
        for s in &socks {
            while let Ok((n, from)) = s.recv_from(&mut buf) {
                if own.contains(&from.ip()) {
                    continue;
                }
                for d in parse_mdns(&buf[..n], from.ip()) {
                    if !out.iter().any(|o| o.ep.same_host(&d.ep)) {
                        out.push(d);
                    }
                }
            }
        }
    }
    out
}

fn query() -> Vec<u8> {
    let mut q = vec![0x54, 0x52, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for l in SERVICE.split('.') {
        q.push(l.len() as u8);
        q.extend(l.as_bytes());
    }
    q.extend([0, 0, PTR as u8, 0, 1]);
    q
}

/// Reads a possibly compressed name. Returns it with the position after it.
fn name(d: &[u8], mut p: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut end = None;
    for _ in 0..64 {
        let n = *d.get(p)? as usize;
        if n == 0 {
            return Some((out, end.unwrap_or(p + 1)));
        }
        if n & 0xc0 == 0xc0 {
            end.get_or_insert(p + 2);
            p = (n & 0x3f) << 8 | *d.get(p + 1)? as usize;
            continue;
        }
        if !out.is_empty() {
            out.push('.');
        }
        out += &String::from_utf8_lossy(d.get(p + 1..p + 1 + n)?);
        p += 1 + n;
    }
    None
}

#[derive(Default)]
struct Service {
    port: Option<u16>,
    txt: Vec<(String, String)>,
}

fn parse_mdns(d: &[u8], from: IpAddr) -> Vec<Device> {
    let mut found: Vec<(String, Service)> = vec![];
    let _ = read_records(d, &mut found);
    found.into_iter().filter_map(|(instance, s)| device(&instance, &s, from)).collect()
}

fn read_records(d: &[u8], found: &mut Vec<(String, Service)>) -> Option<()> {
    let u16_at = |p: usize| Some(u16::from_be_bytes(d.get(p..p + 2)?.try_into().ok()?));
    let mut p = 12;
    for _ in 0..u16_at(4)? {
        p = name(d, p)?.1 + 4;
    }
    let records = u16_at(6)? as usize + u16_at(8)? as usize + u16_at(10)? as usize;
    for _ in 0..records {
        let (owner, q) = name(d, p)?;
        let (kind, len) = (u16_at(q)?, u16_at(q + 8)? as usize);
        let data = q + 10;
        p = data + len;
        let body = d.get(data..p)?;
        if !owner.to_ascii_lowercase().ends_with(SERVICE) || (kind != SRV && kind != TXT) {
            continue;
        }
        let i = found.iter().position(|(n, _)| *n == owner).unwrap_or_else(|| {
            found.push((owner, Service::default()));
            found.len() - 1
        });
        let s = &mut found[i].1;
        if kind == SRV {
            s.port = Some(u16_at(data + 4)?);
        } else {
            let mut b = body;
            while let Some((&n, rest)) = b.split_first() {
                let kv = rest.get(..n as usize)?;
                b = &rest[n as usize..];
                if let Some((k, v)) = String::from_utf8_lossy(kv).split_once('=') {
                    s.txt.push((k.to_ascii_lowercase(), v.into()));
                }
            }
        }
    }
    Some(())
}

fn device(instance: &str, s: &Service, from: IpAddr) -> Option<Device> {
    let txt = |k: &str| s.txt.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty());
    let ep = match txt("url").and_then(Endpoint::parse) {
        Some(ep) => ep,
        None => Endpoint {
            https: txt("scheme") == Some("https"),
            // The sender's address is the one known to work from here.
            host: from.to_string(),
            port: txt("port").and_then(|p| p.parse().ok()).or(s.port)?,
            token: String::new(),
        },
    };
    let label = instance.split("._tailremote").next().unwrap_or(instance);
    Some(Device {
        name: txt("name").unwrap_or(label).into(),
        os: txt("os").unwrap_or("").to_ascii_lowercase(),
        ep,
        online: true,
        latency_ms: None,
        route: Route::Lan,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_tailscale_status() {
        let v = json!({"BackendState": "Running", "Peer": {
            "a": {"DNSName": "mac.t.ts.net.", "OS": "macOS", "Online": true, "CurAddr": "1.2.3.4:1"},
            "b": {"DNSName": "phone.t.ts.net.", "OS": "iOS", "Online": true},
            "c": {"DNSName": "off.t.ts.net.", "OS": "linux", "Online": false},
            "d": {"DNSName": "box.t.ts.net.", "OS": "linux", "Online": true, "Relay": "fra", "CurAddr": ""},
        }});
        let (t, d) = parse_tailscale(&v);
        assert_eq!(t, Tailnet::Running);
        let got: Vec<_> = d.iter().map(|d| (d.name.as_str(), d.os.as_str(), d.route)).collect();
        assert_eq!(got, [("box", "linux", Route::Relay), ("mac", "macos", Route::Direct)]);
        assert_eq!(parse_tailscale(&Value::Null).0, Tailnet::Stopped);
    }

    fn reply() -> Vec<u8> {
        let mut d = vec![0x54, 0x52, 0x84, 0, 0, 1, 0, 2, 0, 0, 0, 0];
        d.extend(&query()[12..]);
        // SRV record for "My PC", pointing back at the question's name.
        let srv = [&b"\x05My PC\xc0\x0c"[..], &[0, 33, 0x80, 1, 0, 0, 0, 10, 0, 8, 0, 0, 0, 0, 0x1d, 0x12, 0xc0, 0x0c]]
            .concat();
        let at = d.len() as u8;
        d.extend(srv);
        let txt = b"\x0aname=My PC\x08os=Linux";
        d.extend([0xc0, at, 0, 16, 0x80, 1, 0, 0, 0, 10, 0, txt.len() as u8]);
        d.extend(txt);
        d
    }

    #[test]
    fn reads_mdns_replies() {
        let ip: IpAddr = "10.0.0.9".parse().unwrap();
        let d = parse_mdns(&reply(), ip);
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].name.as_str(), d[0].os.as_str()), ("My PC", "linux"));
        assert_eq!(d[0].ep, Endpoint { https: false, host: "10.0.0.9".into(), port: 7442, token: String::new() });
    }

    #[test]
    fn broken_mdns_is_harmless() {
        let ip: IpAddr = "10.0.0.9".parse().unwrap();
        let full = reply();
        for n in 0..full.len() {
            parse_mdns(&full[..n], ip);
            let mut bad = full.clone();
            bad[n] ^= 0xff;
            parse_mdns(&bad, ip);
        }
        // A name that points at itself.
        assert!(name(&[0xc0, 0], 0).is_none());
    }
}
