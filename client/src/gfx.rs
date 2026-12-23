//! Drawing: one instanced shader for all UI shapes and text, and one for video.
//! Public coordinates are logical pixels; the scale factor is applied here.

use crate::media::{Frame, Layout};
use ab_glyph::{Font, FontRef, FontVec, GlyphId, PxScale, ScaleFont, point};
use glow::HasContext;
use std::collections::HashMap;

pub type Color = [f32; 4];

pub const fn rgb(hex: u32) -> Color {
    rgba(hex, 1.0)
}

pub const fn rgba(hex: u32, a: f32) -> Color {
    [(hex >> 16 & 255) as f32 / 255.0, (hex >> 8 & 255) as f32 / 255.0, (hex & 255) as f32 / 255.0, a]
}

pub fn mix(a: Color, b: Color, t: f32) -> Color {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

pub fn fade(c: Color, a: f32) -> Color {
    [c[0], c[1], c[2], c[3] * a]
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn contains(&self, (x, y): (f32, f32)) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    pub fn inset(&self, d: f32) -> Rect {
        Rect::new(self.x + d, self.y + d, self.w - 2.0 * d, self.h - 2.0 * d)
    }
    pub fn offset(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
    /// The largest centered rectangle with the given proportions.
    pub fn fit(&self, w: f32, h: f32) -> Rect {
        let s = (self.w / w).min(self.h / h);
        let (fw, fh) = (w * s, h * s);
        Rect::new(self.x + (self.w - fw) / 2.0, self.y + (self.h - fh) / 2.0, fw, fh)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Weight {
    Medium,
    Bold,
}

const VERTEX: &str = r#"#version 300 es
precision highp float;
layout(location=0) in vec4 rect; layout(location=1) in vec4 par;
layout(location=2) in vec4 c0; layout(location=3) in vec4 c1; layout(location=4) in vec4 ext;
uniform vec2 view;
out vec2 pos; out vec2 uv;
flat out vec4 r, p, a, b, q;
void main() {
  vec2 u = vec2(gl_VertexID & 1, gl_VertexID >> 1);
  float pad = par.w == 1. ? 0. : par.z + 1.;
  pos = mix(rect.xy - pad, rect.xy + rect.zw + pad, u);
  uv = mix(ext.xy, ext.zw, u);
  r = rect; p = par; a = c0; b = c1; q = ext;
  vec2 n = pos / view * 2. - 1.;
  gl_Position = vec4(n.x, -n.y, 0, 1);
}"#;

// Kinds: 0 rounded box, 1 glyph, 2 line, 3 arc, 4 image, 5 box used as a mask.
const FRAGMENT: &str = r#"#version 300 es
precision highp float;
in vec2 pos; in vec2 uv;
flat in vec4 r, p, a, b, q;
uniform sampler2D atlas; uniform sampler2D image;
out vec4 o;
float box(vec2 c, vec2 h, float rad) {
  vec2 d = abs(c) - h + rad;
  return length(max(d, 0.)) + min(max(d.x, d.y), 0.) - rad;
}
void main() {
  vec4 col = a; float cov = 1.;
  if (p.w == 1.) cov = texture(atlas, uv).r;
  else if (p.w == 2.) {
    vec2 ab = q.zw - q.xy, ap = pos - q.xy;
    float t = clamp(dot(ap, ab) / max(dot(ab, ab), 1e-4), 0., 1.);
    cov = clamp(p.x + .5 - length(ap - ab * t), 0., 1.);
  } else if (p.w == 3.) {
    vec2 d = pos - r.xy - r.zw * .5;
    float ang = mod(atan(d.y, d.x) - q.x, 6.2831853);
    float t = ang / q.y;
    vec2 e0 = p.x * vec2(cos(q.x), sin(q.x)), e1 = p.x * vec2(cos(q.x + q.y), sin(q.x + q.y));
    float dist = t <= 1. ? abs(length(d) - p.x) : min(length(d - e0), length(d - e1));
    cov = clamp(p.y + .5 - dist, 0., 1.);
    col = mix(a, b, t <= 1. ? t : (length(d - e0) < length(d - e1) ? 0. : 1.));
  } else {
    float d = box(pos - r.xy - r.zw * .5, r.zw * .5, min(p.x, min(r.z, r.w) * .5));
    cov = p.z > 0. ? 1. - smoothstep(-p.z, p.z, d) : clamp(.5 - d, 0., 1.);
    if (p.w == 4.) col = vec4(texture(image, (pos - r.xy) / r.zw).rgb, a.a);
    else if (p.y > 0.) col = mix(a, b, clamp(d + p.y + .5, 0., 1.));
    else col = mix(a, b, clamp((pos.y - r.y) / r.w, 0., 1.));
    if (p.w == 5.) { o = vec4(cov); return; }
  }
  float alpha = col.a * cov;
  float noise = fract(sin(dot(gl_FragCoord.xy, vec2(12.9898, 78.233))) * 43758.5453) - .5;
  o = vec4(col.rgb * alpha + noise * min(alpha, .5) / 128., alpha);
}"#;

const VIDEO_VERTEX: &str = r#"#version 300 es
precision highp float;
uniform vec4 dst;
out vec2 uv;
void main() {
  vec2 u = vec2(gl_VertexID & 1, gl_VertexID >> 1);
  uv = u;
  gl_Position = vec4(mix(dst.xy, dst.zw, u), 0, 1);
}"#;

// BT.709. When the picture is scaled down, four samples per pixel keep small text readable.
const VIDEO_FRAGMENT: &str = r#"#version 300 es
precision highp float;
in vec2 uv;
uniform sampler2D ty, tu, tv;
uniform bool nv12, full;
out vec4 o;
vec3 fetch(vec2 p) {
  vec2 c = nv12 ? texture(tu, p).rg : vec2(texture(tu, p).r, texture(tv, p).r);
  return vec3(texture(ty, p).r, c);
}
void main() {
  vec2 px = abs(vec2(dFdx(uv.x), dFdy(uv.y)));
  vec3 c;
  if (px.x * float(textureSize(ty, 0).x) > 1.05) {
    vec2 d = px * .25;
    c = (fetch(uv + d) + fetch(uv - d) + fetch(uv + vec2(d.x, -d.y)) + fetch(uv + vec2(-d.x, d.y))) * .25;
  } else c = fetch(uv);
  if (full) c.yz -= .50196; else c = (c - vec3(.062745, .50196, .50196)) * vec3(1.16438, 1.13839, 1.13839);
  o = vec4(clamp(vec3(c.x + 1.5748 * c.z, c.x - .18732 * c.y - .46812 * c.z, c.x + 1.8556 * c.y), 0., 1.), 1);
}"#;

const ATLAS: i32 = 1024;
const FLOATS: usize = 20;

#[allow(clippy::large_enum_variant)] // There are only a few.
enum Font_ {
    Built(FontRef<'static>),
    System(FontVec),
}

impl Font_ {
    fn id(&self, c: char) -> GlyphId {
        match self {
            Font_::Built(f) => f.glyph_id(c),
            Font_::System(f) => f.glyph_id(c),
        }
    }
    /// ab_glyph scales by line height; convert from the usual em size.
    fn scale(&self, em: f32) -> PxScale {
        let (h, u) = match self {
            Font_::Built(f) => (f.height_unscaled(), f.units_per_em()),
            Font_::System(f) => (f.height_unscaled(), f.units_per_em()),
        };
        PxScale::from(em * h / u.unwrap_or(1000.0))
    }
    fn advance(&self, id: GlyphId, em: f32) -> f32 {
        match self {
            Font_::Built(f) => f.as_scaled(self.scale(em)).h_advance(id),
            Font_::System(f) => f.as_scaled(self.scale(em)).h_advance(id),
        }
    }
    fn outline(&self, id: GlyphId, em: f32, dx: f32) -> Option<ab_glyph::OutlinedGlyph> {
        let g = id.with_scale_and_position(self.scale(em), point(dx, 0.0));
        match self {
            Font_::Built(f) => f.outline_glyph(g),
            Font_::System(f) => f.outline_glyph(g),
        }
    }
}

#[derive(Clone, Copy)]
struct Glyph {
    /// Offset from the pen, and size, in pixels.
    at: [f32; 4],
    uv: [f32; 4],
}

/// Keys: font, glyph, size in quarter pixels, horizontal position in quarter pixels.
type GlyphKey = (u8, u16, u16, u8);

struct Text {
    fonts: Vec<Font_>,
    chars: HashMap<(char, Weight), (u8, GlyphId)>,
    glyphs: HashMap<GlyphKey, Option<Glyph>>,
    shelf: (i32, i32, i32),
}

impl Text {
    fn new() -> Text {
        let load = |b| Font_::Built(FontRef::try_from_slice(b).expect("built-in font"));
        Text {
            fonts: vec![
                load(include_bytes!("../assets/inter-medium.otf")),
                load(include_bytes!("../assets/inter-semibold.otf")),
            ],
            chars: HashMap::new(),
            glyphs: HashMap::new(),
            shelf: (1, 1, 0),
        }
    }

    fn lookup(&mut self, c: char, w: Weight) -> (u8, GlyphId) {
        if let Some(r) = self.chars.get(&(c, w)) {
            return *r;
        }
        let main = w as u8;
        let mut r = (main, self.fonts[main as usize].id(c));
        if r.1.0 == 0 && !c.is_control() {
            // Computer names can use any script. Borrow the system's font for those.
            let known = (2..self.fonts.len()).find(|i| self.fonts[*i].id(c).0 != 0);
            let found = known.or_else(|| {
                let f = system_font(c).filter(|_| self.fonts.len() < 8)?;
                self.fonts.push(f);
                Some(self.fonts.len() - 1)
            });
            if let Some(i) = found {
                r = (i as u8, self.fonts[i].id(c));
            }
        }
        self.chars.insert((c, w), r);
        r
    }
}

fn system_font(c: char) -> Option<Font_> {
    let out = std::process::Command::new("fc-match")
        .args(["-f", "%{index} %{file}", &format!("sans:charset={:x}", c as u32)])
        .output()
        .ok()?;
    let s = String::from_utf8(out.stdout).ok()?;
    let (index, file) = s.split_once(' ')?;
    let f = FontVec::try_from_vec_and_index(std::fs::read(file).ok()?, index.parse().ok()?).ok()?;
    let f = Font_::System(f);
    (f.id(c).0 != 0).then_some(f)
}

pub struct Texture(glow::Texture);

enum Op {
    Shapes(usize),
    Image(glow::Texture),
}

pub struct Gfx {
    gl: glow::Context,
    ui: glow::Program,
    ui_view: Option<glow::UniformLocation>,
    video: glow::Program,
    uniforms: HashMap<&'static str, glow::UniformLocation>,
    vbo: glow::Buffer,
    vao: glow::VertexArray,
    empty_vao: glow::VertexArray,
    atlas: glow::Texture,
    text: Text,
    data: Vec<f32>,
    ops: Vec<Op>,
    planes: [glow::Texture; 3],
    plane_sizes: [(i32, i32, u32); 3],
    layout: Layout,
    fbo: glow::Framebuffer,
    /// Size of the current video picture, if there is one.
    pub picture: Option<(i32, i32)>,
    pub scale: f32,
    /// Window size in physical pixels.
    pub size: (u32, u32),
}

impl Gfx {
    pub fn new(gl: glow::Context) -> Result<Gfx, String> {
        unsafe {
            let ui = program(&gl, VERTEX, FRAGMENT)?;
            let video = program(&gl, VIDEO_VERTEX, VIDEO_FRAGMENT)?;
            gl.use_program(Some(ui));
            gl.uniform_1_i32(gl.get_uniform_location(ui, "atlas").as_ref(), 0);
            gl.uniform_1_i32(gl.get_uniform_location(ui, "image").as_ref(), 1);
            let uniforms = ["dst", "ty", "tu", "tv", "nv12", "full"]
                .into_iter()
                .filter_map(|n| Some((n, gl.get_uniform_location(video, n)?)))
                .collect();
            let empty_vao = gl.create_vertex_array()?;
            let vao = gl.create_vertex_array()?;
            let vbo = gl.create_buffer()?;
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            for i in 0..5 {
                gl.enable_vertex_attrib_array(i);
                gl.vertex_attrib_pointer_f32(i, 4, glow::FLOAT, false, FLOATS as i32 * 4, i as i32 * 16);
                gl.vertex_attrib_divisor(i, 1);
            }
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            let atlas = texture(&gl, glow::NEAREST)?;
            let blank = vec![0u8; (ATLAS * ATLAS) as usize];
            upload(&gl, glow::R8, ATLAS, ATLAS, glow::RED, Some(&blank));
            let planes = [texture(&gl, glow::LINEAR)?, texture(&gl, glow::LINEAR)?, texture(&gl, glow::LINEAR)?];
            Ok(Gfx {
                ui_view: gl.get_uniform_location(ui, "view"),
                fbo: gl.create_framebuffer()?,
                gl,
                ui,
                video,
                uniforms,
                vbo,
                vao,
                empty_vao,
                atlas,
                text: Text::new(),
                data: vec![],
                ops: vec![],
                planes,
                plane_sizes: [(0, 0, 0); 3],
                layout: Layout::Nv12,
                picture: None,
                scale: 1.0,
                size: (1, 1),
            })
        }
    }

    /// Window size in logical pixels.
    pub fn logical(&self) -> (f32, f32) {
        (self.size.0 as f32 / self.scale, self.size.1 as f32 / self.scale)
    }

    /// Rounds to whole physical pixels.
    fn snap(&self, v: f32) -> f32 {
        (v * self.scale).round() / self.scale
    }

    pub fn snapped(&self, r: Rect) -> Rect {
        let (x, y) = (self.snap(r.x), self.snap(r.y));
        Rect::new(x, y, self.snap(r.x + r.w) - x, self.snap(r.y + r.h) - y)
    }

    // ---- shapes ----

    fn push(&mut self, r: Rect, p: [f32; 4], c0: Color, c1: Color, q: [f32; 4]) {
        let s = self.scale;
        self.data.extend([r.x * s, r.y * s, r.w * s, r.h * s]);
        self.data.extend(p);
        self.data.extend(c0);
        self.data.extend(c1);
        self.data.extend(q);
        match self.ops.last_mut() {
            Some(Op::Shapes(n)) => *n += 1,
            _ => self.ops.push(Op::Shapes(1)),
        }
    }

    pub fn rect(&mut self, r: Rect, radius: f32, c: Color) {
        self.gradient(r, radius, c, c);
    }

    /// Fades from `top` to `bottom`.
    pub fn gradient(&mut self, r: Rect, radius: f32, top: Color, bottom: Color) {
        let r = self.snapped(r);
        self.push(r, [radius * self.scale, 0.0, 0.0, 0.0], top, bottom, [0.0; 4]);
    }

    pub fn bordered(&mut self, r: Rect, radius: f32, fill: Color, border: Color) {
        let r = self.snapped(r);
        let w = self.scale.round().max(1.0);
        self.push(r, [radius * self.scale, w, 0.0, 0.0], fill, border, [0.0; 4]);
    }

    pub fn shadow(&mut self, r: Rect, radius: f32, blur: f32, c: Color) {
        let s = self.scale;
        self.push(r, [(radius + blur * 0.5) * s, 0.0, blur * s, 0.0], c, c, [0.0; 4]);
    }

    pub fn line(&mut self, a: (f32, f32), b: (f32, f32), width: f32, c: Color) {
        let (s, w) = (self.scale, width / 2.0);
        let (x, y) = (a.0.min(b.0) - w, a.1.min(b.1) - w);
        let r = Rect::new(x, y, a.0.max(b.0) + w - x, a.1.max(b.1) + w - y);
        self.push(r, [w * s, 0.0, 0.0, 2.0], c, c, [a.0 * s, a.1 * s, b.0 * s, b.1 * s]);
    }

    /// Angles in radians, clockwise from the right. Fades from `c0` to `c1` along the arc.
    #[allow(clippy::too_many_arguments)]
    pub fn arc(&mut self, center: (f32, f32), radius: f32, width: f32, start: f32, sweep: f32, c0: Color, c1: Color) {
        let (s, o) = (self.scale, radius + width / 2.0);
        let r = Rect::new(center.0 - o, center.1 - o, o * 2.0, o * 2.0);
        self.push(r, [radius * s, width / 2.0 * s, 0.0, 3.0], c0, c1, [start, sweep, 0.0, 0.0]);
    }

    pub fn image(&mut self, t: &Texture, r: Rect, radius: f32, alpha: f32) {
        let r = self.snapped(r);
        self.ops.push(Op::Image(t.0));
        self.push(r, [radius * self.scale, 0.0, 0.0, 4.0], [0.0, 0.0, 0.0, alpha], [0.0; 4], [0.0; 4]);
    }

    // ---- text ----

    pub fn text_width(&mut self, s: &str, size: f32, w: Weight) -> f32 {
        let em = size * self.scale;
        let mut x = 0.0;
        for c in s.chars() {
            let (f, id) = self.text.lookup(c, w);
            x += self.text.fonts[f as usize].advance(id, em);
        }
        x / self.scale
    }

    /// Draws one line. `y` is the middle of the capital letters. Returns the width.
    pub fn text(&mut self, x: f32, y: f32, size: f32, w: Weight, c: Color, s: &str) -> f32 {
        let em = (size * self.scale * 4.0).round() / 4.0;
        let base = (y * self.scale + em * 0.3636).round();
        let start = x * self.scale;
        let mut pen = start;
        for ch in s.chars() {
            let (f, id) = self.text.lookup(ch, w);
            let sub = (pen.fract() * 4.0).floor().clamp(0.0, 3.0);
            if let Some(g) = self.glyph((f, id.0, (em * 4.0) as u16, sub as u8), em) {
                let k = 1.0 / self.scale;
                let r = Rect::new((pen.floor() + g.at[0]) * k, (base + g.at[1]) * k, g.at[2] * k, g.at[3] * k);
                self.push(r, [0.0, 0.0, 0.0, 1.0], c, c, g.uv);
            }
            pen += self.text.fonts[f as usize].advance(id, em);
        }
        (pen - start) / self.scale
    }

    pub fn text_center(&mut self, x: f32, y: f32, size: f32, w: Weight, c: Color, s: &str) {
        let tw = self.text_width(s, size, w);
        self.text(x - tw / 2.0, y, size, w, c, s);
    }

    /// Shortens with an ellipsis to fit `max`.
    pub fn fit_text(&mut self, s: &str, size: f32, w: Weight, max: f32) -> String {
        if self.text_width(s, size, w) <= max {
            return s.into();
        }
        let mut out = String::new();
        let mut room = max - self.text_width("…", size, w);
        for c in s.chars() {
            room -= self.text_width(c.encode_utf8(&mut [0; 4]), size, w);
            if room < 0.0 {
                break;
            }
            out.push(c);
        }
        out.truncate(out.trim_end().len());
        out.push('…');
        out
    }

    /// Breaks into lines no wider than `max`.
    pub fn wrap(&mut self, s: &str, size: f32, w: Weight, max: f32) -> Vec<String> {
        let mut lines: Vec<String> = vec![String::new()];
        for word in s.split_whitespace() {
            let cur = lines.last_mut().unwrap();
            let next = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if cur.is_empty() || self.text_width(&next, size, w) <= max {
                *cur = next;
            } else {
                lines.push(word.into());
            }
        }
        lines.into_iter().map(|l| self.fit_text(&l, size, w, max)).collect()
    }

    fn glyph(&mut self, key: GlyphKey, em: f32) -> Option<Glyph> {
        if let Some(g) = self.text.glyphs.get(&key) {
            return *g;
        }
        let out = self.text.fonts[key.0 as usize].outline(GlyphId(key.1), em, key.3 as f32 / 4.0 + 0.125);
        let g = out.and_then(|o| {
            let b = o.px_bounds();
            let (w, h) = (b.width().ceil() as i32, b.height().ceil() as i32);
            if w <= 0 || h <= 0 || w > 256 || h > 256 {
                return None;
            }
            let (mut x, mut y, mut row) = self.text.shelf;
            if x + w + 1 > ATLAS {
                (x, y, row) = (1, y + row + 1, 0);
            }
            if y + h + 1 > ATLAS {
                // Full. What was queued may point at replaced glyphs for one frame.
                self.text.glyphs.clear();
                (x, y, row) = (1, 1, 0);
            }
            self.text.shelf = (x + w + 1, y, row.max(h));
            let mut px = vec![0u8; (w * h) as usize];
            o.draw(|gx, gy, c| {
                if let Some(p) = px.get_mut((gy as i32 * w + gx as i32) as usize) {
                    *p = (c.clamp(0.0, 1.0) * 255.0) as u8;
                }
            });
            unsafe {
                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
                self.gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    x,
                    y,
                    w,
                    h,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&px)),
                );
            }
            let a = ATLAS as f32;
            Some(Glyph {
                at: [b.min.x, b.min.y, w as f32, h as f32],
                uv: [x as f32 / a, y as f32 / a, (x + w) as f32 / a, (y + h) as f32 / a],
            })
        });
        self.text.glyphs.insert(key, g);
        g
    }

    // ---- frame ----

    pub fn begin(&mut self, clear: Color) {
        self.data.clear();
        self.ops.clear();
        unsafe {
            self.gl.viewport(0, 0, self.size.0 as i32, self.size.1 as i32);
            self.gl.clear_color(clear[0], clear[1], clear[2], clear[3]);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
        }
    }

    /// Draws everything queued since `begin`. A corner radius rounds the window itself.
    pub fn end(&mut self, corner: Option<f32>) {
        if let Some(r) = corner {
            let (w, h) = self.logical();
            self.ops.push(Op::Shapes(0));
            self.push(Rect::new(0.0, 0.0, w, h), [r * self.scale, 0.0, 0.0, 5.0], [0.0; 4], [0.0; 4], [0.0; 4]);
        }
        let gl = &self.gl;
        unsafe {
            gl.use_program(Some(self.ui));
            gl.uniform_2_f32(self.ui_view.as_ref(), self.size.0 as f32, self.size.1 as f32);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
            gl.bind_vertex_array(Some(self.vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            let bytes = std::slice::from_raw_parts(self.data.as_ptr().cast::<u8>(), self.data.len() * 4);
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STREAM_DRAW);
            let mut first = 0;
            for (i, op) in self.ops.iter().enumerate() {
                match op {
                    Op::Image(t) => {
                        gl.active_texture(glow::TEXTURE1);
                        gl.bind_texture(glow::TEXTURE_2D, Some(*t));
                    }
                    Op::Shapes(n) => {
                        if corner.is_some() && i == self.ops.len() - 1 {
                            // Multiplies what is already there by the coverage.
                            gl.blend_func(glow::ZERO, glow::SRC_ALPHA);
                        }
                        // GLES 3.0 has no base instance, so point the attributes at the range.
                        for a in 0..5 {
                            let at = (first * FLOATS * 4) as i32 + a as i32 * 16;
                            gl.vertex_attrib_pointer_f32(a, 4, glow::FLOAT, false, FLOATS as i32 * 4, at);
                        }
                        gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, *n as i32);
                        first += n;
                    }
                }
            }
            gl.disable(glow::BLEND);
        }
    }

    // ---- video ----

    pub fn clear_picture(&mut self) {
        self.picture = None;
    }

    pub fn upload_frame(&mut self, f: &Frame) {
        let Some(layout) = f.layout() else { return };
        let (w, h) = f.size();
        let (cw, ch) = ((w + 1) / 2, (h + 1) / 2);
        let planes = match layout {
            Layout::Nv12 => 2,
            Layout::I420 { .. } => 3,
        };
        for i in 0..planes {
            let (pw, ph) = if i == 0 { (w, h) } else { (cw, ch) };
            let Some((data, stride)) = f.plane(i, ph) else { return };
            let two = planes == 2 && i == 1;
            let (internal, format) = if two { (glow::RG8, glow::RG) } else { (glow::R8, glow::RED) };
            unsafe {
                let gl = &self.gl;
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.planes[i]));
                if self.plane_sizes[i] != (pw, ph, internal) {
                    upload(gl, internal, pw, ph, format, None);
                    self.plane_sizes[i] = (pw, ph, internal);
                }
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, if two { stride / 2 } else { stride });
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    pw,
                    ph,
                    format,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(data)),
                );
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            }
        }
        self.layout = layout;
        self.picture = Some((w, h));
    }

    /// Draws the picture right away, so it ends up below everything queued.
    pub fn draw_picture(&self, r: Rect) {
        let (w, h) = self.logical();
        let x = |v: f32| v / w * 2.0 - 1.0;
        let y = |v: f32| 1.0 - v / h * 2.0;
        self.blit([x(r.x), y(r.y), x(r.x + r.w), y(r.y + r.h)]);
    }

    fn blit(&self, dst: [f32; 4]) {
        if self.picture.is_none() {
            return;
        }
        let gl = &self.gl;
        let u = |n| self.uniforms.get(n);
        unsafe {
            gl.use_program(Some(self.video));
            for (i, n) in ["ty", "tu", "tv"].into_iter().enumerate() {
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.planes[i]));
                gl.uniform_1_i32(u(n), i as i32);
            }
            gl.uniform_4_f32(u("dst"), dst[0], dst[1], dst[2], dst[3]);
            gl.uniform_1_i32(u("nv12"), (self.layout == Layout::Nv12) as i32);
            gl.uniform_1_i32(u("full"), (self.layout == Layout::I420 { full_range: true }) as i32);
            gl.bind_vertex_array(Some(self.empty_vao));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
    }

    /// Keeps a small copy of the picture, in graphics memory only.
    pub fn thumbnail(&mut self) -> Option<Texture> {
        let (w, h) = self.picture?;
        // Fills 16:9, cutting off what sticks out.
        let wide = (w as f32 / h as f32) / (16.0 / 9.0);
        let (x, y) = (wide.max(1.0), (1.0 / wide).max(1.0));
        unsafe {
            self.gl.active_texture(glow::TEXTURE1);
            let t = texture(&self.gl, glow::LINEAR).ok()?;
            upload(&self.gl, glow::RGBA8, 640, 360, glow::RGBA, None);
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo));
            self.gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(t), 0);
            self.gl.viewport(0, 0, 640, 360);
            // Textures start at the bottom, so this stores the picture the way `image` reads it.
            self.blit([-x, -y, x, y]);
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            Some(Texture(t))
        }
    }

    pub fn free(&self, t: Texture) {
        unsafe { self.gl.delete_texture(t.0) }
    }
}

