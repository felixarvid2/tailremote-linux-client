//! The view of a remote computer: its picture, the controls above it and input going to it.

use crate::app::HEADER;
use crate::discover::Device;
use crate::gfx::{Rect, Weight::*, fade, rgb, rgba};
use crate::media::Frame;
use crate::session::{Cmd, Handle, HostInfo, Params, Stats, mods};
use crate::store::Store;
use crate::ui::{self, Icon, Ui, id};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use winit::keyboard::KeyCode;
use winit::window::CursorIcon;

const REVEAL: Duration = Duration::from_millis(2600);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    Connecting,
    Live,
    Reconnecting,
}

pub enum Act {
    Back,
    Fullscreen,
    Mute,
    Saver,
    Keys,
    Swap,
    Stats,
    Display(String),
}

pub struct Remote {
    pub device: Device,
    pub params: Params,
    pub handle: Handle,
    pub info: HostInfo,
    pub phase: Phase,
    pub stats: Option<Stats>,
    pub show_stats: bool,
    /// The remote's pointer shape; `None` when it is hidden.
    pub cursor: Option<CursorIcon>,
    /// The picture already contains the pointer.
    pub cursor_embedded: bool,
    /// Text both clipboards are known to hold.
    pub clipboard: Option<String>,
    /// What a Linux host's clipboard held last. Those do not tell when something is copied.
    remote_clipboard: Option<String>,
    check_clipboard: Option<Instant>,
    held: Vec<(KeyCode, String)>,
    buttons: u8,
    at: (f32, f32),
    picture: Rect,
    controls: Rect,
    reveal_until: Instant,
    shown: bool,
}

/// The names the host expects are the ones browsers use, and winit's match except for Super.
fn code_name(c: KeyCode, swap: bool) -> String {
    let c = match c {
        KeyCode::ControlLeft if swap => KeyCode::SuperLeft,
        KeyCode::ControlRight if swap => KeyCode::SuperRight,
        KeyCode::SuperLeft if swap => KeyCode::ControlLeft,
        KeyCode::SuperRight if swap => KeyCode::ControlRight,
        c => c,
    };
    match c {
        KeyCode::SuperLeft => "MetaLeft".into(),
        KeyCode::SuperRight => "MetaRight".into(),
        c => format!("{c:?}"),
    }
}

impl Remote {
    pub fn new(device: Device, params: Params, handle: Handle) -> Remote {
        Remote {
            device,
            params,
            handle,
            info: HostInfo::default(),
            phase: Phase::Connecting,
            stats: None,
            show_stats: false,
            cursor: Some(CursorIcon::Default),
            cursor_embedded: false,
            clipboard: None,
            remote_clipboard: None,
            check_clipboard: None,
            held: vec![],
            buttons: 0,
            at: (0.0, 0.0),
            picture: Rect::default(),
            controls: Rect::default(),
            reveal_until: Instant::now(),
            shown: false,
        }
    }

    pub fn set_phase(&mut self, p: Phase) {
        if p != Phase::Live {
            self.forget_input();
        }
        self.phase = p;
        self.expect_copy(Duration::ZERO);
        self.reveal_controls();
    }

    pub fn set_muted(&self, on: bool) {
        self.handle.shared.muted.store(on, Relaxed);
    }

    /// Connects again with changed `params`.
    pub fn restart(&mut self) {
        self.set_phase(Phase::Connecting);
        self.stats = None;
        self.handle.send(Cmd::Reconfigure(Box::new(self.params.clone())));
    }

    pub fn take_frame(&self) -> Option<Frame> {
        self.handle.shared.frame.lock().unwrap().take()
    }

    pub fn reveal_controls(&mut self) {
        self.reveal_until = Instant::now() + REVEAL;
    }

    fn is_mac(&self) -> bool {
        self.info.platform == "macos"
    }

    // ---- input ----

