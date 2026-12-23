//! One remote session: signaling, the WebRTC connection, reconnects and the wire format for input.
//! Runs on its own thread and talks to the UI through [`Cmd`] and [`Event`].

use crate::media::{self, AudioDecoder, AudioOut, Codec, Frame, VideoDecoder};
use crate::net::{self, ApiError, Endpoint, api, url_encode};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use str0m::change::SdpAnswer;
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::format::Codec as RtcCodec;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event as RtcEvent, IceConnectionState, Input, Output, Rtc};

const RETRY_DELAYS: [u64; 6] = [250, 500, 1000, 2000, 3500, 5000];
const RETRY_FOR: Duration = Duration::from_secs(120);
/// How long the host can be quiet before the connection counts as lost.
const SILENCE: Duration = Duration::from_secs(5);
const API_TIMEOUT: Duration = Duration::from_secs(12);
/// Hovering resends the last position, as those packets may be lost.
const SETTLE: [u64; 3] = [22, 48, 100];
const MOVE_INTERVAL: Duration = Duration::from_micros(1950);

pub mod mods {
    pub const SHIFT: u8 = 1;
    pub const CTRL: u8 = 2;
    pub const ALT: u8 = 4;
    pub const META: u8 = 8;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CodecPref {
    #[default]
    Auto,
    H264,
    H265,
}

/// What the session should show. Changing it reconnects.
#[derive(Clone, Debug, PartialEq)]
pub struct Params {
    pub ep: Endpoint,
    pub display: Option<String>,
    pub data_saver: bool,
    pub codec: CodecPref,
    pub client_id: String,
    /// The viewer's monitor: physical size, scale and refresh rate.
    pub screen: (u32, u32),
    pub scale: f64,
    pub hz: u32,
    pub take_over: bool,
}

#[derive(Clone, Debug)]
pub enum Cmd {
    Move {
        x: f32,
        y: f32,
        mods: u8,
        dragging: bool,
    },
    Button {
        down: bool,
        button: u8,
        x: f32,
        y: f32,
        mods: u8,
    },
    Wheel {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        mods: u8,
    },
    Key {
        down: bool,
        code: String,
        mods: u8,
        repeat: bool,
    },
    /// Puts text on the remote clipboard. Later input waits, so a following paste gets it.
    SetClipboard(String),
    /// Asks for the remote clipboard, answered by [`Event::ClipboardIs`].
    CheckClipboard,
    Reconfigure(Box<Params>),
    Stop,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub id: String,
    pub name: String,
    pub size: (u32, u32),
    pub pixels: (u32, u32),
    pub hz: u32,
    pub primary: bool,
    pub is_virtual: bool,
}

#[derive(Clone, Debug, Default)]
pub struct HostInfo {
    pub name: String,
    pub platform: String,
    pub displays: Vec<Display>,
    pub codecs: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub mbps: f32,
    pub fps: f32,
    pub rtt_ms: Option<f32>,
    pub loss: f32,
    pub decode_ms: f32,
    pub codec: &'static str,
    pub hardware: bool,
}

#[derive(Clone, Debug)]
pub enum End {
    NeedsToken,
    ReverseControl,
    Failed { title: String, detail: String },
}

#[derive(Clone, Debug)]
pub enum Event {
    Info(HostInfo, String),
    /// Trying again after a lost connection.
    Reconnecting,
    Live,
    Frame,
    Cursor(String),
    CursorEmbedded(bool),
    /// Something was copied on the remote.
    Clipboard(String),
    /// What the remote clipboard holds, which may be old.
    ClipboardIs(String),
    Stats(Stats),
    Notice(String),
    End(End),
}

/// State shared between the session, the decoder and the UI.
#[derive(Default)]
pub struct Shared {
    pub frame: Mutex<Option<Frame>>,
    pub muted: AtomicBool,
    decoded: AtomicU64,
    decode_us: AtomicU32,
    hardware: AtomicBool,
    need_keyframe: AtomicBool,
    decoder_failed: AtomicBool,
}

type Emit = Arc<dyn Fn(Event) + Send + Sync>;

/// UI side of a running session. Dropping it ends the session.
pub struct Handle {
    tx: Sender<Cmd>,
    wake: Arc<Wake>,
    pub shared: Arc<Shared>,
    done: Receiver<()>,
}

impl Handle {
    /// Ends the session and gives the host a moment to hear about it.
    pub fn finish(self) {
        self.send(Cmd::Stop);
        let _ = self.done.recv_timeout(Duration::from_millis(1500));
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
        self.wake.signal();
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.send(Cmd::Stop);
    }
}

pub fn start(params: Params, muted: bool, emit: Emit) -> Handle {
    let (tx, rx) = mpsc::channel();
    let wake = Arc::new(Wake::new());
    let shared = Arc::new(Shared::default());
    shared.muted.store(muted, Relaxed);
    let (w, s) = (wake.clone(), shared.clone());
    let (done_tx, done) = mpsc::channel();
    thread::Builder::new()
        .name("session".into())
        .spawn(move || {
            Session { rx, wake: w, shared: s, emit, queue: VecDeque::new(), hevc_failed: false }.run(params);
            let _ = done_tx.send(());
        })
        .expect("spawn thread");
    Handle { tx, wake, shared, done }
}

/// An eventfd, so a thread sleeping in `poll` can be woken.
struct Wake(OwnedFd);

impl Wake {
    fn new() -> Wake {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(fd >= 0, "eventfd");
        Wake(unsafe { OwnedFd::from_raw_fd(fd) })
    }
    fn signal(&self) {
        let one = 1u64;
        unsafe { libc::write(self.0.as_raw_fd(), (&raw const one).cast(), 8) };
    }
    fn clear(&self) {
        let mut n = 0u64;
        unsafe { libc::read(self.0.as_raw_fd(), (&raw mut n).cast(), 8) };
    }
}

fn poll(fds: &mut [libc::pollfd], timeout: Duration) {
    let ts = libc::timespec { tv_sec: timeout.as_secs() as _, tv_nsec: timeout.subsec_nanos() as _ };
    unsafe { libc::ppoll(fds.as_mut_ptr(), fds.len() as _, &ts, std::ptr::null()) };
}

/// Why a connection stopped.
enum Stop {
    /// The user closed it.
    User,
    Restart(Box<Params>),
    /// Worth trying again.
    Lost {
        reason: String,
        was_live: bool,
    },
    Final(End),
}

struct Session {
    rx: Receiver<Cmd>,
    wake: Arc<Wake>,
    shared: Arc<Shared>,
    emit: Emit,
    queue: VecDeque<Cmd>,
    hevc_failed: bool,
}

impl Session {
    fn run(mut self, mut params: Params) {
        let mut attempt = 0;
        let mut since = None;
        loop {
            let stop = self.connect(&mut params);
            params.take_over = false;
            match stop {
                Stop::User => return,
                Stop::Restart(p) => {
                    if p.codec != params.codec {
                        self.hevc_failed = false;
                    }
                    params = *p;
                    (attempt, since) = (0, None);
                }
                Stop::Final(end) => {
                    (self.emit)(Event::End(end));
                    return;
                }
                Stop::Lost { reason, was_live } => {
                    if was_live {
                        (attempt, since) = (0, None);
                    }
                    // A computer that never answered is most likely off, or the address is wrong.
                    let hopeless = !self.ever_live();
                    if hopeless || since.get_or_insert_with(Instant::now).elapsed() > RETRY_FOR {
                        let title = if hopeless {
                            t!("Could not connect", "Kunde inte ansluta")
                        } else {
                            t!("Connection lost", "Anslutningen bröts")
                        };
                        (self.emit)(Event::End(End::Failed { title: title.into(), detail: reason }));
                        return;
                    }
                    let delay = RETRY_DELAYS[attempt.min(RETRY_DELAYS.len() - 1)];
                    attempt += 1;
                    (self.emit)(Event::Reconnecting);
                    match self.pause(Duration::from_millis(delay)) {
                        Some(Stop::Restart(p)) => params = *p,
                        Some(_) => return,
                        None => {}
                    }
                }
            }
        }
    }

