//! Without a console of its own, RustInput logs to the terminal it was started
//! from, or else into a file in [`rustinput_ipc::log_dir`]. The Windows
//! service and the installer (`windows-setup`) log into
//! `%SystemRoot%\Logs\RustInput`, which every user may read
//! and only administrators may write: a service writing where a user may
//! write could be tricked into overwriting other files.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};

/// logs of "Copy to RustInput" are kept up to this size
const MAX_APPENDED: u64 = 1024 * 1024;

/// a log file that starts again at this size (the old one is kept as
/// `.old.log`): a service that runs for months, and strangers who can make it
/// log, would otherwise fill the disk
const MAX_LOG: u64 = 10 * 1024 * 1024;

/// a log file that rotates by size
struct Rotating {
    file: File,
    path: PathBuf,
    previous: PathBuf,
    written: u64,
}

impl Rotating {
    fn rotate(&mut self) -> io::Result<()> {
        let _ = self.file.flush();
        let _ = fs::rename(&self.path, &self.previous);
        // a new file, never one that is there (see `setup`)
        let _ = fs::remove_file(&self.path);
        self.file = new_file(&self.path)?;
        self.written = 0;
        Ok(())
    }
}

impl Write for Rotating {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.written >= MAX_LOG {
            self.rotate()?;
        }
        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn new_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().create_new(true).append(true).open(path)
}

pub(super) fn setup(logger: &mut env_logger::Builder) {
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    // the service and the installer, as administrator
    let setup = args.first().is_some_and(|a| a == "windows-setup");
    let service = setup || args.first().is_some_and(|a| a == "windows-service");
    let dir = if service {
        std::env::var_os("SystemRoot").map(|r| PathBuf::from(r).join("Logs").join("RustInput"))
    } else {
        rustinput_ipc::log_dir()
    };
    let Some(dir) = dir else {
        return;
    };
    let (name, append) = if setup {
        // install, uninstall: the log of every run counts
        ("setup.log", true)
    } else if service {
        ("service.log", false)
    } else if args.iter().any(|a| a == "daemon") {
        ("daemon.log", false)
    } else if args.iter().any(|a| a == "send-files") {
        // started once per selected item, the log of every start counts
        ("send-files.log", true)
    } else {
        ("rustinput.log", false)
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(name);
    let previous = path.with_extension("old.log");
    let too_large = fs::metadata(&path).is_ok_and(|m| m.len() > MAX_APPENDED);
    let file = if !append || too_large {
        let _ = fs::rename(&path, &previous);
        // A new file, never one that is there: the daemon may run as SYSTEM
        // in the folder of its user, where a program of the user could have
        // put a hard link to another file in its place.
        let _ = fs::remove_file(&path);
        new_file(&path)
    } else {
        OpenOptions::new().create(true).append(true).open(&path)
    };
    if let Ok(file) = file {
        let written = file.metadata().map_or(0, |m| m.len());
        let rotating = Rotating {
            file,
            path,
            previous,
            written,
        };
        logger.target(env_logger::Target::Pipe(Box::new(rotating)));
    }
}
