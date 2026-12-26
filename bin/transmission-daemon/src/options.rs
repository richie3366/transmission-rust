//! The command line.

use std::path::PathBuf;

use tr_base::num::{parse_float_prefix, parse_int_prefix};
use tr_base::types::{EncryptionMode, LogLevel};
use tr_cli::{Program, err};
use tr_core::settings::SessionSettings;
use tr_getopt::{Arg, Opt, Parsed, Parser};
use tr_variant::{Map, Variant};

pub const PROGRAM: Program<Id> = Program {
    name: "transmission-daemon",
    usage: "Transmission {version}  https://transmissionbt.com/\n\
            A fast and easy BitTorrent client\n\
            \n\
            transmission-daemon is a headless Transmission session that can be\n\
            controlled via transmission-qt, transmission-remote, or its web interface.\n\
            \n\
            Usage: transmission-daemon [options]",
    options: OPTIONS,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Id {
    Allowed,
    Blocklist,
    NoBlocklist,
    WatchDir,
    NoWatchDir,
    IncompleteDir,
    NoIncompleteDir,
    DumpSettings,
    DefaultTrackers,
    Logfile,
    Foreground,
    ConfigDir,
    Port,
    Auth,
    NoAuth,
    Username,
    Password,
    Version,
    LogLevel,
    LogError,
    LogInfo,
    LogDebug,
    DownloadDir,
    Paused,
    Dht,
    NoDht,
    Lpd,
    NoLpd,
    PreferredTransports,
    Utp,
    NoUtp,
    Peerport,
    Portmap,
    NoPortmap,
    PeerlimitGlobal,
    PeerlimitTorrent,
    EncryptionRequired,
    EncryptionPreferred,
    EncryptionTolerated,
    BindAddressIpv4,
    BindAddressIpv6,
    RpcBindAddress,
    GlobalSeedratio,
    NoGlobalSeedratio,
    SequentialDownload,
    NoSequentialDownload,
    PidFile,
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
    opt(
        Id::Allowed,
        "allowed",
        "a",
        "Allowed IP addresses. (Default: '127.0.0.1,::1')",
        Arg::Required("<list>"),
    ),
    opt(Id::Blocklist, "blocklist", "b", "Enable peer blocklists", Arg::None),
    opt(Id::NoBlocklist, "no-blocklist", "B", "Disable peer blocklists", Arg::None),
    opt(
        Id::WatchDir,
        "watch-dir",
        "c",
        "Where to watch for new torrent files",
        Arg::Required("<directory>"),
    ),
    opt(Id::NoWatchDir, "no-watch-dir", "C", "Disable the watch-dir", Arg::None),
    opt(
        Id::IncompleteDir,
        "incomplete-dir",
        "",
        "Where to store new torrents until they're complete",
        Arg::Required("<directory>"),
    ),
    opt(
        Id::NoIncompleteDir,
        "no-incomplete-dir",
        "",
        "Don't store incomplete torrents in a different location",
        Arg::None,
    ),
    opt(Id::DumpSettings, "dump-settings", "d", "Dump the settings and exit", Arg::None),
    opt(
        Id::DefaultTrackers,
        "default-trackers",
        "",
        "Trackers for public torrents to use automatically",
        Arg::Required("<list>"),
    ),
    opt(
        Id::Logfile,
        "logfile",
        "e",
        "Dump the log messages to this filename",
        Arg::Required("<filename>"),
    ),
    opt(
        Id::Foreground,
        "foreground",
        "f",
        "Run in the foreground instead of daemonizing",
        Arg::None,
    ),
    opt(
        Id::ConfigDir,
        "config-dir",
        "g",
        "Where to look for configuration files",
        Arg::Required("<path>"),
    ),
    opt(Id::Port, "port", "p", "RPC port (Default: 9091)", Arg::Required("<port>")),
    opt(Id::Auth, "auth", "t", "Require authentication", Arg::None),
    opt(Id::NoAuth, "no-auth", "T", "Don't require authentication", Arg::None),
    opt(
        Id::Username,
        "username",
        "u",
        "Set username for authentication",
        Arg::Required("<username>"),
    ),
    opt(
        Id::Password,
        "password",
        "v",
        "Set password for authentication",
        Arg::Required("<password>"),
    ),
    opt(Id::Version, "version", "V", "Show version number and exit", Arg::None),
    opt(
        Id::LogLevel,
        "log-level",
        "",
        "Must be 'critical', 'error', 'warn', 'info', 'debug', or 'trace'.",
        Arg::Required("<level>"),
    ),
    opt(Id::LogError, "log-error", "", "Deprecated. Use --log-level=error", Arg::None),
    opt(Id::LogInfo, "log-info", "", "Deprecated. Use --log-level=info", Arg::None),
    opt(Id::LogDebug, "log-debug", "", "Deprecated. Use --log-level=debug", Arg::None),
    opt(
        Id::DownloadDir,
        "download-dir",
        "w",
        "Where to save downloaded data",
        Arg::Required("<path>"),
    ),
    opt(Id::Paused, "paused", "", "Pause all torrents on startup", Arg::None),
    opt(Id::Dht, "dht", "o", "Enable distributed hash tables (DHT)", Arg::None),
    opt(Id::NoDht, "no-dht", "O", "Disable distributed hash tables (DHT)", Arg::None),
    opt(Id::Lpd, "lpd", "y", "Enable local peer discovery (LPD)", Arg::None),
    opt(Id::NoLpd, "no-lpd", "Y", "Disable local peer discovery (LPD)", Arg::None),
    opt(
        Id::PreferredTransports,
        "preferred-transports",
        "",
        "Comma-separated list specifying preference of transport protocols",
        Arg::Required("<protocol(s)>"),
    ),
    opt(Id::Utp, "utp", "", "*DEPRECATED* Enable µTP for peer connections", Arg::None),
    opt(Id::NoUtp, "no-utp", "", "*DEPRECATED* Disable µTP for peer connections", Arg::None),
    opt(
        Id::Peerport,
        "peerport",
        "P",
        "Port for incoming peers (Default: 51413)",
        Arg::Required("<port>"),
    ),
    opt(Id::Portmap, "portmap", "m", "Enable portmapping via NAT-PMP or UPnP", Arg::None),
    opt(Id::NoPortmap, "no-portmap", "M", "Disable portmapping", Arg::None),
    opt(
        Id::PeerlimitGlobal,
        "peerlimit-global",
        "L",
        "Maximum overall number of peers (Default: 200)",
        Arg::Required("<limit>"),
    ),
    opt(
        Id::PeerlimitTorrent,
        "peerlimit-torrent",
        "l",
        "Maximum number of peers per torrent (Default: 50)",
        Arg::Required("<limit>"),
    ),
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
        Id::BindAddressIpv4,
        "bind-address-ipv4",
        "i",
        "Where to listen for peer connections",
        Arg::Required("<ipv4 addr>"),
    ),
    opt(
        Id::BindAddressIpv6,
        "bind-address-ipv6",
        "I",
        "Where to listen for peer connections",
        Arg::Required("<ipv6 addr>"),
    ),
    opt(
        Id::RpcBindAddress,
        "rpc-bind-address",
        "r",
        "Where to listen for RPC connections",
        Arg::Required("<ip addr>"),
    ),
    opt(
        Id::GlobalSeedratio,
        "global-seedratio",
        "gsr",
        "All torrents, unless overridden by a per-torrent setting, should seed until a specific ratio",
        Arg::Required("ratio"),
    ),
    opt(
        Id::NoGlobalSeedratio,
        "no-global-seedratio",
        "GSR",
        "All torrents, unless overridden by a per-torrent setting, should seed regardless of ratio",
        Arg::None,
    ),
    opt(
        Id::SequentialDownload,
        "sequential-download",
        "seq",
        "Enable sequential download by default",
        Arg::None,
    ),
    opt(
        Id::NoSequentialDownload,
        "no-sequential-download",
        "SEQ",
        "Disable sequential download by default",
        Arg::None,
    ),
    opt(Id::PidFile, "pid-file", "x", "Enable PID file", Arg::Required("<pid-file>")),
];

