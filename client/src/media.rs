//! Decoding with the system's FFmpeg and audio output through PulseAudio/PipeWire.
//!
//! The libraries are opened at run time, so one small binary works with FFmpeg 4.4 to 8. Only
//! the leading fields of `AVFrame` and `AVPacket` are read directly; they have the same layout in
//! all of those versions. Everything else goes through exported functions and `AVOption`s.

use libloading::Library;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    H265,
}

impl Codec {
    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::H265 => "HEVC",
        }
    }
}

type P = *mut c_void;

#[repr(C)]
struct AvFrame {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
}

#[repr(C)]
struct AvPacket {
    buf: P,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: c_int,
}

/// Leading fields of `AVOption`.
#[repr(C)]
struct AvOption {
    name: *const c_char,
    help: *const c_char,
    offset: c_int,
}

macro_rules! library {
    ($name:ident { $($f:ident: fn($($a:ty),*) $(-> $r:ty)?;)* }) => {
        #[allow(non_snake_case)]
        struct $name { $($f: unsafe extern "C" fn($($a),*) $(-> $r)?,)* }
        impl $name {
            /// Looks each symbol up in the given libraries, which are kept open forever.
            unsafe fn load(libs: Vec<Library>) -> Option<$name> {
                unsafe {
                    let out = $name { $($f: {
                        let name = concat!(stringify!($f), "\0").as_bytes();
                        *libs.iter().find_map(|l| l.get(name).ok())?
                    },)* };
                    libs.into_iter().for_each(std::mem::forget);
                    Some(out)
                }
            }
        }
    };
}

library!(Av {
    avcodec_find_decoder_by_name: fn(*const c_char) -> P;
    avcodec_alloc_context3: fn(P) -> P;
    avcodec_free_context: fn(*mut P);
    avcodec_open2: fn(P, P, *mut P) -> c_int;
    avcodec_send_packet: fn(P, *const AvPacket) -> c_int;
    avcodec_receive_frame: fn(P, *mut AvFrame) -> c_int;
    av_packet_alloc: fn() -> *mut AvPacket;
    av_packet_free: fn(*mut *mut AvPacket);
    av_new_packet: fn(*mut AvPacket, c_int) -> c_int;
    av_frame_alloc: fn() -> *mut AvFrame;
    av_frame_free: fn(*mut *mut AvFrame);
    av_opt_set: fn(P, *const c_char, *const c_char, c_int) -> c_int;
    av_opt_find: fn(P, *const c_char, *const c_char, c_int, c_int) -> *const AvOption;
    av_get_pix_fmt_name: fn(c_int) -> *const c_char;
    av_hwdevice_find_type_by_name: fn(*const c_char) -> c_int;
    av_hwdevice_ctx_create: fn(*mut P, c_int, *const c_char, P, c_int) -> c_int;
    av_hwframe_transfer_data: fn(*mut AvFrame, *const AvFrame, c_int) -> c_int;
    av_buffer_ref: fn(P) -> P;
    av_buffer_unref: fn(*mut P);
    av_log_set_level: fn(c_int);
});

library!(Pulse {
    pa_simple_new: fn(*const c_char, *const c_char, c_int, *const c_char, *const c_char, *const PaSpec, P, *const PaBufferAttr, *mut c_int) -> P;
    pa_simple_write: fn(P, *const c_void, usize, *mut c_int) -> c_int;
    pa_simple_free: fn(P);
});

library!(Va {
    vaInitialize: fn(P, *mut c_int, *mut c_int) -> c_int;
    vaTerminate: fn(P) -> c_int;
    vaMaxNumEntrypoints: fn(P) -> c_int;
    vaQueryConfigEntrypoints: fn(P, c_int, *mut c_int, *mut c_int) -> c_int;
    vaSetInfoCallback: fn(P, P, P) -> P;
    vaSetErrorCallback: fn(P, P, P) -> P;
    vaGetDisplayDRM: fn(c_int) -> P;
});

#[repr(C)]
struct PaSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

