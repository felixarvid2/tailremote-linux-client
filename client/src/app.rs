//! The application window: the list of computers, dialogs and the window frame.

use crate::Ev;
use crate::discover::{self, Device, Route, Scan, Tailnet};
use crate::gfx::{Gfx, Rect, Texture, Weight::*, fade, mix, rgb, rgba};
use crate::grab::Grab;
use crate::net::{Endpoint, clean_token};
use crate::remote::{Act, Phase, Remote};
use crate::session::{self, End, Event, Params};
use crate::store::Store;
use crate::ui::{self, Edit, Field, Icon, Ui, id};
use copypasta::ClipboardProvider;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::EventLoopProxy;
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, ResizeDirection, Window};

pub const HEADER: f32 = 44.0;
const FOOTER: f32 = 40.0;
const RESCAN: Duration = Duration::from_secs(12);
const TOAST: Duration = Duration::from_millis(3200);

enum Ask {
    Token,
    Reverse,
    Failed { title: String, detail: String },
}

struct Dialog {
    device: Device,
    ask: Ask,
    field: Field,
}

/// How the window is framed.
#[derive(Clone, Copy)]
pub struct Frame {
    /// The desktop expects windows to bring their own buttons.
    pub buttons: bool,
    /// The surface has transparency, so corners can be rounded.
    pub alpha: bool,
}

pub struct App {
    pub ui: Ui,
    // Before `window`, as both use its surface.
    grab: Option<Grab>,
    clipboard: Option<Box<dyn ClipboardProvider>>,
    pub window: Arc<Window>,
    proxy: EventLoopProxy<Ev>,
    frame: Frame,
    store: Store,
    devices: Vec<Device>,
    tailnet: Tailnet,
    scanning: bool,
    last_scan: Option<Instant>,
    field: Field,
    field_focused: bool,
    selected: Option<usize>,
    scroll: f32,
    scroll_max: f32,
    columns: usize,
    dialog: Option<Dialog>,
    remote: Option<Box<Remote>>,
    generation: u64,
    thumbs: HashMap<String, Texture>,
    toasts: Vec<(String, Instant)>,
    mods: ModifiersState,
    last_press: Option<(Instant, (f32, f32))>,
    focused: bool,
    shown_cursor: Option<Option<CursorIcon>>,
    pub quit: bool,
    last_draw: Instant,
}

fn os_label(os: &str) -> &str {
    match os.to_ascii_lowercase().as_str() {
        "macos" | "darwin" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        _ => os,
    }
}

impl App {
    pub fn new(
        gfx: Gfx,
        window: Arc<Window>,
        proxy: EventLoopProxy<Ev>,
        frame: Frame,
        clipboard: Option<Box<dyn ClipboardProvider>>,
    ) -> App {
        let store = Store::load();
        let mut app = App {
            ui: Ui::new(gfx),
            grab: Grab::new(&window),
            clipboard,
            window,
            proxy,
            frame,
            devices: store.recent.iter().map(|r| r.device.clone()).collect(),
            store,
            tailnet: Tailnet::Unknown,
            scanning: false,
            last_scan: None,
            field: Field::default(),
            field_focused: false,
            selected: None,
            scroll: 0.0,
            scroll_max: 0.0,
            columns: 1,
            dialog: None,
            remote: None,
            generation: 0,
            thumbs: HashMap::new(),
            toasts: vec![],
            mods: ModifiersState::empty(),
            last_press: None,
            focused: true,
            shown_cursor: None,
            quit: false,
            last_draw: Instant::now(),
        };
        app.scan();
        app
    }

    pub fn toast(&mut self, s: impl Into<String>) {
        self.toasts.push((s.into(), Instant::now()));
        self.window.request_redraw();
    }