    fn mods(&self) -> u8 {
        self.held.iter().fold(0, |m, (_, c)| {
            m | match c.as_str() {
                "ShiftLeft" | "ShiftRight" => mods::SHIFT,
                "ControlLeft" | "ControlRight" => mods::CTRL,
                "AltLeft" | "AltRight" => mods::ALT,
                "MetaLeft" | "MetaRight" => mods::META,
                _ => 0,
            }
        })
    }

    fn holds(&self, l: KeyCode, r: KeyCode) -> bool {
        self.held.iter().any(|(k, _)| *k == l || *k == r)
    }

    /// Ctrl+Alt+Shift is reserved for the viewer's own shortcuts.
    pub fn is_shortcut(&self) -> bool {
        use KeyCode::*;
        self.holds(ControlLeft, ControlRight) && self.holds(AltLeft, AltRight) && self.holds(ShiftLeft, ShiftRight)
    }

    pub fn is_paste(&self, code: KeyCode, swap: bool) -> bool {
        let m = self.mods();
        let main = if self.is_mac() { mods::META } else { mods::CTRL };
        code_name(code, swap) == "KeyV" && m & main != 0 && m & mods::ALT == 0
            || code == KeyCode::Insert && m == mods::SHIFT
    }

    pub fn offer_clipboard(&mut self, text: Option<String>) {
        if text.is_some() && text != self.clipboard {
            self.handle.send(Cmd::SetClipboard(text.clone().unwrap()));
            self.remote_clipboard = text.clone();
            self.clipboard = text;
        }
    }

    /// Looks at the remote clipboard shortly, if the host does not report changes itself.
    pub fn expect_copy(&mut self, wait: Duration) {
        if self.info.platform == "linux" && self.phase == Phase::Live {
            self.check_clipboard = Some(Instant::now() + wait);
        }
    }

    /// Returns when it wants to be called again.
    pub fn tick(&mut self, now: Instant) -> Option<Instant> {
        if self.check_clipboard? <= now {
            self.check_clipboard = None;
            self.handle.send(Cmd::CheckClipboard);
        }
        self.check_clipboard
    }

    /// Whether `text` was copied since the last look.
    pub fn is_new_copy(&mut self, text: &str) -> bool {
        let old = self.remote_clipboard.replace(text.into());
        !text.is_empty() && old.is_some_and(|o| o != text)
    }

    pub fn key(&mut self, down: bool, code: KeyCode, repeat: bool, swap: bool) {
        // Release what was pressed, even if the swap setting changed in between.
        let old = self.held.iter().position(|(k, _)| *k == code);
        let name = if down {
            let name = old.map_or_else(|| code_name(code, swap && self.is_mac()), |i| self.held[i].1.clone());
            if old.is_none() {
                self.held.push((code, name.clone()));
            }
            name
        } else {
            let Some(i) = old else { return };
            self.held.remove(i).1
        };
        if down && matches!(code, KeyCode::KeyC | KeyCode::KeyX | KeyCode::Insert) && self.mods() & mods::CTRL != 0 {
            self.expect_copy(Duration::from_millis(350));
        }
        self.handle.send(Cmd::Key { down, code: name, mods: self.mods(), repeat: repeat && old.is_some() });
    }

    fn norm(&self, p: (f32, f32)) -> (f32, f32) {
        let r = self.picture;
        let n = |v: f32, len: f32| (v / (len - 1.0).max(1.0)).clamp(0.0, 1.0);
        (n(p.0 - r.x, r.w), n(p.1 - r.y, r.h))
    }

    /// Returns whether the remote took it, so the view does not have to be drawn again.
    pub fn moved(&mut self, p: (f32, f32), busy: bool) -> bool {
        if self.phase != Phase::Live || self.buttons == 0 && (busy || !self.picture.contains(p)) {
            return false;
        }
        self.at = self.norm(p);
        let (x, y) = self.at;
        self.handle.send(Cmd::Move { x, y, mods: self.mods(), dragging: self.buttons != 0 });
        // The controls slide in at the top and away again.
        !self.shown && p.1 > 3.0
    }

