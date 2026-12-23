//! Sends shortcuts the desktop normally keeps (Super, Alt+Tab) to the remote computer.

use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Manager,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1 as Inhibitor,
};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use winit::window::Window;
use x11_dl::xlib;

#[allow(clippy::large_enum_variant)] // There is only one.
pub enum Grab {
    Wayland(Wayland),
    X11 { lib: Box<xlib::Xlib>, display: *mut xlib::Display, window: xlib::Window, on: bool },
}

pub struct Wayland {
    queue: EventQueue<State>,
    manager: Manager,
    seat: wl_seat::WlSeat,
    surface: wl_surface::WlSurface,
    active: Option<Inhibitor>,
}

pub struct State;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore Manager);
delegate_noop!(State: ignore Inhibitor);

impl Grab {
    /// `None` when the compositor does not offer it.
    pub fn new(window: &Window) -> Option<Grab> {
        match (window.display_handle().ok()?.as_raw(), window.window_handle().ok()?.as_raw()) {
            (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) => {
                // The pointers belong to winit, which outlives this value.
                let backend = unsafe { Backend::from_foreign_display(d.display.as_ptr().cast()) };
                let conn = Connection::from_backend(backend);
                let (globals, queue) = registry_queue_init::<State>(&conn).ok()?;
                let qh = queue.handle();
                let manager = globals.bind(&qh, 1..=1, ()).ok()?;
                let seat = globals.bind(&qh, 1..=1, ()).ok()?;
                let id =
                    unsafe { ObjectId::from_ptr(wl_surface::WlSurface::interface(), w.surface.as_ptr().cast()).ok()? };
                let surface = wl_surface::WlSurface::from_id(&conn, id).ok()?;
                Some(Grab::Wayland(Wayland { queue, manager, seat, surface, active: None }))
            }
            (RawDisplayHandle::Xlib(d), RawWindowHandle::Xlib(w)) => Some(Grab::X11 {
                lib: Box::new(xlib::Xlib::open().ok()?),
                display: d.display?.as_ptr().cast(),
                window: w.window,
                on: false,
            }),
            _ => None,
        }
    }

    pub fn set(&mut self, want: bool) {
        match self {
            Grab::Wayland(w) => {
                if want && w.active.is_none() {
                    let qh = w.queue.handle();
                    w.active = Some(w.manager.inhibit_shortcuts(&w.surface, &w.seat, &qh, ()));
                } else if !want {
                    let Some(i) = w.active.take() else { return };
                    i.destroy();
                } else {
                    return;
                }
                let _ = w.queue.flush();
                let _ = w.queue.dispatch_pending(&mut State);
            }
            Grab::X11 { lib, display, window, on } => {
                if want == *on {
                    return;
                }
                unsafe {
                    if want {
                        let mode = xlib::GrabModeAsync;
                        let r = (lib.XGrabKeyboard)(*display, *window, xlib::True, mode, mode, xlib::CurrentTime);
                        *on = r == xlib::GrabSuccess;
                    } else {
                        (lib.XUngrabKeyboard)(*display, xlib::CurrentTime);
                        *on = false;
                    }
                    (lib.XFlush)(*display);
                }
            }
        }
    }
}