/// What the arguments ask for, apart from settings.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Choices {
    pub is_foreground: bool,
    pub dumps_settings: bool,
    pub log_file: Option<PathBuf>,
}

/// Why the program ends without starting a session.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    ShowVersion,
    ShowUsage,
    Unexpected(String),
}

/// Finds the configuration folder, which is needed before the other options can be applied.
#[must_use]
pub fn config_dir(args: &[String]) -> Option<PathBuf> {
    Parser::new(OPTIONS, args).find_map(|parsed| match parsed {
        Parsed::Option(Id::ConfigDir, folder) => folder.map(PathBuf::from),
        _ => None,
    })
}

const UTP: &str = "utp";
const TRANSPORTS: &str = "preferred_transports";

/// Handles the deprecated options `--utp` and `--no-utp`.
///
/// The list of transports overrules the older setting `utp_enabled`, so that is only changed if
/// there is no list.
fn set_utp(settings: &mut Map, is_enabled: bool) {
    // One transport can also be given as text. It is kept if it says the same as the option.
    if settings.str(TRANSPORTS).is_some_and(|name| (name == UTP) != is_enabled) {
        settings.remove(TRANSPORTS);
    }
    let Some(list) = settings.get_mut(TRANSPORTS).and_then(Variant::as_list_mut) else {
        settings.insert("utp_enabled", is_enabled);
        return;
    };
    if !is_enabled {
        list.retain(|name| name.as_str() != Some(UTP));
    } else if list.iter().all(|name| name.as_str() != Some(UTP)) {
        list.insert(0, UTP.into());
    }
}