    pub fn button(&mut self, down: bool, button: u8, p: (f32, f32), busy: bool) -> bool {
        let bit = 1 << button;
        if down && (busy || !self.picture.contains(p)) || !down && self.buttons & bit == 0 {
            return false;
        }
        self.buttons = if down { self.buttons | bit } else { self.buttons & !bit };
        self.at = self.norm(p);
        let (x, y) = self.at;
        self.handle.send(Cmd::Button { down, button, x, y, mods: self.mods() });
        true
    }

    pub fn wheel(&mut self, p: (f32, f32), dx: f32, dy: f32) {
        if self.phase != Phase::Live || !self.picture.contains(p) {
            return;
        }
        let (x, y) = self.norm(p);
        self.handle.send(Cmd::Wheel { x, y, dx, dy, mods: self.mods() });
    }

    /// Lets go of everything, so nothing stays pressed on the remote.
    pub fn release_all(&mut self) {
        while let Some((_, code)) = self.held.pop() {
            self.handle.send(Cmd::Key { down: false, code, mods: self.mods(), repeat: false });
        }
        for button in 0..5 {
            if self.buttons & 1 << button != 0 {
                let (x, y) = self.at;
                self.handle.send(Cmd::Button { down: false, button, x, y, mods: 0 });
            }
        }
        self.buttons = 0;
    }

    fn forget_input(&mut self) {
        self.held.clear();
        self.buttons = 0;
    }

    pub fn over_controls(&self, p: (f32, f32)) -> bool {
        self.buttons == 0 && self.shown && self.controls.contains(p)
    }

    pub fn pointer(&self, p: (f32, f32)) -> Option<CursorIcon> {
        if self.buttons == 0 && !self.picture.contains(p) {
            Some(CursorIcon::Default)
        } else if self.cursor_embedded {
            None
        } else {
            self.cursor
        }
    }

    // ---- drawing ----

    /// Draws the picture and what covers it. `begin` must have been called.
    pub fn draw_picture(&mut self, ui: &mut Ui, fullscreen: bool) -> Option<Act> {
        let (w, h) = ui.g.logical();
        let top = if fullscreen { 0.0 } else { HEADER };
        let area = Rect::new(0.0, top, w, h - top);
        if let Some((pw, ph)) = ui.g.picture {
            // At exactly the remote's size, avoid scaling by a hair.
            let r = ui.g.snapped(area.fit(pw as f32, ph as f32));
            self.picture = r;
            ui.g.draw_picture(r);
        }
        if self.show_stats && self.phase == Phase::Live {
            self.draw_stats(ui, area);
        }
        let veil = ui.anim(id("veil"), (self.phase != Phase::Live) as u8 as f32);
        if veil == 0.0 {
            return None;
        }
        if ui.g.picture.is_some() {
            ui.g.rect(area, 0.0, rgba(0x07080b, 0.72 * veil));
        }
        if self.phase == Phase::Live {
            return None;
        }
        let (cx, cy) = area.center();
        let cy = cy - 40.0;
        if ui.g.picture.is_none() {
            ui.g.shadow(Rect::new(cx - 90.0, cy - 60.0, 180.0, 120.0), 60.0, 130.0, rgba(0x1573d8, 0.16));
        }
        ui.spinner((cx, cy), 34.0, 3.0);
        ui.icon(Icon::Monitor, (cx, cy), 26.0, ui::INK);
        let title = match self.phase {
            Phase::Reconnecting => t!("Reconnecting…", "Återansluter…").to_string(),
            _ => format!("{} {}", t!("Connecting to", "Ansluter till"), self.device.name),
        };
        let title = ui.g.fit_text(&title, 18.0, Bold, w - 40.0);
        ui.g.text_center(cx, cy + 66.0, 18.0, Bold, ui::INK, &title);
        ui.g.text_center(cx, cy + 90.0, 13.0, Medium, ui::SOFT, &self.device.ep.authority());
        let b = Rect::new(cx - 60.0, cy + 118.0, 120.0, 38.0);
        ui.button(id("cancel"), b, t!("Cancel", "Avbryt"), false).then_some(Act::Back)
    }

