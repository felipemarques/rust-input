//! Runs the daemon ahead of ordinary work, so the pointer and the keys stay quick when the computer is busy.

/// Called once, first thing in the daemon, on the main thread: on Linux the whole input path runs
/// there (one-thread tokio runtime: capture, emulation, network).
pub async fn raise() {
    #[cfg(windows)]
    windows();
    #[cfg(target_os = "linux")]
    linux().await;
}

#[cfg(windows)]
fn windows() {
    use windows_sys::Win32::System::Threading::*;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: plain calls on the pseudo handle of this process; `state` outlives the call.
    let (high, eco) = unsafe {
        let process = GetCurrentProcess();
        (
            SetPriorityClass(process, HIGH_PRIORITY_CLASS) != 0,
            // Windows 11 throttles background processes without a window (EcoQoS)
            SetProcessInformation(
                process,
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            ) != 0,
        )
    };
    let text = format!("priority: high class {high}, power throttling off {eco}");
    if high && eco {
        log::info!("{text}");
    } else {
        log::warn!("{text}: {}", std::io::Error::last_os_error());
    }
}

#[cfg(target_os = "linux")]
async fn linux() {
    const NICE: i32 = -10;
    // nice is per thread on Linux; threads started later inherit it from this path, not from
    // RealtimeKit's, which sets SCHED_RESET_ON_FORK (file transfers then stay at normal priority)
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, NICE) } == 0 {
        log::info!("priority: nice {NICE}");
        return;
    }
    let denied = std::io::Error::last_os_error();
    // without the right to lower nice, RealtimeKit (rtkit-daemon) does it for a process in a session
    let ask = async {
        let tid = unsafe { libc::gettid() } as u64;
        zbus::Connection::system()
            .await?
            .call_method(
                Some("org.freedesktop.RealtimeKit1"),
                "/org/freedesktop/RealtimeKit1",
                Some("org.freedesktop.RealtimeKit1"),
                "MakeThreadHighPriority",
                &(tid, NICE),
            )
            .await
    };
    match tokio::time::timeout(std::time::Duration::from_secs(2), ask).await {
        Ok(Ok(_)) => log::info!("priority: nice {NICE} through RealtimeKit ({denied} directly)"),
        Ok(Err(e)) => log::info!("priority: normal ({denied}; RealtimeKit: {e})"),
        Err(_) => log::info!("priority: normal ({denied}; RealtimeKit did not answer in 2 s)"),
    }
}
