//! Turns options into requests.
//!
//! Options are handled one after the other. Those that change settings are collected, and sent
//! together when something else comes. What they change depends on the options before them: a new
//! torrent, the chosen torrents, or the whole session.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tr_base::num::{parse_float_prefix, parse_int, parse_int_prefix, parse_number_range};
use tr_cli::{err, out};
use tr_crypto::encoding::to_base64;
use tr_rpc::client::{Client, Credentials, Error, Options};
use tr_variant::{Map, Variant};

use crate::address::{Address, parse_whole};
use crate::filter::Filter;
use crate::options::Id;
use crate::{display, netrc};

const TIMEOUT: Duration = Duration::from_secs(60);
/// The server has to fetch the list first.
const BLOCKLIST_TIMEOUT: Duration = Duration::from_secs(300);
/// The newest version of the interface that we know.
const KNOWN_MAJOR_VERSION: u32 = 6;

const FILE_FIELDS: &[&str] = &["files", "name", "priorities", "wanted"];
const LIST_FIELDS: &[&str] = &[
    "added_date",
    "error",
    "error_string",
    "eta",
    "id",
    "is_finished",
    "left_until_done",
    "name",
    "peers_getting_from_us",
    "peers_sending_to_us",
    "rate_download",
    "rate_upload",
    "size_when_done",
    "status",
    "upload_ratio",
];
const DETAIL_FIELDS: &[&str] = &[
    "activity_date",
    "added_date",
    "bandwidth_priority",
    "comment",
    "corrupt_ever",
    "creator",
    "date_created",
    "desired_available",
    "done_date",
    "download_dir",
    "downloaded_ever",
    "download_limit",
    "download_limited",
    "error",
    "error_string",
    "eta",
    "group",
    "hash_string",
    "have_unchecked",
    "have_valid",
    "honors_session_limits",
    "id",
    "is_finished",
    "is_private",
    "labels",
    "left_until_done",
    "magnet_link",
    "name",
    "peers_connected",
    "peers_getting_from_us",
    "peers_sending_to_us",
    "peer_limit",
    "percent_done",
    "piece_count",
    "piece_size",
    "rate_download",
    "rate_upload",
    "recheck_progress",
    "seconds_downloading",
    "seconds_seeding",
    "seed_idle_mode",
    "seed_idle_limit",
    "seed_ratio_mode",
    "seed_ratio_limit",
    "sequential_download",
    "sequential_download_from_piece",
    "size_when_done",
    "source",
    "start_date",
    "status",
    "total_size",
    "uploaded_ever",
    "upload_limit",
    "upload_limited",
    "upload_ratio",
    "webseeds",
    "webseeds_sending_to_us",
];

/// An option needs a number, but got this.
#[derive(Debug, PartialEq, Eq)]
pub struct NotANumber(pub String);

/// What a request is for. This decides how its answer is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Servers do not answer such requests, unless they only know the old dialect.
    Notification,
    Change,
    Session,
    Stats,
    Details,
    Files,
    Filter,
    Groups,
    List,
    Peers,
    Pieces,
    PortTest,
    AddTorrent,
    Trackers,
    Blocklist,
}

/// Torrents that will be added with the same options.
#[derive(Default)]
struct NewTorrents {
    /// Each has its contents, or where the server can find it.
    sources: Vec<(&'static str, Variant)>,
    params: Map,
}

pub struct Remote {
    runtime: tokio::runtime::Runtime,
    address: Address,
    user_agent: String,
    credentials: Option<Credentials>,
    netrc: Option<PathBuf>,
    unix_socket: Option<PathBuf>,
    uses_tls: bool,
    checks_certificate: bool,
    prints_json: bool,
    client: Option<Client>,
    has_warned: bool,

