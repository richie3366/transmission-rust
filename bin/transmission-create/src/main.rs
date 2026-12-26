//! Creates torrent files.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use tr_base::error_text::describe;
use tr_base::locale::format_float;
use tr_base::num::parse_int_prefix;
use tr_base::values::{Memory, Storage};
use tr_cli::{Program, err, out};
use tr_getopt::{Arg, Opt, Parsed, Parser};
use tr_metainfo::AnnounceList;
use tr_metainfo::builder::{Builder, Progress};
use tr_metainfo::files::{NameRules, sanitize_path};

const PROGRAM: Program<char> = Program {
    name: "transmission-create",
    usage: "Usage: transmission-create [options] <file|directory>",
    options: &[
        Opt {
            id: 'p',
            long: "private",
            short: "p",
            description: "Allow this torrent to only be used with the specified tracker(s)",
            arg: Arg::None,
        },
        Opt {
            id: 'r',
            long: "source",
            short: "r",
            description: "Set the source for private trackers",
            arg: Arg::Required("<source>"),
        },
        Opt {
            id: 'o',
            long: "outfile",
            short: "o",
            description: "Save the generated .torrent to this filename",
            arg: Arg::Required("<file>"),
        },
        Opt {
            id: 's',
            long: "piecesize",
            short: "s",
            description: "Set the piece size in KiB, overriding the preferred default",
            arg: Arg::Required("<KiB>"),
        },
        Opt {
            id: 'c',
            long: "comment",
            short: "c",
            description: "Add a comment",
            arg: Arg::Required("<comment>"),
        },
        Opt {
            id: 't',
            long: "tracker",
            short: "t",
            description: "Add a tracker's announce URL",
            arg: Arg::Required("<url>"),
        },
        Opt {
            id: 'w',
            long: "webseed",
            short: "w",
            description: "Add a webseed URL",
            arg: Arg::Required("<url>"),
        },
        Opt {
            id: 'x',
            long: "anonymize",
            short: "",
            description: "Omit \"Creation date\" and \"Created by\" info",
            arg: Arg::None,
        },
        Opt {
            id: 'V',
            long: "version",
            short: "V",
            description: "Show version number and exit",
            arg: Arg::None,
        },
    ],
};

#[derive(Default)]
struct Options {
    trackers: AnnounceList,
    webseeds: Vec<String>,
    outfile: Option<PathBuf>,
    comment: String,
    infile: Option<PathBuf>,
    source: String,
    /// Zero means the default.
    piece_size: u64,
    anonymize: bool,
    is_private: bool,
    show_version: bool,
}

/// Reads a size in KiB, or in MiB if it ends with `M`. Zero if it is not a number.
fn parse_piece_size(text: &str) -> u64 {
    let (size, rest) = parse_int_prefix::<u32>(text).unwrap_or((0, ""));
    let unit = if rest.starts_with('M') { 1024 * 1024 } else { 1024 };
    u64::from(size) * unit
}

/// `None` if an argument is missing.
fn parse_options(args: &[String]) -> Option<Options> {
    let mut options = Options::default();
    for parsed in Parser::new(PROGRAM.options, args) {
        match parsed {
            Parsed::Unknown(path) => options.infile = Some(path.into()),
            Parsed::MissingArgument => return None,
            Parsed::Option(id, value) => {
                let value = value.unwrap_or_default();
                match id {
                    'V' => options.show_version = true,
                    'p' => options.is_private = true,
                    'o' => options.outfile = Some(value.into()),
                    'c' => options.comment = value.into(),
                    't' => _ = options.trackers.add(value),
                    'w' => options.webseeds.push(value.into()),
                    's' => options.piece_size = parse_piece_size(value),
                    'r' => options.source = value.into(),
                    'x' => options.anonymize = true,
                    _ => {}
                }
            }
        }
    }
    Some(options)
}

