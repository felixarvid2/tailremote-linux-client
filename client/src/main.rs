//! A small native viewer for TailRemote hosts.

/// Picks the interface language: English or Swedish.
macro_rules! t {
    ($en:expr, $sv:expr) => {
        if crate::swedish() { $sv } else { $en }
    };
}

mod app;
mod discover;
mod gfx;
mod grab;
mod media;
mod net;
mod remote;
mod session;
mod store;
mod ui;

use app::{App, Frame};
use copypasta::ClipboardProvider;
use glutin::config::{Config, ConfigTemplateBuilder, GlConfig};
use glutin::context::{ContextApi, ContextAttributesBuilder, NotCurrentGlContext, PossiblyCurrentContext, Version};
use glutin::display::{Display, DisplayApiPreference, GlDisplay};
use glutin::surface::{GlSurface, Surface, SurfaceAttributesBuilder, SwapInterval, WindowSurface};
use std::num::NonZeroU32;
use std::sync::{Arc, OnceLock};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::platform::{wayland, x11};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle};
use winit::window::{Window, WindowId};

const APP_ID: &str = "tailremote-viewer";
const HELP: &str = "TailRemote viewer

Usage: tailremote-viewer [OPTIONS] [ADDRESS]

ADDRESS is a computer name, or the link TailRemote shows on that computer.

  -f, --fullscreen  start in full screen
  -V, --version     show the version
  -h, --help        show this help

While connected:
  Ctrl+Alt+Shift+F  full screen
  Ctrl+Alt+Shift+M  sound
  Ctrl+Alt+Shift+D  statistics
  Ctrl+Alt+Shift+Q  disconnect";

/// What other threads send to the window.
pub enum Ev {
    Scan(discover::Scan),
    Session(u64, session::Event),
}

pub fn swedish() -> bool {
    static SV: OnceLock<bool> = OnceLock::new();
    *SV.get_or_init(|| {
        let set = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
        set("LC_ALL").or_else(|| set("LC_MESSAGES")).or_else(|| set("LANG")).is_some_and(|l| l.starts_with("sv"))
    })
}

struct Gl {
    surface: Surface<WindowSurface>,
    context: PossiblyCurrentContext,
    size: (u32, u32),
}

struct Main {
    proxy: EventLoopProxy<Ev>,
    address: Option<String>,
    fullscreen: bool,
    // Dropped in this order: the window outlives what draws on it.
    app: Option<App>,
    gl: Option<Gl>,
    error: Option<String>,
}

/// Desktops that arrange windows themselves need no buttons or resize edges.
fn tiling() -> bool {
    ["SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE", "NIRI_SOCKET", "I3SOCK"].iter().any(|k| std::env::var_os(k).is_some())
}

