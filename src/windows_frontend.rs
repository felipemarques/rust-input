//! One window of RustInput per Windows session. GApplication would keep a
//! second launch from opening a second window, but only through D-Bus, which
//! a Windows install may not have, so a named mutex says whether a frontend
//! runs and the second launch asks it, through the daemon, to show its window.

use std::{
    ptr::null,
    sync::atomic::{AtomicUsize, Ordering},
};

use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError},
        System::Threading::CreateMutexW,
    },
    w,
};

/// the mutex of this process while it runs the frontend, `0` when none
static MUTEX: AtomicUsize = AtomicUsize::new(0);

/// Takes the right to run the frontend: `false` when another process of
/// this user session has it. Local\ names are per session, so another user
/// on the same computer has a frontend of their own.
pub fn acquire() -> bool {
    let mutex = unsafe {
        CreateMutexW(
            null(),
            0,
            w!("Local\\io.github.felipemarques.RustInput.frontend"),
        )
    };
    if mutex.is_null() {
        // better a second window than none
        log::warn!("could not create the frontend mutex: {}", unsafe {
            GetLastError()
        });
        return true;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(mutex) };
        return false;
    }
    MUTEX.store(mutex as usize, Ordering::SeqCst);
    true
}

/// Gives the right up, before this process starts its own successor.
pub fn release() {
    let mutex = MUTEX.swap(0, Ordering::SeqCst);
    if mutex != 0 {
        unsafe { CloseHandle(mutex as _) };
    }
}