/// `<current folder>/<name>.torrent`
fn default_outfile(infile: &Path) -> std::io::Result<PathBuf> {
    let infile = match infile.file_name() {
        Some(_) => infile.to_owned(),
        None => infile.canonicalize()?,
    };
    let mut name = infile.file_name().unwrap_or_default().to_owned();
    name.push(".torrent");
    Ok(std::env::current_dir()?.join(name))
}

fn main() -> ExitCode {
    let args = PROGRAM.start();
    let Some(options) = parse_options(&args) else { return ExitCode::FAILURE };
    if options.show_version {
        return PROGRAM.show_version();
    }
    let Some(infile) = &options.infile else {
        return PROGRAM.fail_with_usage("No input file or directory specified.");
    };
    let outfile = match options.outfile.clone().map_or_else(|| default_outfile(infile), Ok) {
        Ok(outfile) => outfile,
        Err(error) => {
            err!("Couldn't use '{}': {}\n", infile.display(), describe(&error));
            return ExitCode::FAILURE;
        }
    };

    if options.trackers.is_empty() {
        if options.is_private {
            err!("ERROR: no trackers specified for a private torrent\n");
            return ExitCode::FAILURE;
        }
        out!("WARNING: no trackers specified\n");
    }
    out!("Creating torrent \"{}\"\n", outfile.display());

    let mut builder = Builder::new(infile);
    if builder.files().is_empty() {
        err!("ERROR: Cannot find specified input file or directory.\n");
        return ExitCode::FAILURE;
    }
    for (path, _) in builder.files().iter() {
        let portable = sanitize_path(path, NameRules::AllSystems);
        if portable != path {
            err!(
                "WARNING\nfilename \"{path}\" may not be portable on all systems.\n\
                 consider \"{portable}\" instead.\n"
            );
        }
    }
    if options.piece_size != 0
        && !u32::try_from(options.piece_size).is_ok_and(|size| builder.set_piece_size(size))
    {
        err!("ERROR: piece size must be at least 16 KiB and must be a power of two.\n");
        return ExitCode::FAILURE;
    }

    print_summary(&builder);
    builder.comment = options.comment;
    builder.source = options.source;
    builder.is_private = options.is_private;
    builder.anonymize = options.anonymize;
    builder.webseeds = options.webseeds;
    builder.trackers = options.trackers;

    let result = hash_with_progress(&mut builder);
    out!(" ");
    if let Err(error) = result {
        out!("ERROR: {}\n", describe(&error));
        return ExitCode::FAILURE;
    }
    if let Err(error) = tr_fs::file::save(&outfile, &builder.to_bytes()) {
        err!("Couldn't save '{}': {}\n", outfile.display(), describe(&error));
        return ExitCode::FAILURE;
    }
    out!("done!\n");
    ExitCode::SUCCESS
}

fn print_summary(builder: &Builder) {
    let count = |n: usize| format_float(n as f64, 0);
    let files = builder.files().len();
    let total_size = Storage::from_base(builder.files().total_size());
    out!("{} {}, {total_size}\n", count(files), if files == 1 { "file" } else { "files" });

    let pieces = builder.block_info().piece_count() as usize;
    let piece_size = Memory::from_base(builder.block_info().standard_piece_size().into());
    if pieces == 1 {
        out!("1 piece, {piece_size}\n");
    } else {
        out!("{} pieces, {piece_size} each\n", count(pieces));
    }
}

/// Shows the current piece every half second.
fn hash_with_progress(builder: &mut Builder) -> std::io::Result<()> {
    let progress = Progress::default();
    let total = builder.block_info().piece_count();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let _ = sender.send(builder.hash_pieces(&progress));
        });
        let mut last = None;
        loop {
            match receiver.recv_timeout(Duration::from_millis(500)) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(std::io::ErrorKind::Other.into());
                }
                Err(RecvTimeoutError::Timeout) => {
                    let current = Some(progress.piece());
                    if last != current {
                        last = current;
                        out!("\rPiece {}/{total} ...", progress.piece());
                    }
                }
            }
        }
    })
}