    /// The chosen torrents, as the user has typed them. Empty if there are none.
    torrents: String,
    session_changes: Option<Map>,
    torrent_changes: Option<Map>,
    new_torrents: Option<NewTorrents>,
    /// Decides which torrents of the next answer are chosen.
    filter: Option<Filter>,
    /// The file that the next `--rename` is about.
    path: String,
    is_ok: bool,
}

fn number(text: &str) -> Result<Variant, NotANumber> {
    parse_whole::<i64>(text).map(Variant::Int).ok_or_else(|| NotANumber(text.to_owned()))
}

/// Text that is a number or a list of numbers becomes one, and anything else stays text.
fn number_list(text: &str) -> Variant {
    match parse_number_range(text)[..] {
        [] => text.into(),
        [number] => number.into(),
        ref numbers => Variant::List(numbers.iter().map(|number| (*number).into()).collect()),
    }
}

fn text_list(text: &str) -> impl Iterator<Item = Variant> {
    text.split_terminator(',').map(Variant::from)
}

/// The numbers of files. An empty list means all.
fn file_list(text: &str) -> Variant {
    let text = if text.is_empty() {
        err!("No files specified!\n");
        // No file has this number.
        "-1"
    } else {
        text
    };
    let numbers = if text == "all" { Vec::new() } else { parse_number_range(text) };
    Variant::List(numbers.into_iter().map(Variant::from).collect())
}

/// Minutes since midnight, from text such as `0930`.
fn time_of_day(text: &str) -> Option<i64> {
    let hours: i64 = parse_int(text.get(..2)?)?;
    let minutes: i64 = parse_int(text.get(2..).filter(|rest| rest.len() == 2)?)?;
    let is_valid = (0..24).contains(&hours) && (0..60).contains(&minutes);
    is_valid.then_some(hours * 60 + minutes)
}

/// The bits for some weekdays. Sunday is 0 or 7.
fn weekdays(text: &str) -> Option<i64> {
    let days = parse_number_range(text).into_iter().filter(|day| (0..=7).contains(day));
    Some(days.fold(0, |bits, day| bits | 1 << (day % 7))).filter(|bits| *bits != 0)
}

fn append(map: &mut Map, key: &'static str, values: impl IntoIterator<Item = Variant>) {
    map.try_insert(key, Variant::List(Vec::new()));
    if let Some(list) = map.get_mut(key).and_then(Variant::as_list_mut) {
        list.extend(values);
    }
}

fn credentials(text: &str) -> Option<Credentials> {
    let (username, password) = text.split_once(':').unwrap_or((text, ""));
    let credentials = Credentials { username: username.into(), password: password.into() };
    (!text.is_empty()).then_some(credentials)
}

impl Remote {
    pub fn new(address: Address, user_agent: String) -> std::io::Result<Self> {
        Ok(Self {
            runtime: tokio::runtime::Builder::new_current_thread().enable_all().build()?,
            uses_tls: address.is_https,
            address,
            user_agent,
            credentials: None,
            netrc: None,
            unix_socket: None,
            checks_certificate: false,
            prints_json: false,
            client: None,
            has_warned: false,
            torrents: String::new(),
            session_changes: None,
            torrent_changes: None,
            new_torrents: None,
            filter: None,
            path: String::new(),
            is_ok: true,
        })
    }

    pub fn fail(&mut self) {
        self.is_ok = false;
    }

    fn fail_with(&mut self, message: &str) {
        err!("{message}\n");
        self.fail();
    }

    // --- Requests

    fn client_options(&self) -> Options {
        let (host, has_user) = self.address.host();
        let from_file = || {
            let path = self.netrc.clone().or_else(netrc::default_path)?;
            (!has_user).then(|| netrc::find(&path, host))?
        };
        let scheme = if self.uses_tls { "https" } else { "http" };
        Options {
            url: format!("{scheme}://{}", self.address.rest),
            credentials: self.credentials.clone().or_else(from_file),
            user_agent: self.user_agent.clone(),
            unix_socket: self.unix_socket.clone(),
            checks_certificate: self.checks_certificate,
        }
    }

    fn send(&mut self, request: &Variant, timeout: Duration) -> Result<(u16, Vec<u8>), Error> {
        let options = self.client_options();
        let client = match &mut self.client {
            Some(client) => {
                client.set_options(options)?;
                client
            }
            none => none.insert(Client::new(options)?),
        };
        let answer = self.runtime.block_on(client.send(request, timeout))?;
        if let Some(version) = client.server_version().filter(|_| !self.has_warned)
            && parse_int_prefix::<u32>(version)
                .is_some_and(|(major, _)| major > KNOWN_MAJOR_VERSION)
        {
            self.has_warned = true;
            err!(
                "Warning: Server RPC version is {version}, which may be incompatible with our \
                 version {}.\n",
                tr_rpc::VERSION
            );
        }
        Ok((answer.status, answer.body))
    }

