//! The command line.

use std::path::PathBuf;

use tr_base::num::parse_int_prefix;
use tr_base::types::EncryptionMode;
use tr_cli::Program;
use tr_getopt::{Arg, Opt, Parsed, Parser};
use tr_variant::{Map, Variant};

pub const PROGRAM: Program<Id> = Program {
    name: "transmission-cli",
    usage: "A fast and easy BitTorrent client\n\
            \n\
            Usage: transmission-cli [options] <file|url|magnet>",
    options: OPTIONS,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Id {
    Blocklist,
    NoBlocklist,
    Downlimit,
    NoDownlimit,
    EncryptionRequired,
    EncryptionPreferred,
    EncryptionTolerated,
    Finish,
    ConfigDir,
    Portmap,
    NoPortmap,
    Port,
    Tos,
    Uplimit,
    NoUplimit,
    Verify,
    Version,
    DownloadDir,
    SequentialDownload,
}

const fn opt(
    id: Id,
    long: &'static str,
    short: &'static str,
    description: &'static str,
    arg: Arg,
) -> Opt<Id> {
    Opt { id, long, short, description, arg }
}

const OPTIONS: &[Opt<Id>] = &[
    opt(Id::Blocklist, "blocklist", "b", "Enable peer blocklists", Arg::None),
    opt(Id::NoBlocklist, "no-blocklist", "B", "Disable peer blocklists", Arg::None),
    opt(
        Id::Downlimit,
        "downlimit",
        "d",
        "Set max download speed in kB/s",
        Arg::Required("<speed>"),
    ),
    opt(Id::NoDownlimit, "no-downlimit", "D", "Don't limit the download speed", Arg::None),
    opt(
        Id::EncryptionRequired,
        "encryption-required",
        "er",
        "Encrypt all peer connections",
        Arg::None,
    ),
    opt(
        Id::EncryptionPreferred,
        "encryption-preferred",
        "ep",
        "Prefer encrypted peer connections",
        Arg::None,
    ),
    opt(
        Id::EncryptionTolerated,
        "encryption-tolerated",
        "et",
        "Prefer unencrypted peer connections",
        Arg::None,
    ),
    opt(
        Id::Finish,
        "finish",
        "f",
        "Run a script when the torrent finishes",
        Arg::Required("<script>"),
    ),
    opt(
        Id::ConfigDir,
        "config-dir",
        "g",
        "Where to find configuration files",
        Arg::Required("<path>"),
    ),
    opt(Id::Portmap, "portmap", "m", "Enable portmapping via NAT-PMP or UPnP", Arg::None),
    opt(Id::NoPortmap, "no-portmap", "M", "Disable portmapping", Arg::None),
    opt(Id::Port, "port", "p", "Port for incoming peers (Default: 51413)", Arg::Required("<port>")),
    opt(
        Id::Tos,
        "tos",
        "t",
        "Peer socket DSCP / ToS. Number or DSCP string, e.g. 'af11' or 'cs0' (Default: 'le')",
        Arg::Required("<dscp-or-tos>"),
    ),
    opt(Id::Uplimit, "uplimit", "u", "Set max upload speed in kB/s", Arg::Required("<speed>")),
    opt(Id::NoUplimit, "no-uplimit", "U", "Don't limit the upload speed", Arg::None),
    opt(Id::Verify, "verify", "v", "Verify the specified torrent", Arg::None),
    opt(Id::Version, "version", "V", "Show version number and exit", Arg::None),
    opt(
        Id::DownloadDir,
        "download-dir",
        "w",
        "Where to save downloaded data",
        Arg::Required("<path>"),
    ),
    opt(
        Id::SequentialDownload,
        "sequential-download",
        "seq",
        "Download pieces sequentially",
        Arg::None,
    ),
];

/// What the arguments ask for, apart from settings.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Choices {
    pub shows_version: bool,
    pub verifies: bool,
    /// A file, an address or a magnet link.
    pub torrent: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    MissingArgument,
    NotANumber(String),
}

