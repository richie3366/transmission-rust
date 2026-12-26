//! Controls a running Transmission from the command line.

mod address;
mod display;
mod filter;
mod netrc;
mod options;
mod remote;

use std::process::ExitCode;

use tr_base::error_text::describe;
use tr_base::version::long_version;
use tr_cli::err;
use tr_getopt::{Parsed, Parser};

use crate::address::Address;
use crate::options::{Id, PROGRAM};
use crate::remote::{NotANumber, Remote};

fn main() -> ExitCode {
    let args = PROGRAM.start();
    let Some(first) = args.first() else {
        PROGRAM.print_usage();
        return ExitCode::FAILURE;
    };
    let (address, options) = if first.starts_with('-') {
        (Address::default(), &args[..])
    } else {
        (Address::parse(first), &args[1..])
    };
    let mut remote = match Remote::new(address, format!("{}/{}", PROGRAM.name, long_version())) {
        Ok(remote) => remote,
        Err(error) => {
            err!("Couldn't start: {}\n", describe(&error));
            return ExitCode::FAILURE;
        }
    };

    for parsed in Parser::new(PROGRAM.options, options) {
        match parsed {
            Parsed::Option(Id::Version, _) => return PROGRAM.show_version(),
            Parsed::Option(Id::Authenv, _) => {
                if !remote.use_environment() {
                    err!("The TR_AUTH environment variable is not set\n");
                    return ExitCode::SUCCESS;
                }
            }
            Parsed::Option(id, value) => {
                if let Err(NotANumber(text)) = remote.on_option(id, value) {
                    err!("Not a number: '{text}'\n");
                    PROGRAM.print_usage();
                    return ExitCode::FAILURE;
                }
            }
            Parsed::Unknown(word) => remote.on_word(word),
            Parsed::MissingArgument => {
                err!("invalid option\n");
                PROGRAM.print_usage();
                remote.fail();
            }
        }
    }
    if remote.finish() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