    fn ever_live(&self) -> bool {
        self.shared.decoded.load(Relaxed) > 0
    }

    /// Reads pending commands. Input is dropped while there is nothing to send it to.
    fn control(&mut self) -> Option<Stop> {
        self.wake.clear();
        while let Ok(c) = self.rx.try_recv() {
            match c {
                Cmd::Stop => return Some(Stop::User),
                Cmd::Reconfigure(p) => return Some(Stop::Restart(p)),
                _ => {}
            }
        }
        None
    }

    fn pause(&mut self, d: Duration) -> Option<Stop> {
        let end = Instant::now() + d;
        loop {
            if let Some(s) = self.control() {
                return Some(s);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            poll(&mut [self.wake_fd()], left);
        }
    }

    fn wake_fd(&self) -> libc::pollfd {
        libc::pollfd { fd: self.wake.0.as_raw_fd(), events: libc::POLLIN, revents: 0 }
    }

    /// Runs blocking work on a helper thread while still reacting to `Stop`.
    fn wait<T: Send + 'static>(&mut self, f: impl FnOnce() -> T + Send + 'static) -> Result<T, Stop> {
        let (tx, rx) = mpsc::channel();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let _ = tx.send(f());
            wake.signal();
        });
        loop {
            if let Some(s) = self.control() {
                return Err(s);
            }
            match rx.try_recv() {
                Ok(v) => return Ok(v),
                Err(mpsc::TryRecvError::Empty) => poll(&mut [self.wake_fd()], Duration::from_secs(1)),
                Err(_) => return Err(lost("internal error")),
            }
        }
    }

    fn call(
        &mut self,
        ep: &Endpoint,
        method: &'static str,
        path: String,
        body: Option<Value>,
    ) -> Result<Result<net::Reply, ApiError>, Stop> {
        let ep = ep.clone();
        self.wait(move || api(&ep, method, &path, body.as_ref(), API_TIMEOUT))
    }

    fn connect(&mut self, p: &mut Params) -> Stop {
        match self.try_connect(p) {
            Ok(never) => match never {},
            Err(s) => s,
        }
    }

    fn try_connect(&mut self, p: &mut Params) -> Result<std::convert::Infallible, Stop> {
        let status = self.call(&p.ep, "GET", "/api/status".into(), None)?.map_err(api_stop)?;
        let mut info = parse_status(&status.body).ok_or_else(|| {
            fail(t!("This address does not run TailRemote.", "Den här adressen kör inte TailRemote."))
        })?;
        if status.body["sameDevice"].as_bool() == Some(true) {
            return Err(fail(t!("This is the computer you are sitting at.", "Det här är datorn du sitter vid.")));
        }
        if info.platform == "macos" && status.body["screenRecording"].as_bool() == Some(false) {
            return Err(fail(t!(
                "Allow Screen Recording for TailRemote on the Mac first.",
                "Tillåt skärminspelning för TailRemote på Macen först."
            )));
        }
        let pick = |id: &Option<String>| info.displays.iter().position(|d| Some(&d.id) == id.as_ref());
        let i = pick(&p.display)
            .or_else(|| info.displays.iter().position(|d| d.primary))
            .or((!info.displays.is_empty()).then_some(0))
            .ok_or_else(|| fail(t!("The computer has no active display.", "Datorn har ingen aktiv skärm.")))?;

        // Virtual displays follow the viewer's screen.
        if let Some(mode) = virtual_mode(&info, &info.displays[i], p) {
            let path = format!("/api/displays/{}/mode", url_encode(&info.displays[i].id));
            if let Ok(r) = self.call(&p.ep, "POST", path, Some(mode))?
                && let Some(d) = parse_display(&r.body)
            {
                info.displays[i] = d;
            }
        }
        let display = info.displays[i].clone();
        p.display = Some(display.id.clone());
        (self.emit)(Event::Info(info.clone(), display.id.clone()));

        let hw = self.wait(media::hardware)?;
        let host_has = |c: &str| info.codecs.is_empty() || info.codecs.iter().any(|x| x == c);
        let auto_hevc = hw.is_some_and(|h| h.h265) && !self.hevc_failed;
        let prefer = match p.codec {
            CodecPref::H264 => Codec::H264,
            CodecPref::H265 => Codec::H265,
            CodecPref::Auto if auto_hevc => Codec::H265,
            CodecPref::Auto => Codec::H264,
        };
        let prefer = if host_has(if prefer == Codec::H265 { "H265" } else { "H264" }) { prefer } else { Codec::H264 };

        // ICE needs the addresses in the offer, so bind one socket per local address. The one the
        // host was reached from goes first and works even if listing the interfaces failed.
        let mut ips = vec![status.local_ip];
        ips.extend(net::local_ips().into_iter().filter(|ip| *ip != status.local_ip));
        let socks: Vec<(SocketAddr, UdpSocket)> = ips.into_iter().take(10).filter_map(bind).collect();

        let mut cfg = Rtc::builder()
            .clear_codecs()
            .enable_opus(true, false)
            // One 4K keyframe is hundreds of packets; wait for resends rather than skipping.
            .set_reordering_size_video(1500)
            .set_stats_interval(Some(Duration::from_secs(1)));
        let codecs = cfg.codec_config();
        if prefer == Codec::H265 {
            codecs.add_h265(104.into(), Some(105.into()), 1, 0, 183);
        }
        codecs.add_h264(102.into(), Some(103.into()), true, 0x640034);
        let mut rtc = cfg.build(Instant::now());
        for (addr, _) in &socks {
            if let Ok(c) = Candidate::host(*addr, "udp") {
                rtc.add_local_candidate(c);
            }
        }
        let mut change = rtc.sdp_api();
        let input = change.add_channel("input".into());
        let mouse = change.add_channel_with_config(ChannelConfig {
            label: "mouse".into(),
            ordered: false,
            reliability: Reliability::MaxRetransmits { retransmits: 0 },
            ..Default::default()
        });
        let video = change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        change.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let (offer, pending) = change.apply().ok_or_else(|| lost("offer"))?;

        let fps = if p.data_saver { 30 } else { tier(display.hz).min(tier(p.hz)) };
        let mut body = json!({
            "sdp": opus_stereo(&offer.to_sdp_string()),
            "displayID": display.id,
            "fps": fps,
            "audio": true,
            "showCursor": false,
            "clientId": p.client_id,
        });
        if p.data_saver {
            body["maxBitrateMbps"] = json!(3);
        }
        body[if p.codec == CodecPref::Auto { "preferredCodec" } else { "codec" }] =
            json!(if prefer == Codec::H265 { "H265" } else { "H264" });
        if prefer == Codec::H265 {
            body["hevcLevel"] = json!(183);
        }
        if p.take_over {
            body["switchDirection"] = json!(true);
        }
        let (w, h) = (p.screen.0 & !1, p.screen.1 & !1);
        if w >= 320 && h >= 320 {
            body["maxWidth"] = json!(w);
            body["maxHeight"] = json!(h);
        }
        let answer = self.call(&p.ep, "POST", "/api/offer".into(), Some(body))?.map_err(api_stop)?.body;
        let session_id = answer["sessionID"].as_str().unwrap_or("").to_string();
        let mut bye = Goodbye { ep: p.ep.clone(), id: session_id, wait: false };
        let sdp = answer["sdp"].as_str().unwrap_or("");
        let sdp = SdpAnswer::from_sdp_string(sdp).map_err(|e| lost(e.to_string()))?;
        rtc.sdp_api().accept_answer(pending, sdp).map_err(|e| lost(e.to_string()))?;

        let mut c = Conn {
            s: self,
            rtc,
            socks,
            input,
            mouse,
            video,
            ep: p.ep.clone(),
            title: info.name.clone(),
            open: [false; 2],
            tx_video: None,
            tx_audio: None,
            seq: 0,
            settle: None,
            pending_move: None,
            last_move: None,
            unconfirmed: None,
            clipboard: None,
            waiting_for_key: true,
            last_pli: None,
            frames: 0,
            first_frame: None,
            started: Instant::now(),
            disconnected: None,
            last_packet: Instant::now(),
            stats: StatsState::default(),
            codec: None,
        };
        let stop = c.run();
        bye.wait = matches!(stop, Stop::User);
        Err(stop)
    }
}

