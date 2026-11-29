//! Where RustInput keeps its files, shared by the service and the interface.

use std::path::{Path, PathBuf};

/// The AppImage this RustInput runs from (`$APPIMAGE`), only when this very
/// executable is inside it (`$APPDIR`, where the AppImage is mounted). A
/// RustInput started from the terminal of another AppImage, an editor say,
/// inherits that one's variables, and must not update, start again or start
/// with the session in its place.
pub fn own_appimage() -> Option<PathBuf> {
    appimage_of(
        std::env::var_os("APPIMAGE").map(PathBuf::from),
        std::env::var_os("APPDIR").map(PathBuf::from),
        &std::env::current_exe().ok()?,
    )
}

fn appimage_of(appimage: Option<PathBuf>, appdir: Option<PathBuf>, exe: &Path) -> Option<PathBuf> {
    let (appimage, appdir) = (appimage?, appdir?);
    (appimage.is_absolute()
        && appimage.is_file()
        && appdir.is_absolute()
        && exe.starts_with(&appdir))
    .then_some(appimage)
}

/// per user folder for data that can be recreated
fn cache_base() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Caches"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
    base.map(|b| b.join("rustinput"))
}

/// per user folder for logs
fn state_base() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("rustinput"));
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Logs/rustinput"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|d| d.join("rustinput"));
    base
}

/// folder holding the received files until they are pasted
pub fn received_dir() -> Option<PathBuf> {
    cache_base().map(|b| b.join("received"))
}

/// log of the file transfers, kept across restarts
pub fn transfer_log() -> Option<PathBuf> {
    state_base().map(|b| b.join("transfers.log"))
}

/// folder of the log files written when there is no console to log to
pub fn log_dir() -> Option<PathBuf> {
    state_base().map(|b| b.join("logs"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // AppImages are of Linux, and the paths below absolute only on Unix
    #[cfg(unix)]
    #[test]
    fn only_the_appimage_it_runs_from() {
        let image = std::env::temp_dir().join(format!("rustinput-{}.AppImage", std::process::id()));
        std::fs::write(&image, b"").unwrap();
        let mount = PathBuf::from("/tmp/.mount_RustInXYZ");
        let inside = mount.join("usr/bin/rustinput");
        assert_eq!(
            appimage_of(Some(image.clone()), Some(mount.clone()), &inside),
            Some(image.clone())
        );
        // started from the terminal of another AppImage: its variables,
        // but this executable is elsewhere
        let elsewhere = Path::new("/home/u/.local/bin/rustinput");
        assert_eq!(
            appimage_of(Some(image.clone()), Some(mount.clone()), elsewhere),
            None
        );
        assert_eq!(appimage_of(Some(image.clone()), None, &inside), None);
        let gone = image.with_extension("gone");
        assert_eq!(appimage_of(Some(gone), Some(mount), &inside), None);
        let _ = std::fs::remove_file(&image);
    }
}
