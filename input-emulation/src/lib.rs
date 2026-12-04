use async_trait::async_trait;
use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
};

use input_event::{Event, KeyboardEvent, PointerEvent};

pub use self::error::{EmulationCreationError, EmulationError, InputEmulationError};

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

#[cfg(wlroots)]
mod wlroots;

#[cfg(rdp)]
mod xdg_desktop_portal;

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

/// fallback input emulation (logs events)
mod dummy;
mod error;

pub type EmulationHandle = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(wlroots)]
    Wlroots,
    #[cfg(libei)]
    Libei,
    #[cfg(rdp)]
    Xdp,
    #[cfg(x11)]
    X11,
    #[cfg(windows)]
    Windows,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(wlroots)]
            Backend::Wlroots => write!(f, "wlroots"),
            #[cfg(libei)]
            Backend::Libei => write!(f, "libei"),
            #[cfg(rdp)]
            Backend::Xdp => write!(f, "xdg-desktop-portal"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "macos"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

pub struct InputEmulation {
    emulation: Box<dyn Emulation>,
    handles: HashSet<EmulationHandle>,
    pressed_keys: HashMap<EmulationHandle, HashSet<u32>>,
}

impl InputEmulation {
    async fn with_backend(backend: Backend) -> Result<InputEmulation, EmulationCreationError> {
        let emulation: Box<dyn Emulation> = match backend {
            #[cfg(wlroots)]
            Backend::Wlroots => Box::new(wlroots::WlrootsEmulation::new()?),
            #[cfg(libei)]
            Backend::Libei => Box::new(libei::LibeiEmulation::new().await?),
            #[cfg(x11)]
            Backend::X11 => Box::new(x11::X11Emulation::new()?),
            #[cfg(rdp)]
            Backend::Xdp => Box::new(xdg_desktop_portal::DesktopPortalEmulation::new().await?),
            #[cfg(windows)]
            Backend::Windows => Box::new(windows::WindowsEmulation::new()?),
            #[cfg(target_os = "macos")]
            Backend::MacOs => Box::new(macos::MacOSEmulation::new()?),
            Backend::Dummy => Box::new(dummy::DummyEmulation::new()),
        };
        Ok(Self {
            emulation,
            handles: HashSet::new(),
            pressed_keys: HashMap::new(),
        })
    }

    pub async fn new(backend: Option<Backend>) -> Result<InputEmulation, EmulationCreationError> {
        if let Some(backend) = backend {
            let b = Self::with_backend(backend).await;
            if b.is_ok() {
                log::info!("using emulation backend: {backend}");
            }
            return b;
        }

        for backend in [
            #[cfg(wlroots)]
            Backend::Wlroots,
            #[cfg(libei)]
            Backend::Libei,
            #[cfg(rdp)]
            Backend::Xdp,
            #[cfg(x11)]
            Backend::X11,
            #[cfg(windows)]
            Backend::Windows,
            #[cfg(target_os = "macos")]
            Backend::MacOs,
            Backend::Dummy,
        ] {
            match Self::with_backend(backend).await {
                Ok(b) => {
                    log::info!("using emulation backend: {backend}");
                    return Ok(b);
                }
                Err(e) if e.cancelled_by_user() => return Err(e),
                Err(e) => log::warn!("{e}"),
            }
        }

        Err(EmulationCreationError::NoAvailableBackend)
    }

    pub async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        // everything a peer sends is untrusted: validate once, for all backends
        let Some(event) = sanitize(event) else {
            return Ok(());
        };
        match event {
            Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => {
                // prevent double pressed / released keys
                if self.update_pressed_keys(handle, key, state) {
                    self.emulation.consume(event, handle).await?;
                }
                Ok(())
            }
            _ => self.emulation.consume(event, handle).await,
        }
    }

    /// Puts the pointer at `fraction` along `edge` of the desktop, where it
    /// left the controlling device (see [`input_event::edge`]). A no-op for
    /// backends that can not place the pointer.
    pub async fn warp(&mut self, edge: input_event::edge::Edge, fraction: f64) {
        self.emulation.warp(edge, fraction).await
    }

    pub async fn create(&mut self, handle: EmulationHandle) -> bool {
        if self.handles.insert(handle) {
            self.pressed_keys.insert(handle, HashSet::new());
            self.emulation.create(handle).await;
            true
        } else {
            false
        }
    }

    pub async fn destroy(&mut self, handle: EmulationHandle) {
        let _ = self.release_keys(handle).await;
        if self.handles.remove(&handle) {
            self.pressed_keys.remove(&handle);
            self.emulation.destroy(handle).await
        }
    }

    pub async fn terminate(&mut self) {
        for handle in self.handles.iter().cloned().collect::<Vec<_>>() {
            self.destroy(handle).await
        }
        self.emulation.terminate().await
    }

    pub async fn release_keys(&mut self, handle: EmulationHandle) -> Result<(), EmulationError> {
        if let Some(keys) = self.pressed_keys.get_mut(&handle) {
            let keys = keys.drain().collect::<Vec<_>>();
            for key in keys {
                let event = Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state: 0,
                });
                self.emulation.consume(event, handle).await?;
                if let Ok(key) = input_event::scancode::Linux::try_from(key) {
                    log::warn!("releasing stuck key: {key:?}");
                }
            }
        }

        let event = Event::Keyboard(KeyboardEvent::Modifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 0,
        });
        self.emulation.consume(event, handle).await?;
        Ok(())
    }

    pub fn has_pressed_keys(&self, handle: EmulationHandle) -> bool {
        self.pressed_keys
            .get(&handle)
            .is_some_and(|p| !p.is_empty())
    }

    /// update the pressed_keys for the given handle
    /// returns whether the event should be processed
    fn update_pressed_keys(&mut self, handle: EmulationHandle, key: u32, state: u8) -> bool {
        let Some(pressed_keys) = self.pressed_keys.get_mut(&handle) else {
            return false;
        };

        if state == 0 {
            // currently pressed => can release
            pressed_keys.remove(&key)
        } else {
            // currently not pressed => can press
            pressed_keys.insert(key)
        }
    }
}

