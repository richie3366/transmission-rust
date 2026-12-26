//! What Transmission's command-line programs have in common.

mod locale;
mod logger;

use std::io::Write;
use std::process::ExitCode;

use tr_base::version::long_version;
use tr_getopt::{Opt, usage, wants_help};

/// Writes to standard output. Errors are ignored: the reader may have closed the pipe.
pub fn write_out(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

/// Writes to standard error.
pub fn write_err(text: &str) {
    let _ = std::io::stderr().write_all(text.as_bytes());
}

#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => { $crate::write_out(&format!($($arg)*)) };
}

#[macro_export]
macro_rules! err {
    ($($arg:tt)*) => { $crate::write_err(&format!($($arg)*)) };
}

/// A program's name and help text.
pub struct Program<T: 'static> {
    pub name: &'static str,
    /// The start of the help page. `{version}` stands for the version.
    pub usage: &'static str,
    pub options: &'static [Opt<T>],
}

impl<T: Copy> Program<T> {
    /// Prepares the program and returns its arguments.
    ///
    /// Prints the help page and exits if it was asked for.
    #[must_use]
    pub fn start(&self) -> Vec<String> {
        logger::init();
        self.start_without_logger()
    }

    /// Like [`Self::start`], for programs with a logger of their own.
    #[must_use]
    pub fn start_without_logger(&self) -> Vec<String> {
        locale::init();
        let args: Vec<_> =
            std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
        if wants_help(&args) {
            self.print_usage();
            std::process::exit(0);
        }
        args
    }

    pub fn print_usage(&self) {
        write_out(&usage(&self.usage.replace("{version}", &long_version()), self.options));
    }

    pub fn show_version(&self) -> ExitCode {
        err!("{} {}\n", self.name, long_version());
        ExitCode::SUCCESS
    }

    /// Reports a mistake in the arguments, followed by the help page.
    pub fn fail_with_usage(&self, message: &str) -> ExitCode {
        err!("ERROR: {message}\n");
        self.print_usage();
        err!("\n");
        ExitCode::FAILURE
    }
}
