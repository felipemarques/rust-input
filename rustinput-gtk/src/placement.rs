//! Windows that open centered on the screen with the mouse pointer (0.65.0,
//! the first show 0.65.1, Windows 0.66.0).
//!
//! GTK4 has no call to position a window, so the window manager places it.
//! Muffin (Cinnamon) puts a window that is shown again, from the system tray
//! for instance, exactly at the corner of the monitor, which leaves its title
//! bar under the panel of a lower monitor. On X11 the window is therefore
//! moved on the map signal, over the Xlib connection of GDK itself, so the
//! window manager receives the move after the map request, in order. The
//! position hint (`PPosition`, `USPosition`) tells it not to place the window
//! again.
//!
//! On Windows GDK itself puts a window, each time it is shown, where Windows
//! places new windows (`CW_USEDEFAULT`, near the top left corner of the main
//! monitor). There the window is moved on the map signal too, which comes
//! after GDK has shown it with its size, and centered on the work area (the
//! monitor without the taskbar). Elsewhere (Wayland, macOS) nothing is done.

use gtk::prelude::*;

/// Centers `window` on the monitor with the mouse pointer each time it is
/// shown. Windows with a parent (the window manager, or GDK on Windows,
/// centers them over it) and maximized or fullscreen ones are left alone.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn center_when_shown(window: &impl IsA<gtk::Window>) {
    window.upcast_ref::<gtk::Window>().connect_map(x11::center);
}

/// Centers `window` on the monitor with the mouse pointer each time it is
/// shown (0.66.0).
#[cfg(windows)]
pub(crate) fn center_when_shown(window: &impl IsA<gtk::Window>) {
    window
        .upcast_ref::<gtk::Window>()
        .connect_map(win32::center);
}

/// Nothing to do on macOS.
#[cfg(target_os = "macos")]
pub(crate) fn center_when_shown(_window: &impl IsA<gtk::Window>) {}

/// A rectangle in device pixels.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// Where the top left corner of a window of `width` by `height` goes to be
/// centered on the monitor with the pointer; `fallback` is the index of the
/// monitor used when the pointer is on none. The window never starts above or
/// left of the monitor, so a window larger than it shows its top.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn centered_position(
    monitors: &[Rect],
    pointer: (i32, i32),
    fallback: usize,
    width: i32,
    height: i32,
) -> Option<(i32, i32)> {
    let contains = |m: &&Rect| {
        pointer.0 >= m.x
            && pointer.0 < m.x + m.width
            && pointer.1 >= m.y
            && pointer.1 < m.y + m.height
    };
    let monitor = monitors
        .iter()
        .find(contains)
        .or_else(|| monitors.get(fallback))
        .or_else(|| monitors.first())?;
    Some((
        (monitor.x + (monitor.width - width) / 2).max(monitor.x),
        (monitor.y + (monitor.height - height) / 2).max(monitor.y),
    ))
}

#[cfg(all(unix, not(target_os = "macos")))]
mod x11 {
    use std::{cell::RefCell, rc::Rc};

    use super::{Rect, centered_position};
    use gdk4_x11::x11::xlib;
    use gtk::{glib, prelude::*};

    pub(super) fn center(window: &gtk::Window) {
        center_now(window, true);
    }

