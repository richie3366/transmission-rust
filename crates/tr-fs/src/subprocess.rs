//! Starts scripts without waiting for them.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Command;

/// Runs `command` in the background. Fails if it cannot be started.
///
/// `env` is added to our own environment. `folder` is its working folder.
pub fn spawn(
    command: &[impl AsRef<OsStr>],
    env: &[(&str, String)],
    folder: Option<&Path>,
) -> io::Result<()> {
    let (program, args) = command.split_first().ok_or(io::ErrorKind::InvalidInput)?;
    let mut command = Command::new(program);
    command.args(args).envs(env.iter().map(|(key, value)| (key, value)));
    if let Some(folder) = folder {
        command.current_dir(folder);
    }
    let mut child = command.spawn()?;
    // Unix keeps a finished process until someone asks for its result.
    std::thread::spawn(move || child.wait());
    Ok(())
}
