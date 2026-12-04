//! RustInput at the screen to log on, on Linux with LightDM (1.1.0).
//!
//! After a reboot nobody is logged in and the daemon does not run yet, so the
//! other computers cannot reach this one at the greeter. `rustinput
//! login-screen enable` installs, as root (`pkexec`):
//!
//! * two POSIX shell scripts, embedded in this program, in a folder of root
//!   (`/usr/local/libexec/rustinput`): `login-greeter` starts `rustinput
//!   daemon --login-screen` as the user when LightDM starts a greeter, and
//!   `login-session` stops it when a session starts;
//! * `/etc/rustinput/login-screen.conf` (root), with the user and the program;
//! * the drop-in `/etc/lightdm/lightdm.conf.d/80-rustinput.conf`, which makes
//!   LightDM run the scripts (`greeter-setup-script`, `session-setup-script`).
//!
//! The daemon of the login screen has only the mouse and the keyboard: see
//! [`crate::config::Config::login_screen`].

use clap::{Subcommand, ValueEnum};

/// the script of LightDM that starts the daemon at the greeter
pub const GREETER_SCRIPT: &str = include_str!("../scripts/linux-login-screen/login-greeter");
/// the script of LightDM that stops it when the session starts
pub const SESSION_SCRIPT: &str = include_str!("../scripts/linux-login-screen/login-session");

#[derive(Subcommand, Clone, Debug, Eq, PartialEq)]
pub enum Action {
    /// start RustInput at the screen to log on (asks for the password of an
    /// administrator)
    Enable,
    /// no longer start RustInput at the screen to log on (asks for the
    /// password of an administrator)
    Disable,
    /// `enabled`, `disabled` or `unsupported` (not Linux with LightDM)
    Status,
    /// (as root, run by `enable`) install the scripts and the LightDM drop-in
    #[command(hide = true)]
    Install {
        /// the user whose RustInput runs at the screen to log on
        #[arg(long)]
        user: String,
        /// the RustInput of that user
        #[arg(long)]
        exe: std::path::PathBuf,
    },
    /// (as root, run by `disable`) remove them
    #[command(hide = true)]
    Uninstall,
    /// (for the tests) print a script
    #[command(hide = true)]
    PrintScript { which: Script },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum Script {
    Greeter,
    Session,
}

/// the script `which`
pub fn script(which: Script) -> &'static str {
    match which {
        Script::Greeter => GREETER_SCRIPT,
        Script::Session => SESSION_SCRIPT,
    }
}

/// does what was asked and returns the exit code of the process
pub fn run(action: Action) -> i32 {
    if let Action::PrintScript { which } = action {
        print!("{}", script(which));
        return 0;
    }
    #[cfg(target_os = "linux")]
    {
        linux::run(action)
    }
    #[cfg(not(target_os = "linux"))]
    {
        match action {
            Action::Status => {
                println!("unsupported");
                0
            }
            _ => {
                eprintln!("the screen to log on is for Linux with LightDM only");
                1
            }
        }
    }
}

/// Ends the daemon when the X server it works on goes away (a connection
/// that worked and ended), and makes SIGTERM (what `login-session` and the
/// end of a session send) end it like Ctrl+C does. In the daemon of the login
/// screen a display that cannot be reached at the start ends it too; in the
/// normal daemon that is only logged.
#[cfg(target_os = "linux")]
pub fn watch_display(login_screen: bool) {
    linux::watch_display(login_screen)
}