fn open(names: &[&str]) -> Option<Vec<Library>> {
    names.iter().map(|n| unsafe { Library::new(n).ok() }).collect()
}

fn av() -> Option<&'static Av> {
    static AV: OnceLock<Option<Av>> = OnceLock::new();
    AV.get_or_init(|| {
        // avcodec and avutil major versions that belong together, newest first.
        for (codec, util) in [(62, 60), (61, 59), (60, 58), (59, 57), (58, 56)] {
            let names = [format!("libavutil.so.{util}"), format!("libavcodec.so.{codec}")];
            let Some(libs) = open(&[&names[0], &names[1]]) else { continue };
            if let Some(av) = unsafe { Av::load(libs) } {
                unsafe { (av.av_log_set_level)(-8) };
                return Some(av);
            }
        }
        None
    })
    .as_ref()
}

fn missing_ffmpeg() -> String {
    t!(
        "FFmpeg (libavcodec) is missing. Install your distribution's ffmpeg package.",
        "FFmpeg (libavcodec) saknas. Installera paketet ffmpeg från din distribution."
    )
    .into()
}

/// Hardware decoding available on this machine.
#[derive(Clone, Debug)]
pub struct Hardware {
    kind: &'static CStr,
    device: Option<CString>,
    pub h264: bool,
    pub h265: bool,
}

/// Probes the GPU once. Takes a moment the first time.
pub fn hardware() -> Option<&'static Hardware> {
    static HW: OnceLock<Option<Hardware>> = OnceLock::new();
    HW.get_or_init(|| {
        if std::env::var_os("TAILREMOTE_SOFTWARE_DECODE").is_some() {
            return None;
        }
        let av = av()?;
        for n in 128..136 {
            let path = format!("/dev/dri/renderD{n}");
            let Some((h264, h265)) = probe_vaapi(&path) else { continue };
            let hw = Hardware { kind: c"vaapi", device: CString::new(path).ok(), h264, h265 };
            if (h264 || h265) && HwDevice::create(av, &hw).is_some() {
                return Some(hw);
            }
        }
        if std::path::Path::new("/dev/nvidiactl").exists() {
            // Every NVIDIA GPU with a supported driver decodes both.
            let hw = Hardware { kind: c"cuda", device: None, h264: true, h265: true };
            if HwDevice::create(av, &hw).is_some() {
                return Some(hw);
            }
        }
        None
    })
    .as_ref()
}

/// Whether the VA-API device decodes H.264 High and HEVC Main.
fn probe_vaapi(path: &str) -> Option<(bool, bool)> {
    use std::os::fd::AsRawFd;
    const HEVC_MAIN: c_int = 17;
    const H264_HIGH: c_int = 7;
    const DECODE: c_int = 1;
    let file = std::fs::OpenOptions::new().read(true).write(true).open(path).ok()?;
    static VA: OnceLock<Option<Va>> = OnceLock::new();
    let va = VA.get_or_init(|| unsafe { Va::load(open(&["libva.so.2", "libva-drm.so.2"])?) }).as_ref()?;
    unsafe {
        let dpy = (va.vaGetDisplayDRM)(file.as_raw_fd());
        if dpy.is_null() {
            return None;
        }
        (va.vaSetInfoCallback)(dpy, null_mut(), null_mut());
        (va.vaSetErrorCallback)(dpy, null_mut(), null_mut());
        let (mut major, mut minor) = (0, 0);
        let ready = (va.vaInitialize)(dpy, &mut major, &mut minor) == 0;
        let decodes = |profile| {
            let mut list = vec![0; (va.vaMaxNumEntrypoints)(dpy).max(1) as usize];
            let mut n = 0;
            (va.vaQueryConfigEntrypoints)(dpy, profile, list.as_mut_ptr(), &mut n) == 0
                && list.iter().take(n.max(0) as usize).any(|e| *e == DECODE)
        };
        let out = ready.then(|| (decodes(H264_HIGH), decodes(HEVC_MAIN)));
        (va.vaTerminate)(dpy);
        out
    }
}