    fn call(&mut self, method: &str, kind: Kind, params: Option<Map>) {
        let mut request = Map::new();
        request.insert("jsonrpc", "2.0");
        request.insert("method", method);
        if kind != Kind::Notification {
            // The answer comes on the same connection, so any number will do.
            request.insert("id", kind as i64 - 1);
        }
        if let Some(params) = params {
            request.insert("params", params);
        }
        let timeout = if kind == Kind::Blocklist { BLOCKLIST_TIMEOUT } else { TIMEOUT };
        match self.send(&request.into(), timeout) {
            Err(error) => {
                let url = self.client_options().url;
                self.fail_with(&format!("Unable to send request to '{url}': {error}"));
            }
            Ok((200, body)) if self.prints_json => {
                out!("{}\n", String::from_utf8_lossy(&body));
            }
            Ok((200, body)) => self.on_answer(kind, &body),
            Ok((204, _)) if self.prints_json => {}
            Ok((204, _)) => out!("{} acknowledged notification\n", self.address.rest),
            Ok((_, body)) => {
                let body = String::from_utf8_lossy(&body);
                self.fail_with(&format!("Unexpected response: {body}"));
            }
        }
    }

    fn on_answer(&mut self, kind: Kind, body: &[u8]) {
        let answer = tr_rpc::client::Answer { status: 200, body: body.to_vec() };
        let Some(answer) = answer.parse() else {
            let body = String::from_utf8_lossy(body);
            self.fail_with(&format!("Unable to parse response '{body}'"));
            return;
        };
        let Some(answer) = answer.as_map() else {
            self.fail_with("Response was not a JSON object");
            return;
        };
        if answer.str("jsonrpc") != Some("2.0") {
            self.fail_with("Response was not JSON-RPC 2.0");
            return;
        }
        if let Some(error) = answer.map("error") {
            let details = error.map("data").and_then(|data| data.str("error_string"));
            let message = details.or_else(|| error.str("message")).unwrap_or("unknown error");
            out!("Error: {message}\n");
            self.fail();
            return;
        }
        let empty = Map::new();
        let result = answer.map("result").unwrap_or(&empty);
        let text = match kind {
            Kind::Session => display::session(result),
            Kind::Stats => display::session_stats(result),
            Kind::Details => display::details(result),
            Kind::Files => display::files(result),
            Kind::Groups => display::groups(result),
            Kind::List => display::list(result),
            Kind::Peers => display::peers(result),
            Kind::Pieces => display::pieces(result),
            Kind::PortTest => display::port_test(result),
            Kind::Trackers => display::trackers(result, jiff::Timestamp::now().as_second()),
            Kind::Blocklist => display::blocklist(result),
            Kind::Filter => {
                if let Some(filter) = self.filter.take() {
                    self.torrents = filter.choose(result);
                }
                String::new()
            }
            Kind::AddTorrent => {
                let id = result.map("torrent_added").and_then(|added| added.value::<i64>("id"));
                if let Some(id) = id {
                    // Later options are about the new torrents.
                    let separator = if self.torrents.is_empty() { "" } else { "," };
                    self.torrents += &format!("{separator}{id}");
                }
                self.success()
            }
            Kind::Notification | Kind::Change => self.success(),
        };
        out!("{text}");
    }

    fn success(&self) -> String {
        format!("{} returned a successful response\n", self.address.rest)
    }

    // --- Torrents

    /// Says which torrents a request is about.
    fn add_ids(&self, params: &mut Map, fallback: &str) {
        let mut ids = if self.torrents.is_empty() { fallback } else { &self.torrents };
        if ids.is_empty() {
            err!("No torrent specified!  Please use the -t option first.\n");
            // No torrent has this number.
            ids = "-1";
        }
        let is_number = ids.bytes().all(|byte| byte.is_ascii_digit());
        match ids {
            "all" => {}
            "active" => params.insert("ids", "recently_active"),
            _ if is_number || ids.contains([',', '-']) => params.insert("ids", number_list(ids)),
            // The hash of a torrent.
            _ => params.insert("ids", ids),
        }
    }