/// Finds the configuration folder, which is needed before the other options can be applied.
#[must_use]
pub fn config_dir(args: &[String]) -> Option<PathBuf> {
    Parser::new(OPTIONS, args).find_map(|parsed| match parsed {
        Parsed::Option(Id::ConfigDir, folder) => folder.map(PathBuf::from),
        _ => None,
    })
}

fn number(text: &str) -> Result<Variant, Problem> {
    let number = parse_int_prefix::<u32>(text).filter(|(_, rest)| rest.is_empty());
    number.map(|(number, _)| number.into()).ok_or_else(|| Problem::NotANumber(text.to_owned()))
}

/// Applies the arguments to `settings`.
pub fn parse(args: &[String], settings: &mut Map) -> Result<Choices, Problem> {
    let mut choices = Choices::default();
    for parsed in Parser::new(OPTIONS, args) {
        let (id, text) = match parsed {
            Parsed::Option(id, text) => (id, text.unwrap_or_default()),
            Parsed::Unknown(word) => {
                choices.torrent.get_or_insert_with(|| word.to_owned());
                continue;
            }
            Parsed::MissingArgument => return Err(Problem::MissingArgument),
        };
        let mut set = |key: &'static str, value: Variant| settings.insert(key, value);
        match id {
            Id::Blocklist => set("blocklist_enabled", true.into()),
            Id::NoBlocklist => set("blocklist_enabled", false.into()),
            Id::Downlimit => {
                set("speed_limit_down", number(text)?);
                set("speed_limit_down_enabled", true.into());
            }
            Id::NoDownlimit => set("speed_limit_down_enabled", false.into()),
            Id::Uplimit => {
                set("speed_limit_up", number(text)?);
                set("speed_limit_up_enabled", true.into());
            }
            Id::NoUplimit => set("speed_limit_up_enabled", false.into()),
            Id::EncryptionRequired => {
                set("encryption", (EncryptionMode::EncryptionRequired as i64).into());
            }
            Id::EncryptionPreferred => {
                set("encryption", (EncryptionMode::EncryptionPreferred as i64).into());
            }
            Id::EncryptionTolerated => {
                set("encryption", (EncryptionMode::ClearPreferred as i64).into());
            }
            Id::Finish => {
                set("script_torrent_done_filename", text.into());
                set("script_torrent_done_enabled", true.into());
            }
            // See `config_dir`.
            Id::ConfigDir => {}
            Id::Portmap => set("port_forwarding_enabled", true.into()),
            Id::NoPortmap => set("port_forwarding_enabled", false.into()),
            Id::Port => set("peer_port", number(text)?),
            Id::Tos => set("peer_socket_diffserv", text.into()),
            Id::Verify => choices.verifies = true,
            Id::Version => choices.shows_version = true,
            Id::DownloadDir => set("download_dir", text.into()),
            Id::SequentialDownload => set("sequential_download", true.into()),
        }
    }
    Ok(choices)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> (Result<Choices, Problem>, Map) {
        let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
        let mut settings = Map::new();
        let result = parse(&args, &mut settings);
        (result, settings)
    }

    #[test]
    fn arguments_become_settings() {
        let (choices, settings) = parsed(&["-d", "9", "-U", "-p99", "-v", "a.torrent", "b"]);
        let torrent = Some("a.torrent".to_owned());
        assert_eq!(choices, Ok(Choices { verifies: true, torrent, ..Choices::default() }));
        assert_eq!(settings.value("speed_limit_down"), Some(9_i64));
        assert_eq!(settings.value("speed_limit_down_enabled"), Some(true));
        assert_eq!(settings.value("speed_limit_up_enabled"), Some(false));
        assert_eq!(settings.value("peer_port"), Some(99_i64));
    }

    #[test]
    fn mistakes_are_found() {
        assert_eq!(parsed(&["-d", "x"]).0, Err(Problem::NotANumber("x".to_owned())));
        assert_eq!(parsed(&["-p"]).0, Err(Problem::MissingArgument));
    }
}
