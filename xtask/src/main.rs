//! Development tasks. Run with `cargo xtask <task>`.

use std::process::ExitCode;

use tr_interop::root;
use tr_interop::tools::{CASES, recording_path, run};

/// Runs the C++ tools and saves what they do.
fn record() -> std::io::Result<()> {
    let folder = root().join("build/cpp/utils");
    for case in CASES {
        let text = run(case, &|name| folder.join(name));
        std::fs::write(recording_path(case.name), text)?;
    }
    println!("recorded {} scenarios", CASES.len());
    Ok(())
}

/// Saves what the Rust tools do in one scenario, as a deliberate difference.
fn accept(name: &str) -> std::io::Result<()> {
    let case = CASES
        .iter()
        .find(|case| case.name == name)
        .ok_or_else(|| std::io::Error::other(format!("no scenario named '{name}'")))?;
    let folder = root().join("target/debug");
    let text = run(case, &|name| folder.join(name));
    std::fs::write(recording_path(&format!("{name}.rust")), text)
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["record"] => record(),
        ["accept", name] => accept(name),
        _ => {
            eprintln!("Usage: cargo xtask record\n       cargo xtask accept <scenario>");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
