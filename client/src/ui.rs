//! A small immediate-mode toolkit: colors, icons and the few widgets the viewer needs.

use crate::gfx::{Color, Gfx, Rect, Weight, fade, mix, rgb, rgba};
use std::collections::HashMap;
use std::f32::consts::{PI, TAU};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};
use winit::window::CursorIcon;

pub const BG: Color = rgb(0x0b0c10);
pub const SURFACE: Color = rgb(0x15171d);
pub const RAISED: Color = rgb(0x1f222a);
pub const LINE: Color = rgb(0x262a33);
pub const INK: Color = rgb(0xf3f5f8);
pub const SOFT: Color = rgb(0x9aa2af);
pub const DIM: Color = rgb(0x656d7b);
pub const ACCENT: Color = rgb(0x39a9f6);
pub const ACCENT_DEEP: Color = rgb(0x0a72e0);
pub const GOOD: Color = rgb(0x3ddc84);
pub const WARN: Color = rgb(0xf5b942);
pub const BAD: Color = rgb(0xf0616d);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Back,
    Search,
    Refresh,
    Close,
    Minimize,
    Maximize,
    Fullscreen,
    Windowed,
    Sound,
    Muted,
    Keyboard,
    Saver,
    Stats,
    Lock,
    Monitor,
    Warning,
    Swap,
}

/// A line of text being edited. `cursor` is a byte offset.
#[derive(Default, Clone, Debug)]
pub struct Field {
    pub text: String,
    pub cursor: usize,
    /// Everything is selected and the next edit replaces it.
    pub all: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Edit {
    Left,
    Right,
    Home,
    End,
    Backspace,
    BackspaceWord,
    Delete,
    SelectAll,
}

impl Field {
    pub fn insert(&mut self, s: &str) {
        if self.all {
            *self = Field::default();
        }
        let clean: String = s.chars().filter(|c| !c.is_control()).take(512).collect();
        if self.text.len() + clean.len() <= 1024 {
            self.text.insert_str(self.cursor, &clean);
            self.cursor += clean.len();
        }
    }