impl Main {
    fn open(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        let err =
            |e: &dyn std::fmt::Display| format!("{}: {e}", t!("Could not start OpenGL", "Kunde inte starta OpenGL"));
        let mut attrs = Window::default_attributes()
            .with_title("TailRemote")
            .with_inner_size(LogicalSize::new(1000.0, 724.0))
            .with_min_inner_size(LogicalSize::new(420.0, 360.0))
            .with_decorations(false)
            .with_transparent(true);
        let raw = el.display_handle().map_err(|e| err(&e))?.as_raw();
        let is_wayland = matches!(raw, RawDisplayHandle::Wayland(_));
        attrs = if is_wayland {
            wayland::WindowAttributesExtWayland::with_name(attrs, APP_ID, APP_ID)
        } else {
            x11::WindowAttributesExtX11::with_name(attrs, APP_ID, APP_ID)
        };

        let display = unsafe { Display::new(raw, DisplayApiPreference::Egl) }.map_err(|e| err(&e))?;
        let template = ConfigTemplateBuilder::new().with_alpha_size(8).build();
        let configs = unsafe { display.find_configs(template) }.map_err(|e| err(&e))?;
        let mut configs: Vec<Config> = configs.collect();
        // Transparency first, for the rounded corners.
        configs.sort_by_key(|c| (c.supports_transparency() != Some(true), c.num_samples(), c.depth_size()));
        let mut last = t!("no usable format", "inget användbart format").to_string();
        for config in configs {
            let mut a = attrs.clone();
            if !is_wayland && let Some(v) = glutin::platform::x11::X11GlConfigExt::x11_visual(&config) {
                a = x11::WindowAttributesExtX11::with_x11_visual(a, v.visual_id() as _);
            }
            match self.try_open(el, &display, &config, a, is_wayland) {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(err(&last))
    }

    fn try_open(
        &mut self,
        el: &ActiveEventLoop,
        display: &Display,
        config: &Config,
        attrs: winit::window::WindowAttributes,
        is_wayland: bool,
    ) -> Result<(), String> {
        let s = |e: glutin::error::Error| e.to_string();
        let window = Arc::new(el.create_window(attrs).map_err(|e| e.to_string())?);
        let handle = window.window_handle().map_err(|e| e.to_string())?.as_raw();
        let api = ContextApi::Gles(Some(Version::new(3, 0)));
        let context = ContextAttributesBuilder::new().with_context_api(api).build(Some(handle));
        let context = unsafe { display.create_context(config, &context) }.map_err(s)?;
        let size = window.inner_size();
        let nz = |v: u32| NonZeroU32::new(v.max(1)).unwrap();
        let surface = SurfaceAttributesBuilder::<WindowSurface>::new().build(handle, nz(size.width), nz(size.height));
        let surface = unsafe { display.create_window_surface(config, &surface) }.map_err(s)?;
        let context = context.make_current(&surface).map_err(s)?;
        // Waiting for the screen here would hold up input. Drawing is paced elsewhere.
        let _ = surface.set_swap_interval(&context, SwapInterval::DontWait);
        let gl = unsafe { glow::Context::from_loader_function_cstr(|n| display.get_proc_address(n)) };
        let gfx = gfx::Gfx::new(gl)?;

        let clipboard: Option<Box<dyn ClipboardProvider>> = match window.display_handle().map(|h| h.as_raw()) {
            Ok(RawDisplayHandle::Wayland(d)) => {
                let (_, c) =
                    unsafe { copypasta::wayland_clipboard::create_clipboards_from_external(d.display.as_ptr()) };
                Some(Box::new(c))
            }
            _ => copypasta::ClipboardContext::new().ok().map(|c| Box::new(c) as _),
        };
        let frame = Frame { buttons: !tiling(), alpha: is_wayland && config.supports_transparency() == Some(true) };
        if self.fullscreen {
            window.set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
        }
        let mut app = App::new(gfx, window, self.proxy.clone(), frame, clipboard);
        if let Some(a) = self.address.take() {
            app.open_address(&a);
        }
        self.app = Some(app);
        self.gl = Some(Gl { surface, context, size: (size.width, size.height) });
        Ok(())
    }

    fn draw(&mut self) {
        let (Some(app), Some(gl)) = (&mut self.app, &mut self.gl) else { return };
        let s = app.window.inner_size();
        if (s.width, s.height) != gl.size
            && let (Some(w), Some(h)) = (NonZeroU32::new(s.width), NonZeroU32::new(s.height))
        {
            gl.surface.resize(&gl.context, w, h);
            gl.size = (s.width, s.height);
        }
        app.draw();
        app.window.pre_present_notify();
        let _ = gl.surface.swap_buffers(&gl.context);
    }
}

impl ApplicationHandler<Ev> for Main {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.app.is_none()
            && let Err(e) = self.open(el)
        {
            self.error = Some(e);
            el.exit();
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, e: Ev) {
        if let Some(app) = &mut self.app {
            app.event(e);
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, e: WindowEvent) {
        if matches!(e, WindowEvent::RedrawRequested) {
            self.draw();
        } else if let Some(app) = &mut self.app {
            app.window_event(e);
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let Some(app) = &mut self.app else { return };
        if app.quit {
            app.shutdown();
            el.exit();
            return;
        }
        el.set_control_flow(app.tick().map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

fn main() {
    let (mut address, mut fullscreen) = (None, false);
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "-h" | "--help" => return println!("{HELP}"),
            "-V" | "--version" => return println!("tailremote-viewer {}", env!("CARGO_PKG_VERSION")),
            "-f" | "--fullscreen" => fullscreen = true,
            _ if !a.starts_with('-') && address.is_none() => address = Some(a),
            _ => {
                eprintln!("tailremote-viewer: {} {a}\n\n{HELP}", t!("unexpected argument", "oväntat argument"));
                std::process::exit(2);
            }
        }
    }
    let run = || -> Result<(), String> {
        let el = EventLoop::<Ev>::with_user_event().build().map_err(|e| e.to_string())?;
        let mut m = Main { proxy: el.create_proxy(), address, fullscreen, app: None, gl: None, error: None };
        el.run_app(&mut m).map_err(|e| e.to_string())?;
        m.error.take().map_or(Ok(()), Err)
    };
    if let Err(e) = run() {
        eprintln!("tailremote-viewer: {e}");
        std::process::exit(1);
    }
}
