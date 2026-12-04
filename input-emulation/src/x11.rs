use async_trait::async_trait;
use std::ptr;
use x11::{
    xlib::{self, XCloseDisplay},
    xtest,
};

use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
    edge::{Area, Edge},
};

use crate::error::EmulationError;

use super::{Emulation, EmulationHandle, error::X11EmulationCreationError};

/// one wheel click in the 120 per click units of `AxisDiscrete120`
const CLICK: f64 = 120.0;

/// continuous scroll values (`Axis`) are in pixels, 15 of them make a click
/// (the same ratio the wlroots backend uses)
const UNITS_PER_PIXEL: f64 = CLICK / 15.0;

/// the most clicks emitted for one event
const MAX_CLICKS: i32 = 100;

/// Collects scroll movement per axis and hands out whole wheel clicks, so a
/// touchpad sending 15 at a time or a fast wheel sending 240 scrolls as far
/// as it moved.
#[derive(Default)]
struct ScrollAccumulator {
    /// movement not yet emitted, in 1/120 clicks
    pending: [f64; 2],
}

impl ScrollAccumulator {
    /// adds `units` (1/120 clicks) to `axis`, returns the clicks now due:
    /// negative for up / left
    fn add(&mut self, axis: u8, units: f64) -> i32 {
        if !units.is_finite() {
            return 0;
        }
        let pending = &mut self.pending[usize::from(axis == 1)];
        if *pending * units < 0.0 {
            // the direction changed: what was left over is stale
            *pending = 0.0;
        }
        *pending += units;
        let clicks = (*pending / CLICK).trunc();
        *pending -= clicks * CLICK;
        (clicks as i32).clamp(-MAX_CLICKS, MAX_CLICKS)
    }
}

pub(crate) struct X11Emulation {
    display: *mut xlib::Display,
    scroll: ScrollAccumulator,
}

unsafe impl Send for X11Emulation {}

impl X11Emulation {
    pub(crate) fn new() -> Result<Self, X11EmulationCreationError> {
        let display = unsafe {
            match xlib::XOpenDisplay(ptr::null()) {
                d if std::ptr::eq(d, ptr::null_mut::<xlib::Display>()) => {
                    Err(X11EmulationCreationError::OpenDisplay)
                }
                display => Ok(display),
            }
        }?;
        Ok(Self {
            display,
            scroll: ScrollAccumulator::default(),
        })
    }

    fn relative_motion(&self, dx: i32, dy: i32) {
        unsafe {
            xtest::XTestFakeRelativeMotionEvent(self.display, dx, dy, 0, 0);
        }
    }

    fn emulate_mouse_button(&self, button: u32, state: u32) {
        unsafe {
            let x11_button = match button {
                BTN_RIGHT => 3,
                BTN_MIDDLE => 2,
                BTN_BACK => 8,
                BTN_FORWARD => 9,
                BTN_LEFT => 1,
                _ => 1,
            };
            xtest::XTestFakeButtonEvent(self.display, x11_button, state as i32, 0);
        };
    }

    const SCROLL_UP: u32 = 4;
    const SCROLL_DOWN: u32 = 5;
    const SCROLL_LEFT: u32 = 6;
    const SCROLL_RIGHT: u32 = 7;

    /// scrolls by `units`, in 1/120 of a wheel click
    fn emulate_scroll(&mut self, axis: u8, units: f64) {
        let clicks = self.scroll.add(axis, units);
        if clicks == 0 {
            return;
        }
        let direction = match (axis, clicks < 0) {
            (1, true) => Self::SCROLL_LEFT,
            (1, false) => Self::SCROLL_RIGHT,
            (_, true) => Self::SCROLL_UP,
            (_, false) => Self::SCROLL_DOWN,
        };

        unsafe {
            for _ in 0..clicks.abs() {
                xtest::XTestFakeButtonEvent(self.display, direction, 1, 0);
                xtest::XTestFakeButtonEvent(self.display, direction, 0, 0);
            }
        }
    }

    #[allow(dead_code)]
    fn emulate_key(&self, key: u32, state: u8) {
        let Some(keycode) = x11_keycode(key) else {
            log::debug!("key {key} has no X11 keycode, ignoring");
            return;
        };
        unsafe {
            xtest::XTestFakeKeyEvent(self.display, keycode, state as i32, 0);
        }
    }
}