impl Stop {
    fn after(self, live: bool) -> Stop {
        match self {
            Stop::Lost { reason, was_live } => Stop::Lost { reason, was_live: was_live || live },
            s => s,
        }
    }
}

fn lost(reason: impl Into<String>) -> Stop {
    Stop::Lost { reason: reason.into(), was_live: false }
}

fn fail(detail: &str) -> Stop {
    Stop::Final(End::Failed { title: t!("Could not connect", "Kunde inte ansluta").into(), detail: detail.into() })
}

fn api_stop(e: ApiError) -> Stop {
    if e.auth {
        Stop::Final(End::NeedsToken)
    } else if e.code == "reverse-control" {
        Stop::Final(End::ReverseControl)
    } else if (400..500).contains(&e.status) && e.status != 404 && e.status != 429 {
        fail(&e.message)
    } else {
        lost(e.message)
    }
}

/// Ends the session on the host, whichever way this side stops.
struct Goodbye {
    ep: Endpoint,
    id: String,
    wait: bool,
}

impl Drop for Goodbye {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            let (ep, path) = (self.ep.clone(), format!("/api/sessions/{}", url_encode(&self.id)));
            let t = thread::spawn(move || api(&ep, "DELETE", &path, None, Duration::from_secs(2)).map(|_| ()));
            if self.wait {
                let _ = t.join();
            }
        }
    }
}

