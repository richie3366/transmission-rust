//! Writes log messages to a file, to the terminal or to the system's log.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use log::{Level, LevelFilter, Log, Metadata, Record};

pub enum Target {
    Stderr,
    File(PathBuf),
    /// The log of the system, for programs without a terminal.
    System,
}

enum Output {
    /// Messages are kept until it is clear where they go.
    Waiting(Vec<(Level, String)>),
    Stderr,
    /// The path is needed to open the file again.
    File(File, PathBuf),
    System,
}

struct Logger {
    output: Mutex<Output>,
}

static LOGGER: Logger = Logger { output: Mutex::new(Output::Waiting(Vec::new())) };

impl Output {
    fn write(&mut self, level: Level, text: &str) {
        let name = match level {
            Level::Error => "ERR",
            Level::Warn => "WRN",
            Level::Info => "inf",
            Level::Debug => "dbg",
            Level::Trace => "trc",
        };
        let line = || {
            let time = jiff::Zoned::now().strftime("%Y-%m-%dT%H:%M:%S%.3f%z");
            format!("[{time}] {name} {text}\n")
        };
        match self {
            Self::Waiting(messages) => messages.push((level, text.to_owned())),
            Self::Stderr => tr_cli::write_err(&line()),
            // There is no place left to report an error.
            Self::File(file, _) => drop(file.write_all(line().as_bytes())),
            Self::System => crate::platform::write_system_log(level, text),
        }
    }
}

impl Logger {
    fn output(&self) -> MutexGuard<'_, Output> {
        self.output.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        // Some libraries log every step of a request, which would hide our own messages.
        let is_ours = ["tr_", "transmission"].iter().any(|own| metadata.target().starts_with(own));
        is_ours && metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let file =
                record.file().map_or("", |path| path.rsplit(['/', '\\']).next().unwrap_or(""));
            let text = format!("{} ({file}:{})", record.args(), record.line().unwrap_or(0));
            self.output().write(record.level(), &text);
        }
    }

    fn flush(&self) {}
}

/// Collects messages until [`open`] is called. The session sets the level later.
pub fn init() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Error);
    }
}

fn open_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().append(true).create(true).open(path)
}

/// Writes all messages to `target` from now on.
pub fn open(target: Target) -> io::Result<()> {
    let new = match target {
        Target::Stderr => Output::Stderr,
        Target::File(path) => Output::File(open_file(&path)?, path),
        Target::System => Output::System,
    };
    let mut output = LOGGER.output();
    if let Output::Waiting(messages) = std::mem::replace(&mut *output, new) {
        for (level, text) in messages {
            output.write(level, &text);
        }
    }
    Ok(())
}

/// Opens the log file again. Tools that rotate log files rename the old one and ask for this.
pub fn reopen() -> io::Result<()> {
    if let Output::File(file, path) = &mut *LOGGER.output() {
        *file = open_file(path)?;
    }
    Ok(())
}