struct HwDevice(&'static Av, P);

impl HwDevice {
    fn create(av: &'static Av, hw: &Hardware) -> Option<HwDevice> {
        unsafe {
            let kind = (av.av_hwdevice_find_type_by_name)(hw.kind.as_ptr());
            let device = hw.device.as_ref().map_or(null(), |d| d.as_ptr());
            let mut ctx = null_mut();
            let ok = kind > 0 && (av.av_hwdevice_ctx_create)(&mut ctx, kind, device, null_mut(), 0) >= 0;
            ok.then_some(HwDevice(av, ctx))
        }
    }
}

impl Drop for HwDevice {
    fn drop(&mut self) {
        unsafe { (self.0.av_buffer_unref)(&mut self.1) }
    }
}

/// A decoded frame in system memory.
pub struct Frame(&'static Av, *mut AvFrame);
unsafe impl Send for Frame {}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Layout {
    /// Y, U and V planes.
    I420 { full_range: bool },
    /// Y plane and interleaved UV plane.
    Nv12,
}

impl Frame {
    fn new(av: &'static Av) -> Frame {
        let f = unsafe { (av.av_frame_alloc)() };
        assert!(!f.is_null(), "out of memory");
        Frame(av, f)
    }
    fn raw(&self) -> &AvFrame {
        unsafe { &*self.1 }
    }
    pub fn size(&self) -> (i32, i32) {
        (self.raw().width, self.raw().height)
    }
    fn format(&self) -> &str {
        let n = unsafe { (self.0.av_get_pix_fmt_name)(self.raw().format) };
        if n.is_null() { "" } else { unsafe { CStr::from_ptr(n) }.to_str().unwrap_or("") }
    }
    pub fn layout(&self) -> Option<Layout> {
        match self.format() {
            "yuv420p" => Some(Layout::I420 { full_range: false }),
            "yuvj420p" => Some(Layout::I420 { full_range: true }),
            "nv12" => Some(Layout::Nv12),
            _ => None,
        }
    }
    /// Bytes of a plane with `rows` rows, and its stride.
    pub fn plane(&self, i: usize, rows: i32) -> Option<(&[u8], i32)> {
        let f = self.raw();
        let (data, stride) = (f.data[i], f.linesize[i]);
        if data.is_null() || stride <= 0 || rows <= 0 {
            return None;
        }
        Some((unsafe { std::slice::from_raw_parts(data, (stride * rows) as usize) }, stride))
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { (self.0.av_frame_free)(&mut self.1) }
    }
}

struct Context {
    av: &'static Av,
    ctx: P,
    pkt: *mut AvPacket,
}

impl Context {
    fn open(names: &[&CStr], opts: &[(&CStr, &CStr)], hw: Option<&HwDevice>) -> Result<Context, String> {
        let av = av().ok_or_else(missing_ffmpeg)?;
        unsafe {
            let codec =
                names.iter().map(|n| (av.avcodec_find_decoder_by_name)(n.as_ptr())).find(|c| !c.is_null()).ok_or_else(
                    || {
                        format!(
                            "{} {}",
                            t!("Your FFmpeg cannot decode", "Din FFmpeg kan inte avkoda"),
                            names[0].to_string_lossy()
                        )
                    },
                )?;
            let c = Context { av, ctx: (av.avcodec_alloc_context3)(codec), pkt: (av.av_packet_alloc)() };
            if c.ctx.is_null() || c.pkt.is_null() {
                return Err("out of memory".into());
            }
            for (k, v) in opts {
                (av.av_opt_set)(c.ctx, k.as_ptr(), v.as_ptr(), 0);
            }
            if let Some(hw) = hw {
                // `hw_device_ctx` has no option of its own but sits right before `hwaccel_flags`
                // in every FFmpeg version. With it set, FFmpeg picks the hardware format itself
                // and falls back to software when the stream is unsupported.
                let o = (av.av_opt_find)(c.ctx, c"hwaccel_flags".as_ptr(), null(), 0, 0);
                if !o.is_null() {
                    let slot = (*o).offset as usize - size_of::<P>();
                    if slot.is_multiple_of(align_of::<P>()) {
                        *(c.ctx.cast::<u8>().add(slot) as *mut P) = (av.av_buffer_ref)(hw.1);
                    }
                }
            }
            if (av.avcodec_open2)(c.ctx, codec, null_mut()) < 0 {
                return Err(t!("The decoder could not start.", "Avkodaren kunde inte starta.").into());
            }
            Ok(c)
        }
    }

    fn send(&mut self, data: &[u8]) -> bool {
        unsafe {
            if (self.av.av_new_packet)(self.pkt, data.len() as c_int) < 0 {
                return false;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), (*self.pkt).data, data.len());
            let ok = (self.av.avcodec_send_packet)(self.ctx, self.pkt) >= 0;
            // Drops the reference this packet holds, the decoder keeps its own.
            (self.av.av_buffer_unref)(&raw mut (*self.pkt).buf);
            (*self.pkt).data = null_mut();
            (*self.pkt).size = 0;
            ok
        }
    }

    fn receive(&mut self) -> Option<Frame> {
        let f = Frame::new(self.av);
        (unsafe { (self.av.avcodec_receive_frame)(self.ctx, f.1) } >= 0).then_some(f)
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        unsafe {
            (self.av.avcodec_free_context)(&mut self.ctx);
            (self.av.av_packet_free)(&mut self.pkt);
        }
    }
}

pub struct VideoDecoder {
    ctx: Context,
    /// True once a frame has come from the GPU.
    pub in_hardware: bool,
    pub codec: Codec,
}

impl VideoDecoder {
    pub fn new(codec: Codec, use_hw: bool) -> Result<VideoDecoder, String> {
        let hw = hardware().filter(|h| {
            use_hw
                && match codec {
                    Codec::H264 => h.h264,
                    Codec::H265 => h.h265,
                }
        });
        let device = av().zip(hw).and_then(|(av, h)| HwDevice::create(av, h));
        let names: &[&CStr] = match codec {
            Codec::H264 => &[c"h264", c"libopenh264"],
            Codec::H265 => &[c"hevc"],
        };
        // Slice threads add no delay, unlike frame threads.
        let threads = if device.is_some() { c"1" } else { c"auto" };
        let opts = [(c"flags", c"low_delay"), (c"thread_type", c"slice"), (c"threads", threads)];
        let ctx = Context::open(names, &opts, device.as_ref())?;
        Ok(VideoDecoder { ctx, in_hardware: false, codec })
    }

    /// Decodes one access unit and returns the newest finished frame.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Frame>, String> {
        if !self.ctx.send(data) {
            return Err("decode".into());
        }
        let mut newest = None;
        while let Some(f) = self.ctx.receive() {
            newest = Some(f);
        }
        let Some(mut f) = newest else { return Ok(None) };
        self.in_hardware = matches!(f.format(), "vaapi" | "cuda");
        if self.in_hardware {
            let copy = Frame::new(self.ctx.av);
            if unsafe { (self.ctx.av.av_hwframe_transfer_data)(copy.1, f.1, 0) } < 0 {
                return Err("transfer".into());
            }
            // The copy has the size of the hardware surface; keep the visible size.
            unsafe {
                (*copy.1).width = f.raw().width;
                (*copy.1).height = f.raw().height;
            }
            f = copy;
        }
        if f.layout().is_none() {
            return Err(format!("{}: {}", t!("Unsupported picture format", "Bildformatet stöds inte"), f.format()));
        }
        Ok(Some(f))
    }
}

