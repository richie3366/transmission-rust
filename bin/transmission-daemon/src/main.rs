//! Transmission without a user interface. It is controlled over HTTP.

mod daemon;
mod logger;
mod notify;
mod options;
#[cfg_attr(unix, path = "unix.rs")]
#[cfg_attr(windows, path = "windows.rs")]
mod platform;
mod watch;

use std::process::ExitCode;

use tr_base::error_text::describe;
use tr_cli::{err, out};
use tr_fs::platform::Platform;

use crate::daemon::Config;
use crate::logger::Target;
use crate::options::{PROGRAM, Stop};

fn main() -> ExitCode {
    // No other thread may run before the program has moved to the background.
    let args = PROGRAM.start_without_logger();
    logger::init();
    let config_dir =
        options::config_dir(&args).unwrap_or_else(|| Platform::default().config_dir(PROGRAM.name));
    let mut settings = daemon::load_settings(&config_dir);
    let choices = match options::parse(&args, &mut settings) {
        Ok(choices) => choices,
        Err(Stop::ShowVersion) => return PROGRAM.show_version(),
        Err(Stop::ShowUsage) => {
            PROGRAM.print_usage();
            return ExitCode::SUCCESS;
        }
        Err(Stop::Unexpected(word)) => {
            err!("Unexpected argument: {word} \n");
            PROGRAM.print_usage();
            return ExitCode::FAILURE;
        }
    };

    let is_foreground = choices.is_foreground;
    let default = if is_foreground { Target::Stderr } else { Target::System };
    let file = choices.log_file.map(|path| (path.display().to_string(), Target::File(path)));
    let has_file = file.is_some_and(|(path, target)| {
        logger::open(target)
            .inspect_err(|error| err!("Couldn't open '{path}': {}\n", describe(error)))
            .is_ok()
    });
    if !has_file {
        // This only fails for files.
        let _ = logger::open(default);
    }

    if choices.dumps_settings {
        out!("{}\n", daemon::dump(settings));
        return ExitCode::SUCCESS;
    }
    match platform::spawn(Config { config_dir, settings, is_foreground }) {
        Ok(code) => code,
        Err(error) => {
            err!("Couldn't daemonize: {error}\n");
            ExitCode::FAILURE
        }
    }
}