    fn draw_stats(&self, ui: &mut Ui, area: Rect) {
        let Some(s) = &self.stats else { return };
        let (pw, ph) = ui.g.picture.unwrap_or_default();
        let how = if s.hardware { t!("graphics card", "grafikkort") } else { t!("processor", "processor") };
        let rows = [
            (t!("Picture", "Bild"), format!("{pw} × {ph}")),
            (t!("Frame rate", "Bildfrekvens"), format!("{:.0} fps", s.fps)),
            (t!("Data", "Data"), format!("{:.1} Mbit/s", s.mbps)),
            (t!("Round trip", "Svarstid"), s.rtt_ms.map_or("–".into(), |r| format!("{:.0} ms", r.max(1.0)))),
            (t!("Loss", "Förlust"), format!("{:.1} %", s.loss * 100.0)),
            (t!("Decoding", "Avkodning"), format!("{:.1} ms", s.decode_ms)),
            (t!("Codec", "Format"), format!("{}, {how}", s.codec)),
        ];
        let r = Rect::new(area.x + 14.0, area.y + 14.0, 232.0, rows.len() as f32 * 21.0 + 20.0);
        ui.g.bordered(r, 12.0, rgba(0x0b0c10, 0.92), rgba(0xffffff, 0.12));
        for (i, (k, v)) in rows.iter().enumerate() {
            let y = r.y + 20.5 + i as f32 * 21.0;
            ui.g.text(r.x + 14.0, y, 12.0, Medium, ui::SOFT, k);
            let vw = ui.g.text_width(v, 12.0, Bold);
            ui.g.text(r.x + r.w - 14.0 - vw, y, 12.0, Bold, ui::INK, v);
        }
    }

    fn summary(&self) -> String {
        match (&self.stats, self.phase) {
            (Some(s), Phase::Live) => {
                // Hosts send nothing while the picture stands still.
                let fps = (s.fps >= 1.0).then(|| format!("{:.0} fps", s.fps));
                let rtt = s.rtt_ms.map(|r| format!("{:.0} ms", r.max(1.0)));
                [fps, rtt].into_iter().flatten().collect::<Vec<_>>().join("  ·  ")
            }
            _ => String::new(),
        }
    }

    fn icon_count(&self, fullscreen: bool) -> f32 {
        // Sound, saver, stats, fullscreen, and keys or swap where they apply.
        4.0 + (!fullscreen) as u8 as f32 + self.is_mac() as u8 as f32
    }

    pub fn controls_width(&self, ui: &mut Ui, _: &Store) -> f32 {
        let n = self.info.displays.len();
        let displays = if n > 1 { n as f32 * 30.0 + 18.0 } else { 0.0 };
        let name = ui.g.text_width(&self.device.name, 13.5, Bold).min(220.0);
        52.0 + name + 14.0 + 104.0 + displays + self.icon_count(true) * 34.0 + 10.0
    }

