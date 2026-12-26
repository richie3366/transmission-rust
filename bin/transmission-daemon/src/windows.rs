//! What is special on Windows. In the background, the program is a service.
// The macro that defines the entry point of the service needs it.
#![allow(unsafe_code)]

use std::ffi::OsString;
use std::io;
use std::process::ExitCode;
use std::sync::{Mutex, PoisonError, mpsc as std_mpsc};
use std::time::Duration;

use log::Level;
use tokio::signal::windows::{
    CtrlBreak, CtrlC, CtrlClose, CtrlShutdown, ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown,
};
use tokio::sync::mpsc;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

use crate::daemon::{self, Config, Control};

const SERVICE_NAME: &str = "TransmissionDaemon";
/// How long Windows should wait for us. We report progress more often than that.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// The ways to end a program that has a console.
struct Console {
    c: CtrlC,
    r#break: CtrlBreak,
    close: CtrlClose,
    shutdown: CtrlShutdown,
}

/// Signals from the user. A service has none.
pub struct Signals(Option<Console>);

impl Signals {
    pub fn new(is_foreground: bool) -> io::Result<Self> {
        if !is_foreground {
            return Ok(Self(None));
        }
        Ok(Self(Some(Console {
            c: ctrl_c()?,
            r#break: ctrl_break()?,
            close: ctrl_close()?,
            shutdown: ctrl_shutdown()?,
        })))
    }

    pub async fn next(&mut self) -> Control {
        let Some(console) = &mut self.0 else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = console.c.recv() => {}
            _ = console.r#break.recv() => {}
            _ = console.close.recv() => {}
            _ = console.shutdown.recv() => {}
        }
        Control::Stop
    }
}

/// Windows calls a function without arguments, so the configuration waits here.
static CONFIG: Mutex<Option<Config>> = Mutex::new(None);

define_windows_service!(ffi_service_main, service_main);

/// Runs the daemon in this console, or as a service that Windows has started.
pub fn spawn(config: Config) -> io::Result<ExitCode> {
    if config.is_foreground {
        let (sender, controls) = mpsc::unbounded_channel();
        return Ok(daemon::run(config, sender, controls));
    }
    *CONFIG.lock().unwrap_or_else(PoisonError::into_inner) = Some(config);
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).map_err(io::Error::other)?;
    Ok(ExitCode::SUCCESS)
}

fn service_main(_args: Vec<OsString>) {
    let config = CONFIG.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(config) = config
        && let Err(error) = run_service(config)
    {
        log::error!("The service has failed: {error}");
    }
}

fn run_service(config: Config) -> windows_service::Result<()> {
    let (sender, controls) = mpsc::unbounded_channel();
    let (stop_sender, stop_receiver) = std_mpsc::channel();
    let handler = {
        let sender = sender.clone();
        move |control| {
            // Nobody listens if the daemon has ended already.
            match control {
                ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
                    let _ = stop_sender.send(());
                    let _ = sender.send(Control::Stop);
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::ParamChange => {
                    let _ = sender.send(Control::Reload);
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        }
    };
    let status_handle = service_control_handler::register(SERVICE_NAME, handler)?;
    let report = |state, checkpoint, wait_hint, exit_code| {
        let controls_accepted = if state == ServiceState::Running {
            ServiceControlAccept::STOP
                | ServiceControlAccept::SHUTDOWN
                | ServiceControlAccept::PRESHUTDOWN
                | ServiceControlAccept::PARAM_CHANGE
        } else {
            ServiceControlAccept::empty()
        };
        status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted,
            exit_code,
            checkpoint,
            wait_hint,
            process_id: None,
        })
    };
    let ok = ServiceExitCode::NO_ERROR;
    report(ServiceState::StartPending, 1, Duration::from_secs(1), ok)?;
    let daemon =
        std::thread::spawn(move || daemon::run(config, sender, controls) == ExitCode::SUCCESS);
    report(ServiceState::Running, 0, Duration::ZERO, ok)?;

    let mut checkpoint = 0;
    while !daemon.is_finished() {
        let is_stopping = checkpoint > 0;
        if is_stopping {
            std::thread::sleep(PROGRESS_INTERVAL);
        } else if stop_receiver.recv_timeout(PROGRESS_INTERVAL).is_err() {
            continue;
        }
        checkpoint += 1;
        report(ServiceState::StopPending, checkpoint, STOP_TIMEOUT, ok)?;
    }
    let is_ok = daemon.join().unwrap_or(false);
    let exit_code = if is_ok { ok } else { ServiceExitCode::ServiceSpecific(1) };
    report(ServiceState::Stopped, 0, Duration::ZERO, exit_code)
}

/// A service only logs to a file.
pub fn write_system_log(_level: Level, _text: &str) {}

/// Only systemd needs this.
pub fn monotonic_microseconds() -> u64 {
    0
}
