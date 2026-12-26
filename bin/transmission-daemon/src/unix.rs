//! What is special on Linux and macOS.
#![allow(unsafe_code)]

use std::ffi::CString;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::process::ExitCode;

use log::Level;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;

use crate::daemon::{self, Config, Control};

/// Signals from the user or the system.
pub struct Signals {
    hangup: Signal,
    interrupt: Signal,
    terminate: Signal,
}

impl Signals {
    pub fn new(_is_foreground: bool) -> io::Result<Self> {
        Ok(Self {
            hangup: signal(SignalKind::hangup())?,
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    pub async fn next(&mut self) -> Control {
        tokio::select! {
            _ = self.hangup.recv() => Control::Reload,
            _ = self.interrupt.recv() => Control::Stop,
            _ = self.terminate.recv() => Control::Stop,
        }
    }
}

/// Runs the daemon, in the background if wanted. In that case, this returns at once in the
/// process that the user has started.
pub fn spawn(config: Config) -> io::Result<ExitCode> {
    if !config.is_foreground && !continue_in_background()? {
        return Ok(ExitCode::SUCCESS);
    }
    let (sender, controls) = mpsc::unbounded_channel();
    Ok(daemon::run(config, sender, controls))
}

/// Splits the process. Returns `true` in the new one, which has no terminal.
fn continue_in_background() -> io::Result<bool> {
    let null = OpenOptions::new().read(true).write(true).open("/dev/null")?;
    // SAFETY: No other thread is running, so the new process can go on as usual.
    match unsafe { libc::fork() } {
        -1 => return Err(io::Error::last_os_error()),
        0 => {}
        _ => return Ok(false),
    }
    // SAFETY: This takes no arguments and only changes the session of this process.
    if unsafe { libc::setsid() } == -1 {
        return Err(io::Error::last_os_error());
    }
    for target in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: `null` is open. The targets belong to no Rust object that would close them.
        if unsafe { libc::dup2(null.as_raw_fd(), target) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(true)
}

pub fn write_system_log(level: Level, text: &str) {
    let priority = match level {
        Level::Error => libc::LOG_ERR,
        Level::Warn => libc::LOG_WARNING,
        Level::Info => libc::LOG_INFO,
        Level::Debug | Level::Trace => libc::LOG_DEBUG,
    };
    // A C string cannot contain zeros.
    let Ok(text) = CString::new(text.replace('\0', "")) else {
        return;
    };
    let options = libc::LOG_CONS | libc::LOG_PID;
    // SAFETY: All strings end with a zero. The name is static, as `openlog` keeps a pointer to
    // it. The text is an argument of the format `%s`, so nothing in it has a special meaning.
    unsafe {
        libc::openlog(c"transmission-daemon".as_ptr(), options, libc::LOG_DAEMON);
        libc::syslog(priority, c"%s".as_ptr(), text.as_ptr());
    }
}

/// The time that systemd compares with its own.
pub fn monotonic_microseconds() -> u64 {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `time` is valid for writes. If the call fails, it stays zero.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut time) };
    let part = |value: i64| u64::try_from(value).unwrap_or(0);
    part(time.tv_sec) * 1_000_000 + part(time.tv_nsec) / 1000
}