pub struct AudioDecoder(Context);

impl AudioDecoder {
    pub fn new() -> Result<AudioDecoder, String> {
        Context::open(&[c"opus", c"libopus"], &[(c"ar", c"48000")], None).map(AudioDecoder)
    }

    /// Decodes a packet to interleaved 48 kHz stereo.
    pub fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) {
        const S16: c_int = 1;
        const FLOAT: c_int = 3;
        const FLOAT_PLANAR: c_int = 8;
        out.clear();
        if !self.0.send(data) {
            return;
        }
        while let Some(f) = self.0.receive() {
            let r = f.raw();
            let n = r.nb_samples.max(0) as usize;
            let (l, rt) = (r.data[0], r.data[1]);
            if l.is_null() {
                continue;
            }
            unsafe {
                match r.format {
                    FLOAT_PLANAR => {
                        let l = std::slice::from_raw_parts(l as *const f32, n);
                        let rt = if rt.is_null() { l } else { std::slice::from_raw_parts(rt as *const f32, n) };
                        out.extend(l.iter().zip(rt).flat_map(|(a, b)| [*a, *b]));
                    }
                    FLOAT => out.extend_from_slice(std::slice::from_raw_parts(l as *const f32, n * 2)),
                    S16 => out
                        .extend(std::slice::from_raw_parts(l as *const i16, n * 2).iter().map(|s| *s as f32 / 32768.0)),
                    _ => {}
                }
            }
        }
    }
}