fn parse_log_level(name: &str) -> Option<LogLevel> {
    const KEY: &str = "message_level";
    let value = Variant::from(name);
    if !SessionSettings::accepts(KEY, &value) {
        return None;
    }
    let mut settings = SessionSettings::default();
    settings.load(&[(KEY, value)].into_iter().collect());
    Some(settings.log_level)
}

/// Applies the arguments to `settings`. Values that are not valid are ignored.
pub fn parse(args: &[String], settings: &mut Map) -> Result<Choices, Stop> {
    let mut choices = Choices::default();
    for parsed in Parser::new(OPTIONS, args) {
        let (id, text) = match parsed {
            Parsed::Option(id, text) => (id, text.unwrap_or_default()),
            Parsed::Unknown(word) => return Err(Stop::Unexpected(word.to_owned())),
            Parsed::MissingArgument => return Err(Stop::ShowUsage),
        };
        let mut set = |key: &'static str, value: Variant| settings.insert(key, value);
        match id {
            Id::Allowed => {
                set("rpc_whitelist", text.into());
                set("rpc_whitelist_enabled", true.into());
            }
            Id::Blocklist => set("blocklist_enabled", true.into()),
            Id::NoBlocklist => set("blocklist_enabled", false.into()),
            Id::WatchDir => {
                set("watch_dir", text.into());
                set("watch_dir_enabled", true.into());
            }
            Id::NoWatchDir => set("watch_dir_enabled", false.into()),
            Id::IncompleteDir => {
                set("incomplete_dir", text.into());
                set("incomplete_dir_enabled", true.into());
            }
            Id::NoIncompleteDir => set("incomplete_dir_enabled", false.into()),
            Id::DefaultTrackers => set("default_trackers", text.into()),
            Id::SequentialDownload => set("sequential_download", true.into()),
            Id::NoSequentialDownload => set("sequential_download", false.into()),
            Id::DumpSettings => choices.dumps_settings = true,
            Id::Logfile => choices.log_file = Some(text.into()),
            Id::Foreground => choices.is_foreground = true,
            // See `config_dir`.
            Id::ConfigDir => {}
            Id::Version => return Err(Stop::ShowVersion),
            Id::Dht => set("dht_enabled", true.into()),
            Id::NoDht => set("dht_enabled", false.into()),
            Id::Port => {
                if let Some((port, _)) = parse_int_prefix::<u16>(text) {
                    set("rpc_port", port.into());
                }
            }
            Id::Auth => set("rpc_authentication_required", true.into()),
            Id::NoAuth => set("rpc_authentication_required", false.into()),
            Id::Username => set("rpc_username", text.into()),
            Id::Password => set("rpc_password", text.into()),
            Id::DownloadDir => set("download_dir", text.into()),
            Id::Peerport => {
                if let Some((port, _)) = parse_int_prefix::<u16>(text) {
                    set("peer_port", port.into());
                }
            }
            Id::Portmap => set("port_forwarding_enabled", true.into()),
            Id::NoPortmap => set("port_forwarding_enabled", false.into()),
            Id::PeerlimitGlobal => {
                if let Some((limit, _)) = parse_int_prefix::<u32>(text) {
                    set("peer_limit_global", limit.into());
                }
            }
            Id::PeerlimitTorrent => {
                if let Some((limit, _)) = parse_int_prefix::<u32>(text) {
                    set("peer_limit_per_torrent", limit.into());
                }
            }
            Id::Paused => set("start_paused", true.into()),
            Id::EncryptionRequired => {
                set("encryption", (EncryptionMode::EncryptionRequired as i64).into());
            }
            Id::EncryptionPreferred => {
                set("encryption", (EncryptionMode::EncryptionPreferred as i64).into());
            }
            Id::EncryptionTolerated => {
                set("encryption", (EncryptionMode::ClearPreferred as i64).into());
            }
            Id::BindAddressIpv4 => set("bind_address_ipv4", text.into()),
            Id::BindAddressIpv6 => set("bind_address_ipv6", text.into()),
            Id::RpcBindAddress => set("rpc_bind_address", text.into()),
            Id::GlobalSeedratio => {
                if let Some((ratio, _)) = parse_float_prefix(text) {
                    set("seed_ratio_limit", ratio.into());
                }
                set("seed_ratio_limited", true.into());
            }
            Id::NoGlobalSeedratio => set("seed_ratio_limited", false.into()),
            Id::PidFile => set("pidfile", text.into()),
            Id::Lpd => set("lpd_enabled", true.into()),
            Id::NoLpd => set("lpd_enabled", false.into()),
            Id::LogLevel => match parse_log_level(text) {
                Some(level) => set("message_level", (level as i64).into()),
                None => err!("Couldn't parse log level '{text}'\n"),
            },
            Id::LogError => {
                err!("WARN: --log-error is deprecated. Use --log-level=error\n");
                set("message_level", (LogLevel::Error as i64).into());
            }
            Id::LogInfo => {
                err!("WARN: --log-info is deprecated. Use --log-level=info\n");
                set("message_level", (LogLevel::Info as i64).into());
            }
            Id::LogDebug => {
                err!("WARN: --log-debug is deprecated. Use --log-level=debug\n");
                set("message_level", (LogLevel::Debug as i64).into());
            }
            Id::PreferredTransports => {
                set(
                    TRANSPORTS,
                    Variant::List(text.split_terminator(',').map(Variant::from).collect()),
                );
            }
            Id::Utp => set_utp(settings, true),
            Id::NoUtp => set_utp(settings, false),
        }
    }
    Ok(choices)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> (Result<Choices, Stop>, Map) {
        let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
        let mut settings = Map::new();
        let result = parse(&args, &mut settings);
        (result, settings)
    }

    fn transports(settings: &Map) -> Vec<&str> {
        settings.list(TRANSPORTS).into_iter().flatten().filter_map(Variant::as_str).collect()
    }

    #[test]
    fn arguments_become_settings() {
        let (choices, settings) = parsed(&["-f", "-p", "99", "-a", "1.*", "-gsr", "1.5", "-er"]);
        assert_eq!(choices, Ok(Choices { is_foreground: true, ..Choices::default() }));
        assert_eq!(settings.value("rpc_port"), Some(99_i64));
        assert_eq!(settings.str("rpc_whitelist"), Some("1.*"));
        assert_eq!(settings.value("rpc_whitelist_enabled"), Some(true));
        assert_eq!(settings.value("seed_ratio_limit"), Some(1.5));
        assert_eq!(settings.value("seed_ratio_limited"), Some(true));
        assert_eq!(settings.value("encryption"), Some(2_i64));
    }

    #[test]
    fn invalid_numbers_are_ignored() {
        let (choices, settings) = parsed(&["-p", "70000", "-P", "x", "-L", "-5", "--log-level=x"]);
        assert_eq!(choices, Ok(Choices::default()));
        assert!(settings.is_empty(), "{settings:?}");
    }

    #[test]
    fn some_arguments_end_the_program() {
        assert_eq!(parsed(&["-V"]).0, Err(Stop::ShowVersion));
        assert_eq!(parsed(&["-p"]).0, Err(Stop::ShowUsage));
        assert_eq!(parsed(&["-f", "x"]).0, Err(Stop::Unexpected("x".to_owned())));
    }

    #[test]
    fn utp_changes_the_list_of_transports_if_there_is_one() {
        let (_, settings) = parsed(&["--no-utp"]);
        assert_eq!(settings.value("utp_enabled"), Some(false));
        assert!(!settings.contains(TRANSPORTS));

        let (_, settings) = parsed(&["--preferred-transports=tcp", "--utp"]);
        assert_eq!(transports(&settings), ["utp", "tcp"]);
        let (_, settings) = parsed(&["--preferred-transports=utp,tcp", "--no-utp"]);
        assert_eq!(transports(&settings), ["tcp"]);
        assert!(!settings.contains("utp_enabled"));

        for (name, is_enabled) in [("tcp", true), ("utp", false)] {
            let mut settings: Map = [(TRANSPORTS, Variant::from(name))].into_iter().collect();
            set_utp(&mut settings, is_enabled);
            assert!(!settings.contains(TRANSPORTS));
            assert_eq!(settings.value("utp_enabled"), Some(is_enabled));
        }
    }

    #[test]
    fn the_configuration_folder_is_found_anywhere() {
        let args = ["-f", "-p", "9", "--config-dir=/x", "nonsense"].map(str::to_owned);
        assert_eq!(config_dir(&args), Some("/x".into()));
        assert_eq!(config_dir(&args[..3]), None);
    }
}
