//! Keeps the pointer visible while another computer controls this one.
//!
//! Windows draws the pointer only when it believes a mouse is present. A PC
//! with no mouse plugged in (its keyboard and mouse are on another computer,
//! which controls it through RustInput) gets an invisible pointer, although
//! `SendInput` moves it and clicks it. Mouse Keys, the accessibility feature,
//! counts as a mouse: with it on, the pointer is drawn. So Mouse Keys is on
//! while another computer controls this one and the pointer would be hidden,
//! and the settings of the user are put back when the control ends.
//!
//! RustInput is often killed rather than closed (the service ends the SYSTEM
//! daemon with `TerminateProcess` when the user logs on), so a restore at the
//! end cannot be counted on. A global atom, which lives in the window station
//! and so outlives the process, marks that RustInput turned Mouse Keys on and
//! holds the settings to put back. The next RustInput to start restores them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::System::DataExchange::{GlobalAddAtomW, GlobalDeleteAtom, GlobalFindAtomW};
use windows::Win32::UI::Accessibility::MOUSEKEYS;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetSystemMetrics, MKF_AVAILABLE, MKF_INDICATOR,
    MKF_LEFTBUTTONDOWN, MKF_LEFTBUTTONSEL, MKF_MOUSEKEYSON, MKF_MOUSEMODE, MKF_REPLACENUMBERS,
    MKF_RIGHTBUTTONDOWN, MKF_RIGHTBUTTONSEL, SM_MOUSEPRESENT, SPI_GETMOUSEKEYS, SPI_SETMOUSEKEYS,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::PCWSTR;

/// the settings of Mouse Keys that RustInput changes and puts back
const SAVED: u32 = MKF_AVAILABLE | MKF_INDICATOR | MKF_REPLACENUMBERS;

/// everything RustInput sets while it forces Mouse Keys on
const OWNED: u32 = SAVED | MKF_MOUSEKEYSON;

/// the bits that only report a state: they are not part of what is set
const STATUS: u32 = MKF_MOUSEMODE
    | MKF_LEFTBUTTONDOWN
    | MKF_RIGHTBUTTONDOWN
    | MKF_LEFTBUTTONSEL
    | MKF_RIGHTBUTTONSEL;

/// how often the keypad is checked while Mouse Keys is forced
const CHECK_EVERY: Duration = Duration::from_secs(1);

/// how long after an injected Num Lock the keypad is checked: Windows
/// toggles the key asynchronously
const AFTER_NUMLOCK: Duration = Duration::from_millis(50);

const MARKER_PREFIX: &str = "RustInput.MouseKeys.";

/// what the thread of the input is asked to do about the pointer
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CursorCommand {
    /// another computer controls this one: make sure the pointer shows
    Show,
    /// the control ended: put the settings of the user back
    Restore,
    /// a Num Lock key was injected: the keypad is checked soon
    NumLock,
}

/// flags that force Mouse Keys on, with no icon in the notification area
fn forced_flags(current: u32) -> u32 {
    (current | MKF_MOUSEKEYSON | MKF_AVAILABLE) & !MKF_INDICATOR & !STATUS
}

/// flags that put back the settings of the user, `original` being what
/// [`SAVED`] held before: Mouse Keys was off then
fn restored_flags(current: u32, original: u32) -> u32 {
    ((current & !OWNED) | (original & SAVED)) & !STATUS
}

/// the same flags with the replacing of the numbers flipped: Mouse Keys then
/// answers in the other state of Num Lock
fn flip_replace_numbers(flags: u32) -> u32 {
    (flags ^ MKF_REPLACENUMBERS) & !STATUS
}

/// the name of the marker that holds `original` (only [`SAVED`] is kept)
fn marker_name(original: u32) -> String {
    format!("{MARKER_PREFIX}{:x}", original & SAVED)
}

/// the settings a marker name holds (the markers are found by trying every
/// name, so this is for the tests)
#[cfg(test)]
fn marker_bits(name: &str) -> Option<u32> {
    let bits = u32::from_str_radix(name.strip_prefix(MARKER_PREFIX)?, 16).ok()?;
    (bits & !SAVED == 0).then_some(bits)
}