    /// Sends a request about the chosen torrents.
    fn call_with_ids(&mut self, method: &str, kind: Kind, mut params: Map) {
        self.add_ids(&mut params, "");
        self.call(method, kind, Some(params));
    }

    fn get_torrents(&mut self, kind: Kind, fields: &[&str], fallback: &str) {
        self.send_torrent_changes();
        let mut params = Map::new();
        self.add_ids(&mut params, fallback);
        params
            .insert("fields", Variant::List(fields.iter().map(|field| (*field).into()).collect()));
        self.call("torrent_get", kind, Some(params));
    }

    // --- Changes that are sent together

    fn send_session_changes(&mut self) {
        if let Some(params) = self.session_changes.take() {
            self.call("session_set", Kind::Change, Some(params));
        }
    }

    fn send_torrent_changes(&mut self) {
        if let Some(params) = self.torrent_changes.take() {
            self.call_with_ids("torrent_set", Kind::Change, params);
        }
    }

    fn send_new_torrents(&mut self) {
        let Some(NewTorrents { sources, params }) = self.new_torrents.take() else {
            return;
        };
        self.torrents.clear();
        if sources.is_empty() {
            self.call("torrent_add", Kind::AddTorrent, Some(params));
            return;
        }
        for (key, source) in sources {
            let mut params = params.clone();
            params.insert(key, source);
            self.call("torrent_add", Kind::AddTorrent, Some(params));
        }
    }

    fn set_session(&mut self, key: &'static str, value: impl Into<Variant>) {
        self.session_changes.get_or_insert_default().insert(key, value);
    }

    fn set_torrent(&mut self, key: &'static str, value: impl Into<Variant>) {
        self.torrent_changes.get_or_insert_default().insert(key, value);
    }

    /// The changes for the new torrents if there are any, or for the chosen ones.
    fn torrent_params(&mut self) -> &mut Map {
        match &mut self.new_torrents {
            Some(new) => &mut new.params,
            None => self.torrent_changes.get_or_insert_default(),
        }
    }

    /// Changes the chosen torrents, or the session if there are none.
    fn set_either(
        &mut self,
        torrent_key: &'static str,
        session_key: &'static str,
        value: impl Into<Variant>,
    ) {
        if self.torrents.is_empty() {
            self.set_session(session_key, value);
        } else {
            self.set_torrent(torrent_key, value);
        }
    }

    // --- Options

    /// Handles an argument that is not an option. It is a torrent if some should be added.
    pub fn on_word(&mut self, word: &str) {
        let Some(new) = &mut self.new_torrents else {
            self.fail_with(&format!("Unknown option: {word}"));
            return;
        };
        // The server may be elsewhere, so it gets the contents of local files.
        let contents = std::fs::read(Path::new(word)).ok().filter(|contents| !contents.is_empty());
        new.sources.push(match contents {
            Some(contents) => ("metainfo", to_base64(&contents).into()),
            None => ("filename", word.into()),
        });
    }

    /// Parses a number that an option needs. Without one, the option is ignored.
    fn parse<T>(&mut self, parsed: Option<(T, &str)>, option: &str, expected: &str) -> Option<T> {
        if parsed.is_none() {
            self.fail_with(&format!("Argument to {option} should be {expected}"));
        }
        parsed.map(|(number, _)| number)
    }

    fn integer(&mut self, text: &str, option: &str) -> Option<i64> {
        self.parse(parse_int_prefix(text), option, "an integer")
    }

    fn float(&mut self, text: &str, option: &str) -> Option<f64> {
        self.parse(parse_float_prefix(text), option, "a number")
    }

    fn set_time(&mut self, key: &'static str, text: &str) {
        match time_of_day(text) {
            Some(minutes) => self.set_session(key, minutes),
            None => err!("Please specify the time of day in 'hhmm' format.\n"),
        }
    }

    fn set_transports(&mut self, text: &str) {
        let changes = self.session_changes.get_or_insert_default();
        append(changes, "preferred_transports", text_list(text));
    }