fn bind(ip: IpAddr) -> Option<(SocketAddr, UdpSocket)> {
    let s = UdpSocket::bind((ip, 0)).ok()?;
    s.set_nonblocking(true).ok()?;
    let size: libc::c_int = 4 << 20;
    unsafe {
        libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, (&raw const size).cast(), 4);
    }
    Some((s.local_addr().ok()?, s))
}

/// Hosts stream at 30, 60, 90 or 120.
fn tier(hz: u32) -> u32 {
    match hz {
        110.. => 120,
        82..110 => 90,
        _ => 60,
    }
}

fn opus_stereo(sdp: &str) -> String {
    let pt = sdp.lines().find_map(|l| l.strip_prefix("a=rtpmap:")?.strip_suffix(" opus/48000/2"));
    let Some(prefix) = pt.map(|pt| format!("a=fmtp:{pt} ")) else { return sdp.into() };
    let mut out = String::with_capacity(sdp.len() + 16);
    for l in sdp.lines() {
        out += l;
        if l.starts_with(&prefix) && !l.contains("stereo=") {
            out += ";stereo=1";
        }
        out += "\r\n";
    }
    out
}

fn parse_display(v: &Value) -> Option<Display> {
    let n = |k: &str| v[k].as_f64().map_or(0, |n| n.max(0.0) as u32);
    let id = v["id"].as_str()?.to_string();
    let size = (n("width"), n("height"));
    let or = |a, b| if a > 0 { a } else { b };
    Some(Display {
        name: v["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(&id).into(),
        id,
        size,
        pixels: (or(n("pixelWidth"), size.0), or(n("pixelHeight"), size.1)),
        hz: or(n("refreshRate"), 60),
        primary: v["primary"].as_bool().unwrap_or(false),
        is_virtual: v["isVirtual"].as_bool().unwrap_or(false),
    })
}

fn parse_status(v: &Value) -> Option<HostInfo> {
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    Some(HostInfo {
        displays: v["displays"].as_array()?.iter().filter_map(parse_display).collect(),
        name: s("name"),
        platform: s("platform"),
        codecs: v["codecs"].as_array().into_iter().flatten().filter_map(|c| Some(c.as_str()?.into())).collect(),
    })
}

/// The mode a virtual display should switch to, if it does not match the viewer already.
fn virtual_mode(info: &HostInfo, d: &Display, p: &Params) -> Option<Value> {
    let (pw, ph) = p.screen;
    if !d.is_virtual || pw < 640 || ph < 480 {
        return None;
    }
    if info.platform == "windows" {
        return (d.pixels != p.screen).then(|| json!({"width": pw, "height": ph, "hiDPI": false}));
    }
    let scale = p.scale.max(1.0);
    let hidpi = scale >= 1.5;
    let size = ((pw as f64 / scale).round() as u32, (ph as f64 / scale).round() as u32);
    let same = d.size == size && (d.pixels.0 > d.size.0) == hidpi;
    (!same).then(|| json!({"width": size.0, "height": size.1, "hiDPI": hidpi}))
}

#[derive(Default)]
struct StatsState {
    bytes: u64,
    decoded: u64,
    at: Option<Instant>,
}

/// One encoded picture, its codec and whether it is a keyframe.
type Packet = (Arc<[u8]>, Codec, bool);

struct Conn<'a> {
    s: &'a mut Session,
    rtc: Rtc,
    socks: Vec<(SocketAddr, UdpSocket)>,
    input: ChannelId,
    mouse: ChannelId,
    video: Mid,
    ep: Endpoint,
    title: String,
    /// Whether the input and mouse channels are open.
    open: [bool; 2],
    tx_video: Option<SyncSender<Packet>>,
    tx_audio: Option<SyncSender<Arc<[u8]>>>,
    seq: u32,
    /// Position to resend, when it was sent, and how often it was resent.
    settle: Option<(Move, Instant, usize)>,
    pending_move: Option<Move>,
    last_move: Option<Instant>,
    /// Last hover position, if it only went over the lossy channel.
    unconfirmed: Option<Move>,
    /// Set while the remote clipboard is being written; input waits for it.
    clipboard: Option<Receiver<()>>,
    waiting_for_key: bool,
    last_pli: Option<Instant>,
    frames: u64,
    first_frame: Option<Instant>,
    started: Instant,
    disconnected: Option<Instant>,
    last_packet: Instant,
    stats: StatsState,
    codec: Option<Codec>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Move {
    x: f32,
    y: f32,
    mods: u8,
    dragging: bool,
}

impl Conn<'_> {
    fn run(&mut self) -> Stop {
        let mut buf = vec![0u8; 2048];
        let decoded_before = self.s.shared.decoded.load(Relaxed);
        let mut live = false;
        loop {
            let rtc_due = match self.pump() {
                Ok(t) => t,
                Err(stop) => return stop.after(live),
            };
            let now = Instant::now();
            if !live && self.s.shared.decoded.load(Relaxed) > decoded_before {
                live = true;
                self.send_input(b"video-ready", false);
                (self.s.emit)(Event::Live);
            }
            if let Some(stop) = self.supervise(now, live) {
                return stop;
            }

            let mut due = rtc_due.min(now + Duration::from_millis(250));
            if let Some(t) = self.input_due() {
                due = due.min(t);
            }
            let mut fds: Vec<_> = vec![self.s.wake_fd()];
            fds.extend(self.socks.iter().map(|(_, s)| libc::pollfd {
                fd: s.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }));
            poll(&mut fds, due.saturating_duration_since(Instant::now()));

            if fds[0].revents != 0 {
                self.s.wake.clear();
                while let Ok(c) = self.s.rx.try_recv() {
                    match c {
                        Cmd::Stop => {
                            self.shutdown();
                            return Stop::User;
                        }
                        Cmd::Reconfigure(p) => {
                            self.shutdown();
                            return Stop::Restart(p);
                        }
                        c => self.s.queue.push_back(c),
                    }
                }
            }
            self.flush_input();
            for i in 0..self.socks.len() {
                if fds[i + 1].revents == 0 {
                    continue;
                }
                // Bounded, so input is never starved by a flood of video.
                for _ in 0..64 {
                    let (local, sock) = &self.socks[i];
                    let Ok((n, from)) = sock.recv_from(&mut buf) else { break };
                    self.last_packet = Instant::now();
                    let Ok(contents) = buf[..n].try_into() else { continue };
                    let r = Receive { proto: Protocol::Udp, source: from, destination: *local, contents };
                    let input = Input::Receive(Instant::now(), r);
                    if self.rtc.accepts(&input) {
                        if let Err(e) = self.rtc.handle_input(input) {
                            return lost(e.to_string()).after(live);
                        }
                        if let Err(stop) = self.pump() {
                            return stop.after(live);
                        }
                    }
                }
            }
            if let Err(e) = self.rtc.handle_input(Input::Timeout(Instant::now())) {
                return lost(e.to_string()).after(live);
            }
        }
    }

    fn fetch_clipboard(&self, event: fn(String) -> Event) {
        let (ep, emit) = (self.ep.clone(), self.s.emit.clone());
        thread::spawn(move || {
            if let Ok(r) = api(&ep, "GET", "/api/clipboard", None, API_TIMEOUT) {
                emit(event(r.body["text"].as_str().unwrap_or("").into()));
            }
        });
    }

    fn shutdown(&mut self) {
        let _ = self.rtc.close();
        let _ = self.pump();
    }

    /// Sends what the engine has queued and handles its events, until it wants to wait.
    fn pump(&mut self) -> Result<Instant, Stop> {
        loop {
            match self.rtc.poll_output().map_err(|e| lost(e.to_string()))? {
                Output::Timeout(t) => return Ok(t),
                Output::Transmit(t) => {
                    if let Some((_, s)) = self.socks.iter().find(|(a, _)| *a == t.source) {
                        let _ = s.send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(e) => self.event(e)?,
            }
        }
    }

    fn event(&mut self, e: RtcEvent) -> Result<(), Stop> {
        match e {
            RtcEvent::IceConnectionStateChange(s) => {
                self.disconnected =
                    (s == IceConnectionState::Disconnected).then(|| self.disconnected.unwrap_or_else(Instant::now));
            }
            RtcEvent::ChannelOpen(id, _) => {
                self.open[(id == self.mouse) as usize] = true;
            }
            RtcEvent::ChannelClose(id) => {
                self.open[(id == self.mouse) as usize] = false;
                if id == self.input {
                    return Err(lost(t!("The host closed the connection.", "Datorn stängde anslutningen.")));
                }
            }
            RtcEvent::ChannelData(d) => self.host_message(&d.data, d.binary)?,
            RtcEvent::MediaData(d) => match d.params.spec().codec {
                RtcCodec::Opus => self.audio(d.data),
                RtcCodec::H264 => self.video(d.data.clone(), Codec::H264, d.is_keyframe(), d.contiguous),
                RtcCodec::H265 => self.video(d.data.clone(), Codec::H265, d.is_keyframe(), d.contiguous),
                _ => {}
            },
            RtcEvent::PeerStats(p) => {
                let now = Instant::now();
                let decoded = self.s.shared.decoded.load(Relaxed);
                if let Some(at) = self.stats.at {
                    let dt = (now - at).as_secs_f32().max(0.01);
                    let rtt = p.selected_candidate_pair.and_then(|c| c.current_round_trip_time).or(p.rtt);
                    (self.s.emit)(Event::Stats(Stats {
                        mbps: p.peer_bytes_rx.saturating_sub(self.stats.bytes) as f32 * 8.0 / 1e6 / dt,
                        fps: (decoded - self.stats.decoded) as f32 / dt,
                        rtt_ms: rtt.map(|r| r.as_secs_f32() * 1000.0),
                        loss: p.ingress_loss_fraction.unwrap_or(0.0) * 100.0,
                        decode_ms: self.s.shared.decode_us.load(Relaxed) as f32 / 1000.0,
                        codec: self.codec.map_or("", Codec::label),
                        hardware: self.s.shared.hardware.load(Relaxed),
                    }));
                }
                self.stats = StatsState { bytes: p.peer_bytes_rx, decoded, at: Some(now) };
            }
            RtcEvent::Closed => {
                return Err(lost(t!("The host closed the connection.", "Datorn stängde anslutningen.")));
            }
            _ => {}
        }
        Ok(())
    }

    fn supervise(&mut self, now: Instant, live: bool) -> Option<Stop> {
        let lost = |reason: &str| Some(lost(reason).after(live));
        if !self.rtc.is_alive() {
            return lost(t!("The connection was closed.", "Anslutningen stängdes."));
        }
        // Even an idle host answers connectivity checks every few seconds.
        let silent = self.rtc.is_connected() && now.saturating_duration_since(self.last_packet) > SILENCE;
        if silent || self.disconnected.is_some_and(|t| now - t > Duration::from_millis(1500)) {
            return lost(t!("The network connection was lost.", "Nätverksanslutningen bröts."));
        }
        if !self.rtc.is_connected() && now - self.started > Duration::from_secs(12) {
            return lost(t!(
                "The host answered, but no media connection could be made. A firewall may block UDP.",
                "Datorn svarade, men ingen medieanslutning kunde upprättas. En brandvägg kan blockera UDP."
            ));
        }
        if self.s.shared.need_keyframe.swap(false, Relaxed) {
            self.waiting_for_key = true;
        }
        if self.waiting_for_key && self.rtc.is_connected() {
            self.request_keyframe(now);
        }
        let no_picture = self.first_frame.is_some_and(|t| now - t > Duration::from_secs(5)) && !live;
        if self.s.shared.decoder_failed.swap(false, Relaxed) || no_picture {
            if self.codec == Some(Codec::H265) && !self.s.hevc_failed {
                self.s.hevc_failed = true;
                (self.s.emit)(Event::Notice(
                    t!("HEVC did not work here, using H.264.", "HEVC fungerade inte här, använder H.264.").into(),
                ));
                return Some(Stop::Lost { reason: String::new(), was_live: true });
            }
            return Some(fail(t!("The video could not be decoded.", "Videon kunde inte avkodas.")));
        }
        None
    }

    fn request_keyframe(&mut self, now: Instant) {
        if self.last_pli.is_some_and(|t| now - t < Duration::from_millis(400)) {
            return;
        }
        self.last_pli = Some(now);
        if let Some(mut w) = self.rtc.writer(self.video) {
            let _ = w.request_keyframe(None, KeyframeRequestKind::Pli);
        }
        if self.frames == 0 {
            self.send_input(b"request-keyframe", false);
        }
    }

    fn video(&mut self, data: Arc<[u8]>, codec: Codec, key: bool, contiguous: bool) {
        self.frames += 1;
        self.first_frame.get_or_insert_with(Instant::now);
        self.codec = Some(codec);
        // Decoding past a gap smears the picture. Hold the last good one until a keyframe.
        if !contiguous && self.frames > 1 {
            self.waiting_for_key = true;
        }
        if self.waiting_for_key && !key {
            return;
        }
        let tx = self
            .tx_video
            .get_or_insert_with(|| spawn_video(self.s.shared.clone(), self.s.emit.clone(), self.s.wake.clone()));
        match tx.try_send((data, codec, key)) {
            Ok(()) => self.waiting_for_key = false,
            // The decoder cannot keep up. Skip ahead instead of building up delay.
            Err(TrySendError::Full(_)) => self.waiting_for_key = true,
            Err(TrySendError::Disconnected(_)) => self.s.shared.decoder_failed.store(true, Relaxed),
        }
    }

    fn audio(&mut self, data: Arc<[u8]>) {
        let tx = self.tx_audio.get_or_insert_with(|| spawn_audio(self.s.shared.clone(), self.title.clone()));
        // A full queue means playback runs behind; dropping keeps sound in step with the picture.
        let _ = tx.try_send(data);
    }

    fn host_message(&mut self, d: &[u8], binary: bool) -> Result<(), Stop> {
        if !binary {
            match d {
                b"display-configuration-changed" => {
                    return Err(Stop::Lost { reason: String::new(), was_live: true });
                }
                // Reconnecting here would throw the other viewer out again, and so on.
                b"session-replaced" | b"direction-switched" => {
                    return Err(Stop::Final(End::Failed {
                        title: t!("Disconnected", "Frånkopplad").into(),
                        detail: t!("Another device took over the session.", "En annan enhet tog över sessionen.")
                            .into(),
                    }));
                }
                _ => return Ok(()),
            }
        }
        match decode_host(d) {
            Some(HostMsg::CursorEmbedded(b)) => (self.s.emit)(Event::CursorEmbedded(b)),
            Some(HostMsg::Cursor(c)) => (self.s.emit)(Event::Cursor(c)),
            Some(HostMsg::Clipboard(t)) => (self.s.emit)(Event::Clipboard(t)),
            Some(HostMsg::FetchClipboard) => self.fetch_clipboard(Event::Clipboard),
            None => {}
        }
        Ok(())
    }

    // ---- input ----

    fn send_input(&mut self, data: &[u8], binary: bool) -> bool {
        self.open[0] && self.rtc.channel(self.input).is_some_and(|mut c| c.write(binary, data).unwrap_or(false))
    }

    fn input_due(&self) -> Option<Instant> {
        if self.pending_move.is_some() {
            return Some(self.last_move? + MOVE_INTERVAL);
        }
        let (_, at, n) = self.settle?;
        Some(at + Duration::from_millis(SETTLE[n]))
    }

    fn flush_input(&mut self) {
        if let Some(rx) = &self.clipboard {
            if matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                return;
            }
            self.clipboard = None;
        }
        while let Some(c) = self.s.queue.pop_front() {
            match c {
                Cmd::Move { x, y, mods, dragging } => {
                    self.pending_move = Some(Move { x, y, mods, dragging });
                    continue;
                }
                Cmd::Button { down, button, x, y, mods } => {
                    // The button carries its position. Only the end of a drag path matters before it.
                    if self.pending_move.is_some_and(|m| m.dragging) {
                        self.flush_move(true);
                    }
                    self.pending_move = None;
                    self.settle = None;
                    self.unconfirmed = None;
                    self.seq = next_seq(self.seq);
                    let m = wire::button(down, button, x, y, mods, self.seq);
                    self.send_input(&m, true);
                }
                Cmd::Wheel { x, y, dx, dy, mods } => {
                    self.confirm_position();
                    self.send_input(&wire::wheel(x, y, dx, dy, mods), true);
                }
                Cmd::Key { down, code, mods, repeat } => {
                    self.confirm_position();
                    if let Some(m) = wire::key(down, &code, mods, repeat) {
                        self.send_input(&m, true);
                    }
                }
                Cmd::SetClipboard(text) => {
                    let (tx, rx) = mpsc::channel();
                    let (ep, wake) = (self.ep.clone(), self.s.wake.clone());
                    thread::spawn(move || {
                        let body = json!({ "text": text });
                        let _ = api(&ep, "POST", "/api/clipboard", Some(&body), Duration::from_secs(4));
                        let _ = tx.send(());
                        wake.signal();
                    });
                    self.clipboard = Some(rx);
                    return;
                }
                Cmd::CheckClipboard => self.fetch_clipboard(Event::ClipboardIs),
                Cmd::Reconfigure(_) | Cmd::Stop => {}
            }
        }
        self.flush_move(false);
        let now = Instant::now();
        if let Some((m, at, n)) = self.settle
            && self.pending_move.is_none()
            && now >= at + Duration::from_millis(SETTLE[n])
        {
            self.write_move(m, false);
            self.settle = (n + 1 < SETTLE.len()).then_some((m, at, n + 1));
        }
    }

    fn flush_move(&mut self, force: bool) {
        let now = Instant::now();
        let wait = self.last_move.is_some_and(|t| now - t < MOVE_INTERVAL);
        if wait && !force {
            return;
        }
        if let Some(m) = self.pending_move.take() {
            let reliable = m.dragging || !self.open[1];
            self.write_move(m, reliable);
            self.last_move = Some(now);
            self.settle = (!reliable).then_some((m, now, 0));
        }
    }

    /// Makes sure the host has the current position before input that depends on it.
    fn confirm_position(&mut self) {
        self.settle = None;
        if let Some(m) = self.pending_move.take().or(self.unconfirmed) {
            self.write_move(m, true);
        }
    }

    fn write_move(&mut self, m: Move, reliable: bool) {
        self.seq = next_seq(self.seq);
        let data = wire::moved(m.x, m.y, m.mods, self.seq);
        if reliable {
            self.send_input(&data, true);
            self.unconfirmed = None;
        } else {
            if let Some(mut c) = self.rtc.channel(self.mouse) {
                let _ = c.write(true, &data);
            }
            self.unconfirmed = Some(m);
        }
    }
}

fn next_seq(s: u32) -> u32 {
    s.wrapping_add(1).max(1)
}

fn spawn_video(shared: Arc<Shared>, emit: Emit, wake: Arc<Wake>) -> SyncSender<Packet> {
    let (tx, rx) = mpsc::sync_channel::<Packet>(12);
    thread::Builder::new()
        .name("video".into())
        .spawn(move || {
            let mut dec: Option<VideoDecoder> = None;
            let mut hw = true;
            let mut errors = 0;
            for (data, codec, key) in rx {
                if dec.as_ref().is_none_or(|d| d.codec != codec) {
                    dec = match VideoDecoder::new(codec, hw) {
                        Ok(d) => Some(d),
                        Err(e) => {
                            emit(Event::Notice(e));
                            shared.decoder_failed.store(true, Relaxed);
                            wake.signal();
                            return;
                        }
                    };
                }
                let d = dec.as_mut().unwrap();
                let t0 = Instant::now();
                match d.decode(&data) {
                    Ok(Some(f)) => {
                        errors = 0;
                        let us = t0.elapsed().as_micros() as u32;
                        let old = shared.decode_us.load(Relaxed);
                        shared.decode_us.store(if old == 0 { us } else { (old * 7 + us) / 8 }, Relaxed);
                        shared.hardware.store(d.in_hardware, Relaxed);
                        *shared.frame.lock().unwrap() = Some(f);
                        if shared.decoded.fetch_add(1, Relaxed) == 0 || key {
                            wake.signal();
                        }
                        emit(Event::Frame);
                    }
                    Ok(None) => {}
                    Err(_) => {
                        errors += 1;
                        shared.need_keyframe.store(true, Relaxed);
                        // The GPU may refuse this stream. Continue in software.
                        if errors >= 3 && hw {
                            (hw, errors, dec) = (false, 0, None);
                        } else if errors >= 10 {
                            shared.decoder_failed.store(true, Relaxed);
                            wake.signal();
                            return;
                        }
                    }
                }
            }
        })
        .expect("spawn thread");
    tx
}

fn spawn_audio(shared: Arc<Shared>, title: String) -> SyncSender<Arc<[u8]>> {
    let (tx, rx) = mpsc::sync_channel::<Arc<[u8]>>(8);
    thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            let Ok(mut dec) = AudioDecoder::new() else { return };
            let mut out: Option<AudioOut> = None;
            let mut retry_at = Instant::now();
            let mut pcm = Vec::new();
            for data in rx {
                if shared.muted.load(Relaxed) {
                    out = None;
                    continue;
                }
                dec.decode(&data, &mut pcm);
                if out.is_none() && Instant::now() >= retry_at {
                    out = AudioOut::open(&title);
                    retry_at = Instant::now() + Duration::from_secs(3);
                }
                if !pcm.is_empty() && out.as_mut().is_some_and(|o| !o.write(&pcm)) {
                    out = None;
                }
            }
        })
        .expect("spawn thread");
    tx
}