/// Whether the daemon runs in an X11 session, where it ends with its X
/// display (a daemon left on a dead display would keep the port and be taken
/// for the one of the next session). Never on Wayland: XWayland can come and go.
#[cfg(target_os = "linux")]
pub fn x11_session() -> bool {
    linux::x11_session(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()),
    )
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Action, GREETER_SCRIPT, SESSION_SCRIPT};
    use std::{
        ffi::CString,
        fs, io,
        os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        path::{Path, PathBuf},
    };

    const DROPIN_NAME: &str = "80-rustinput.conf";
    const GREETER_NAME: &str = "login-greeter";
    const SESSION_NAME: &str = "login-session";

    /// where everything is; the tests use other places
    struct Paths {
        /// the folder of the scripts
        libexec: PathBuf,
        /// what the scripts read
        conf: PathBuf,
        /// the drop-in of LightDM
        dropin: PathBuf,
        /// the display manager of the system
        default_dm: PathBuf,
        /// the program of LightDM
        lightdm_bin: PathBuf,
        /// the folders of drop-ins of LightDM, in the order it reads them
        lightdm_dirs: Vec<PathBuf>,
        /// the main file of LightDM
        lightdm_conf: PathBuf,
    }

    impl Paths {
        fn system() -> Self {
            Self {
                libexec: "/usr/local/libexec/rustinput".into(),
                conf: "/etc/rustinput/login-screen.conf".into(),
                dropin: Path::new("/etc/lightdm/lightdm.conf.d").join(DROPIN_NAME),
                default_dm: "/etc/X11/default-display-manager".into(),
                lightdm_bin: "/usr/sbin/lightdm".into(),
                lightdm_dirs: [
                    "/usr/local/share/lightdm/lightdm.conf.d",
                    "/usr/share/lightdm/lightdm.conf.d",
                    "/etc/xdg/lightdm/lightdm.conf.d",
                    "/etc/lightdm/lightdm.conf.d",
                ]
                .map(PathBuf::from)
                .into(),
                lightdm_conf: "/etc/lightdm/lightdm.conf".into(),
            }
        }

        fn greeter(&self) -> PathBuf {
            self.libexec.join(GREETER_NAME)
        }

        fn session(&self) -> PathBuf {
            self.libexec.join(SESSION_NAME)
        }
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(super) enum Status {
        Enabled,
        Disabled,
        Unsupported,
    }

    impl Status {
        fn word(self) -> &'static str {
            match self {
                Status::Enabled => "enabled",
                Status::Disabled => "disabled",
                Status::Unsupported => "unsupported",
            }
        }
    }

    /// whether LightDM is the display manager of the system
    fn lightdm_in_use(paths: &Paths) -> bool {
        let Ok(text) = fs::read_to_string(&paths.default_dm) else {
            return false;
        };
        let name = text.trim().rsplit('/').next().unwrap_or("");
        name == "lightdm" && paths.lightdm_bin.exists()
    }

    fn status(paths: &Paths) -> Status {
        if !lightdm_in_use(paths) {
            Status::Unsupported
        } else if paths.dropin.is_file() && paths.greeter().is_file() && paths.session().is_file() {
            Status::Enabled
        } else {
            Status::Disabled
        }
    }

    pub(super) fn run(action: Action) -> i32 {
        let paths = Paths::system();
        let result = match action {
            Action::Status => {
                println!("{}", status(&paths).word());
                Ok(())
            }
            Action::Enable => enable(&paths),
            Action::Disable => disable(&paths),
            Action::Install { user, exe } => {
                require_root().and_then(|()| install(&paths, &user, &exe))
            }
            Action::Uninstall => require_root().and_then(|()| uninstall(&paths)),
            Action::PrintScript { .. } => Ok(()),
        };
        match result {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        }
    }

    fn require_root() -> Result<(), String> {
        // SAFETY: geteuid has no preconditions
        if unsafe { libc::geteuid() } == 0 {
            Ok(())
        } else {
            Err("this is run as root, by `rustinput login-screen enable|disable`".into())
        }
    }

    /// the uid of a user, `None` if there is none
    fn uid_of(user: &str) -> Option<u32> {
        let name = CString::new(user).ok()?;
        // SAFETY: `name` is a C string; the result is read at once
        let entry = unsafe { libc::getpwnam(name.as_ptr()) };
        // SAFETY: not null: points to a passwd entry
        (!entry.is_null()).then(|| unsafe { (*entry).pw_uid })
    }

    /// the name of the user running this
    fn current_user() -> Result<String, String> {
        // SAFETY: the result is read at once
        let entry = unsafe { libc::getpwuid(libc::geteuid()) };
        if entry.is_null() {
            return Err("the name of this user is unknown".into());
        }
        // SAFETY: pw_name is a C string
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).pw_name) };
        Ok(name.to_string_lossy().into_owned())
    }

    /// a name the scripts accept: letters, digits, `_`, `.` and `-`, not
    /// starting with a digit, `.` or `-`
    pub(super) fn valid_user_name(name: &str) -> bool {
        let mut chars = name.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
            && name.len() <= 64
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    }

    /// what is wrong with the program, if anything
    pub(super) fn check_exe(exe: &Path) -> Result<(), String> {
        if !exe.is_absolute() {
            return Err(format!("{} is not an absolute path", exe.display()));
        }
        let text = exe.to_string_lossy();
        if text.chars().any(|c| c.is_control()) {
            return Err("the path of the program has a control character".into());
        }
        // rustinput, rustinput-1.0.0, RustInput-x86_64.AppImage
        let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.to_ascii_lowercase().starts_with("rustinput") {
            return Err(format!("{} is not named rustinput*", exe.display()));
        }
        match fs::metadata(exe) {
            Ok(m) if m.is_file() => Ok(()),
            _ => Err(format!("{} is not a file", exe.display())),
        }
    }

    fn enable(paths: &Paths) -> Result<(), String> {
        if status(paths) == Status::Unsupported {
            return Err("this is for Linux with LightDM as display manager only".into());
        }
        let exe = crate::self_update::program().map_err(|e| e.to_string())?;
        check_exe(&exe)?;
        let user = current_user()?;
        pkexec(&[
            "login-screen".as_ref(),
            "install".as_ref(),
            "--user".as_ref(),
            user.as_ref(),
            "--exe".as_ref(),
            exe.as_os_str(),
        ])?;
        // the daemon of the greeter stops when the session starts: this
        // starts the one of the session
        autostart::set(true).map_err(|e| format!("the autostart entry: {e}"))?;
        println!("enabled");
        Ok(())
    }

    fn disable(paths: &Paths) -> Result<(), String> {
        if status(paths) == Status::Unsupported {
            return Err("this is for Linux with LightDM as display manager only".into());
        }
        pkexec(&["login-screen".as_ref(), "uninstall".as_ref()])?;
        println!("disabled");
        Ok(())
    }

    /// runs this program as root, from the /usr/bin of the system (not the
    /// one the PATH of this user finds), as the update does
    fn pkexec(args: &[&std::ffi::OsStr]) -> Result<(), String> {
        // the AppImage itself: its temporary mount is gone after a reboot
        let exe = crate::self_update::program().map_err(|e| e.to_string())?;
        let status = std::process::Command::new("/usr/bin/pkexec")
            .arg(&exe)
            .args(args)
            .status()
            .map_err(|e| format!("pkexec: {e}"))?;
        match status.code() {
            Some(0) => Ok(()),
            Some(126) => Err("the password was not given".into()),
            _ => Err(format!("it did not work ({status})")),
        }
    }

    /// `text` in `path` atomically (a temporary file, then rename), with
    /// the mode, and never through a link at the end of `path`
    pub(super) fn write_atomic(path: &Path, text: &str, mode: u32) -> io::Result<()> {
        use io::Write;
        let dir = path.parent().ok_or_else(|| io::Error::other("no folder"))?;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let temp = dir.join(format!(".{name}.tmp{}", std::process::id()));
        let _ = fs::remove_file(&temp);
        let result = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&temp)?;
            file.write_all(text.as_bytes())?;
            // not the mode that the umask left
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            file.sync_all()?;
            fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    /// makes `dir`, owned by root and writable by no one else
    fn private_dir(dir: &Path, as_root: bool) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        if !meta.is_dir() {
            return Err(format!("{} is not a folder", dir.display()));
        }
        if as_root && meta.uid() != 0 {
            return Err(format!("{} is not owned by root", dir.display()));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(format!("{} can be written by others", dir.display()));
        }
        Ok(())
    }

    /// the setting `key` of the section `[Seat:*]` (or `[SeatDefaults]`) in
    /// the text of a file of LightDM
    pub(super) fn setting(text: &str, key: &str) -> Option<String> {
        let mut inside = false;
        let mut found = None;
        for line in text.lines() {
            let line = line.trim();
            if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                inside = matches!(section.trim(), "Seat:*" | "SeatDefaults");
            } else if inside && !line.starts_with('#') {
                if let Some((k, v)) = line.split_once('=') {
                    if k.trim() == key {
                        found = Some(v.trim().to_owned()).filter(|v| !v.is_empty());
                    }
                }
            }
        }
        found
    }

    /// the files of settings of LightDM, in the order it reads them (the last
    /// to set a key wins), without this one
    fn lightdm_files(paths: &Paths) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for dir in &paths.lightdm_dirs {
            let mut in_dir: Vec<PathBuf> = fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "conf"))
                .collect();
            in_dir.sort();
            files.extend(in_dir);
        }
        files.push(paths.lightdm_conf.clone());
        files.retain(|f| f.file_name().is_none_or(|n| n != DROPIN_NAME));
        files
    }

    /// the script that LightDM runs for `key` already, set by somebody else
    /// (not by this program in an earlier install)
    fn previous_script(paths: &Paths, key: &str) -> Option<String> {
        let ours = [
            paths.greeter().to_string_lossy().into_owned(),
            paths.session().to_string_lossy().into_owned(),
        ];
        let mut value = None;
        for file in lightdm_files(paths) {
            if let Some(v) = fs::read_to_string(&file)
                .ok()
                .and_then(|text| setting(&text, key))
            {
                value = Some(v);
            }
        }
        value.filter(|v| !ours.contains(v) && !v.contains(['\n', '\r']))
    }

    /// what `login-screen.conf` says
    pub(super) fn conf_text(
        user: &str,
        exe: &Path,
        previous_greeter: Option<&str>,
        previous_session: Option<&str>,
    ) -> String {
        let mut text = String::from(
            "# Written by `rustinput login-screen enable`; the scripts of LightDM read it.\n",
        );
        text.push_str(&format!("USER={user}\nEXE={}\n", exe.display()));
        if let Some(p) = previous_greeter {
            text.push_str(&format!("PREVIOUS_GREETER={p}\n"));
        }
        if let Some(p) = previous_session {
            text.push_str(&format!("PREVIOUS_SESSION={p}\n"));
        }
        text
    }

    /// the drop-in of LightDM
    pub(super) fn dropin_text(greeter: &Path, session: &Path) -> String {
        format!(
            "# RustInput at the screen to log on. Written by `rustinput login-screen enable`,\n\
             # removed by `rustinput login-screen disable`.\n\
             [Seat:*]\n\
             greeter-setup-script={}\n\
             session-setup-script={}\n",
            greeter.display(),
            session.display()
        )
    }

    /// as root: the scripts, the configuration, then the drop-in, the last, so
    /// that LightDM never points at a script that is not there
    fn install(paths: &Paths, user: &str, exe: &Path) -> Result<(), String> {
        install_as(paths, user, exe, true)
    }

    fn install_as(paths: &Paths, user: &str, exe: &Path, as_root: bool) -> Result<(), String> {
        if !valid_user_name(user) {
            return Err(format!("{user:?} is not a valid user name"));
        }
        match uid_of(user) {
            None => return Err(format!("there is no user {user}")),
            Some(0) if as_root => return Err("not for root".into()),
            Some(_) => {}
        }
        check_exe(exe)?;
        if !lightdm_in_use(paths) {
            return Err("LightDM is not the display manager of this computer".into());
        }
        let previous_greeter = previous_script(paths, "greeter-setup-script");
        let previous_session = previous_script(paths, "session-setup-script");

        private_dir(&paths.libexec, as_root)?;
        let conf_dir = paths
            .conf
            .parent()
            .ok_or("no folder for the configuration")?;
        private_dir(conf_dir, as_root)?;
        let dropin_dir = paths.dropin.parent().ok_or("no folder for the drop-in")?;
        fs::create_dir_all(dropin_dir).map_err(|e| format!("{}: {e}", dropin_dir.display()))?;

        let e = |p: &Path| {
            let p = p.to_owned();
            move |e: io::Error| format!("{}: {e}", p.display())
        };
        write_atomic(&paths.greeter(), GREETER_SCRIPT, 0o755).map_err(e(&paths.greeter()))?;
        write_atomic(&paths.session(), SESSION_SCRIPT, 0o755).map_err(e(&paths.session()))?;
        write_atomic(
            &paths.conf,
            &conf_text(
                user,
                exe,
                previous_greeter.as_deref(),
                previous_session.as_deref(),
            ),
            0o644,
        )
        .map_err(e(&paths.conf))?;
        write_atomic(
            &paths.dropin,
            &dropin_text(&paths.greeter(), &paths.session()),
            0o644,
        )
        .map_err(e(&paths.dropin))?;
        println!("installed");
        Ok(())
    }

    /// as root: the drop-in first, then the scripts
    fn uninstall(paths: &Paths) -> Result<(), String> {
        let remove = |p: &Path| match fs::remove_file(p) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("{}: {e}", p.display())),
            _ => Ok(()),
        };
        remove(&paths.dropin)?;
        remove(&paths.greeter())?;
        remove(&paths.session())?;
        remove(&paths.conf)?;
        // only if they are empty
        let _ = fs::remove_dir(&paths.libexec);
        if let Some(dir) = paths.conf.parent() {
            let _ = fs::remove_dir(dir);
        }
        println!("uninstalled");
        Ok(())
    }

    /// The entry of the autostart folder of the desktop that starts RustInput
    /// without its window with the session: the same as the one the window
    /// writes (rustinput-gtk/src/autostart.rs, with its own copy of this).
    pub(super) mod autostart {
        use std::{
            fs, io,
            path::{Path, PathBuf},
        };

        const ENTRY: &str = "io.github.felipemarques.RustInput.desktop";

        pub(super) fn path() -> Option<PathBuf> {
            let config = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
            Some(config.join("autostart").join(ENTRY))
        }

        fn quoted(path: &Path) -> String {
            let text = path.to_string_lossy();
            let mut out = String::from("\"");
            for c in text.chars() {
                if matches!(c, '"' | '`' | '$' | '\\') {
                    out.push('\\');
                }
                out.push(c);
            }
            out.push('"');
            out
        }

        pub(super) fn entry(program: &Path) -> String {
            format!(
                "[Desktop Entry]\n\
                 Type=Application\n\
                 Name=RustInput\n\
                 Comment=Mouse and keyboard sharing\n\
                 Exec=env RUSTINPUT_HIDDEN=1 {}\n\
                 Icon=io.github.felipemarques.RustInput\n\
                 Terminal=false\n\
                 X-GNOME-Autostart-enabled=true\n",
                quoted(program)
            )
        }

        pub(super) fn set(on: bool) -> io::Result<()> {
            let path =
                path().ok_or_else(|| io::Error::other("no folder for the autostart entry"))?;
            if on {
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir)?;
                }
                fs::write(&path, entry(&crate::self_update::program()?))
            } else {
                match fs::remove_file(&path) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                }
            }
        }
    }

    extern "C" fn on_term(_: libc::c_int) {
        // SAFETY: kill and getpid may be called from a signal handler
        unsafe {
            libc::kill(libc::getpid(), libc::SIGINT);
        }
    }

    pub(super) fn x11_session(
        session_type: Option<&str>,
        wayland_display: bool,
        display: bool,
    ) -> bool {
        if !display {
            return false;
        }
        match session_type {
            Some("x11") => true,
            Some(t) if !t.is_empty() => false,
            _ => !wayland_display,
        }
    }

    pub(super) fn watch_display(login_screen: bool) {
        // SAFETY: the handler only calls async-signal-safe functions
        unsafe {
            libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
        }
        std::thread::spawn(move || {
            use x11rb::connection::Connection;
            let conn = match x11rb::connect(None) {
                Ok((conn, _)) => conn,
                Err(e) if login_screen => {
                    log::error!("login screen: no X display: {e}");
                    std::process::exit(1);
                }
                Err(e) => {
                    log::warn!("not watching the X display: {e}");
                    return;
                }
            };
            // no events are asked for: this returns only when the connection ends
            while conn.wait_for_event().is_ok() {}
            log::info!("the X display went away, ending");
            // like Ctrl+C
            on_term(0);
            std::thread::sleep(std::time::Duration::from_secs(3));
            std::process::exit(0);
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tempfile::TempDir;

        fn fake(dir: &Path) -> Paths {
            Paths {
                libexec: dir.join("usr/libexec/rustinput"),
                conf: dir.join("etc/rustinput/login-screen.conf"),
                dropin: dir.join("etc/lightdm/lightdm.conf.d").join(DROPIN_NAME),
                default_dm: dir.join("default-display-manager"),
                lightdm_bin: dir.join("lightdm"),
                lightdm_dirs: vec![
                    dir.join("usr/share/lightdm/lightdm.conf.d"),
                    dir.join("etc/lightdm/lightdm.conf.d"),
                ],
                lightdm_conf: dir.join("etc/lightdm/lightdm.conf"),
            }
        }

        fn with_lightdm(paths: &Paths) {
            fs::write(&paths.default_dm, "/usr/sbin/lightdm\n").unwrap();
            fs::write(&paths.lightdm_bin, "").unwrap();
        }

        fn me() -> String {
            current_user().unwrap()
        }

        fn fake_exe(dir: &Path) -> PathBuf {
            let exe = dir.join("rustinput");
            fs::write(&exe, "#!/bin/sh\n").unwrap();
            exe
        }

        #[test]
        fn user_names() {
            assert!(valid_user_name("felipe"));
            assert!(valid_user_name("_apt"));
            assert!(valid_user_name("a.b-c_1"));
            for bad in [
                "", "1a", "-a", ".a", "a b", "a\nb", "a/b", "a;b", "$a", "a=b",
            ] {
                assert!(!valid_user_name(bad), "{bad:?}");
            }
            assert!(!valid_user_name(&"a".repeat(65)));
        }

        #[test]
        fn programs() {
            let dir = TempDir::new().unwrap();
            let exe = fake_exe(dir.path());
            assert!(check_exe(&exe).is_ok());
            assert!(
                check_exe(Path::new("rustinput"))
                    .unwrap_err()
                    .contains("absolute")
            );
            let other = dir.path().join("other");
            fs::write(&other, "").unwrap();
            assert!(check_exe(&other).unwrap_err().contains("rustinput*"));
            assert!(check_exe(&dir.path().join("rustinput-missing")).is_err());
            let folder = dir.path().join("rustinput-dir");
            fs::create_dir(&folder).unwrap();
            assert!(check_exe(&folder).is_err());
            let appimage = dir.path().join("RustInput-x86_64.AppImage");
            fs::write(&appimage, "").unwrap();
            assert!(check_exe(&appimage).is_ok());
            let odd = dir.path().join("rustinput\nx");
            assert!(check_exe(&odd).unwrap_err().contains("control"));
        }

        #[test]
        fn dropin_and_conf_text() {
            let text = dropin_text(Path::new("/x/login-greeter"), Path::new("/x/login-session"));
            assert!(text.contains("\n[Seat:*]\n"));
            assert!(text.contains("greeter-setup-script=/x/login-greeter\n"));
            assert!(text.contains("session-setup-script=/x/login-session\n"));
            assert_eq!(
                setting(&text, "greeter-setup-script").unwrap(),
                "/x/login-greeter"
            );

            let conf = conf_text("ana", Path::new("/h/rustinput"), Some("/a b"), None);
            assert_eq!(
                conf.lines()
                    .filter(|l| !l.starts_with('#'))
                    .collect::<Vec<_>>(),
                ["USER=ana", "EXE=/h/rustinput", "PREVIOUS_GREETER=/a b"]
            );
        }

        #[test]
        fn status_follows_the_files() {
            let dir = TempDir::new().unwrap();
            let paths = fake(dir.path());
            assert_eq!(status(&paths), Status::Unsupported);
            fs::write(&paths.default_dm, "/usr/sbin/gdm3\n").unwrap();
            fs::write(&paths.lightdm_bin, "").unwrap();
            assert_eq!(status(&paths), Status::Unsupported);
            with_lightdm(&paths);
            assert_eq!(status(&paths), Status::Disabled);
            // no lightdm program
            fs::remove_file(&paths.lightdm_bin).unwrap();
            assert_eq!(status(&paths), Status::Unsupported);
            fs::write(&paths.lightdm_bin, "").unwrap();

            let exe = fake_exe(dir.path());
            install_as(&paths, &me(), &exe, false).unwrap();
            assert_eq!(status(&paths), Status::Enabled);
            assert_eq!(Status::Enabled.word(), "enabled");
            uninstall(&paths).unwrap();
            assert_eq!(status(&paths), Status::Disabled);
        }

        #[test]
        fn install_writes_everything_and_uninstall_removes_it() {
            let dir = TempDir::new().unwrap();
            let paths = fake(dir.path());
            with_lightdm(&paths);
            let exe = fake_exe(dir.path());
            install_as(&paths, &me(), &exe, false).unwrap();
            assert_eq!(fs::read_to_string(paths.greeter()).unwrap(), GREETER_SCRIPT);
            assert_eq!(fs::read_to_string(paths.session()).unwrap(), SESSION_SCRIPT);
            let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o777;
            assert_eq!(mode(&paths.greeter()), 0o755);
            assert_eq!(mode(&paths.session()), 0o755);
            assert_eq!(mode(&paths.conf), 0o644);
            let conf = fs::read_to_string(&paths.conf).unwrap();
            assert!(conf.contains(&format!("USER={}\n", me())));
            assert!(conf.contains(&format!("EXE={}\n", exe.display())));
            assert!(!conf.contains("PREVIOUS"));
            let dropin = fs::read_to_string(&paths.dropin).unwrap();
            assert!(dropin.contains(&format!("={}\n", paths.greeter().display())));
            // no temporary file is left
            for d in [&paths.libexec, paths.conf.parent().unwrap()] {
                assert!(
                    !fs::read_dir(d)
                        .unwrap()
                        .flatten()
                        .any(|e| e.file_name().to_string_lossy().contains(".tmp"))
                );
            }
            // again: the same
            install_as(&paths, &me(), &exe, false).unwrap();
            assert!(
                !fs::read_to_string(&paths.conf)
                    .unwrap()
                    .contains("PREVIOUS")
            );

            uninstall(&paths).unwrap();
            assert!(!paths.dropin.exists());
            assert!(!paths.greeter().exists() && !paths.session().exists());
            assert!(!paths.conf.exists());
            // nothing there: no error
            uninstall(&paths).unwrap();
        }

        #[test]
        fn install_refuses_what_is_wrong() {
            let dir = TempDir::new().unwrap();
            let paths = fake(dir.path());
            let exe = fake_exe(dir.path());
            // LightDM is not the display manager
            assert!(
                install_as(&paths, &me(), &exe, false)
                    .unwrap_err()
                    .contains("LightDM")
            );
            with_lightdm(&paths);
            assert!(install_as(&paths, "no such user x", &exe, false).is_err());
            assert!(
                install_as(&paths, "no_such_user_xyz", &exe, false)
                    .unwrap_err()
                    .contains("no user")
            );
            assert!(install_as(&paths, &me(), Path::new("rustinput"), false).is_err());
            assert!(install_as(&paths, &me(), &dir.path().join("rustinput-gone"), false).is_err());
            // nothing was written
            assert!(!paths.dropin.exists() && !paths.libexec.exists());
            // root is not a user for this
            assert!(
                install_as(&paths, "root", &exe, true)
                    .unwrap_err()
                    .contains("root")
            );
        }

        #[test]
        fn a_script_that_was_set_is_recorded() {
            let dir = TempDir::new().unwrap();
            let paths = fake(dir.path());
            with_lightdm(&paths);
            let share = &paths.lightdm_dirs[0];
            fs::create_dir_all(share).unwrap();
            fs::write(
                share.join("90-other.conf"),
                "[Seat:*]\ngreeter-setup-script=/usr/bin/other-greeter\n",
            )
            .unwrap();
            let etc = &paths.lightdm_dirs[1];
            fs::create_dir_all(etc).unwrap();
            fs::write(
                etc.join("70-mine.conf"),
                "[Seat:*]\n#session-setup-script=/commented\nsession-setup-script = /opt/my session\n[Other]\ngreeter-setup-script=/wrong\n",
            )
            .unwrap();
            let exe = fake_exe(dir.path());
            install_as(&paths, &me(), &exe, false).unwrap();
            let conf = fs::read_to_string(&paths.conf).unwrap();
            // the later file of /etc wins over /usr/share for the greeter
            assert!(
                conf.contains("PREVIOUS_GREETER=/usr/bin/other-greeter\n"),
                "{conf}"
            );
            assert!(
                conf.contains("PREVIOUS_SESSION=/opt/my session\n"),
                "{conf}"
            );
            // again: our own drop-in is not taken for another script
            install_as(&paths, &me(), &exe, false).unwrap();
            let again = fs::read_to_string(&paths.conf).unwrap();
            assert_eq!(conf, again);
            assert_eq!(
                setting(
                    "[SeatDefaults]\ngreeter-setup-script=/s\n",
                    "greeter-setup-script"
                )
                .unwrap(),
                "/s"
            );
            assert_eq!(
                setting(
                    "[LightDM]\ngreeter-setup-script=/s\n",
                    "greeter-setup-script"
                ),
                None
            );
        }

        #[test]
        fn a_folder_of_others_is_refused() {
            let dir = TempDir::new().unwrap();
            let paths = fake(dir.path());
            with_lightdm(&paths);
            fs::create_dir_all(&paths.libexec).unwrap();
            fs::set_permissions(&paths.libexec, fs::Permissions::from_mode(0o777)).unwrap();
            let exe = fake_exe(dir.path());
            assert!(
                install_as(&paths, &me(), &exe, false)
                    .unwrap_err()
                    .contains("written by others")
            );
            assert!(!paths.dropin.exists());
        }

        #[test]
        fn the_autostart_entry_is_the_one_of_the_window() {
            let text = autostart::entry(Path::new("/opt/Rust Input/rustinput"));
            assert!(text.contains("Exec=env RUSTINPUT_HIDDEN=1 \"/opt/Rust Input/rustinput\"\n"));
            assert!(text.starts_with("[Desktop Entry]\n"));
            assert!(text.ends_with("X-GNOME-Autostart-enabled=true\n"));
        }

        #[test]
        fn the_daemon_ends_with_an_x11_display_only() {
            assert!(x11_session(Some("x11"), false, true));
            assert!(x11_session(Some("x11"), true, true));
            assert!(!x11_session(Some("wayland"), true, true));
            assert!(!x11_session(Some("wayland"), false, true));
            assert!(!x11_session(Some("x11"), false, false));
            assert!(x11_session(None, false, true));
            assert!(x11_session(Some(""), false, true));
            assert!(!x11_session(None, true, true));
            assert!(!x11_session(None, false, false));
            // tty and the like: not an X session
            assert!(!x11_session(Some("tty"), false, true));
        }

        #[test]
        fn the_scripts_are_there() {
            for s in [GREETER_SCRIPT, SESSION_SCRIPT] {
                assert!(s.starts_with("#!/bin/sh\n"));
                assert!(!s.lines().any(|l| l.trim_start().starts_with("set ")));
            }
            assert!(GREETER_SCRIPT.contains("daemon --login-screen"));
        }
    }
}