    /// Draws the bar with everything in it: across the window, or floating in full screen.
    pub fn draw_controls(&mut self, ui: &mut Ui, store: &Store, r: Rect, fullscreen: bool) -> Option<Act> {
        let mut r = r;
        if fullscreen {
            let now = Instant::now();
            let reach = Rect::new(r.x - 30.0, 0.0, r.w + 60.0, if self.shown { r.y + r.h + 24.0 } else { 3.0 });
            let near = self.buttons == 0 && ui.mouse_in && reach.contains(ui.mouse);
            if near {
                self.reveal_until = self.reveal_until.max(now + Duration::from_millis(500));
            }
            let show = near || now < self.reveal_until || self.phase != Phase::Live;
            let a = ui.anim(id("pill"), show as u8 as f32);
            self.shown = a > 0.0;
            if show && !near {
                ui.wake(self.reveal_until);
            }
            r.y -= (r.h + 16.0) * (1.0 - a);
            self.controls = r;
            if !self.shown {
                return None;
            }
            ui.g.shadow(r.offset(0.0, 8.0), 15.0, 20.0, rgba(0, 0.5));
            ui.g.bordered(r, 15.0, rgba(0x14161c, 0.95), rgb(0x31363f));
        } else {
            self.shown = true;
            self.controls = Rect::new(0.0, 0.0, 1e6, r.h);
            ui.g.rect(Rect::new(0.0, r.h - 1.0, 1e5, 1.0), 0.0, ui::LINE);
        }

        let mut act = None;
        let y = r.center().1;
        let mut right = r.x + r.w - if fullscreen { 8.0 } else { 4.0 };
        let mut button = |ui: &mut Ui, icon, on, hint: &str, a: Act| {
            right -= 34.0;
            if ui.icon_button(id(("bar", icon as u8)), Rect::new(right, y - 15.0, 30.0, 30.0), icon, on, hint) {
                act = Some(a);
            }
        };
        if fullscreen {
            button(ui, Icon::Windowed, false, t!("Leave full screen", "Lämna helskärm"), Act::Fullscreen);
        } else {
            button(
                ui,
                Icon::Fullscreen,
                false,
                t!("Full screen (Ctrl+Alt+Shift+F)", "Helskärm (Ctrl+Alt+Skift+F)"),
                Act::Fullscreen,
            );
        }
        button(ui, Icon::Stats, self.show_stats, t!("Statistics", "Statistik"), Act::Stats);
        button(ui, Icon::Saver, store.data_saver, t!("Data saver", "Datasparläge"), Act::Saver);
        if !fullscreen {
            button(
                ui,
                Icon::Keyboard,
                store.grab_keys,
                t!("Send system shortcuts", "Skicka systemgenvägar"),
                Act::Keys,
            );
        }
        if self.is_mac() {
            button(ui, Icon::Swap, store.swap_cmd, t!("Use Ctrl as ⌘", "Använd Ctrl som ⌘"), Act::Swap);
        }
        let (icon, hint) = if store.muted {
            (Icon::Muted, t!("Turn sound on", "Slå på ljudet"))
        } else {
            (Icon::Sound, t!("Mute", "Stäng av ljudet"))
        };
        button(ui, icon, false, hint, Act::Mute);

        let n = self.info.displays.len();
        if n > 1 {
            right -= 8.0 + n as f32 * 30.0;
            ui.g.rect(Rect::new(right - 2.0, y - 15.0, n as f32 * 30.0 + 2.0, 30.0), 9.0, fade(ui::INK, 0.06));
            for (i, d) in self.info.displays.iter().enumerate() {
                let c = Rect::new(right + i as f32 * 30.0, y - 13.0, 28.0, 26.0);
                let on = self.params.display.as_ref() == Some(&d.id);
                if ui.segment(id(("display", i)), c, &(i + 1).to_string(), on, &d.name) && !on {
                    act = Some(Act::Display(d.id.clone()));
                }
            }
            right -= 10.0;
        }

        if ui.icon_button(
            id("back"),
            Rect::new(r.x + 8.0, y - 15.0, 30.0, 30.0),
            Icon::Back,
            false,
            t!("Disconnect", "Koppla från"),
        ) {
            act = Some(Act::Back);
        }
        let x = r.x + 46.0;
        let name = ui.g.fit_text(&self.device.name, 13.5, Bold, (right - x - 6.0).max(0.0));
        let used = ui.g.text(x, y, 13.5, Bold, ui::INK, &name) + 14.0;
        let s = self.summary();
        if ui.g.text_width(&s, 12.0, Medium) + used + x < right {
            ui.g.text(x + used, y, 12.0, Medium, ui::SOFT, &s);
        }
        act
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_match_browsers() {
        assert_eq!(code_name(KeyCode::KeyA, false), "KeyA");
        assert_eq!(code_name(KeyCode::IntlBackslash, false), "IntlBackslash");
        assert_eq!(code_name(KeyCode::Digit1, true), "Digit1");
        assert_eq!(code_name(KeyCode::NumpadEnter, false), "NumpadEnter");
        assert_eq!(code_name(KeyCode::SuperLeft, false), "MetaLeft");
        assert_eq!(code_name(KeyCode::ControlLeft, true), "MetaLeft");
        assert_eq!(code_name(KeyCode::SuperRight, true), "ControlRight");
    }
}