#[derive(Debug, PartialEq)]
enum HostMsg {
    CursorEmbedded(bool),
    Cursor(String),
    Clipboard(String),
    FetchClipboard,
}

fn decode_host(d: &[u8]) -> Option<HostMsg> {
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    match *d.first()? {
        0x10 => Some(HostMsg::CursorEmbedded(*d.get(1)? != 0)),
        0x11 => {
            let n = *d.get(1)? as usize;
            Some(HostMsg::Cursor(text(d.get(2..2 + n)?)))
        }
        0x12 => {
            let n = u32::from_le_bytes(d.get(2..6)?.try_into().ok()?) as usize;
            if d[1] & 1 != 0 {
                return Some(HostMsg::FetchClipboard);
            }
            Some(HostMsg::Clipboard(text(d.get(6..)?.get(..n)?)))
        }
        _ => None,
    }
}

/// Binary input messages, all little endian. Mirrors `web/input-sender.js`.
mod wire {
    fn unit(v: f32) -> [u8; 2] {
        // NaN becomes 0 through `max`.
        ((v.clamp(0.0, 1.0) * 65535.0).round() as u16).to_le_bytes()
    }

    pub fn moved(x: f32, y: f32, mods: u8, seq: u32) -> Vec<u8> {
        [&[1, mods][..], &unit(x), &unit(y), &seq.to_le_bytes()].concat()
    }