/// every value [`SAVED`] can take
fn saved_subsets() -> impl Iterator<Item = u32> {
    let bits = [MKF_AVAILABLE, MKF_INDICATOR, MKF_REPLACENUMBERS];
    (0..8u32).map(move |n| {
        bits.iter()
            .enumerate()
            .filter(|(i, _)| n & (1 << i) != 0)
            .fold(0, |all, (_, bit)| all | bit)
    })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// the marker in the window station, with the settings it holds
fn find_marker() -> Option<u32> {
    saved_subsets().find(|&bits| {
        let name = wide(&marker_name(bits));
        // SAFETY: `name` ends with a null and outlives the call
        unsafe { GlobalFindAtomW(PCWSTR(name.as_ptr())) != 0 }
    })
}

fn add_marker(original: u32) -> bool {
    let name = wide(&marker_name(original));
    // SAFETY: `name` ends with a null and outlives the call
    unsafe { GlobalAddAtomW(PCWSTR(name.as_ptr())) != 0 }
}

/// Removes every marker. Atoms are counted by how often they were added, so
/// each one is deleted until it is gone, but not forever.
fn delete_markers() {
    for bits in saved_subsets() {
        let name = wide(&marker_name(bits));
        for _ in 0..16 {
            // SAFETY: `name` ends with a null and outlives the calls
            unsafe {
                let atom = GlobalFindAtomW(PCWSTR(name.as_ptr()));
                if atom == 0 {
                    break;
                }
                GlobalDeleteAtom(atom);
            }
        }
    }
}

fn read_mouse_keys() -> Option<MOUSEKEYS> {
    let mut mk = MOUSEKEYS {
        cbSize: std::mem::size_of::<MOUSEKEYS>() as u32,
        ..Default::default()
    };
    // SAFETY: `mk` is a MOUSEKEYS with its size set, as the action wants
    unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEKEYS,
            mk.cbSize,
            Some(std::ptr::from_mut(&mut mk).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()?;
    Some(mk)
}

/// Sets the flags of Mouse Keys, the speeds as they are. `fWinIni` is 0 on
/// purpose: nothing is written to the profile of the user (it is gone at
/// logoff) and no window gets a message of a changed setting at each crossing.
fn write_flags(mut mk: MOUSEKEYS, flags: u32) -> windows::core::Result<()> {
    mk.cbSize = std::mem::size_of::<MOUSEKEYS>() as u32;
    mk.dwFlags = flags & !STATUS;
    // SAFETY: `mk` is a MOUSEKEYS with its size set, as the action wants
    unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSEKEYS,
            mk.cbSize,
            Some(std::ptr::from_mut(&mut mk).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
}

/// whether Windows would hide the pointer now
fn pointer_hidden() -> bool {
    // SAFETY: plain query
    if unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } == 0 {
        return true;
    }
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` has its size set
    unsafe { GetCursorInfo(&mut info) }.is_ok() && info.flags.0 & CURSOR_SHOWING.0 == 0
}

/// The state of Mouse Keys, owned by the thread of the input.
#[derive(Default)]
pub(super) struct Cursor {
    /// the settings of the user ([`SAVED`] only) while RustInput forces Mouse Keys on
    forced: Option<u32>,
    /// when the keypad is checked next, while forced
    check_at: Option<Instant>,
    /// a Num Lock was injected and not yet looked at
    numlock: bool,
    warned_set: bool,
    warned_mode: bool,
}

impl Cursor {
    pub(super) fn handle(&mut self, command: CursorCommand) {
        match command {
            CursorCommand::Show => self.show(),
            CursorCommand::Restore => self.restore(),
            CursorCommand::NumLock => {
                if self.forced.is_some() {
                    self.numlock = true;
                    self.check_at = Some(Instant::now() + AFTER_NUMLOCK);
                }
            }
        }
    }

    /// how long the thread may wait for input before the keypad is checked;
    /// `None` when there is nothing to check
    pub(super) fn wait(&self) -> Option<Duration> {
        self.forced?;
        let due = self.check_at.unwrap_or_else(Instant::now);
        Some(due.saturating_duration_since(Instant::now()))
    }

    /// the wait for input ended: the keypad is checked when it is due
    pub(super) fn timed_out(&mut self) {
        if self.forced.is_some() {
            self.check_keypad();
        }
    }

    /// Input arrived: a Num Lock before it is looked at first, once Windows
    /// had the time to toggle it (at most [`AFTER_NUMLOCK`] of a wait, and
    /// only right after a Num Lock), so that a number typed next does not
    /// move the pointer.
    pub(super) fn before_batch(&mut self) {
        if self.numlock && self.forced.is_some() {
            if let Some(at) = self.check_at {
                let left = at.saturating_duration_since(Instant::now());
                std::thread::sleep(left.min(AFTER_NUMLOCK));
            }
            self.check_keypad();
        }
    }

    fn show(&mut self) {
        if self.forced.is_some() {
            self.check_keypad();
            return;
        }
        let Some(mk) = read_mouse_keys() else {
            log::debug!(
                "could not read Mouse Keys: {}",
                std::io::Error::last_os_error()
            );
            return;
        };
        if mk.dwFlags & MKF_MOUSEKEYSON != 0 {
            match find_marker() {
                // a RustInput that was killed left it on: this one takes over
                Some(original) => {
                    self.forced = Some(original);
                    self.check_keypad();
                }
                None => log::debug!("Mouse Keys is on, by the user: nothing to do"),
            }
            return;
        }
        if !pointer_hidden() {
            log::debug!("Windows shows the pointer: Mouse Keys stays as it is");
            return;
        }
        self.force_now(mk);
    }

    /// Turns Mouse Keys on, whether the pointer needs it or not. The marker
    /// goes first: a kill between the two steps then leaves a restore to do,
    /// not Mouse Keys on with nobody knowing why.
    fn force_now(&mut self, mk: MOUSEKEYS) {
        let original = mk.dwFlags & SAVED;
        if !add_marker(original) {
            log::warn!(
                "could not mark Mouse Keys as set by RustInput: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        if let Err(e) = write_flags(mk, forced_flags(mk.dwFlags)) {
            delete_markers();
            if !self.warned_set {
                self.warned_set = true;
                log::warn!("could not turn Mouse Keys on to show the pointer: {e}");
            }
            return;
        }
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            log::info!(
                "Windows hides the pointer without a mouse plugged in: Mouse Keys is on \
                 while another computer controls this one, so that the pointer shows"
            );
        }
        self.forced = Some(original);
        self.check_keypad();
    }

    /// Makes sure the numeric keypad does not move the pointer: when it does
    /// (the status bit of Mouse Keys), the replacing of the numbers is
    /// flipped, so that Mouse Keys answers only in the state of Num Lock that
    /// is not in use.
    fn check_keypad(&mut self) {
        self.numlock = false;
        self.check_at = Some(Instant::now() + CHECK_EVERY);
        let Some(mk) = read_mouse_keys() else { return };
        if mk.dwFlags & MKF_MOUSEMODE == 0 {
            return;
        }
        if let Err(e) = write_flags(mk, flip_replace_numbers(mk.dwFlags)) {
            self.warn_mode(&format!("could not set Mouse Keys ({e})"));
            return;
        }
        if read_mouse_keys().is_some_and(|mk| mk.dwFlags & MKF_MOUSEMODE != 0) {
            self.warn_mode("it still answers");
        }
    }

    fn warn_mode(&mut self, why: &str) {
        if !self.warned_mode {
            self.warned_mode = true;
            log::warn!("the numeric keypad may move the pointer while Mouse Keys is on: {why}");
        }
    }

    /// Puts the settings of the user back. With no Mouse Keys forced by this
    /// process, a marker left by a RustInput that was killed is acted on.
    pub(super) fn restore(&mut self) {
        let original = self.forced.take().or_else(|| {
            let original = find_marker()?;
            // the user turned Mouse Keys on since: it is theirs now
            read_mouse_keys()
                .is_some_and(|mk| mk.dwFlags & MKF_MOUSEKEYSON != 0)
                .then_some(original)
        });
        self.check_at = None;
        self.numlock = false;
        if let Some(original) = original {
            if let Some(mk) = read_mouse_keys() {
                if let Err(e) = write_flags(mk, restored_flags(mk.dwFlags, original)) {
                    log::warn!("could not put Mouse Keys back as it was: {e}");
                }
            }
        }
        delete_markers();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{MKF_HOTKEYACTIVE, MKF_MODIFIERS};

    #[test]
    fn forcing_turns_it_on_without_an_icon() {
        let flags = forced_flags(MKF_INDICATOR | MKF_REPLACENUMBERS | MKF_MOUSEMODE);
        assert_eq!(flags & MKF_MOUSEKEYSON, MKF_MOUSEKEYSON);
        assert_eq!(flags & MKF_AVAILABLE, MKF_AVAILABLE);
        assert_eq!(flags & MKF_INDICATOR, 0);
        assert_eq!(flags & MKF_REPLACENUMBERS, MKF_REPLACENUMBERS);
        assert_eq!(flags & STATUS, 0);
    }

    #[test]
    fn restoring_puts_the_saved_bits_back() {
        for original in saved_subsets() {
            let forced = forced_flags(original);
            let back = restored_flags(forced, original);
            assert_eq!(back & OWNED, original);
            assert_eq!(back & MKF_MOUSEKEYSON, 0);
        }
    }

    #[test]
    fn restoring_keeps_what_is_not_ours() {
        let other = MKF_HOTKEYACTIVE | MKF_MODIFIERS;
        let back = restored_flags(forced_flags(other), 0);
        assert_eq!(back, other);
    }

    #[test]
    fn flipping_replace_numbers_twice_is_a_no_op() {
        let flags = forced_flags(0);
        let flipped = flip_replace_numbers(flags);
        assert_eq!(flipped ^ flags, MKF_REPLACENUMBERS);
        assert_eq!(flip_replace_numbers(flipped), flags);
        assert_eq!(flip_replace_numbers(MKF_MOUSEMODE) & MKF_MOUSEMODE, 0);
    }

    #[test]
    fn saved_and_owned() {
        assert_eq!(SAVED, 2 | 32 | 128);
        assert_eq!(OWNED, SAVED | 1);
        assert_eq!(saved_subsets().count(), 8);
        assert!(saved_subsets().all(|s| s & !SAVED == 0));
    }

    #[test]
    fn marker_names_round_trip() {
        let mut seen = std::collections::HashSet::new();
        for original in saved_subsets() {
            let name = marker_name(original);
            assert!(name.starts_with(MARKER_PREFIX));
            assert_eq!(marker_bits(&name), Some(original));
            assert!(seen.insert(name));
        }
        // bits outside what is saved are dropped
        assert_eq!(
            marker_name(MKF_MOUSEKEYSON | MKF_AVAILABLE),
            marker_name(MKF_AVAILABLE)
        );
        assert_eq!(marker_bits("RustInput.MouseKeys.1"), None);
        assert_eq!(marker_bits("RustInput.MouseKeys.zz"), None);
        assert_eq!(marker_bits("Other.2"), None);
    }

    /// puts the user's Mouse Keys back, even when the test fails
    struct Guard(MOUSEKEYS);

    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = write_flags(self.0, self.0.dwFlags);
            delete_markers();
        }
    }

    /// against the real API; only where it does no harm: a CI runner
    #[test]
    fn forces_and_restores_on_windows() {
        if std::env::var_os("CI").is_none() {
            return;
        }
        let Some(saved) = read_mouse_keys() else {
            panic!("could not read Mouse Keys");
        };
        if saved.dwFlags & MKF_MOUSEKEYSON != 0 {
            return;
        }
        let _guard = Guard(saved);
        delete_markers();

        let mut cursor = Cursor::default();
        cursor.force_now(saved);
        let now = read_mouse_keys().expect("read");
        assert_ne!(now.dwFlags & MKF_MOUSEKEYSON, 0, "Mouse Keys is not on");
        assert_eq!(
            now.dwFlags & MKF_MOUSEMODE,
            0,
            "the keypad moves the pointer"
        );
        assert_eq!(find_marker(), Some(saved.dwFlags & SAVED));

        cursor.restore();
        let back = read_mouse_keys().expect("read");
        assert_eq!(back.dwFlags & OWNED, saved.dwFlags & OWNED);
        assert_eq!(find_marker(), None);
    }
}