    /// Centers `window` now, or, when its X window does not have its size yet
    /// and `may_wait`, once it has (0.65.1).
    fn center_now(window: &gtk::Window, may_wait: bool) {
        if window.transient_for().is_some() || window.is_maximized() || window.is_fullscreen() {
            return;
        }
        let Some(surface) = window.surface() else {
            return;
        };
        let Some(x_surface) = surface.downcast_ref::<gdk4_x11::X11Surface>() else {
            return;
        };
        let display = surface.display();
        let Some(x_display) = display.downcast_ref::<gdk4_x11::X11Display>() else {
            return;
        };
        let xid = x_surface.xid();
        // SAFETY: the pointer is the connection of GDK, valid while the
        // display lives, and used only here on the main thread, as GDK does.
        let dpy = unsafe { x_display.xdisplay() };
        if dpy.is_null() {
            return;
        }
        let root = x_display.xrootwindow();

        // the size the server has: the cached one of the surface is 1x1 at the
        // first map
        let (mut root_return, mut x, mut y) = (0, 0, 0);
        let (mut w, mut h, mut border, mut depth) = (0, 0, 0, 0);
        // SAFETY: valid display and window; all out parameters are valid.
        let ok = unsafe {
            xlib::XGetGeometry(
                dpy,
                xid,
                &mut root_return,
                &mut x,
                &mut y,
                &mut w,
                &mut h,
                &mut border,
                &mut depth,
            )
        };
        if ok == 0 {
            return;
        }
        // At the first map the size GDK asked for may not be applied yet: the
        // request goes through the window manager, and the X window is still
        // 1x1 (2 times in 5 under Muffin). Centering that would leave the
        // window off center, so it is centered when the surface gets its size,
        // before its first frame.
        if w <= 1 || h <= 1 {
            if may_wait {
                log::debug!("the window has no size yet, centering it once it has");
                let handler = Rc::new(RefCell::new(None));
                let id = surface.connect_layout(glib::clone!(
                    #[weak]
                    window,
                    #[strong]
                    handler,
                    move |surface, _, _| {
                        if let Some(id) = handler.borrow_mut().take() {
                            surface.disconnect(id);
                        }
                        center_now(&window, false);
                    }
                ));
                handler.replace(Some(id));
            }
            return;
        }

        let (mut root_r, mut child_r) = (0, 0);
        let (mut px, mut py, mut wx, mut wy, mut mask) = (0, 0, 0, 0, 0);
        // SAFETY: valid display and root window; all out parameters are valid.
        let ok = unsafe {
            xlib::XQueryPointer(
                dpy,
                root,
                &mut root_r,
                &mut child_r,
                &mut px,
                &mut py,
                &mut wx,
                &mut wy,
                &mut mask,
            )
        };
        if ok == 0 {
            return;
        }

        let list = display.monitors();
        let rects: Vec<Rect> = (0..list.n_items())
            .filter_map(|i| list.item(i)?.downcast::<gtk::gdk::Monitor>().ok())
            .map(|m| {
                let g = m.geometry();
                let s = m.scale_factor().max(1);
                Rect {
                    x: g.x() * s,
                    y: g.y() * s,
                    width: g.width() * s,
                    height: g.height() * s,
                }
            })
            .collect();
        let fallback = display
            .monitor_at_surface(&surface)
            .and_then(|current| {
                (0..list.n_items()).find(|&i| list.item(i).as_ref() == Some(current.upcast_ref()))
            })
            .unwrap_or(0) as usize;

        let Some((nx, ny)) = centered_position(&rects, (px, py), fallback, w as i32, h as i32)
        else {
            return;
        };
        log::debug!("centering the window at {nx},{ny} (size {w}x{h}, pointer {px},{py})");

        // SAFETY: valid display and window; the hints are allocated by Xlib
        // and freed here.
        unsafe {
            let hints = xlib::XAllocSizeHints();
            if hints.is_null() {
                return;
            }
            let mut supplied = 0;
            if xlib::XGetWMNormalHints(dpy, xid, hints, &mut supplied) == 0 {
                *hints = std::mem::zeroed();
            }
            (*hints).flags |= xlib::PPosition | xlib::USPosition;
            (*hints).x = nx;
            (*hints).y = ny;
            xlib::XSetWMNormalHints(dpy, xid, hints);
            xlib::XFree(hints.cast());
            xlib::XMoveWindow(dpy, xid, nx, ny);
            xlib::XFlush(dpy);
        }
    }
}

#[cfg(windows)]
mod win32 {
    use std::{cell::RefCell, rc::Rc, time::Duration};