    pub fn button(down: bool, button: u8, x: f32, y: f32, mods: u8, seq: u32) -> Vec<u8> {
        [&[if down { 2 } else { 3 }, mods, button][..], &unit(x), &unit(y), &seq.to_le_bytes()].concat()
    }

    pub fn wheel(x: f32, y: f32, dx: f32, dy: f32, mods: u8) -> Vec<u8> {
        const PIXELS: u8 = 1;
        const HAS_POSITION: u8 = 2;
        [&[4, mods, PIXELS | HAS_POSITION][..], &unit(x), &unit(y), &dx.to_le_bytes(), &dy.to_le_bytes()].concat()
    }

    pub fn key(down: bool, code: &str, mods: u8, repeat: bool) -> Option<Vec<u8>> {
        let n = u8::try_from(code.len()).ok().filter(|n| *n > 0)?;
        Some([&[if down { 5 } else { 6 }, mods, repeat as u8, n][..], code.as_bytes()].concat())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        assert_eq!(wire::moved(0.0, 1.0, 3, 0x01020304), [1, 3, 0, 0, 0xff, 0xff, 4, 3, 2, 1]);
        assert_eq!(wire::moved(f32::NAN, 9.0, 0, 1)[2..6], [0, 0, 0xff, 0xff]);
        assert_eq!(wire::button(true, 2, 1.0, 0.0, 0, 1), [2, 0, 2, 0xff, 0xff, 0, 0, 1, 0, 0, 0]);
        let w = wire::wheel(0.0, 0.0, 0.0, 1.0, 2);
        assert_eq!((w.len(), &w[..3], &w[11..]), (15, &[4, 2, 3][..], &1f32.to_le_bytes()[..]));
        assert_eq!(wire::key(false, "KeyA", 1, false).unwrap(), b"\x06\x01\x00\x04KeyA");
        assert!(wire::key(true, "", 0, false).is_none());
    }