    fn scan(&mut self) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        let known = self.store.recent.iter().map(|r| r.device.clone()).collect();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let _ = proxy.send_event(Ev::Scan(discover::scan(known)));
        });
    }

    // ---- connecting ----

    /// Connects to something the user typed or passed on the command line.
    pub fn open_address(&mut self, s: &str) {
        let Some(mut ep) = Endpoint::parse(s) else {
            self.toast(t!("That is not a valid address", "Det är ingen giltig adress"));
            return;
        };
        let known = self.devices.iter().find(|d| d.ep.same_host(&ep)).cloned();
        if let Some(k) = &known
            && ep.token.is_empty()
        {
            ep.token = k.ep.token.clone();
        }
        let name = known.as_ref().map_or(ep.host.clone(), |k| k.name.clone());
        let os = known.map_or(String::new(), |k| k.os);
        self.connect(Device { ep, name, os, online: false, latency_ms: None, route: Route::Unknown }, false);
    }

    fn connect(&mut self, device: Device, take_over: bool) {
        self.close_remote();
        self.dialog = None;
        self.selected = None;
        self.field_focused = false;
        self.field = Field::default();
        self.generation += 1;
        let monitor = self.window.current_monitor();
        let screen = monitor.as_ref().map_or((0, 0), |m| (m.size().width, m.size().height));
        let hz = monitor.and_then(|m| m.refresh_rate_millihertz()).map_or(60, |r| (r + 500) / 1000);
        let params = Params {
            ep: device.ep.clone(),
            display: self.store.find(&device.ep).and_then(|r| r.display.clone()),
            data_saver: self.store.data_saver,
            codec: self.store.codec,
            client_id: self.store.client_id.clone(),
            screen,
            scale: self.window.scale_factor(),
            hz,
            take_over,
        };
        let (proxy, generation) = (self.proxy.clone(), self.generation);
        let emit = Arc::new(move |e| {
            let _ = proxy.send_event(Ev::Session(generation, e));
        });
        let handle = session::start(params.clone(), self.store.muted, emit);
        self.window.set_title(&format!("{} – TailRemote", device.name));
        self.remote = Some(Box::new(Remote::new(device, params, handle)));
        self.window.request_redraw();
    }

    /// Goes back to the list, keeping a small picture of the last frame.
    fn close_remote(&mut self) -> Option<Box<Remote>> {
        let mut r = self.remote.take()?;
        r.release_all();
        if let Some(t) = self.ui.g.thumbnail()
            && let Some(old) = self.thumbs.insert(r.device.ep.authority(), t)
        {
            self.ui.g.free(old);
        }
        self.ui.g.clear_picture();
        self.window.set_fullscreen(None);
        self.window.set_title("TailRemote");
        self.last_scan = None;
        self.window.request_redraw();
        Some(r)
    }

    pub fn shutdown(&mut self) {
        if let Some(g) = &mut self.grab {
            g.set(false);
        }
        if let Some(r) = self.close_remote() {
            self.window.set_visible(false);
            r.handle.finish();
        }
    }

    pub fn event(&mut self, e: Ev) {
        match e {
            Ev::Scan(Scan { tailnet, devices }) => {
                self.scanning = false;
                self.last_scan = Some(Instant::now());
                self.tailnet = tailnet;
                let old = self.selected.and_then(|i| self.devices.get(i)).map(|d| d.ep.clone());
                // Forgotten while the scan was running.
                self.devices = devices.into_iter().filter(|d| d.online || self.store.find(&d.ep).is_some()).collect();
                let rank = |d: &Device| self.store.recent.iter().position(|r| r.device.ep.same_host(&d.ep));
                self.devices.sort_by_key(|d| (!d.online, rank(d).unwrap_or(usize::MAX), d.name.to_lowercase()));
                self.selected = old.and_then(|ep| self.devices.iter().position(|d| d.ep.same_host(&ep)));
                if self.remote.is_none() {
                    self.window.request_redraw();
                }
            }
            Ev::Session(g, e) if g == self.generation => self.session_event(e),
            Ev::Session(..) => {}
        }
    }

    fn session_event(&mut self, e: Event) {
        let Some(r) = &mut self.remote else { return };
        match e {
            Event::Info(info, display) => {
                if !info.name.is_empty() {
                    r.device.name = info.name.clone();
                }
                if !info.platform.is_empty() {
                    r.device.os = info.platform.clone();
                }
                r.info = info;
                r.params.display = Some(display.clone());
                self.window.set_title(&format!("{} – TailRemote", r.device.name));
                self.store.remember(r.device.clone(), Some(display));
            }
            Event::Reconnecting => r.set_phase(Phase::Reconnecting),
            Event::Live => r.set_phase(Phase::Live),
            Event::Frame => {}
            Event::Cursor(name) => r.cursor = name.parse().ok(),
            Event::CursorEmbedded(on) => r.cursor_embedded = on,
            Event::ClipboardIs(text) if !r.is_new_copy(&text) => return,
            Event::Clipboard(text) if text.is_empty() => return,
            Event::Clipboard(text) | Event::ClipboardIs(text) => {
                if let Some(c) = &mut self.clipboard {
                    let _ = c.set_contents(text.clone());
                }
                r.clipboard = Some(text);
                return;
            }
            Event::Stats(s) => r.stats = Some(s),
            Event::Notice(s) => self.toast(s),
            Event::End(end) => {
                let Some(r) = self.close_remote() else { return };
                let ask = match end {
                    End::NeedsToken => Ask::Token,
                    End::ReverseControl => Ask::Reverse,
                    End::Failed { title, detail } => Ask::Failed { title, detail },
                };
                self.ui.set_anim(id("dialog"), 0.0);
                self.dialog = Some(Dialog { device: r.device.clone(), ask, field: Field::default() });
            }
        }
        self.window.request_redraw();
    }

    // ---- input ----

    pub fn window_event(&mut self, e: WindowEvent) {
        match e {
            WindowEvent::CloseRequested => self.quit = true,
            WindowEvent::ScaleFactorChanged { .. } => {}
            WindowEvent::Focused(f) => {
                self.focused = f;
                if !f && let Some(r) = &mut self.remote {
                    r.release_all();
                    // It may have been copied from a menu.
                    r.expect_copy(Duration::ZERO);
                }
            }
            WindowEvent::ModifiersChanged(m) => {
                self.mods = m.state();
                return;
            }
            WindowEvent::CursorMoved { position, .. } => {
                let s = self.ui.g.scale as f64;
                self.ui.mouse = ((position.x / s) as f32, (position.y / s) as f32);
                self.ui.mouse_in = true;
                let edge = self.edge();
                let busy = self.pointer_busy();
                if let Some(r) = &mut self.remote
                    && edge.is_none()
                    && r.moved(self.ui.mouse, busy)
                {
                    // Nothing local reacts to this, so there is nothing to draw.
                    self.apply_cursor();
                    return;
                }
            }
            WindowEvent::CursorLeft { .. } => self.ui.mouse_in = false,
            WindowEvent::MouseInput { state, button, .. } => self.mouse_button(state == ElementState::Pressed, button),
            WindowEvent::MouseWheel { delta, .. } => self.wheel(delta),
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => self.key(event),
            WindowEvent::Occluded(false) | WindowEvent::Resized(_) => {}
            _ => return,
        }
        self.window.request_redraw();
    }

    /// Whether the pointer is over something of ours rather than the remote picture.
    fn pointer_busy(&self) -> bool {
        let Some(r) = &self.remote else { return true };
        self.dialog.is_some() || r.phase != Phase::Live || r.over_controls(self.ui.mouse)
    }

    fn mouse_button(&mut self, down: bool, button: MouseButton) {
        let busy = self.pointer_busy();
        let edge = self.edge();
        if down
            && button == MouseButton::Left
            && let Some(dir) = edge
        {
            let _ = self.window.drag_resize_window(dir);
            return;
        }
        if let Some(r) = &mut self.remote {
            let n = match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                MouseButton::Back => 3,
                MouseButton::Forward => 4,
                MouseButton::Other(_) => return,
            };
            if r.button(down, n, self.ui.mouse, busy) {
                return;
            }
        }
        if button != MouseButton::Left {
            return;
        }
        if down {
            self.ui.pressed = true;
        } else {
            self.ui.released = true;
        }
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        // Browsers scroll about this far per notch.
        let (dx, dy) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (-x * 120.0, -y * 120.0),
            MouseScrollDelta::PixelDelta(p) => {
                let s = self.ui.g.scale;
                (-p.x as f32 / s, -p.y as f32 / s)
            }
        };
        let busy = self.pointer_busy();
        match &mut self.remote {
            Some(r) if !busy => r.wheel(self.ui.mouse, dx, dy),
            Some(_) => {}
            None => self.scroll = (self.scroll + dy * 0.6).clamp(0.0, self.scroll_max),
        }
    }

    fn key(&mut self, e: KeyEvent) {
        let down = e.state == ElementState::Pressed;
        if self.remote.is_some() {
            return self.remote_key(e, down);
        }
        if !down {
            return;
        }
        let ctrl = self.mods.control_key();
        if ctrl && e.physical_key == PhysicalKey::Code(KeyCode::KeyQ) {
            self.quit = true;
            return;
        }
        if let Key::Named(NamedKey::F11) = e.logical_key {
            self.toggle_fullscreen();
            return;
        }
        let in_dialog = self.dialog.is_some();
        match e.logical_key {
            Key::Named(NamedKey::Escape) => {
                if self.dialog.take().is_none() {
                    self.field = Field::default();
                    self.field_focused = false;
                    self.selected = None;
                }
                return;
            }
            Key::Named(NamedKey::Enter) => {
                if !e.repeat {
                    if in_dialog { self.accept_dialog() } else { self.submit() }
                }
                return;
            }
            Key::Named(k @ (NamedKey::Tab | NamedKey::ArrowDown | NamedKey::ArrowUp)) if !in_dialog => {
                let back = k == NamedKey::ArrowUp || self.mods.shift_key();
                let step = if k == NamedKey::Tab { 1 } else { self.columns };
                self.select(step, back);
                return;
            }
            Key::Named(k @ (NamedKey::ArrowLeft | NamedKey::ArrowRight)) if !in_dialog && self.selected.is_some() => {
                self.select(1, k == NamedKey::ArrowLeft);
                return;
            }
            Key::Named(NamedKey::F5) => {
                self.scan();
                return;
            }
            _ => {}
        }
        let paste = ctrl && e.physical_key == PhysicalKey::Code(KeyCode::KeyV);
        let pasted = if paste { self.clipboard.as_mut().and_then(|c| c.get_contents().ok()) } else { None };
        let edit = match e.logical_key {
            Key::Named(NamedKey::ArrowLeft) => Some(Edit::Left),
            Key::Named(NamedKey::ArrowRight) => Some(Edit::Right),
            Key::Named(NamedKey::Home) => Some(Edit::Home),
            Key::Named(NamedKey::End) => Some(Edit::End),
            Key::Named(NamedKey::Backspace) if ctrl => Some(Edit::BackspaceWord),
            Key::Named(NamedKey::Backspace) => Some(Edit::Backspace),
            Key::Named(NamedKey::Delete) => Some(Edit::Delete),
            _ if ctrl && e.physical_key == PhysicalKey::Code(KeyCode::KeyA) => Some(Edit::SelectAll),
            _ => None,
        };
        let typing = !ctrl && !self.mods.alt_key() && !self.mods.super_key();
        let text = pasted.or_else(|| e.text.filter(|_| typing && edit.is_none()).map(|t| t.to_string()));
        let field = match &mut self.dialog {
            Some(d) if matches!(d.ask, Ask::Token) => &mut d.field,
            Some(_) => return,
            None => &mut self.field,
        };
        if let Some(e) = edit {
            field.edit(e);
        } else if let Some(t) = text.filter(|t| t.chars().any(|c| !c.is_control())) {
            field.insert(t.trim_matches(['\n', '\r']));
        } else {
            return;
        }
        if !in_dialog {
            // Typing anywhere starts a search.
            self.field_focused = true;
            self.selected = None;
            self.scroll = 0.0;
        }
    }

    fn remote_key(&mut self, e: KeyEvent, down: bool) {
        let PhysicalKey::Code(code) = e.physical_key else { return };
        let r = self.remote.as_mut().unwrap();
        if down && r.is_shortcut() {
            let act = match code {
                KeyCode::KeyF => Some(Act::Fullscreen),
                KeyCode::KeyQ => Some(Act::Back),
                KeyCode::KeyD => Some(Act::Stats),
                KeyCode::KeyM => Some(Act::Mute),
                _ => None,
            };
            if let Some(a) = act {
                if !e.repeat {
                    r.release_all();
                    self.act(a);
                }
                return;
            }
        }
        if r.phase != Phase::Live {
            if down && code == KeyCode::Escape {
                self.close_remote();
            }
            return;
        }
        if down && !e.repeat && r.is_paste(code, self.store.swap_cmd) {
            // Hand over what was copied here before the remote pastes it.
            let text = self.clipboard.as_mut().and_then(|c| c.get_contents().ok()).filter(|t| !t.is_empty());
            r.offer_clipboard(text);
        }
        r.key(down, code, e.repeat, self.store.swap_cmd);
    }

    fn select(&mut self, step: usize, back: bool) {
        let n = self.shown().len();
        self.selected = match self.selected {
            _ if n == 0 => None,
            None => (!back).then_some(0),
            Some(i) if back => i.checked_sub(step),
            Some(i) => Some((i + step).min(n - 1)),
        };
        self.field_focused = self.selected.is_none();
    }

    /// Indexes of the computers matching what is typed.
    fn shown(&self) -> Vec<usize> {
        let q = self.field.text.trim().to_lowercase();
        let hit = |d: &Device| q.is_empty() || d.name.to_lowercase().contains(&q) || d.ep.origin().contains(&q);
        (0..self.devices.len()).filter(|i| hit(&self.devices[*i])).collect()
    }

    fn submit(&mut self) {
        let shown = self.shown();
        let typed = self.field.text.trim().to_string();
        let pick = self.selected.or((!typed.is_empty() && !shown.is_empty()).then_some(0));
        if let Some(i) = pick.and_then(|i| shown.get(i)) {
            self.connect(self.devices[*i].clone(), false);
        } else if !typed.is_empty() {
            self.open_address(&typed);
        }
    }

    fn accept_dialog(&mut self) {
        let Some(d) = &self.dialog else { return };
        let mut device = d.device.clone();
        let take_over = matches!(d.ask, Ask::Reverse);
        if matches!(d.ask, Ask::Token) {
            let token = clean_token(&d.field.text);
            if token.is_empty() {
                return;
            }
            device.ep.token = token;
        }
        self.connect(device, take_over);
    }

    fn toggle_fullscreen(&mut self) {
        let on = self.window.fullscreen().is_none();
        self.window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
        if let Some(r) = &mut self.remote {
            r.reveal_controls();
        }
    }

    pub fn fullscreen(&self) -> bool {
        self.window.fullscreen().is_some()
    }

    fn act(&mut self, a: Act) {
        match a {
            Act::Back => {
                self.close_remote();
                return;
            }
            Act::Fullscreen => self.toggle_fullscreen(),
            Act::Mute => self.store.muted ^= true,
            Act::Saver => self.store.data_saver ^= true,
            Act::Keys => self.store.grab_keys ^= true,
            Act::Swap => self.store.swap_cmd ^= true,
            Act::Stats | Act::Display(_) => {}
        }
        self.store.save();
        let Some(r) = &mut self.remote else { return };
        r.release_all();
        match a {
            Act::Stats => r.show_stats ^= true,
            Act::Mute => r.set_muted(self.store.muted),
            Act::Saver => {
                r.params.data_saver = self.store.data_saver;
                r.restart();
                self.toast(if self.store.data_saver {
                    t!("Data saver: 30 fps, 3 Mbit/s", "Datasparläge: 30 fps, 3 Mbit/s")
                } else {
                    t!("Full quality", "Full kvalitet")
                });
            }
            Act::Display(d) => {
                r.params.display = Some(d);
                r.restart();
            }
            Act::Keys if self.store.grab_keys => {
                self.toast(t!(
                    "Super, Alt+Tab and the like go to the remote",
                    "Super, Alt+Tab med flera går till fjärrdatorn"
                ));
            }
            Act::Swap if self.store.swap_cmd => {
                self.toast(t!("Ctrl works as ⌘", "Ctrl fungerar som ⌘"));
            }
            _ => {}
        }
        self.window.request_redraw();
    }

    // ---- timing ----

    /// Does periodic work. Returns when to be called again.
    pub fn tick(&mut self) -> Option<Instant> {
        if let Some(g) = &mut self.grab {
            let fs = self.window.fullscreen().is_some();
            let live = self.remote.as_ref().is_some_and(|r| r.phase == Phase::Live);
            g.set(self.focused && live && (fs || self.store.grab_keys));
        }
        let now = Instant::now();
        let mut next = None;
        let mut at = |t: Instant| next = Some(next.map_or(t, |n: Instant| n.min(t)));
        if let Some(t) = self.remote.as_mut().and_then(|r| r.tick(now)) {
            at(t);
        }
        if self.remote.is_none() && self.focused && !self.scanning {
            let due = self.last_scan.map_or(now, |t| t + RESCAN);
            if due <= now { self.scan() } else { at(due) }
        }
        let frame = Duration::from_micros(15_000);
        let draw = if self.ui.animating { Some(self.last_draw + frame) } else { self.ui.wake_at };
        if let Some(d) = draw {
            if d <= now {
                self.ui.wake_at = None;
                self.window.request_redraw();
            } else {
                at(d);
            }
        }
        next
    }

    // ---- drawing ----

    fn framed(&self) -> bool {
        self.window.fullscreen().is_none() && !self.window.is_maximized()
    }

    /// The window edge under the pointer, if it can be dragged.
    fn edge(&self) -> Option<ResizeDirection> {
        use ResizeDirection::*;
        if !self.framed() || !self.frame.buttons || !self.ui.mouse_in {
            return None;
        }
        let ((x, y), (w, h)) = (self.ui.mouse, self.ui.g.logical());
        let (e, c) = (5.0, 14.0);
        if x > e && y > e && x < w - e && y < h - e {
            return None;
        }
        Some(match (x < c, x > w - c, y < c, y > h - c) {
            (true, _, true, _) => NorthWest,
            (_, true, true, _) => NorthEast,
            (true, _, _, true) => SouthWest,
            (_, true, _, true) => SouthEast,
            (true, ..) => West,
            (_, true, ..) => East,
            (_, _, true, _) => North,
            _ => South,
        })
    }

    fn apply_cursor(&mut self) {
        let want = if let Some(d) = self.edge() {
            Some(d.into())
        } else {
            match &self.remote {
                Some(r) if !self.pointer_busy() => r.pointer(self.ui.mouse),
                _ => Some(self.ui.cursor),
            }
        };
        if self.shown_cursor != Some(want) {
            self.window.set_cursor_visible(want.is_some());
            if let Some(c) = want {
                self.window.set_cursor(c);
            }
            self.shown_cursor = Some(want);
        }
    }

    pub fn draw(&mut self) {
        self.last_draw = Instant::now();
        let s = self.window.inner_size();
        self.ui.g.size = (s.width.max(1), s.height.max(1));
        self.ui.g.scale = self.window.scale_factor() as f32;
        self.ui.begin();
        if self.edge().is_some() {
            self.ui.pressed = false;
        }
        if let Some(mut r) = self.remote.take() {
            let act = self.draw_remote(&mut r);
            self.remote = Some(r);
            if let Some(a) = act {
                self.act(a);
            }
        } else {
            self.draw_hub();
        }
        self.draw_toasts();
        self.ui.end();
        let corner = (self.framed() && self.frame.buttons).then_some(if self.frame.alpha { 12.0 } else { 0.0 });
        if let Some(c) = corner {
            let (w, h) = self.ui.g.logical();
            self.ui.g.bordered(Rect::new(0.0, 0.0, w, h), c, fade(ui::INK, 0.0), rgb(0x2c303a));
        }
        self.ui.g.end(corner.filter(|_| self.frame.alpha));
        self.apply_cursor();
    }

    fn draw_remote(&mut self, r: &mut Remote) -> Option<Act> {
        if let Some(f) = r.take_frame() {
            self.ui.g.upload_frame(&f);
        }
        let fs = self.fullscreen();
        let (w, _) = self.ui.g.logical();
        self.ui.g.begin(if fs { rgb(0) } else { rgb(0x060709) });
        let mut act = r.draw_picture(&mut self.ui, fs);
        if !fs {
            let bar = Rect::new(0.0, 0.0, w, HEADER);
            self.ui.g.rect(bar, 0.0, ui::BG);
            let right = self.window_buttons();
            act = act.or(r.draw_controls(&mut self.ui, &self.store, Rect::new(0.0, 0.0, right, HEADER), fs));
            self.title_drag(bar);
        } else {
            let cw = r.controls_width(&mut self.ui, &self.store).min(w - 24.0);
            act = act.or(r.draw_controls(&mut self.ui, &self.store, Rect::new((w - cw) / 2.0, 10.0, cw, HEADER), fs));
        }
        act
    }

    /// Returns where the buttons start.
    fn window_buttons(&mut self) -> f32 {
        let (w, _) = self.ui.g.logical();
        if !self.frame.buttons {
            return w - 8.0;
        }
        let b = |i: f32| Rect::new(w - 10.0 - 32.0 * i, 8.0, 28.0, 28.0);
        if self.ui.icon_button(id("close"), b(1.0), Icon::Close, false, "") {
            self.quit = true;
        }
        if self.ui.icon_button(id("max"), b(2.0), Icon::Maximize, false, "") {
            self.window.set_maximized(!self.window.is_maximized());
        }
        if self.ui.icon_button(id("min"), b(3.0), Icon::Minimize, false, "") {
            self.window.set_minimized(true);
        }
        b(3.0).x - 6.0
    }

    /// Call after the widgets in the bar, so they get the press first.
    fn title_drag(&mut self, bar: Rect) {
        if !self.ui.pressed || self.ui.captured() || !bar.contains(self.ui.mouse) {
            return;
        }
        let (now, at) = (Instant::now(), self.ui.mouse);
        let twice = self.last_press.is_some_and(|(t, p)| {
            now - t < Duration::from_millis(400) && (p.0 - at.0).abs() + (p.1 - at.1).abs() < 6.0
        });
        if twice {
            self.last_press = None;
            self.window.set_maximized(!self.window.is_maximized());
        } else {
            self.last_press = Some((now, at));
            let _ = self.window.drag_window();
        }
    }

    fn draw_hub(&mut self) {
        let (w, h) = self.ui.g.logical();
        self.ui.g.begin(ui::BG);
        self.ui.g.shadow(Rect::new(w * 0.2, -260.0, w * 0.6, 260.0), 120.0, 190.0, rgba(0x1573d8, 0.2));
        self.ui.enabled = self.dialog.is_none();

        let scroll = {
            let k = id("scroll");
            self.ui.anim(k, self.scroll)
        };
        let margin = (w * 0.05).clamp(18.0, 40.0);
        let cw = (w - margin * 2.0).min(1080.0);
        let x = (w - cw) / 2.0;
        let mut y = HEADER + 24.0 - scroll;

        // The header and footer are drawn on top; keep clicks there from reaching the page.
        let page = Rect::new(0.0, HEADER, w, h - HEADER - FOOTER);
        let on_page = page.contains(self.ui.mouse);
        let enabled = self.ui.enabled;
        self.ui.enabled &= on_page;

        self.ui.g.text(x, y + 13.0, 25.0, Bold, ui::INK, t!("Your computers", "Dina datorer"));
        let refresh = Rect::new(x + cw - 34.0, y - 4.0, 34.0, 34.0);
        if self.scanning {
            self.ui.spinner(refresh.center(), 7.5, 1.7);
        } else if self.ui.icon_button(id("refresh"), refresh, Icon::Refresh, false, t!("Search again", "Sök igen")) {
            self.scan();
        }
        y += 46.0;

        let bar = Rect::new(x, y, cw, 48.0);
        let typed = !self.field.text.trim().is_empty();
        let hint = t!("Search, or enter an address", "Sök, eller skriv en adress");
        let go = Rect::new(bar.x + bar.w - 104.0, bar.y + 7.0, 97.0, 34.0);
        let over_go = typed && go.contains(self.ui.mouse);
        let press = self.ui.pressed;
        if over_go {
            self.ui.pressed = false;
        }
        self.ui.field(bar, &self.field, hint, Icon::Search, self.field_focused, if typed { 100.0 } else { 0.0 });
        self.ui.pressed = press;
        if press && on_page && enabled && !over_go {
            self.field_focused = bar.contains(self.ui.mouse);
            self.selected = None;
        }
        if typed && self.ui.button(id("go"), go, t!("Connect", "Anslut"), true) {
            self.submit();
        }
        y += 48.0 + 24.0;

        let shown = self.shown();
        if self.remote.is_some() {
            return;
        }
        let gap = 16.0;
        self.columns = (((cw + gap) / (250.0 + gap)) as usize).clamp(1, 4);
        let card_w = (cw - gap * (self.columns - 1) as f32) / self.columns as f32;
        let card_h = (card_w - 12.0) * 9.0 / 16.0 + 68.0;
        let mut clicked = None;
        let mut forget = None;
        for (n, i) in shown.iter().enumerate() {
            let r = Rect::new(
                x + (n % self.columns) as f32 * (card_w + gap),
                y + (n / self.columns) as f32 * (card_h + gap),
                card_w,
                card_h,
            );
            if self.selected == Some(n) && self.ui.enabled {
                // Keep the chosen card in view.
                let (top, bottom) = (r.y + scroll - HEADER - 12.0, r.y + scroll + r.h + 12.0 - (h - FOOTER));
                self.scroll = self.scroll.min(top).max(bottom);
            }
            if r.y > h || r.y + r.h < 0.0 {
                continue;
            }
            match self.card(*i, r, self.selected == Some(n)) {
                1 => clicked = Some(*i),
                2 => forget = Some(*i),
                _ => {}
            }
        }
        let rows = shown.len().div_ceil(self.columns) as f32;
        let mut bottom = y + rows * (card_h + gap);
        if shown.is_empty() {
            bottom = self.empty(Rect::new(x, y, cw, (h - FOOTER - y).max(200.0)), typed);
        }
        self.scroll_max = (bottom + scroll - (h - FOOTER)).max(0.0);
        self.scroll = self.scroll.clamp(0.0, self.scroll_max);
        self.ui.enabled = enabled;

        self.footer(Rect::new(0.0, h - FOOTER, w, FOOTER), x, cw);
        if self.dialog.is_some() {
            self.draw_dialog();
        }

        let head = Rect::new(0.0, 0.0, w, HEADER);
        let solid = (scroll / 20.0).min(1.0);
        self.ui.g.rect(head, 0.0, fade(ui::BG, 0.96 * solid));
        self.ui.g.rect(Rect::new(0.0, HEADER - 1.0, w, 1.0), 0.0, fade(ui::LINE, solid));
        self.ui.enabled = true;
        self.ui.logo(Rect::new(12.0, 11.0, 22.0, 22.0));
        self.ui.g.text(43.0, 22.0, 13.5, Bold, ui::INK, "TailRemote");
        self.window_buttons();
        self.title_drag(head);

        if let Some(i) = forget {
            let d = self.devices.remove(i);
            self.store.forget(&d.ep);
            self.store.save();
            self.ui.animating = true;
        }
        if let Some(i) = clicked {
            self.connect(self.devices[i].clone(), false);
        }
    }

    /// Draws a computer. Returns 1 when chosen and 2 when it should be forgotten.
    fn card(&mut self, i: usize, r: Rect, selected: bool) -> u8 {
        let d = self.devices[i].clone();
        let key = id(("card", &d.ep.host, d.ep.port));
        let checking = !d.online && self.last_scan.is_none() && self.tailnet == Tailnet::Unknown;
        let can_forget = !d.online && !checking && self.store.find(&d.ep).is_some();
        let x_btn = Rect::new(r.x + r.w - 40.0, r.y + r.h - 45.0, 28.0, 28.0);
        let on_x = can_forget && x_btn.contains(self.ui.mouse);
        let a = if on_x { ui::Response::default() } else { self.ui.hit(key, r) };
        let hover = (a.hover || on_x) && self.ui.enabled;
        let h = self.ui.anim(key, (hover || selected) as u8 as f32);
        let on = self.ui.anim(key ^ 7, if d.online || checking { 1.0 } else { 0.0 });
        let r = r.offset(0.0, if a.down { 0.0 } else { -3.0 * h });

        self.ui.g.shadow(r.offset(0.0, 8.0 * h), 14.0, 8.0 + 12.0 * h, rgba(0, 0.25 + 0.2 * h));
        let edge = if selected { ui::ACCENT } else { rgb(0x3c4453) };
        self.ui.g.bordered(r, 14.0, mix(ui::SURFACE, rgb(0x1a1d25), h), mix(ui::LINE, edge, h));

        let pic = Rect::new(r.x + 6.0, r.y + 6.0, r.w - 12.0, (r.w - 12.0) * 9.0 / 16.0);
        if let Some(t) = self.thumbs.get(&d.ep.authority()) {
            self.ui.g.rect(pic, 9.0, rgb(0));
            self.ui.g.image(t, pic, 9.0, 0.35 + 0.6 * on);
        } else {
            self.art(pic, &d.name, on);
        }

        let x = r.x + 16.0;
        let ty = pic.y + pic.h + 22.0;
        let room = r.w - 32.0 - if can_forget { 30.0 } else { 0.0 };
        let name = self.ui.g.fit_text(&d.name, 15.0, Bold, room);
        self.ui.g.text(x, ty, 15.0, Bold, mix(ui::SOFT, ui::INK, on), &name);

        let ty = ty + 21.0;
        let dot = if d.online { ui::GOOD } else { ui::DIM };
        let c = (x + 3.5, ty);
        if d.online {
            self.ui.g.rect(Rect::new(c.0 - 6.5, c.1 - 6.5, 13.0, 13.0), 6.5, fade(dot, 0.16));
        }
        self.ui.g.rect(Rect::new(c.0 - 3.5, c.1 - 3.5, 7.0, 7.0), 3.5, dot);
        let mut parts: Vec<String> = vec![];
        if !d.os.is_empty() {
            parts.push(os_label(&d.os).into());
        }
        if checking {
            parts.push(t!("Checking…", "Kontrollerar…").into());
        } else if !d.online {
            parts.push(t!("Offline", "Offline").into());
        } else {
            if let Some(ms) = d.latency_ms {
                parts.push(format!("{} ms", ms.max(1)));
            }
            match d.route {
                Route::Unknown => {}
                Route::Direct => parts.push(t!("Direct", "Direkt").into()),
                Route::Relay => parts.push(t!("Relayed", "Via relä").into()),
                Route::Lan => parts.push(t!("Local network", "Lokalt nät").into()),
            }
        }
        let line = self.ui.g.fit_text(&parts.join("  ·  "), 12.5, Medium, room - 16.0);
        self.ui.g.text(x + 16.0, ty, 12.5, Medium, ui::SOFT, &line);

        if can_forget {
            let b = x_btn.offset(0.0, -3.0 * h);
            if h > 0.05 && self.ui.icon_button(key ^ 9, b, Icon::Close, false, t!("Forget", "Glöm")) {
                return 2;
            }
        }
        a.clicked as u8
    }

    /// A stand-in for the picture, colored by name.
    fn art(&mut self, r: Rect, name: &str, on: f32) {
        const PAIRS: [(u32, u32); 6] = [
            (0x1f6fd6, 0x0d2c63),
            (0x7550d8, 0x271a5c),
            (0x12978f, 0x0a3a45),
            (0xc2577a, 0x46183a),
            (0xc77a35, 0x4a2318),
            (0x4a63e0, 0x181f5a),
        ];
        let (top, bottom) = PAIRS[(id(name) % 6) as usize];
        let gray = |c, g| mix(rgb(g), rgb(c), 0.25 + 0.75 * on);
        self.ui.g.gradient(r, 9.0, gray(top, 0x262a33), gray(bottom, 0x1a1d24));
        let (cx, cy) = r.center();
        let k = r.h / 150.0;
        let white = rgb(0xffffff);
        let s = Rect::new(cx - 38.0 * k, cy - 29.0 * k, 76.0 * k, 48.0 * k);
        self.ui.g.shadow(s.offset(0.0, 8.0 * k), 8.0 * k, 14.0 * k, rgba(0, 0.3));
        self.ui.g.rect(Rect::new(cx - 5.0 * k, cy + 18.0 * k, 10.0 * k, 11.0 * k), 0.0, fade(white, 0.32));
        self.ui.g.rect(Rect::new(cx - 17.0 * k, cy + 27.0 * k, 34.0 * k, 4.0 * k), 2.0 * k, fade(white, 0.5));
        self.ui.g.gradient(s, 7.0 * k, fade(white, 0.92), fade(white, 0.7));
        self.ui.g.gradient(s.inset(4.0 * k), 4.0 * k, gray(top, 0x3a3f4a), gray(bottom, 0x23262e));
    }

    /// Returns where it ends.
    fn empty(&mut self, r: Rect, typed: bool) -> f32 {
        let (cx, _) = r.center();
        let searching = self.scanning && self.last_scan.is_none();
        let (title, text) = if typed {
            (
                t!("No match", "Ingen träff"),
                t!("Press Enter to connect to this address.", "Tryck Enter för att ansluta till adressen."),
            )
        } else if searching {
            (
                t!("Looking for computers…", "Letar efter datorer…"),
                t!("On your tailnet and local network.", "I ditt tailnet och på det lokala nätet."),
            )
        } else {
            (
                t!("No computers yet", "Inga datorer ännu"),
                t!(
                    "Start TailRemote on the computer you want to reach. It shows up here on its own, or enter its address above.",
                    "Starta TailRemote på datorn du vill nå. Den dyker upp här av sig själv, eller skriv dess adress ovanför."
                ),
            )
        };
        let y = r.y + (r.h * 0.5 - 90.0).max(10.0);
        let tile = Rect::new(cx - 32.0, y, 64.0, 64.0);
        self.ui.g.bordered(tile, 18.0, ui::SURFACE, ui::LINE);
        self.ui.icon(if typed { Icon::Search } else { Icon::Monitor }, tile.center(), 30.0, ui::ACCENT);
        self.ui.g.text_center(cx, y + 90.0, 17.0, Bold, ui::INK, title);
        let mut ly = y + 116.0;
        for l in self.ui.g.wrap(text, 13.5, Medium, r.w.min(420.0)) {
            self.ui.g.text_center(cx, ly, 13.5, Medium, ui::SOFT, &l);
            ly += 20.0;
        }
        ly + 8.0
    }

    fn footer(&mut self, r: Rect, x: f32, w: f32) {
        self.ui.g.rect(r, 0.0, fade(ui::BG, 0.96));
        self.ui.g.rect(Rect::new(r.x, r.y, r.w, 1.0), 0.0, ui::LINE);
        let y = r.center().1;
        let (c, s) = match self.tailnet {
            Tailnet::Unknown => (ui::DIM, t!("Checking Tailscale…", "Kontrollerar Tailscale…")),
            Tailnet::Missing => (ui::DIM, t!("Tailscale is not installed", "Tailscale är inte installerat")),
            Tailnet::Stopped => (ui::WARN, t!("Tailscale is not connected", "Tailscale är inte anslutet")),
            Tailnet::Running => (ui::GOOD, t!("Tailscale is connected", "Tailscale är anslutet")),
        };
        self.ui.g.rect(Rect::new(x, y - 3.5, 7.0, 7.0), 3.5, c);
        let used = self.ui.g.text(x + 15.0, y, 12.0, Medium, ui::SOFT, s);
        let v = concat!("v", env!("CARGO_PKG_VERSION"));
        let vw = self.ui.g.text_width(v, 12.0, Medium);
        if used + vw + 40.0 < w {
            self.ui.g.text(x + w - vw, y, 12.0, Medium, ui::DIM, v);
        }
    }

    fn draw_dialog(&mut self) {
        let (w, h) = self.ui.g.logical();
        let a = self.ui.anim(id("dialog"), 1.0);
        self.ui.g.rect(Rect::new(0.0, HEADER, w, h - HEADER), 0.0, rgba(0x050608, 0.66 * a));
        self.ui.enabled = true;
        let Some(d) = &self.dialog else { return };
        let name = &d.device.name;
        let token = matches!(d.ask, Ask::Token);
        let (icon, color, title, text, yes) = match &d.ask {
            Ask::Token if d.device.ep.token.is_empty() => (
                Icon::Lock,
                ui::ACCENT,
                format!("{} {name}", t!("Connect to", "Anslut till")),
                t!(
                    "Enter the token TailRemote shows on that computer.",
                    "Skriv koden som TailRemote visar på den datorn."
                )
                .to_string(),
                t!("Connect", "Anslut"),
            ),
            Ask::Token => (
                Icon::Lock,
                ui::WARN,
                t!("The token did not work", "Koden fungerade inte").into(),
                t!(
                    "Check the token shown on that computer and try again.",
                    "Kontrollera koden som visas på den datorn och försök igen."
                )
                .into(),
                t!("Connect", "Anslut"),
            ),
            Ask::Reverse => (
                Icon::Swap,
                ui::ACCENT,
                t!("It is controlling this computer", "Den styr den här datorn").into(),
                format!(
                    "{name} {}",
                    t!(
                        "is viewing this computer right now. Switch direction to control it instead.",
                        "tittar på den här datorn just nu. Byt riktning för att styra den i stället."
                    )
                ),
                t!("Switch", "Byt riktning"),
            ),
            Ask::Failed { title, detail } => {
                (Icon::Warning, ui::BAD, title.clone(), detail.clone(), t!("Try again", "Försök igen"))
            }
        };
        let field = d.field.clone();
        let bw = (w - 32.0).min(420.0);
        let lines = self.ui.g.wrap(&text, 13.5, Medium, bw - 48.0);
        let extra = if token { 60.0 } else { 0.0 };
        let bh = 24.0 + 44.0 + 18.0 + 22.0 + 10.0 + lines.len() as f32 * 20.0 + extra + 20.0 + 38.0 + 22.0;
        let b = Rect::new((w - bw) / 2.0, ((h + HEADER - bh) / 2.0 + 10.0 * (1.0 - a)).max(HEADER + 8.0), bw, bh);
        self.ui.g.shadow(b.offset(0.0, 16.0), 18.0, 36.0, rgba(0, 0.6 * a));
        self.ui.g.bordered(b, 18.0, rgb(0x14161c), rgb(0x2d323d));
        let x = b.x + 24.0;
        let mut y = b.y + 24.0;
        let tile = Rect::new(x, y, 44.0, 44.0);
        self.ui.g.rect(tile, 13.0, fade(color, 0.15));
        self.ui.icon(icon, tile.center(), 22.0, color);
        y += 44.0 + 18.0;
        let title = self.ui.g.fit_text(&title, 18.0, Bold, bw - 48.0);
        self.ui.g.text(x, y + 9.0, 18.0, Bold, ui::INK, &title);
        y += 22.0 + 10.0;
        for l in &lines {
            self.ui.g.text(x, y + 8.0, 13.5, Medium, ui::SOFT, l);
            y += 20.0;
        }
        if token {
            y += 14.0;
            self.ui.field(Rect::new(x, y, bw - 48.0, 46.0), &field, t!("Token", "Kod"), Icon::Lock, true, 0.0);
            y += 46.0;
        }
        y += 20.0;
        let half = (bw - 48.0 - 10.0) / 2.0;
        if self.ui.button(id("no"), Rect::new(x, y, half, 38.0), t!("Cancel", "Avbryt"), false) {
            self.dialog = None;
            self.ui.animating = true;
        }
        if self.ui.button(id("yes"), Rect::new(x + half + 10.0, y, half, 38.0), yes, true) {
            self.accept_dialog();
        }
    }

    fn draw_toasts(&mut self) {
        let now = Instant::now();
        self.toasts.retain(|(_, t)| now - *t < TOAST);
        let (w, h) = self.ui.g.logical();
        let mut y = h - 64.0;
        for (s, t) in self.toasts.clone().iter().rev() {
            let age = (now - *t).as_secs_f32();
            let left = TOAST.as_secs_f32() - age;
            let a = (age / 0.18).min(left / 0.25).clamp(0.0, 1.0);
            if a < 1.0 {
                self.ui.animating = true;
            } else {
                self.ui.wake(*t + TOAST - Duration::from_millis(250));
            }
            let s = self.ui.g.fit_text(s, 13.0, Medium, w - 80.0);
            let tw = self.ui.g.text_width(&s, 13.0, Medium) + 32.0;
            let r = Rect::new((w - tw) / 2.0, y + 8.0 * (1.0 - a), tw, 38.0);
            self.ui.g.shadow(r.offset(0.0, 6.0), 19.0, 16.0, rgba(0, 0.5 * a));
            self.ui.g.bordered(r, 19.0, fade(ui::RAISED, a), fade(rgb(0x3a404c), a));
            self.ui.g.text(r.x + 16.0, r.center().1, 13.0, Medium, fade(ui::INK, a), &s);
            y -= 46.0;
        }
    }
}
