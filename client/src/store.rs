//! Settings and recent computers, kept in `~/.config/tailremote-viewer/state.json`.

use crate::discover::{Device, Route};
use crate::net::Endpoint;
use crate::session::CodecPref;
use serde_json::{Value, json};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

const MAX_RECENT: usize = 24;

#[derive(Clone, Debug, PartialEq)]
pub struct Recent {
    pub device: Device,
    pub display: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Store {
    pub client_id: String,
    pub muted: bool,
    pub data_saver: bool,
    pub codec: CodecPref,
    pub grab_keys: bool,
    /// Sends Ctrl as Command to Macs, so copy and paste stay on the usual keys.
    pub swap_cmd: bool,
    /// Most recently used first.
    pub recent: Vec<Recent>,
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
    Some(base.join("tailremote-viewer/state.json"))
}

fn new_id() -> String {
    let mut b = [0u8; 16];
    openssl::rand::rand_bytes(&mut b).expect("random bytes");
    b.iter().map(|b| format!("{b:02x}")).collect()
}

impl Store {
    pub fn load() -> Store {
        let v = path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        let mut s = Store::from_json(&v);
        if s.client_id.len() < 8 {
            s.client_id = new_id();
            s.save();
        }
        s
    }

    /// Best effort: the viewer works without being able to remember anything.
    pub fn save(&self) {
        let Some(p) = path() else { return };
        let tmp = p.with_extension("tmp");
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(p.parent().unwrap())?;
            // The file holds access tokens.
            let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
            f.write_all(self.to_json().to_string().as_bytes())?;
            std::fs::rename(&tmp, &p)
        };
        let _ = write();
    }

    fn from_json(v: &Value) -> Store {
        let b = |k: &str| v[k].as_bool().unwrap_or(false);
        let recent = v["recent"].as_array().into_iter().flatten().filter_map(|r| {
            let mut ep = Endpoint::parse(r["url"].as_str()?)?;
            ep.token = r["token"].as_str().unwrap_or("").into();
            Some(Recent {
                device: Device {
                    name: r["name"].as_str().unwrap_or(&ep.host).into(),
                    os: r["os"].as_str().unwrap_or("").into(),
                    ep,
                    online: false,
                    latency_ms: None,
                    route: Route::Unknown,
                },
                display: r["display"].as_str().map(Into::into),
            })
        });
        Store {
            client_id: v["clientId"].as_str().unwrap_or("").into(),
            muted: b("muted"),
            data_saver: b("dataSaver"),
            codec: match v["codec"].as_str() {
                Some("H264") => CodecPref::H264,
                Some("H265") => CodecPref::H265,
                _ => CodecPref::Auto,
            },
            grab_keys: b("grabKeys"),
            swap_cmd: b("swapCommand"),
            recent: recent.take(MAX_RECENT).collect(),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "clientId": self.client_id,
            "muted": self.muted,
            "dataSaver": self.data_saver,
            "codec": match self.codec {
                CodecPref::Auto => "auto",
                CodecPref::H264 => "H264",
                CodecPref::H265 => "H265",
            },
            "grabKeys": self.grab_keys,
            "swapCommand": self.swap_cmd,
            "recent": self.recent.iter().map(|r| json!({
                "url": r.device.ep.origin(),
                "token": r.device.ep.token,
                "name": r.device.name,
                "os": r.device.os,
                "display": r.display,
            })).collect::<Vec<_>>(),
        })
    }

    /// Moves a computer to the front of the list.
    pub fn remember(&mut self, device: Device, display: Option<String>) {
        let old = self.forget(&device.ep);
        let display = display.or(old.and_then(|o| o.display));
        self.recent.insert(0, Recent { device, display });
        self.recent.truncate(MAX_RECENT);
        self.save();
    }

    pub fn forget(&mut self, ep: &Endpoint) -> Option<Recent> {
        let i = self.recent.iter().position(|r| r.device.ep.same_host(ep))?;
        Some(self.recent.remove(i))
    }

    pub fn find(&self, ep: &Endpoint) -> Option<&Recent> {
        self.recent.iter().find(|r| r.device.ep.same_host(ep))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_a_round_trip() {
        let mut s =
            Store { client_id: "12345678".into(), swap_cmd: true, codec: CodecPref::H265, ..Default::default() };
        for u in ["https://mac.t.ts.net:7443", "http://10.0.0.2:7442/?token=AB"] {
            let ep = Endpoint::parse(u).unwrap();
            let device = Device {
                name: "x".into(),
                os: "macos".into(),
                ep,
                online: false,
                latency_ms: None,
                route: Route::Unknown,
            };
            s.recent.push(Recent { device, display: Some("1".into()) });
        }
        assert_eq!(Store::from_json(&s.to_json()), s);
        assert_eq!(Store::from_json(&Value::Null).codec, CodecPref::Auto);
    }
}