/// highest key code a peer may send (evdev `KEY_MAX`)
const KEY_MAX: u32 = 0x2ff;
/// largest scroll accepted in one event: 100 notches of 120 units
const MAX_SCROLL_DISCRETE120: i32 = 100 * 120;
/// the same bound in pixels (120 units are 15 pixels)
const MAX_SCROLL_PIXELS: f64 = 100.0 * 15.0;

/// Validates an event received from a peer. Returns `None` for events that
/// must be dropped and clamps scroll values to a sane range.
fn sanitize(event: Event) -> Option<Event> {
    match event {
        Event::Pointer(e) => match e {
            PointerEvent::Motion { dx, dy, .. } if !dx.is_finite() || !dy.is_finite() => {
                log::debug!("dropping non finite motion event");
                None
            }
            PointerEvent::Button { state, .. } if state > 1 => {
                log::debug!("dropping button event with invalid state {state}");
                None
            }
            PointerEvent::Axis { axis, .. } | PointerEvent::AxisDiscrete120 { axis, .. }
                if axis > 1 =>
            {
                log::debug!("dropping scroll event with invalid axis {axis}");
                None
            }
            PointerEvent::Axis { time, axis, value } => {
                if !value.is_finite() {
                    log::debug!("dropping non finite scroll event");
                    return None;
                }
                let value = value.clamp(-MAX_SCROLL_PIXELS, MAX_SCROLL_PIXELS);
                Some(Event::Pointer(PointerEvent::Axis { time, axis, value }))
            }
            PointerEvent::AxisDiscrete120 { axis, value } => {
                let value = value.clamp(-MAX_SCROLL_DISCRETE120, MAX_SCROLL_DISCRETE120);
                Some(Event::Pointer(PointerEvent::AxisDiscrete120 {
                    axis,
                    value,
                }))
            }
            _ => Some(event),
        },
        Event::Keyboard(KeyboardEvent::Key { key, .. }) if key > KEY_MAX => {
            log::debug!("dropping key event with invalid key code {key:#x}");
            None
        }
        Event::Keyboard(_) => Some(event),
    }
}

#[async_trait]
trait Emulation: Send {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError>;
    async fn create(&mut self, handle: EmulationHandle);
    async fn destroy(&mut self, handle: EmulationHandle);
    async fn terminate(&mut self);
    /// puts the pointer at `fraction` along `edge` of the desktop
    async fn warp(&mut self, _edge: input_event::edge::Edge, _fraction: f64) {}
}

#[cfg(test)]
mod sanitize_tests {
    use super::*;

    fn ptr(e: PointerEvent) -> Option<Event> {
        sanitize(Event::Pointer(e))
    }

    #[test]
    fn invalid_button_state_and_axis_are_dropped() {
        let b = |state| PointerEvent::Button {
            time: 0,
            button: 0x110,
            state,
        };
        assert!(ptr(b(0)).is_some() && ptr(b(1)).is_some());
        assert!(ptr(b(2)).is_none());
        assert!(
            ptr(PointerEvent::Axis {
                time: 0,
                axis: 2,
                value: 1.0
            })
            .is_none()
        );
        assert!(
            ptr(PointerEvent::AxisDiscrete120 {
                axis: 2,
                value: 120
            })
            .is_none()
        );
        assert!(
            ptr(PointerEvent::AxisDiscrete120 {
                axis: 1,
                value: 120
            })
            .is_some()
        );
    }

    #[test]
    fn scroll_is_clamped() {
        assert_eq!(
            ptr(PointerEvent::AxisDiscrete120 {
                axis: 0,
                value: i32::MIN
            }),
            Some(Event::Pointer(PointerEvent::AxisDiscrete120 {
                axis: 0,
                value: -12000
            }))
        );
        assert_eq!(
            ptr(PointerEvent::Axis {
                time: 1,
                axis: 0,
                value: 1e300
            }),
            Some(Event::Pointer(PointerEvent::Axis {
                time: 1,
                axis: 0,
                value: 1500.0
            }))
        );
        assert!(
            ptr(PointerEvent::Axis {
                time: 0,
                axis: 0,
                value: f64::NAN
            })
            .is_none()
        );
        assert!(
            ptr(PointerEvent::Motion {
                time: 0,
                dx: f64::INFINITY,
                dy: 0.0
            })
            .is_none()
        );
    }

    #[test]
    fn key_codes_above_key_max_are_dropped() {
        let k = |key| {
            Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key,
                state: 1,
            })
        };
        assert!(sanitize(k(KEY_MAX)).is_some());
        assert!(sanitize(k(KEY_MAX + 1)).is_none());
        assert!(sanitize(k(u32::MAX)).is_none());
    }
}