pub struct AudioOut(&'static Pulse, P);

impl AudioOut {
    pub fn open(title: &str) -> Option<AudioOut> {
        static PULSE: OnceLock<Option<Pulse>> = OnceLock::new();
        let pa = PULSE.get_or_init(|| unsafe { Pulse::load(open(&["libpulse-simple.so.0"])?) }).as_ref()?;
        const PLAYBACK: c_int = 1;
        const FLOAT32LE: c_int = 5;
        const BYTES_PER_MS: u32 = 48 * 2 * 4;
        let spec = PaSpec { format: FLOAT32LE, rate: 48000, channels: 2 };
        let attr = PaBufferAttr {
            maxlength: 120 * BYTES_PER_MS,
            tlength: 40 * BYTES_PER_MS,
            prebuf: 20 * BYTES_PER_MS,
            minreq: u32::MAX,
            fragsize: u32::MAX,
        };
        let title = CString::new(title.replace('\0', "")).ok()?;
        let s = unsafe {
            (pa.pa_simple_new)(
                null(),
                c"TailRemote".as_ptr(),
                PLAYBACK,
                null(),
                title.as_ptr(),
                &spec,
                null_mut(),
                &attr,
                null_mut(),
            )
        };
        (!s.is_null()).then(|| AudioOut(pa, s))
    }

    /// Blocks until there is room. Returns false when the sound server is gone.
    pub fn write(&mut self, samples: &[f32]) -> bool {
        unsafe { (self.0.pa_simple_write)(self.1, samples.as_ptr().cast(), size_of_val(samples), null_mut()) >= 0 }
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        unsafe { (self.0.pa_simple_free)(self.1) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Runs against whichever FFmpeg is installed; also verifies the option-based offset trick.
    #[test]
    fn hw_device_slot_is_null_by_default() {
        let c = Context::open(&[c"h264"], &[], None).unwrap();
        unsafe {
            let o = (c.av.av_opt_find)(c.ctx, c"hwaccel_flags".as_ptr(), null(), 0, 0);
            assert!(!o.is_null());
            let off = (*o).offset as usize;
            assert_eq!(off % 8, 0);
            assert!((*(c.ctx.cast::<u8>().add(off - 8) as *const P)).is_null());
        }
    }

    #[test]
    fn missing_sound_server_is_harmless() {
        // No other test uses the environment or the sound server.
        unsafe { std::env::set_var("PULSE_SERVER", "unix:/nonexistent") };
        assert!(AudioOut::open("test").is_none());
    }

    #[test]
    fn garbage_does_not_decode() {
        let mut d = VideoDecoder::new(Codec::H264, false).unwrap();
        assert!(!matches!(d.decode(&[0, 0, 0, 1, 0x65, 1, 2, 3]), Ok(Some(_))));
        let mut a = AudioDecoder::new().unwrap();
        let mut out = vec![];
        // A 20 ms fullband CELT stereo packet with silence.
        a.decode(&[0xfc, 0xff, 0xfe], &mut out);
        assert_eq!(out.len(), 960 * 2);
    }
}