    pub fn edit(&mut self, e: Edit) {
        let prev = self.text[..self.cursor].char_indices().next_back().map_or(0, |(i, _)| i);
        let next = self.text[self.cursor..].chars().next().map_or(self.cursor, |c| self.cursor + c.len_utf8());
        let erase = matches!(e, Edit::Backspace | Edit::BackspaceWord | Edit::Delete);
        if self.all && erase {
            *self = Field::default();
            return;
        }
        self.all = false;
        match e {
            Edit::Left => self.cursor = prev,
            Edit::Right => self.cursor = next,
            Edit::Home => self.cursor = 0,
            Edit::End => self.cursor = self.text.len(),
            Edit::Backspace => {
                self.text.drain(prev..self.cursor);
                self.cursor = prev;
            }
            Edit::BackspaceWord => {
                let head = self.text[..self.cursor].trim_end_matches(|c: char| !c.is_alphanumeric());
                let to = head.trim_end_matches(|c: char| c.is_alphanumeric()).len();
                self.text.drain(to..self.cursor);
                self.cursor = to;
            }
            Edit::Delete => {
                self.text.drain(self.cursor..next);
            }
            Edit::SelectAll => {
                self.cursor = self.text.len();
                self.all = !self.text.is_empty();
            }
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Response {
    pub hover: bool,
    pub down: bool,
    pub clicked: bool,
}

pub struct Ui {
    pub g: Gfx,
    pub mouse: (f32, f32),
    pub mouse_in: bool,
    /// Button went down or up since the last frame.
    pub pressed: bool,
    pub released: bool,
    pub cursor: CursorIcon,
    /// Widgets ignore the mouse while a dialog covers them.
    pub enabled: bool,
    active: Option<u64>,
    anims: HashMap<u64, f32>,
    now: Instant,
    dt: f32,
    /// Something is moving, draw again right away.
    pub animating: bool,
    /// Draw again at this time at the latest.
    pub wake_at: Option<Instant>,
    hovered: Option<(u64, Instant)>,
    tooltip: Option<(Rect, String)>,
    pub start: Instant,
}

pub fn id(v: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

impl Ui {
    pub fn new(g: Gfx) -> Ui {
        Ui {
            g,
            mouse: (-1.0, -1.0),
            mouse_in: false,
            pressed: false,
            released: false,
            cursor: CursorIcon::Default,
            enabled: true,
            active: None,
            anims: HashMap::new(),
            now: Instant::now(),
            dt: 0.0,
            animating: false,
            wake_at: None,
            hovered: None,
            tooltip: None,
            start: Instant::now(),
        }
    }

    pub fn begin(&mut self) {
        let now = Instant::now();
        // After a pause the first step is short, so animations never jump.
        self.dt = (now - self.now).as_secs_f32().min(if self.animating { 0.05 } else { 0.016 });
        self.now = now;
        self.animating = false;
        self.wake_at = None;
        self.cursor = CursorIcon::Default;
        self.enabled = true;
        self.tooltip = None;
        if self.anims.len() > 2000 {
            self.anims.clear();
        }
    }

    pub fn end(&mut self) {
        if let Some((r, s)) = self.tooltip.take() {
            self.draw_tooltip(r, &s);
        }
        if self.released {
            self.active = None;
        }
        self.pressed = false;
        self.released = false;
    }

    pub fn time(&self) -> f32 {
        (self.now - self.start).as_secs_f32()
    }

    pub fn wake(&mut self, at: Instant) {
        self.wake_at = Some(self.wake_at.map_or(at, |w| w.min(at)));
    }

    /// Moves smoothly toward `target` across frames.
    pub fn anim(&mut self, key: u64, target: f32) -> f32 {
        let v = self.anims.entry(key).or_insert(target);
        *v += (target - *v) * (1.0 - (-self.dt * 16.0).exp());
        if (target - *v).abs() < 0.002 {
            *v = target;
        } else {
            self.animating = true;
        }
        *v
    }

    pub fn set_anim(&mut self, key: u64, v: f32) {
        self.anims.insert(key, v);
    }

    pub fn hit(&mut self, key: u64, r: Rect) -> Response {
        if !self.enabled {
            return Response::default();
        }
        let hover = self.mouse_in && r.contains(self.mouse) && self.active.is_none_or(|a| a == key);
        if hover && self.pressed {
            self.active = Some(key);
        }
        let down = self.active == Some(key);
        if hover {
            self.cursor = CursorIcon::Pointer;
        }
        Response { hover, down, clicked: down && hover && self.released }
    }

    /// Whether a widget took the current press.
    pub fn captured(&self) -> bool {
        self.active.is_some()
    }

    fn hint(&mut self, key: u64, r: Rect, hover: bool, text: &str) {
        const DELAY: Duration = Duration::from_millis(450);
        if text.is_empty() || !hover {
            if self.hovered.is_some_and(|(k, _)| k == key) {
                self.hovered = None;
            }
            return;
        }
        let since = match self.hovered {
            Some((k, t)) if k == key => t,
            _ => {
                self.hovered = Some((key, self.now));
                self.now
            }
        };
        if self.now - since >= DELAY {
            self.tooltip = Some((r, text.into()));
        } else {
            self.wake(since + DELAY);
        }
    }

    fn draw_tooltip(&mut self, r: Rect, s: &str) {
        let w = self.g.text_width(s, 12.0, Weight::Medium) + 20.0;
        let (sw, sh) = self.g.logical();
        let x = (r.center().0 - w / 2.0).clamp(6.0, (sw - w - 6.0).max(6.0));
        let below = r.y + r.h + 8.0;
        let y = if below + 28.0 > sh { r.y - 36.0 } else { below };
        let t = Rect::new(x, y, w, 28.0);
        self.g.shadow(t.offset(0.0, 3.0), 8.0, 10.0, rgba(0, 0.45));
        self.g.bordered(t, 8.0, RAISED, rgb(0x343945));
        self.g.text(x + 10.0, t.center().1, 12.0, Weight::Medium, INK, s);
    }

    pub fn icon_button(&mut self, key: u64, r: Rect, icon: Icon, on: bool, hint: &str) -> bool {
        let a = self.hit(key, r);
        let h = self.anim(key, a.hover as u8 as f32);
        let o = self.anim(key ^ 1, on as u8 as f32);
        self.g.rect(r, 9.0, mix(fade(rgb(0xffffff), 0.09 * h), fade(ACCENT, 0.18 + 0.06 * h), o));
        let c = mix(mix(SOFT, INK, h), ACCENT, o);
        let size = 18.0 - a.down as u8 as f32;
        self.icon(icon, r.center(), size, c);
        self.hint(key, r, a.hover, hint);
        a.clicked
    }

    /// One choice in a row of them.
    pub fn segment(&mut self, key: u64, r: Rect, label: &str, on: bool, hint: &str) -> bool {
        let a = self.hit(key, r);
        let h = self.anim(key, a.hover as u8 as f32);
        let o = self.anim(key ^ 1, on as u8 as f32);
        self.g.rect(r, 7.0, mix(fade(INK, 0.07 * h), fade(ACCENT, 0.9), o));
        let (x, y) = r.center();
        self.g.text_center(x, y, 12.5, Weight::Bold, mix(SOFT, INK, h.max(o)), label);
        self.hint(key, r, a.hover, hint);
        a.clicked
    }

    pub fn button(&mut self, key: u64, r: Rect, label: &str, primary: bool) -> bool {
        let a = self.hit(key, r);
        let h = self.anim(key, a.hover as u8 as f32);
        let r = if a.down { r.offset(0.0, 1.0) } else { r };
        if primary {
            self.g.shadow(r.offset(0.0, 3.0), 10.0, 9.0, fade(ACCENT_DEEP, 0.25 + 0.2 * h));
            let w = rgb(0xffffff);
            self.g.gradient(r, 10.0, mix(ACCENT, w, 0.1 * h), mix(ACCENT_DEEP, w, 0.1 * h));
        } else {
            self.g.bordered(r, 10.0, mix(SURFACE, RAISED, h), mix(LINE, rgb(0x3a404c), h));
        }
        let (x, y) = r.center();
        self.g.text_center(x, y, 13.5, Weight::Bold, INK, label);
        a.clicked
    }

    pub fn field(&mut self, r: Rect, f: &Field, placeholder: &str, icon: Icon, focused: bool, room: f32) -> bool {
        let key = id(placeholder);
        let a = self.hit(key, r);
        if a.hover {
            self.cursor = CursorIcon::Text;
        }
        let glow = self.anim(key, focused as u8 as f32);
        if glow > 0.0 {
            self.g.rect(Rect::new(r.x - 3.0, r.y - 3.0, r.w + 6.0, r.h + 6.0), 15.0, fade(ACCENT, 0.16 * glow));
        }
        self.g.bordered(r, 12.0, SURFACE, mix(LINE, ACCENT, glow * 0.8));
        let y = r.center().1;
        self.icon(icon, (r.x + 22.0, y), 17.0, mix(DIM, ACCENT, glow));
        let x = r.x + 42.0;
        let max = r.w - 42.0 - 14.0 - room;
        const SIZE: f32 = 14.5;
        if f.text.is_empty() {
            let p = self.g.fit_text(placeholder, SIZE, Weight::Medium, max);
            self.g.text(x, y, SIZE, Weight::Medium, DIM, &p);
        }
        // Show the part around the cursor when the text is too long.
        let mut from = 0;
        while from < f.cursor && self.g.text_width(&f.text[from..f.cursor], SIZE, Weight::Medium) > max {
            from += f.text[from..].chars().next().map_or(1, char::len_utf8);
        }
        let mut shown = &f.text[from..];
        while self.g.text_width(shown, SIZE, Weight::Medium) > max {
            let mut c = shown.chars();
            c.next_back();
            shown = c.as_str();
        }
        if f.all && focused {
            let w = self.g.text_width(shown, SIZE, Weight::Medium);
            self.g.rect(Rect::new(x - 2.0, y - 11.0, w + 4.0, 22.0), 4.0, fade(ACCENT, 0.35));
        }
        self.g.text(x, y, SIZE, Weight::Medium, INK, shown);
        if focused && !f.all {
            let cx = x + self.g.text_width(&f.text[from..f.cursor], SIZE, Weight::Medium);
            self.g.rect(Rect::new(cx, y - 9.0, 1.5, 18.0), 0.0, ACCENT);
        }
        a.clicked
    }

    pub fn spinner(&mut self, center: (f32, f32), radius: f32, width: f32) {
        let t = self.time();
        self.g.arc(center, radius, width, 0.0, TAU, fade(INK, 0.07), fade(INK, 0.07));
        self.g.arc(center, radius, width, t * 4.2 % TAU, PI * 1.25, fade(ACCENT, 0.0), ACCENT);
        self.animating = true;
    }

    /// The TailRemote mark: a friendly screen on a blue tile.
    pub fn logo(&mut self, r: Rect) {
        let u = r.w / 24.0;
        let p = |x: f32, y: f32| (r.x + x * u, r.y + y * u);
        let w = rgb(0xf4f8ff);
        self.g.gradient(r, 6.0 * u, rgb(0x39c8f4), rgb(0x0071e1));
        for (a, b) in [((6., 7.), (18., 7.)), ((6., 16.), (18., 16.)), ((5., 8.), (5., 15.)), ((19., 8.), (19., 15.))] {
            self.g.line(p(a.0, a.1), p(b.0, b.1), 1.7 * u, w);
        }
        for (x, y, a) in [(6., 8., PI), (18., 8., -PI / 2.), (18., 15., 0.), (6., 15., PI / 2.)] {
            self.g.arc(p(x, y), u, 1.7 * u, a, PI / 2.0, w, w);
        }
        self.g.line(p(9., 10.3), p(9., 10.8), 1.7 * u, w);
        self.g.line(p(15., 10.3), p(15., 10.8), 1.7 * u, w);
        self.g.arc(p(12., 11.2), 2.2 * u, 1.3 * u, PI * 0.2, PI * 0.6, w, w);
    }

    pub fn icon(&mut self, icon: Icon, (cx, cy): (f32, f32), size: f32, c: Color) {
        let u = size / 24.0;
        let p = |x: f32, y: f32| (cx + (x - 12.0) * u, cy + (y - 12.0) * u);
        let w = (1.9 * u).max(1.3);
        let g = &mut self.g;
        let mut path = |pts: &[(f32, f32)]| {
            for s in pts.windows(2) {
                g.line(p(s[0].0, s[0].1), p(s[1].0, s[1].1), w, c);
            }
        };
        let mut arcs: Vec<(f32, f32, f32, f32, f32)> = vec![];
        match icon {
            Icon::Back => path(&[(14., 6.), (8., 12.), (14., 18.)]),
            Icon::Search => {
                path(&[(15.6, 15.6), (20., 20.)]);
                arcs.push((10.8, 10.8, 6.6, 0., TAU));
            }
            Icon::Refresh => {
                arcs.push((12., 12., 7.5, -0.35 * PI, 1.62 * PI));
                path(&[(20.2, 4.6), (19.8, 9.4), (15., 8.9)]);
            }
            Icon::Close => {
                path(&[(6.5, 6.5), (17.5, 17.5)]);
                path(&[(17.5, 6.5), (6.5, 17.5)]);
            }
            Icon::Minimize => path(&[(6., 12.5), (18., 12.5)]),
            Icon::Maximize => path(&[(6.5, 6.5), (17.5, 6.5), (17.5, 17.5), (6.5, 17.5), (6.5, 6.5)]),
            Icon::Fullscreen => {
                for (sx, sy) in [(1., 1.), (-1., 1.), (1., -1.), (-1., -1.)] {
                    path(&[
                        (12. - 2.5 * sx, 12. - 7.5 * sy),
                        (12. - 7.5 * sx, 12. - 7.5 * sy),
                        (12. - 7.5 * sx, 12. - 2.5 * sy),
                    ]);
                }
            }
            Icon::Windowed => {
                for (sx, sy) in [(1., 1.), (-1., 1.), (1., -1.), (-1., -1.)] {
                    path(&[
                        (12. - 3. * sx, 12. - 8. * sy),
                        (12. - 3. * sx, 12. - 3. * sy),
                        (12. - 8. * sx, 12. - 3. * sy),
                    ]);
                }
            }
            Icon::Sound | Icon::Muted => {
                path(&[(11., 5.5), (7., 9.), (3.8, 9.), (3.8, 15.), (7., 15.), (11., 18.5), (11., 5.5)]);
                if icon == Icon::Sound {
                    arcs.push((12., 12., 3.6, -0.27 * PI, 0.54 * PI));
                    arcs.push((12., 12., 7.4, -0.27 * PI, 0.54 * PI));
                } else {
                    path(&[(15.5, 9.5), (20.5, 14.5)]);
                    path(&[(20.5, 9.5), (15.5, 14.5)]);
                }
            }
            Icon::Keyboard => {
                path(&[(3.5, 6.5), (20.5, 6.5), (20.5, 17.5), (3.5, 17.5), (3.5, 6.5)]);
                for x in [7.2, 10.4, 13.6, 16.8] {
                    path(&[(x, 10.2), (x + 0.01, 10.2)]);
                }
                path(&[(8.5, 14.), (15.5, 14.)]);
            }
            // A gauge with the needle low.
            Icon::Saver => {
                arcs.push((12., 13.5, 8., 0.85 * PI, 1.3 * PI));
                path(&[(12., 13.5), (7.6, 9.6)]);
            }
            Icon::Stats => {
                for (x, y) in [(5.5, 13.5), (12., 5.5), (18.5, 10.)] {
                    path(&[(x, y), (x, 18.5)]);
                }
            }
            Icon::Lock => {
                path(&[(5.5, 11.), (18.5, 11.), (18.5, 20.), (5.5, 20.), (5.5, 11.)]);
                path(&[(8., 11.), (8., 8.)]);
                path(&[(16., 11.), (16., 8.)]);
                arcs.push((12., 8., 4., PI, PI));
            }
            Icon::Monitor => {
                path(&[(3.5, 4.5), (20.5, 4.5), (20.5, 16.), (3.5, 16.), (3.5, 4.5)]);
                path(&[(12., 16.), (12., 20.)]);
                path(&[(8., 20.), (16., 20.)]);
            }
            Icon::Warning => {
                path(&[(12., 4.), (21., 19.5), (3., 19.5), (12., 4.)]);
                path(&[(12., 10.), (12., 14.)]);
                path(&[(12., 16.8), (12., 16.81)]);
            }
            Icon::Swap => {
                path(&[(4., 8.5), (19., 8.5), (15.5, 5.)]);
                path(&[(20., 15.5), (5., 15.5), (8.5, 19.)]);
            }
        }
        for (x, y, r, a, s) in arcs {
            self.g.arc(p(x, y), r * u, w, a, s, c, c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_respects_characters() {
        let mut f = Field::default();
        f.insert("få\nr");
        assert_eq!((f.text.as_str(), f.cursor), ("får", 4));
        f.edit(Edit::Left);
        f.edit(Edit::Backspace);
        assert_eq!((f.text.as_str(), f.cursor), ("fr", 1));
        f.edit(Edit::Delete);
        f.edit(Edit::Delete);
        assert_eq!(f.text, "f");
        f.edit(Edit::Home);
        f.edit(Edit::Left);
        f.edit(Edit::Backspace);
        assert_eq!((f.text.as_str(), f.cursor), ("f", 0));
        f.edit(Edit::SelectAll);
        f.insert("ny.host.net");
        assert_eq!(f.text, "ny.host.net");
        f.edit(Edit::BackspaceWord);
        assert_eq!(f.text, "ny.host.");
        f.edit(Edit::BackspaceWord);
        assert_eq!(f.text, "ny.");
        f.edit(Edit::SelectAll);
        f.edit(Edit::Backspace);
        assert_eq!((f.text.as_str(), f.cursor, f.all), ("", 0, false));
    }
}
