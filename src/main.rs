// A window program on Windows: it opens no console window of its own, which
// "Copy to RustInput" in Explorer would otherwise do for every selected item.
#![cfg_attr(windows, windows_subsystem = "windows")]

use env_logger::Env;
use input_capture::InputCaptureError;
use input_emulation::InputEmulationError;
use rustinput::{
    capture_test,
    config::{self, Command, Config, ConfigError},
    emulation_test,
    service::{Service, ServiceError},
};
use rustinput_cli::CliError;
#[cfg(feature = "gtk")]
use rustinput_gtk::GtkError;
use rustinput_ipc::{IpcError, IpcListenerCreationError};
use std::{
    future::Future,
    io,
    process::{self, Child},
};
use thiserror::Error;
use tokio::task::LocalSet;

#[derive(Debug, Error)]
enum RustInputError {
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error(transparent)]
    IpcError(#[from] IpcError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Capture(#[from] InputCaptureError),
    #[error(transparent)]
    Emulation(#[from] InputEmulationError),
    #[cfg(feature = "gtk")]
    #[error(transparent)]
    Gtk(#[from] GtkError),
    #[error(transparent)]
    Cli(#[from] CliError),
}

fn main() {
    // as SYSTEM, before the log file in the folder of the user is opened
    #[cfg(windows)]
    let guarded = rustinput::windows_system::guard_redirections();

    // init logging
    let env = Env::default().filter_or("RUSTINPUT_LOG_LEVEL", "info");
    let mut logger = env_logger::Builder::from_env(env);
    #[cfg(windows)]
    windows_log::setup(&mut logger);
    logger.init();
    #[cfg(windows)]
    match guarded {
        Some(Ok(())) => {
            log::info!("Redirection Guard: no junction of a user is followed as SYSTEM")
        }
        Some(Err(e)) => log::warn!(
            "no Redirection Guard ({e}): this Windows does not have it, so junctions in the \
             folders of the user are followed as SYSTEM"
        ),
        None => {}
    }

    // what the installer asks, as administrator, and the Windows service:
    // before the configuration, which is that of a user
    #[cfg(windows)]
    if windows_setup::requested() {
        process::exit(windows_setup::run());
    }
    #[cfg(windows)]
    if windows_supervisor::requested() {
        if let Err(e) = windows_supervisor::run() {
            log::error!("could not run as the Windows service: {e}");
            process::exit(1);
        }
        return;
    }

    if let Err(e) = run() {
        log::error!("{e}");
        process::exit(1);
    }
}

fn run() -> Result<(), RustInputError> {
    // as root (pkexec) and as the tests ask: before the configuration, which
    // would make the files of a configuration in the home of root
    if let Some(Command::LoginScreen { action }) = config::command_only() {
        process::exit(rustinput::login_screen::run(action));
    }
    let config = config::Config::new()?;
    match config.command() {
        Some(command) => match command {
            Command::TestEmulation(args) => run_async(emulation_test::run(config, args))?,
            Command::TestCapture(args) => run_async(capture_test::run(config, args))?,
            Command::Cli(cli_args) => run_async(rustinput_cli::run(cli_args))?,
            Command::SendFiles { paths } => run_async(rustinput_cli::send_files(paths))?,
            Command::Status { waybar } => run_async(rustinput_cli::status(waybar))?,
            Command::Go { computer } => run_async(rustinput_cli::go(Some(computer)))?,
            Command::Home => run_async(rustinput_cli::go(None))?,
            Command::Mcp => run_async(rustinput_cli::mcp::serve(env!("CARGO_PKG_VERSION")))?,
            Command::LoginScreen { action } => process::exit(rustinput::login_screen::run(action)),
            Command::VerifyRelease {
                sums,
                signature,
                file,
                name,
                release_version,
            } => match rustinput::self_update::verify_release(
                &sums,
                &signature,
                &file,
                &name,
                release_version.as_deref(),
            ) {
                Ok(()) => println!("ok {name}: the signature and the checksum match"),
                Err(e) => {
                    eprintln!("{name}: {e}");
                    std::process::exit(1);
                }
            },
            #[cfg(windows)]
            Command::WindowsService => windows_supervisor::run().map_err(io::Error::other)?,
            Command::Daemon { login_screen } => {
                #[cfg(target_os = "linux")]
                if login_screen || rustinput::login_screen::x11_session() {
                    rustinput::login_screen::watch_display(login_screen);
                }
                #[cfg(not(target_os = "linux"))]
                let _ = login_screen;
                // if daemon is specified we run the service
                match run_async(run_service(config)) {
                    Err(RustInputError::Service(ServiceError::IpcListen(
                        IpcListenerCreationError::AlreadyRunning,
                    ))) => log::info!("service already running!"),
                    r => r?,
                }
            }
        },
        None => {
            //  otherwise start the service as a child process and
            //  run a frontend
            #[cfg(all(feature = "gtk", windows))]
            if !windows_frontend::acquire() {
                // the window may be hidden, with no icon to bring it back:
                // the running frontend shows it
                log::info!("RustInput is running already, showing its window");
                if let Err(e) = run_async(rustinput_cli::show_window()) {
                    log::warn!("could not ask the running RustInput to show its window: {e}");
                }
                return Ok(());
            }
            #[cfg(feature = "gtk")]
            {
                // Only spawn a new daemon if one isn't already running
                let mut service = if rustinput_ipc::is_service_running() {
                    log::info!("daemon already running, connecting to existing instance");
                    None
                } else if daemon_from_windows_service() {
                    log::info!("the RustInput service starts the daemon");
                    None
                } else {
                    Some(start_service()?)
                };
                let res = rustinput_gtk::run(
                    env!("CARGO_PKG_VERSION"),
                    config::local_commit(),
                    config.theme(),
                    config.tray_icon(),
                    config.language(),
                );
                if let Some(ref mut service) = service {
                    #[cfg(unix)]
                    {
                        // on unix we give the service a chance to terminate gracefully
                        let pid = service.id() as libc::pid_t;
                        unsafe {
                            libc::kill(pid, libc::SIGINT);
                        }
                        wait_or_kill(service)?;
                    }
                    #[cfg(not(unix))]
                    service.kill()?;
                }
                res?;
                if rustinput_gtk::restart_requested() {
                    restart()?;
                }
            }
            #[cfg(not(feature = "gtk"))]
            {
                // run daemon if gtk is diabled
                match run_async(run_service(config)) {
                    Err(RustInputError::Service(ServiceError::IpcListen(
                        IpcListenerCreationError::AlreadyRunning,
                    ))) => log::info!("service already running!"),
                    r => r?,
                }
            }
        }
    }

    Ok(())
}

/// Waits up to 5 s for the daemon to end after the SIGINT, then kills it,
/// so that shutting down never hangs on it.
#[cfg(all(feature = "gtk", unix))]
fn wait_or_kill(service: &mut Child) -> io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if service.try_wait()?.is_some() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    log::warn!("the daemon did not stop in time, killing it");
    service.kill()?;
    service.wait()?;
    Ok(())
}

/// Starts RustInput again, with the same arguments: the window was asked
/// to, to show itself in the language just picked or to run the version just
/// installed (the AppImage it runs from, or its executable, which the update
/// replaced).
#[cfg(feature = "gtk")]
fn restart() -> Result<(), RustInputError> {
    let exe = rustinput::self_update::program()?;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    log::info!("starting again");
    // the new process must not take this one for the running frontend
    #[cfg(windows)]
    windows_frontend::release();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // in this very process: the name of the window on the session bus
        // is free again before the new one asks for it
        let error = process::Command::new(exe)
            .args(args)
            .env_remove("RUSTINPUT_HIDDEN")
            .exec();
        Err(error.into())
    }
    #[cfg(not(unix))]
    {
        process::Command::new(exe)
            .args(args)
            .env_remove("RUSTINPUT_HIDDEN")
            .spawn()?;
        Ok(())
    }
}

fn run_async<F, E>(f: F) -> Result<(), RustInputError>
where
    F: Future<Output = Result<(), E>>,
    RustInputError: From<E>,
{
    // create single threaded tokio runtime
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;

    // run async event loop
    Ok(runtime.block_on(LocalSet::new().run_until(f))?)
}

/// whether the Windows service starts the daemon, with administrator rights
#[cfg(all(feature = "gtk", windows))]
fn daemon_from_windows_service() -> bool {
    rustinput_ipc::windows_service_runs()
}

#[cfg(all(feature = "gtk", not(windows)))]
fn daemon_from_windows_service() -> bool {
    false
}

fn start_service() -> Result<Child, io::Error> {
    let child = process::Command::new(std::env::current_exe()?)
        .args(std::env::args().skip(1))
        .arg("daemon")
        .spawn()?;
    Ok(child)
}

async fn run_service(config: Config) -> Result<(), ServiceError> {
    rustinput::priority::raise().await;
    let release_bind = config.release_bind();
    let config_path = config.config_path().to_owned();
    #[cfg(windows)]
    log::info!(
        "RustInput {} daemon, {}",
        env!("CARGO_PKG_VERSION"),
        if windows_supervisor::runs_as_system() {
            "with administrator rights, as SYSTEM: also on the lock screen, the screen to log on \
             and the prompts of User Account Control"
        } else if windows_supervisor::runs_as_administrator() {
            "with administrator rights"
        } else {
            "without administrator rights"
        }
    );
    let mut service = Service::new(config).await?;
    log::info!("using config: {config_path:?}");
    log::info!("Press {release_bind:?} to release the mouse");
    service.run().await?;
    log::info!("service exited!");
    Ok(())
}

#[cfg(windows)]
mod windows_frontend;
#[cfg(windows)]
mod windows_log;
#[cfg(windows)]
mod windows_setup;
#[cfg(windows)]
mod windows_supervisor;