    use super::{Rect, centered_position};
    use gtk::{gdk, glib, prelude::*};
    use windows_sys::Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::{
            GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
            MonitorFromWindow,
        },
        UI::WindowsAndMessaging::{
            GetCursorPos, GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
        },
    };

    unsafe extern "C" {
        /// The window of a surface; GDK is part of the GTK library.
        fn gdk_win32_surface_get_handle(surface: *mut gdk::ffi::GdkSurface) -> HWND;
    }

    /// How long a window moved to another monitor may take to change its size
    /// for the scale of that monitor.
    const RESCALE_WAIT: Duration = Duration::from_secs(1);

    pub(super) fn center(window: &gtk::Window) {
        if window.transient_for().is_some() || window.is_maximized() || window.is_fullscreen() {
            return;
        }
        let Some(surface) = window.surface() else {
            return;
        };
        let Some(hwnd) = handle(&surface) else {
            return;
        };
        // SAFETY: a window of this thread.
        let before = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let Some((monitor, size)) = center_on_pointer(hwnd) else {
            return;
        };
        // On a monitor with another scale GTK may give the window the size
        // for that scale only at its next frame: center it again then.
        if monitor != before {
            recenter_when_resized(&surface, size);
        }
    }

    fn handle(surface: &gdk::Surface) -> Option<HWND> {
        // SAFETY: a live surface; on Windows GDK makes only win32 surfaces,
        // and the call checks the type.
        let hwnd = unsafe { gdk_win32_surface_get_handle(surface.as_ptr()) };
        (!hwnd.is_null()).then_some(hwnd)
    }

    fn window_size(hwnd: HWND) -> Option<(i32, i32)> {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: a window of this thread and a valid out parameter.
        (unsafe { GetWindowRect(hwnd, &mut rect) } != 0)
            .then(|| (rect.right - rect.left, rect.bottom - rect.top))
    }

    /// Moves the window to the center of the work area of the monitor with
    /// the pointer; gives that monitor and the size the window ends with.
    fn center_on_pointer(hwnd: HWND) -> Option<(HMONITOR, (i32, i32))> {
        let mut pointer = POINT { x: 0, y: 0 };
        // SAFETY: valid out parameter; without the pointer (another desktop
        // has the input) the monitor of the window is used.
        let monitor = unsafe {
            if GetCursorPos(&mut pointer) != 0 {
                MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST)
            } else {
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
            }
        };
        // SAFETY: MONITORINFO is plain data, valid with all bytes zero.
        let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        // SAFETY: a monitor from Windows and an out parameter with its size.
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return None;
        }
        let work = info.rcWork;
        let area = Rect {
            x: work.left,
            y: work.top,
            width: work.right - work.left,
            height: work.bottom - work.top,
        };
        let mut size = window_size(hwnd)?;
        // moving to a monitor with another scale can resize the window right
        // away: then it is centered again with its new size
        for _ in 0..2 {
            let (x, y) = centered_position(&[area], (pointer.x, pointer.y), 0, size.0, size.1)?;
            log::debug!(
                "centering the window at {x},{y} (size {}x{}, pointer {},{})",
                size.0,
                size.1,
                pointer.x,
                pointer.y
            );
            // SAFETY: a window of this thread.
            unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
                )
            };
            let now = window_size(hwnd)?;
            if now == size {
                break;
            }
            size = now;
        }
        Some((monitor, size))
    }

    /// Centers the window of `surface` again if its size changes from `size`
    /// within [`RESCALE_WAIT`].
    fn recenter_when_resized(surface: &gdk::Surface, size: (i32, i32)) {
        let handler = Rc::new(RefCell::new(None));
        let id = surface.connect_layout(glib::clone!(
            #[strong]
            handler,
            move |surface, _, _| {
                let Some(hwnd) = handle(surface) else {
                    return;
                };
                if window_size(hwnd).is_none_or(|now| now == size) {
                    return;
                }
                if let Some(id) = handler.borrow_mut().take() {
                    surface.disconnect(id);
                }
                log::debug!("the window changed its size on that monitor, centering it again");
                center_on_pointer(hwnd);
            }
        ));
        handler.replace(Some(id));
        glib::timeout_add_local_once(
            RESCALE_WAIT,
            glib::clone!(
                #[weak]
                surface,
                move || {
                    if let Some(id) = handler.borrow_mut().take() {
                        surface.disconnect(id);
                    }
                }
            ),
        );
    }
}

#[cfg(all(test, any(windows, all(unix, not(target_os = "macos")))))]
mod tests {
    use super::*;

    const TOP: Rect = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    const BOTTOM: Rect = Rect {
        x: 0,
        y: 1080,
        width: 1920,
        height: 1080,
    };

    #[test]
    fn pointer_on_the_lower_monitor() {
        let got = centered_position(&[TOP, BOTTOM], (500, 1500), 0, 800, 600);
        assert_eq!(got, Some((560, 1320)));
    }

    #[test]
    fn pointer_on_the_upper_monitor() {
        let got = centered_position(&[TOP, BOTTOM], (500, 200), 1, 800, 600);
        assert_eq!(got, Some((560, 240)));
    }

    #[test]
    fn pointer_outside_uses_the_fallback() {
        let got = centered_position(&[TOP, BOTTOM], (5000, 5000), 1, 800, 600);
        assert_eq!(got, Some((560, 1320)));
        // an index out of range uses the first monitor
        let got = centered_position(&[TOP, BOTTOM], (5000, 5000), 9, 800, 600);
        assert_eq!(got, Some((560, 240)));
    }

    #[test]
    fn larger_than_the_monitor_keeps_the_top_left() {
        let got = centered_position(&[TOP, BOTTOM], (10, 1100), 0, 3000, 2000);
        assert_eq!(got, Some((0, 1080)));
    }

    #[test]
    fn no_monitor_no_position() {
        assert_eq!(centered_position(&[], (0, 0), 0, 10, 10), None);
    }

    #[test]
    fn scaled_monitor_in_device_pixels() {
        // a 1920x1080 logical monitor at scale 2 is 3840x2160 device pixels
        let big = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        let got = centered_position(&[big], (100, 100), 0, 1000, 800);
        assert_eq!(got, Some((1420, 680)));
    }
}