    #[test]
    fn host_messages() {
        assert_eq!(decode_host(&[0x10, 1]), Some(HostMsg::CursorEmbedded(true)));
        assert_eq!(decode_host(b"\x11\x04text"), Some(HostMsg::Cursor("text".into())));
        assert_eq!(decode_host(b"\x11\x09text"), None);
        assert_eq!(decode_host(b"\x12\x00\x02\x00\x00\x00hi"), Some(HostMsg::Clipboard("hi".into())));
        assert_eq!(decode_host(b"\x12\x01\x02\x00\x00\x00"), Some(HostMsg::FetchClipboard));
        assert_eq!(decode_host(b"\x12\x00\xff\xff\xff\xffhi"), None);
        assert_eq!(decode_host(&[]), None);
    }

    #[test]
    fn stereo_is_requested_once() {
        let sdp = "m=audio 9 X 111\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10\r\na=mid:1\r\n";
        let out = opus_stereo(sdp);
        assert!(out.contains("a=fmtp:111 minptime=10;stereo=1\r\n"));
        assert_eq!(opus_stereo(&out), out);
    }

    #[test]
    fn virtual_displays_match_the_viewer() {
        let mut d = parse_display(&json!({"id": "v", "width": 1920, "height": 1080, "isVirtual": true})).unwrap();
        let p = Params {
            ep: Endpoint::default(),
            display: None,
            data_saver: false,
            codec: CodecPref::Auto,
            client_id: String::new(),
            screen: (2880, 1800),
            scale: 2.0,
            hz: 60,
            take_over: false,
        };
        let mut info = HostInfo { platform: "linux".into(), ..Default::default() };
        assert_eq!(virtual_mode(&info, &d, &p), Some(json!({"width": 1440, "height": 900, "hiDPI": true})));
        info.platform = "windows".into();
        assert_eq!(virtual_mode(&info, &d, &p), Some(json!({"width": 2880, "height": 1800, "hiDPI": false})));
        d.is_virtual = false;
        assert_eq!(virtual_mode(&info, &d, &p), None);
    }
}