unsafe fn texture(gl: &glow::Context, filter: u32) -> Result<glow::Texture, String> {
    unsafe {
        let t = gl.create_texture()?;
        gl.bind_texture(glow::TEXTURE_2D, Some(t));
        for (k, v) in [
            (glow::TEXTURE_MIN_FILTER, filter),
            (glow::TEXTURE_MAG_FILTER, filter),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, k, v as i32);
        }
        Ok(t)
    }
}

unsafe fn upload(gl: &glow::Context, internal: u32, w: i32, h: i32, format: u32, data: Option<&[u8]>) {
    let data = glow::PixelUnpackData::Slice(data);
    unsafe { gl.tex_image_2d(glow::TEXTURE_2D, 0, internal as i32, w, h, 0, format, glow::UNSIGNED_BYTE, data) }
}

unsafe fn program(gl: &glow::Context, vs: &str, fs: &str) -> Result<glow::Program, String> {
    unsafe {
        let p = gl.create_program()?;
        for (kind, src) in [(glow::VERTEX_SHADER, vs), (glow::FRAGMENT_SHADER, fs)] {
            let s = gl.create_shader(kind)?;
            gl.shader_source(s, src);
            gl.compile_shader(s);
            if !gl.get_shader_compile_status(s) {
                return Err(gl.get_shader_info_log(s));
            }
            gl.attach_shader(p, s);
            gl.delete_shader(s);
        }
        gl.link_program(p);
        if gl.get_program_link_status(p) { Ok(p) } else { Err(gl.get_program_info_log(p)) }
    }
}
