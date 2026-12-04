//! RustInput at the login screen on Linux: the switch in Preferences runs
//! `rustinput login-screen status|enable|disable`, which ask for the
//! administrator password themselves (pkexec).

use gtk::gio;

/// what `login-screen status` says
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Enabled,
    Disabled,
    Unsupported,
}

/// the one line `login-screen status` prints; `None` for anything else
pub(crate) fn parse_status(output: &str) -> Option<Status> {
    match output.trim() {
        "enabled" => Some(Status::Enabled),
        "disabled" => Some(Status::Disabled),
        "unsupported" => Some(Status::Unsupported),
        _ => None,
    }
}

/// the text to show when a command fails: its stderr, or the exit code
pub(crate) fn failure_text(stderr: &str, code: i32) -> String {
    let text = stderr.trim();
    if text.is_empty() {
        format!("exit code {code}")
    } else {
        text.to_owned()
    }
}

/// runs `rustinput login-screen <arg>` without blocking the main loop;
/// the output on success, the text of the error otherwise
async fn run(arg: &str) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let process = gio::Subprocess::newv(
        &[exe.as_os_str(), "login-screen".as_ref(), arg.as_ref()],
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
    )
    .map_err(|e| e.to_string())?;
    let (stdout, stderr) = process
        .communicate_utf8_future(None)
        .await
        .map_err(|e| e.to_string())?;
    if process.is_successful() {
        Ok(stdout.map(|s| s.to_string()).unwrap_or_default())
    } else {
        Err(failure_text(
            stderr.as_deref().unwrap_or_default(),
            process.exit_status(),
        ))
    }
}

/// the state at the login screen; `None` if the command fails
pub(crate) async fn status() -> Option<Status> {
    match run("status").await {
        Ok(out) => parse_status(&out),
        Err(e) => {
            log::debug!("login-screen status: {e}");
            None
        }
    }
}

/// turns it on or off
pub(crate) async fn set(on: bool) -> Result<(), String> {
    run(if on { "enable" } else { "disable" }).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_status_line() {
        assert_eq!(parse_status("enabled\n"), Some(Status::Enabled));
        assert_eq!(parse_status("disabled"), Some(Status::Disabled));
        assert_eq!(parse_status(" unsupported \r\n"), Some(Status::Unsupported));
        assert_eq!(parse_status(""), None);
        assert_eq!(parse_status("Enabled"), None);
        assert_eq!(parse_status("enabled\nextra"), None);
    }

    #[test]
    fn failure_text_prefers_stderr() {
        assert_eq!(failure_text("wrong password\n", 1), "wrong password");
        assert_eq!(failure_text("  ", 126), "exit code 126");
    }
}