/// xorg keycodes are the evdev codes shifted by 8 and must fit in 8 bits;
/// anything else is a BadValue, which makes Xlib's default handler exit
fn x11_keycode(key: u32) -> Option<u32> {
    key.checked_add(8).filter(|k| (8..=255).contains(k))
}

impl Drop for X11Emulation {
    fn drop(&mut self) {
        unsafe {
            XCloseDisplay(self.display);
        }
    }
}

#[async_trait]
impl Emulation for X11Emulation {
    async fn consume(&mut self, event: Event, _: EmulationHandle) -> Result<(), EmulationError> {
        match event {
            Event::Pointer(pointer_event) => match pointer_event {
                PointerEvent::Motion { time: _, dx, dy } => {
                    self.relative_motion(dx as i32, dy as i32);
                }
                PointerEvent::Button {
                    time: _,
                    button,
                    state,
                } => {
                    self.emulate_mouse_button(button, state);
                }
                PointerEvent::Axis {
                    time: _,
                    axis,
                    value,
                } => {
                    self.emulate_scroll(axis, value * UNITS_PER_PIXEL);
                }
                PointerEvent::AxisDiscrete120 { axis, value } => {
                    self.emulate_scroll(axis, value as f64);
                }
            },
            Event::Keyboard(KeyboardEvent::Key {
                time: _,
                key,
                state,
            }) => {
                self.emulate_key(key, state);
            }
            _ => {}
        }
        unsafe {
            xlib::XFlush(self.display);
        }
        // FIXME
        Ok(())
    }

    async fn create(&mut self, _: EmulationHandle) {
        // for our purposes it does not matter what client sent the event
    }

    async fn destroy(&mut self, _: EmulationHandle) {
        // for our purposes it does not matter what client sent the event
    }

    async fn terminate(&mut self) {
        /* nothing to do */
    }

    async fn warp(&mut self, edge: Edge, fraction: f64) {
        unsafe {
            let screen = xlib::XDefaultScreen(self.display);
            // the root window spans all monitors
            let desktop = Area {
                x: 0,
                y: 0,
                width: xlib::XDisplayWidth(self.display, screen),
                height: xlib::XDisplayHeight(self.display, screen),
            };
            let (x, y) = desktop.point(edge, fraction);
            xtest::XTestFakeMotionEvent(self.display, screen, x, y, 0);
            xlib::XFlush(self.display);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn keycode_must_fit_in_8_bits() {
        assert_eq!(super::x11_keycode(30), Some(38));
        assert_eq!(super::x11_keycode(247), Some(255));
        assert_eq!(super::x11_keycode(248), None);
        assert_eq!(super::x11_keycode(256), None);
        assert_eq!(super::x11_keycode(u32::MAX), None);
    }

    use super::*;

    #[test]
    fn small_steps_add_up_to_a_click() {
        let mut acc = ScrollAccumulator::default();
        let clicks: Vec<i32> = (0..4).map(|_| acc.add(0, 30.0)).collect();
        assert_eq!(clicks, [0, 0, 0, 1]);
    }

    #[test]
    fn fast_wheels_scroll_several_clicks() {
        let mut acc = ScrollAccumulator::default();
        assert_eq!(acc.add(0, 240.0), 2);
        assert_eq!(acc.add(0, -360.0), -3);
        assert_eq!(acc.add(0, 120.0), 1);
    }

    #[test]
    fn the_remainder_is_kept_until_the_direction_changes() {
        let mut acc = ScrollAccumulator::default();
        assert_eq!(acc.add(0, 200.0), 1);
        assert_eq!(acc.add(0, 40.0), 1);
        assert_eq!(acc.add(0, 100.0), 0);
        // 100 left over is dropped when scrolling back
        assert_eq!(acc.add(0, -100.0), 0);
        assert_eq!(acc.add(0, -20.0), -1);
    }

    #[test]
    fn axes_are_independent() {
        let mut acc = ScrollAccumulator::default();
        assert_eq!(acc.add(0, 100.0), 0);
        assert_eq!(acc.add(1, 120.0), 1);
        assert_eq!(acc.add(0, 20.0), 1);
    }

    #[test]
    fn continuous_values_are_pixels() {
        let mut acc = ScrollAccumulator::default();
        // 15 pixels make one click
        assert_eq!(acc.add(0, 15.0 * UNITS_PER_PIXEL), 1);
        assert_eq!(acc.add(0, 5.0 * UNITS_PER_PIXEL), 0);
        assert_eq!(acc.add(0, f64::NAN), 0);
    }
}