    fn set_script(&mut self, keys: [&'static str; 2], path: Option<&str>) {
        if let Some(path) = path {
            self.set_session(keys[0], path);
        }
        self.set_session(keys[1], path.is_some());
    }

    /// Sets the login data from the environment, or returns `false`.
    #[must_use]
    pub fn use_environment(&mut self) -> bool {
        let text = std::env::var("TR_AUTH").unwrap_or_default();
        self.credentials = credentials(&text);
        self.credentials.is_some()
    }

    pub fn on_option(&mut self, id: Id, value: Option<&str>) -> Result<(), NotANumber> {
        const DONE_SCRIPT: [&str; 2] =
            ["script_torrent_done_filename", "script_torrent_done_enabled"];
        const SEEDING_SCRIPT: [&str; 2] =
            ["script_torrent_done_seeding_filename", "script_torrent_done_seeding_enabled"];
        let text = value.unwrap_or_default();
        match id {
            // How to talk to the server.
            Id::Debug => log::set_max_level(log::LevelFilter::Debug),
            Id::Json => self.prints_json = true,
            Id::UnixSocket => self.unix_socket = (!text.is_empty()).then(|| text.into()),
            Id::Auth => self.credentials = credentials(text),
            Id::Netrc => self.netrc = (!text.is_empty()).then(|| text.into()),
            Id::Ssl => self.uses_tls = true,
            Id::SslVerify => {
                self.uses_tls = true;
                self.checks_certificate = true;
            }
            // The caller handles these.
            Id::Version | Id::Authenv => {}

            // Which torrents the next options are about.
            Id::Add => {
                self.send_session_changes();
                self.send_new_torrents();
                self.send_torrent_changes();
                self.new_torrents = Some(NewTorrents::default());
            }
            Id::Torrent => {
                self.send_new_torrents();
                self.send_torrent_changes();
                text.clone_into(&mut self.torrents);
            }
            Id::PrintIds => {
                let ids = if self.torrents.is_empty() { "all" } else { &self.torrents };
                out!("{ids}\n");
            }
            Id::Filter => {
                self.filter = Some(Filter::parse(text)?);
                self.get_torrents(Kind::Filter, DETAIL_FIELDS, "all");
            }

            // Information about torrents.
            Id::Info => self.get_torrents(Kind::Details, DETAIL_FIELDS, ""),
            Id::List => self.get_torrents(Kind::List, LIST_FIELDS, "all"),
            Id::Files => self.get_torrents(Kind::Files, FILE_FIELDS, ""),
            Id::InfoPeers => self.get_torrents(Kind::Peers, &["peers"], ""),
            Id::InfoPieces => self.get_torrents(Kind::Pieces, &["pieces", "piece_count"], ""),
            Id::InfoTrackers => self.get_torrents(Kind::Trackers, &["tracker_stats"], ""),

            // Settings of the session.
            Id::TorrentDoneScript => self.set_script(DONE_SCRIPT, Some(text)),
            Id::NoTorrentDoneScript => self.set_script(DONE_SCRIPT, None),
            Id::TorrentDoneSeedingScript => self.set_script(SEEDING_SCRIPT, Some(text)),
            Id::NoTorrentDoneSeedingScript => self.set_script(SEEDING_SCRIPT, None),
            Id::AltSpeed => self.set_session("alt_speed_enabled", true),
            Id::NoAltSpeed => self.set_session("alt_speed_enabled", false),
            Id::AltSpeedDownlimit => self.set_session("alt_speed_down", number(text)?),
            Id::AltSpeedUplimit => self.set_session("alt_speed_up", number(text)?),
            Id::AltSpeedScheduler => self.set_session("alt_speed_time_enabled", true),
            Id::NoAltSpeedScheduler => self.set_session("alt_speed_time_enabled", false),
            Id::AltSpeedTimeBegin => self.set_time("alt_speed_time_begin", text),
            Id::AltSpeedTimeEnd => self.set_time("alt_speed_time_end", text),
            Id::AltSpeedDays => match weekdays(text) {
                Some(days) => self.set_session("alt_speed_time_day", days),
                None => err!("Please specify the days of the week in '1-3,4,7' format.\n"),
            },
            Id::IncompleteDir => {
                self.set_session("incomplete_dir", text);
                self.set_session("incomplete_dir_enabled", true);
            }
            Id::NoIncompleteDir => self.set_session("incomplete_dir_enabled", false),
            Id::Cache => {
                if let Some(size) = self.integer(text, "'-e'/'--cache'") {
                    self.set_session("cache_size_mib", size);
                }
            }
            Id::EncryptionRequired => self.set_session("encryption", "required"),
            Id::EncryptionPreferred => self.set_session("encryption", "preferred"),
            Id::EncryptionTolerated => self.set_session("encryption", "tolerated"),
            Id::Portmap => self.set_session("port_forwarding_enabled", true),
            Id::NoPortmap => self.set_session("port_forwarding_enabled", false),
            Id::Dht => self.set_session("dht_enabled", true),
            Id::NoDht => self.set_session("dht_enabled", false),
            Id::PreferredTransports => self.set_transports(text),
            Id::Utp => self.set_session("utp_enabled", true),
            Id::NoUtp => self.set_session("utp_enabled", false),
            Id::Port => self.set_session("peer_port", number(text)?),
            Id::RandomPort => self.set_session("peer_port_random_on_start", true),
            Id::Pex => self.set_session("pex_enabled", true),
            Id::NoPex => self.set_session("pex_enabled", false),
            Id::Lpd => self.set_session("lpd_enabled", true),
            Id::NoLpd => self.set_session("lpd_enabled", false),
            Id::GlobalSeedratio => {
                if let Some(ratio) = self.float(text, "'-gsr'/'--global-seedratio'") {
                    self.set_session("seed_ratio_limit", ratio);
                    self.set_session("seed_ratio_limited", true);
                }
            }
            Id::NoGlobalSeedratio => self.set_session("seed_ratio_limited", false),
            Id::GlobalIdleSeedingLimit => {
                let option = "'-gisl'/'--global-idle-seeding-limit'";
                if let Some(minutes) = self.integer(text, option) {
                    self.set_session("idle_seeding_limit", minutes);
                    self.set_session("idle_seeding_limit_enabled", true);
                }
            }
            Id::NoGlobalIdleSeedingLimit => self.set_session("idle_seeding_limit_enabled", false),
            Id::StartPaused => self.set_session("start_added_torrents", false),
            Id::NoStartPaused => self.set_session("start_added_torrents", true),
            Id::TrashTorrent => self.set_session("trash_original_torrent_files", true),
            Id::NoTrashTorrent => self.set_session("trash_original_torrent_files", false),

            // Settings of the chosen torrents, or of the session if there are none.
            Id::Downlimit => {
                self.set_either("download_limit", "speed_limit_down", number(text)?);
                self.set_either("download_limited", "speed_limit_down_enabled", true);
            }
            Id::NoDownlimit => {
                self.set_either("download_limited", "speed_limit_down_enabled", false);
            }
            Id::Uplimit => {
                self.set_either("upload_limit", "speed_limit_up", number(text)?);
                self.set_either("upload_limited", "speed_limit_up_enabled", true);
            }
            Id::NoUplimit => self.set_either("upload_limited", "speed_limit_up_enabled", false),
            Id::Peers => {
                if let Some(limit) = self.integer(text, "'-pr'/'--peers'") {
                    self.set_either("peer_limit", "peer_limit_global", limit);
                }
            }

            // Settings of the chosen torrents.
            Id::TrackerRemove => {
                if let Some(tracker) = self.integer(text, "'-tr'/'--tracker-remove'") {
                    let changes = self.torrent_changes.get_or_insert_default();
                    append(changes, "tracker_remove", [tracker.into()]);
                }
            }
            Id::Seedratio => {
                if let Some(ratio) = self.float(text, "'-sr'/'--seedratio'") {
                    self.set_torrent("seed_ratio_limit", ratio);
                    self.set_torrent("seed_ratio_mode", 1);
                }
            }
            Id::SeedratioDefault => self.set_torrent("seed_ratio_mode", 0),
            Id::NoSeedratio => self.set_torrent("seed_ratio_mode", 2),
            Id::IdleSeedingLimit => {
                if let Some(minutes) = self.integer(text, "'-isl'/'--idle-seeding-limit'") {
                    self.set_torrent("seed_idle_limit", minutes);
                    self.set_torrent("seed_idle_mode", 1);
                }
            }
            Id::DefaultIdleSeedingLimit => self.set_torrent("seed_idle_mode", 0),
            Id::NoIdleSeedingLimit => self.set_torrent("seed_idle_mode", 2),
            Id::HonorSession => self.set_torrent("honors_session_limits", true),
            Id::NoHonorSession => self.set_torrent("honors_session_limits", false),

            // Settings of new torrents, or of the chosen ones.
            Id::Get => self.torrent_params().insert("files_wanted", file_list(text)),
            Id::NoGet => self.torrent_params().insert("files_unwanted", file_list(text)),
            Id::Labels => append(self.torrent_params(), "labels", text_list(text)),
            Id::BandwidthGroup => self.torrent_params().insert("group", text),
            Id::NoBandwidthGroup => self.torrent_params().insert("group", ""),
            Id::PriorityHigh => self.torrent_params().insert("priority_high", file_list(text)),
            Id::PriorityNormal => self.torrent_params().insert("priority_normal", file_list(text)),
            Id::PriorityLow => self.torrent_params().insert("priority_low", file_list(text)),
            Id::BandwidthHigh => self.torrent_params().insert("bandwidth_priority", 1),
            Id::BandwidthNormal => self.torrent_params().insert("bandwidth_priority", 0),
            Id::BandwidthLow => self.torrent_params().insert("bandwidth_priority", -1),
            Id::TrackerAdd => append(self.torrent_params(), "tracker_add", [text.into()]),
            Id::SequentialDownload => {
                let piece = value.map(number).transpose()?;
                let params = self.any_params();
                params.insert("sequential_download", true);
                if let Some(piece) = piece {
                    params.insert("sequential_download_from_piece", piece);
                }
            }
            Id::NoSequentialDownload => self.any_params().insert("sequential_download", false),
            Id::DownloadDir => match &mut self.new_torrents {
                Some(new) => new.params.insert("download_dir", text),
                None => self.set_session("download_dir", text),
            },

            // Actions.
            Id::Remove | Id::RemoveAndDelete => {
                let mut params = Map::new();
                params.insert("delete_local_data", id == Id::RemoveAndDelete);
                self.call_with_ids("torrent_remove", Kind::Notification, params);
            }
            Id::Start | Id::Stop => {
                let is_stop = id == Id::Stop;
                if let Some(new) = &mut self.new_torrents {
                    new.params.insert("paused", is_stop);
                } else {
                    let method = if is_stop { "torrent_stop" } else { "torrent_start" };
                    self.call_with_ids(method, Kind::Notification, Map::new());
                }
            }
            Id::Verify | Id::Reannounce => {
                self.send_torrent_changes();
                let method = if id == Id::Verify { "torrent_verify" } else { "torrent_reannounce" };
                self.call_with_ids(method, Kind::Notification, Map::new());
            }
            Id::Move => self.set_location(text, true),
            Id::Find => match &mut self.new_torrents {
                Some(new) => drop(new.params.try_insert("download_dir", text)),
                None => self.set_location(text, false),
            },
            Id::Path => text.clone_into(&mut self.path),
            Id::Rename => {
                let mut params = Map::new();
                params.insert("path", std::mem::take(&mut self.path).as_str());
                params.insert("name", text);
                self.call_with_ids("torrent_rename_path", Kind::Change, params);
            }
            Id::SessionInfo => self.call("session_get", Kind::Session, None),
            Id::SessionStats => self.call("session_stats", Kind::Stats, None),
            Id::Exit => self.call("session_close", Kind::Notification, None),
            Id::BlocklistUpdate => self.call("blocklist_update", Kind::Blocklist, None),
            Id::PortTest => self.call("port_test", Kind::PortTest, None),
            Id::ListGroups => self.call("group_get", Kind::Groups, None),
        }
        Ok(())
    }

    /// The changes for new torrents, for the chosen ones, or for the session.
    fn any_params(&mut self) -> &mut Map {
        if self.new_torrents.is_none() && self.torrents.is_empty() {
            self.session_changes.get_or_insert_default()
        } else {
            self.torrent_params()
        }
    }

    fn set_location(&mut self, folder: &str, moves: bool) {
        let mut params = Map::new();
        params.insert("location", folder);
        params.insert("move", moves);
        self.call_with_ids("torrent_set_location", Kind::Change, params);
    }

    /// Sends what is left. Returns whether everything went well.
    pub fn finish(mut self) -> bool {
        self.send_new_torrents();
        self.send_torrent_changes();
        self.send_session_changes();
        self.is_ok
    }
}
