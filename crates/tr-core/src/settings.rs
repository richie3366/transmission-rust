//! The settings in `settings.json`.
//!
//! Values with a wrong type are ignored, so that the default stays. Each program adds settings of
//! its own to the same file.

use std::path::Path;

use tr_base::strings::strip;
use tr_base::types::{
    Direction, EncryptionMode, FilePreallocation, LogLevel, PreferredTransport, Script, defaults,
    sched_day,
};
use tr_base::values::{Scale, Speed};
use tr_crypto::password;
use tr_fs::platform::Platform;
use tr_variant::{FromVariant, Map, Variant};

/// A type that settings can have.
trait Setting: Sized {
    fn load(value: &Variant) -> Option<Self>;
    fn save(&self) -> Variant;
}

macro_rules! plain_settings {
    ($($type:ty),+) => {
        $(impl Setting for $type {
            fn load(value: &Variant) -> Option<Self> {
                Self::from_variant(value)
            }
            fn save(&self) -> Variant {
                self.clone().into()
            }
        })+
    };
}

plain_settings!(bool, f64, String, u16, u64, usize);

/// Finds a value by its name, or by its number.
fn lookup<T: Copy>(names: &[(&str, T)], number: impl Fn(T) -> i64, value: &Variant) -> Option<T> {
    let by_name = value.as_str().map(|text| strip(text).to_lowercase());
    names
        .iter()
        .find(|(name, item)| {
            by_name.as_deref() == Some(*name) || value.as_i64() == Some(number(*item))
        })
        .map(|(_, item)| *item)
}

fn name_of<T: PartialEq>(names: &[(&'static str, T)], value: &T) -> Option<&'static str> {
    names.iter().find(|(_, item)| item == value).map(|(name, _)| *name)
}

const ENCRYPTION_NAMES: [(&str, EncryptionMode); 3] = [
    ("required", EncryptionMode::EncryptionRequired),
    ("preferred", EncryptionMode::EncryptionPreferred),
    ("allowed", EncryptionMode::ClearPreferred),
];

impl Setting for EncryptionMode {
    fn load(value: &Variant) -> Option<Self> {
        lookup(&ENCRYPTION_NAMES, |mode| mode as i64, value)
    }
    fn save(&self) -> Variant {
        name_of(&ENCRYPTION_NAMES, self).unwrap_or_default().into()
    }
}

impl Setting for LogLevel {
    fn load(value: &Variant) -> Option<Self> {
        const NAMES: [(&str, LogLevel); 7] = [
            ("off", LogLevel::Off),
            ("critical", LogLevel::Critical),
            ("error", LogLevel::Error),
            ("warn", LogLevel::Warn),
            ("info", LogLevel::Info),
            ("debug", LogLevel::Debug),
            ("trace", LogLevel::Trace),
        ];
        lookup(&NAMES, |level| level as i64, value)
    }
    fn save(&self) -> Variant {
        Variant::Int(*self as i64)
    }
}

impl Setting for FilePreallocation {
    fn load(value: &Variant) -> Option<Self> {
        const NAMES: [(&str, FilePreallocation); 5] = [
            ("off", FilePreallocation::None),
            ("none", FilePreallocation::None),
            ("fast", FilePreallocation::Sparse),
            ("sparse", FilePreallocation::Sparse),
            ("full", FilePreallocation::Full),
        ];
        lookup(&NAMES, |mode| mode as i64, value)
    }
    fn save(&self) -> Variant {
        Variant::Int(*self as i64)
    }
}

/// How thoroughly to check the files of a new torrent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyAdded {
    /// Trust files that look complete.
    Fast = 0,
    Full = 1,
}

const VERIFY_NAMES: [(&str, VerifyAdded); 2] =
    [("fast", VerifyAdded::Fast), ("full", VerifyAdded::Full)];

impl Setting for VerifyAdded {
    fn load(value: &Variant) -> Option<Self> {
        lookup(&VERIFY_NAMES, |mode| mode as i64, value)
    }
    fn save(&self) -> Variant {
        name_of(&VERIFY_NAMES, self).unwrap_or_default().into()
    }
}

/// The transports to use for peers, the best one first.
impl Setting for Vec<PreferredTransport> {
    fn load(value: &Variant) -> Option<Self> {
        const NAMES: [(&str, PreferredTransport); 2] =
            [("utp", PreferredTransport::Utp), ("tcp", PreferredTransport::Tcp)];
        let one = |value: &Variant| lookup(&NAMES, |transport| transport as i64, value);
        let Some(list) = value.as_list() else {
            return one(value).map(|transport| vec![transport]);
        };
        let mut transports = Vec::new();
        for value in list.iter().take(NAMES.len()) {
            let transport = one(value).filter(|transport| !transports.contains(transport))?;
            transports.push(transport);
        }
        Some(transports)
    }
    fn save(&self) -> Variant {
        Variant::List(self.iter().map(|transport| Variant::Int(*transport as i64)).collect())
    }
}

/// Unix file permissions. Written in octal, as people know them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileMode(pub u32);

fn parse_octal(value: &Variant) -> Option<u32> {
    u32::from_str_radix(strip(value.as_str()?), 8).ok()
}

impl Setting for FileMode {
    fn load(value: &Variant) -> Option<Self> {
        parse_octal(value).or_else(|| u32::from_variant(value)).map(Self)
    }
    fn save(&self) -> Variant {
        let digits = if self.0 == 0 { String::new() } else { format!("{:o}", self.0) };
        format!("{:0>3}", format!("0{digits}")).into()
    }
}

/// A number of minutes. The C++ version for macOS writes it in octal, such as `"036"` for 30.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Minutes(pub u16);

impl Setting for Minutes {
    fn load(value: &Variant) -> Option<Self> {
        let octal = parse_octal(value).and_then(|minutes| minutes.try_into().ok());
        octal.or_else(|| u16::from_variant(value)).map(Self)
    }
    fn save(&self) -> Variant {
        self.0.into()
    }
}

/// The type of service field of IP packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeOfService(pub u8);

/// The first name for a value is the preferred one.
const TYPE_OF_SERVICE_NAMES: [(&str, u8); 28] = [
    ("cs0", 0x00),
    ("le", 0x04),
    ("cs1", 0x20),
    ("af11", 0x28),
    ("af12", 0x30),
    ("af13", 0x38),
    ("cs2", 0x40),
    ("af21", 0x48),
    ("af22", 0x50),
    ("af23", 0x58),
    ("cs3", 0x60),
    ("af31", 0x68),
    ("af32", 0x70),
    ("af33", 0x78),
    ("cs4", 0x80),
    ("af41", 0x88),
    ("af42", 0x90),
    ("af43", 0x98),
    ("cs5", 0xa0),
    ("ef", 0xb8),
    ("cs6", 0xc0),
    ("cs7", 0xe0),
    ("routine", 0x00),
    ("lowcost", 0x02),
    ("mincost", 0x02),
    ("reliable", 0x04),
    ("throughput", 0x08),
    ("lowdelay", 0x10),
];

impl Setting for TypeOfService {
    fn load(value: &Variant) -> Option<Self> {
        lookup(&TYPE_OF_SERVICE_NAMES, i64::from, value).map(Self)
    }
    fn save(&self) -> Variant {
        name_of(&TYPE_OF_SERVICE_NAMES, &self.0).map_or(self.0.into(), Into::into)
    }
}

/// Days of the week, as a combination of [`sched_day`] values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Weekdays(pub u8);

impl Setting for Weekdays {
    fn load(value: &Variant) -> Option<Self> {
        u8::from_variant(value).filter(|days| *days <= sched_day::ALL).map(Self)
    }
    fn save(&self) -> Variant {
        self.0.into()
    }
}

impl Setting for Option<String> {
    fn load(value: &Variant) -> Option<Self> {
        if *value == Variant::Null { Some(None) } else { String::from_variant(value).map(Some) }
    }
    fn save(&self) -> Variant {
        self.as_deref().map_or(Variant::Null, Into::into)
    }
}

impl Setting for Vec<String> {
    fn load(value: &Variant) -> Option<Self> {
        value.as_list()?.iter().map(String::from_variant).collect()
    }
    fn save(&self) -> Variant {
        self.clone().into()
    }
}

/// Defines a group of settings with their keys and defaults.
macro_rules! settings {
    (
        $(#[$meta:meta])*
        $name:ident {
            $($(#[$field_meta:meta])* $field:ident: $type:ty = $default:expr, $key:literal;)+
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq)]
        pub struct $name {
            $($(#[$field_meta])* pub $field: $type,)+
        }

        impl Default for $name {
            fn default() -> Self {
                Self { $($field: $default,)+ }
            }
        }

        impl $name {
            pub const KEYS: &'static [&'static str] = &[$($key),+];

            /// Whether a value has the right type and range for a setting.
            #[must_use]
            pub fn accepts(key: &str, value: &Variant) -> bool {
                match key {
                    $($key => <$type as Setting>::load(value).is_some(),)+
                    _ => false,
                }
            }

            fn load_fields(&mut self, map: &Map) {
                $(if let Some(value) = map.get($key).and_then(Setting::load) {
                    self.$field = value;
                })+
            }

            #[must_use]
            pub fn save(&self) -> Map {
                let mut map = Map::new();
                $(map.insert($key, Setting::save(&self.$field));)+
                map
            }
        }
    };
}

fn default_download_dir() -> String {
    Platform::default().download_dir().to_string_lossy().into_owned()
}

settings! {
    SessionSettings {
        announce_ip: String = String::new(), "announce_ip";
        announce_ip_enabled: bool = false, "announce_ip_enabled";
        bind_address_ipv4: String = String::new(), "bind_address_ipv4";
        bind_address_ipv6: String = String::new(), "bind_address_ipv6";
        blocklist_enabled: bool = false, "blocklist_enabled";
        blocklist_url: String = "http://www.example.com/blocklist".to_owned(), "blocklist_url";
        /// Has no effect. Clients still ask for it.
        cache_size_mib: usize = 4, "cache_size_mib";
        /// Added to every public torrent. In the format of a tracker list.
        default_trackers: String = String::new(), "default_trackers";
        dht_enabled: bool = true, "dht_enabled";
        download_dir: String = default_download_dir(), "download_dir";
        download_queue_enabled: bool = true, "download_queue_enabled";
        download_queue_size: usize = 5, "download_queue_size";
        encryption: EncryptionMode = EncryptionMode::EncryptionPreferred, "encryption";
        idle_seeding_limit: Minutes = Minutes(30), "idle_seeding_limit";
        idle_seeding_limit_enabled: bool = false, "idle_seeding_limit_enabled";
        incomplete_dir: String = default_download_dir(), "incomplete_dir";
        incomplete_dir_enabled: bool = false, "incomplete_dir_enabled";
        /// Servers that tell us our public address.
        ip_endpoints_ipv4: Vec<String> = vec!["https://ip4.transmissionbt.com/".to_owned()],
            "ip_endpoints_ipv4";
        ip_endpoints_ipv6: Vec<String> = vec!["https://ip6.transmissionbt.com/".to_owned()],
            "ip_endpoints_ipv6";
        lpd_enabled: bool = true, "lpd_enabled";
        log_level: LogLevel = LogLevel::Info, "message_level";
        peer_congestion_algorithm: String = String::new(), "peer_congestion_algorithm";
        peer_limit_global: usize = defaults::PEER_LIMIT_GLOBAL.into(), "peer_limit_global";
        peer_limit_per_torrent: usize = defaults::PEER_LIMIT_TORRENT.into(),
            "peer_limit_per_torrent";
        peer_port: u16 = defaults::PEER_PORT, "peer_port";
        peer_port_random_high: u16 = 65535, "peer_port_random_high";
        peer_port_random_low: u16 = 49152, "peer_port_random_low";
        peer_port_random_on_start: bool = false, "peer_port_random_on_start";
        peer_socket_diffserv: TypeOfService = TypeOfService(0x04), "peer_socket_diffserv";
        pex_enabled: bool = true, "pex_enabled";
        port_forwarding_enabled: bool = true, "port_forwarding_enabled";
        preallocation: FilePreallocation = FilePreallocation::Sparse, "preallocation";
        preferred_transports: Vec<PreferredTransport> = PreferredTransport::ALL.to_vec(),
            "preferred_transports";
        proxy_url: Option<String> = None, "proxy_url";
        queue_stalled_enabled: bool = true, "queue_stalled_enabled";
        queue_stalled_minutes: usize = 30, "queue_stalled_minutes";
        seed_ratio_limit: f64 = 2.0, "seed_ratio_limit";
        seed_ratio_limited: bool = false, "seed_ratio_limited";
        /// Marks incomplete files with a suffix.
        rename_partial_files: bool = true, "rename_partial_files";
        /// How many requests peers may send at once.
        reqq: usize = 2000, "reqq";
        scrape_paused_torrents_enabled: bool = true, "scrape_paused_torrents_enabled";
        script_torrent_added_enabled: bool = false, "script_torrent_added_enabled";
        script_torrent_added_filename: String = String::new(), "script_torrent_added_filename";
        script_torrent_done_enabled: bool = false, "script_torrent_done_enabled";
        script_torrent_done_filename: String = String::new(), "script_torrent_done_filename";
        script_torrent_done_seeding_enabled: bool = false, "script_torrent_done_seeding_enabled";
        script_torrent_done_seeding_filename: String = String::new(),
            "script_torrent_done_seeding_filename";
        seed_queue_enabled: bool = false, "seed_queue_enabled";
        seed_queue_size: usize = 10, "seed_queue_size";
        sequential_download: bool = false, "sequential_download";
        /// Milliseconds of rest in each second of verifying.
        sleep_per_seconds_during_verify: u64 = 100, "sleep_per_seconds_during_verify";
        /// In kB/s, like all speeds here.
        speed_limit_down: usize = 100, "speed_limit_down";
        speed_limit_down_enabled: bool = false, "speed_limit_down_enabled";
        speed_limit_up: usize = 100, "speed_limit_up";
        speed_limit_up_enabled: bool = false, "speed_limit_up_enabled";
        start_added_torrents: bool = true, "start_added_torrents";
        tcp_enabled: bool = true, "tcp_enabled";
        torrent_added_verify_mode: VerifyAdded = VerifyAdded::Fast, "torrent_added_verify_mode";
        torrent_complete_verify_enabled: bool = false, "torrent_complete_verify_enabled";
        /// Deletes torrent files after they were added.
        trash_original_torrent_files: bool = false, "trash_original_torrent_files";
        umask: FileMode = FileMode(0o022), "umask";
        upload_slots_per_torrent: usize = 8, "upload_slots_per_torrent";
        utp_enabled: bool = true, "utp_enabled";
    }
}

impl SessionSettings {
    /// Takes the values that `map` has.
    pub fn load(&mut self, map: &Map) {
        self.load_fields(map);
        // The list says the same as the older `utp_enabled` and `tcp_enabled`, plus an order.
        if map.contains("preferred_transports") {
            self.utp_enabled = self.preferred_transports.contains(&PreferredTransport::Utp);
            self.tcp_enabled = self.preferred_transports.contains(&PreferredTransport::Tcp);
        } else {
            self.update_preferred_transports();
        }
    }

    /// Adapts the list after `utp_enabled` or `tcp_enabled` have changed.
    pub fn update_preferred_transports(&mut self) {
        let transports = &mut self.preferred_transports;
        transports.retain(|transport| match transport {
            PreferredTransport::Utp => self.utp_enabled,
            PreferredTransport::Tcp => self.tcp_enabled,
        });
        if self.utp_enabled && !transports.contains(&PreferredTransport::Utp) {
            transports.insert(0, PreferredTransport::Utp);
        }
        if self.tcp_enabled && !transports.contains(&PreferredTransport::Tcp) {
            transports.push(PreferredTransport::Tcp);
        }
    }

    /// The normal speed limit, whether it is in use or not.
    #[must_use]
    pub fn speed_limit(&self, direction: Direction) -> Speed {
        let limit = match direction {
            Direction::Up => self.speed_limit_up,
            Direction::Down => self.speed_limit_down,
        };
        Speed::new(limit as u64, Scale::Kilo)
    }

    #[must_use]
    pub fn is_speed_limited(&self, direction: Direction) -> bool {
        match direction {
            Direction::Up => self.speed_limit_up_enabled,
            Direction::Down => self.speed_limit_down_enabled,
        }
    }

    /// How many torrents may upload or download at once. `None` means that all may.
    #[must_use]
    pub fn queue_size(&self, direction: Direction) -> Option<usize> {
        match direction {
            Direction::Up => self.seed_queue_enabled.then_some(self.seed_queue_size),
            Direction::Down => self.download_queue_enabled.then_some(self.download_queue_size),
        }
    }

    /// The path of a script, if it is enabled.
    #[must_use]
    pub fn script(&self, script: Script) -> Option<&str> {
        let (is_enabled, path) = match script {
            Script::OnTorrentAdded => {
                (self.script_torrent_added_enabled, &self.script_torrent_added_filename)
            }
            Script::OnTorrentDone => {
                (self.script_torrent_done_enabled, &self.script_torrent_done_filename)
            }
            Script::OnTorrentDoneSeeding => (
                self.script_torrent_done_seeding_enabled,
                &self.script_torrent_done_seeding_filename,
            ),
        };
        (is_enabled && !path.is_empty()).then_some(path)
    }
}

settings! {
    /// Other speed limits, which can be turned on by hand or at certain times.
    AltSpeedSettings {
        is_active: bool = false, "alt_speed_enabled";
        up: usize = 50, "alt_speed_up";
        down: usize = 50, "alt_speed_down";
        is_scheduled: bool = false, "alt_speed_time_enabled";
        days: Weekdays = Weekdays(sched_day::ALL), "alt_speed_time_day";
        /// In minutes after midnight.
        begin: usize = 9 * 60, "alt_speed_time_begin";
        end: usize = 17 * 60, "alt_speed_time_end";
    }
}

impl AltSpeedSettings {
    pub fn load(&mut self, map: &Map) {
        self.load_fields(map);
    }

    #[must_use]
    pub fn speed_limit(&self, direction: Direction) -> Speed {
        let limit = match direction {
            Direction::Up => self.up,
            Direction::Down => self.down,
        };
        Speed::new(limit as u64, Scale::Kilo)
    }
}

settings! {
    RpcSettings {
        anti_brute_force_enabled: bool = false, "anti_brute_force_enabled";
        anti_brute_force_threshold: usize = 100, "anti_brute_force_threshold";
        authentication_required: bool = false, "rpc_authentication_required";
        bind_address: String = "0.0.0.0".to_owned(), "rpc_bind_address";
        is_enabled: bool = false, "rpc_enabled";
        host_whitelist: String = String::new(), "rpc_host_whitelist";
        host_whitelist_enabled: bool = true, "rpc_host_whitelist_enabled";
        port: u16 = defaults::RPC_PORT, "rpc_port";
        /// Plain text only until the program has read it.
        password: String = String::new(), "rpc_password";
        socket_mode: FileMode = FileMode(0o750), "rpc_socket_mode";
        url: String = defaults::HTTP_SERVER_BASE_PATH.to_owned(), "rpc_url";
        username: String = String::new(), "rpc_username";
        whitelist: String = defaults::RPC_WHITELIST.to_owned(), "rpc_whitelist";
        whitelist_enabled: bool = true, "rpc_whitelist_enabled";
    }
}

/// Marks the path of a Unix socket in [`RpcSettings::bind_address`].
pub const UNIX_SOCKET_PREFIX: &str = "unix:";

impl RpcSettings {
    pub fn load(&mut self, map: &Map) {
        self.load_fields(map);
        self.normalize();
    }

    /// Takes a new password, in plain text or as a hash.
    pub fn set_password(&mut self, password: &str) {
        self.password = if password::is_hash(password) {
            password.to_owned()
        } else {
            password::hash(password)
        };
    }

    fn normalize(&mut self) {
        self.set_password(&self.password.clone());
        if !self.url.ends_with('/') {
            self.url.push('/');
        }
        if self.bind_address.starts_with(UNIX_SOCKET_PREFIX) {
            // Those who connect have no address. The permissions of the socket protect it.
            self.whitelist_enabled = false;
            self.host_whitelist_enabled = false;
        }
    }
}

/// Everything that a session reads from `settings.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub session: SessionSettings,
    pub alt_speeds: AltSpeedSettings,
    pub rpc: RpcSettings,
}

impl Settings {
    pub fn load(&mut self, map: &Map) {
        self.session.load(map);
        self.alt_speeds.load(map);
        self.rpc.load(map);
    }

    #[must_use]
    pub fn save(&self) -> Map {
        let mut map = self.session.save();
        map.merge(self.alt_speeds.save());
        map.merge(self.rpc.save());
        map
    }

    /// The keys of the settings that a session handles itself.
    pub fn keys() -> impl Iterator<Item = &'static str> {
        [SessionSettings::KEYS, AltSpeedSettings::KEYS, RpcSettings::KEYS]
            .into_iter()
            .flatten()
            .copied()
    }
}

const FILE_NAME: &str = "settings.json";

fn read_file(config_dir: &Path) -> Map {
    match crate::read_json(&config_dir.join(FILE_NAME)) {
        Some(Variant::Map(map)) => map,
        _ => Map::new(),
    }
}

/// The settings of a new installation.
#[must_use]
pub fn default_map() -> Map {
    let mut map = Settings::default().save();
    // Otherwise it would overrule the older settings that say the same.
    map.remove("preferred_transports");
    map
}

/// Reads all settings, including those of the program. What the file lacks comes from
/// `app_defaults` or is a default.
#[must_use]
pub fn load_map(config_dir: &Path, app_defaults: Map) -> Map {
    let mut map = read_file(config_dir);
    map.merge(app_defaults);
    map.merge(default_map());
    map
}

/// Saves the settings of a session and of the program. Unknown entries of the file are kept.
pub fn save_file(config_dir: &Path, settings: &Settings, app_settings: Map) {
    let mut map = settings.save();
    map.merge(app_settings);
    map.merge(read_file(config_dir));
    map.merge(default_map());
    crate::write_json(&config_dir.join(FILE_NAME), map.into());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(key: &'static str, value: impl Into<Variant>) -> Settings {
        let mut settings = Settings::default();
        settings.load(&[(key, value)].into_iter().collect());
        settings
    }

    #[test]
    fn everything_survives_a_round_trip() {
        let mut settings = Settings::default();
        let session = &mut settings.session;
        session.seed_ratio_limit = 3.5;
        session.encryption = EncryptionMode::EncryptionRequired;
        session.log_level = LogLevel::Debug;
        session.umask = FileMode(0o777);
        session.peer_port = 8080;
        session.preallocation = FilePreallocation::Full;
        session.peer_socket_diffserv = TypeOfService(0x10);
        session.torrent_added_verify_mode = VerifyAdded::Full;
        session.proxy_url = Some("http://proxy".to_owned());
        session.ip_endpoints_ipv4 = vec!["a".to_owned(), "b".to_owned()];
        session.preferred_transports = vec![PreferredTransport::Tcp];
        session.utp_enabled = false;
        settings.alt_speeds.days = Weekdays(sched_day::MONDAY | sched_day::FRIDAY);
        settings.rpc.socket_mode = FileMode(0o700);

        settings.rpc.set_password("secret");

        let mut copy = Settings::default();
        copy.load(&settings.save());
        assert_eq!(copy, settings);
        assert_eq!(Settings::keys().count(), settings.save().len());
    }

    #[test]
    fn names_and_numbers_are_accepted() {
        assert_eq!(
            loaded("encryption", " Required ").session.encryption,
            EncryptionMode::EncryptionRequired
        );
        assert_eq!(loaded("encryption", 0).session.encryption, EncryptionMode::ClearPreferred);
        assert_eq!(loaded("message_level", "debug").session.log_level, LogLevel::Debug);
        assert_eq!(loaded("message_level", 6).session.log_level, LogLevel::Trace);
        assert_eq!(loaded("preallocation", "full").session.preallocation, FilePreallocation::Full);
        assert_eq!(loaded("umask", "0777").session.umask, FileMode(0o777));
        assert_eq!(loaded("umask", 0o777).session.umask, FileMode(0o777));
        assert_eq!(
            loaded("peer_socket_diffserv", "lowdelay").session.peer_socket_diffserv,
            TypeOfService(0x10)
        );
    }

    #[test]
    fn values_are_written_like_before() {
        let map = Settings::default().save();
        assert_eq!(map.str("encryption"), Some("preferred"));
        assert_eq!(map.get("message_level"), Some(&Variant::Int(4)));
        assert_eq!(map.get("preallocation"), Some(&Variant::Int(1)));
        assert_eq!(map.str("umask"), Some("022"));
        assert_eq!(map.str("rpc_socket_mode"), Some("0750"));
        assert_eq!(map.str("peer_socket_diffserv"), Some("le"));
        assert_eq!(map.get("proxy_url"), Some(&Variant::Null));
        assert_eq!(FileMode(0).save(), "000".into());
    }

    #[test]
    fn wrong_values_leave_the_default() {
        let default = Settings::default();
        for (key, value) in [
            ("peer_port", Variant::Int(0x10000)),
            ("peer_port", Variant::Int(-1)),
            ("queue_stalled_minutes", Variant::Int(-1)),
            ("encryption", "none".into()),
            ("encryption", Variant::Int(9)),
            ("umask", "99".into()),
            ("alt_speed_time_day", Variant::Int(128)),
            ("ip_endpoints_ipv4", vec![Variant::Int(5)].into()),
            ("preferred_transports", vec!["utp", "utp"].into()),
        ] {
            let mut settings = loaded(key, value.clone());
            // The hash is different each time.
            settings.rpc.password.clear();
            assert_eq!(settings, default, "{key}: {value:?}");
        }
    }

    /// The C++ version for macOS writes this number in octal.
    #[test]
    fn minutes_may_be_octal() {
        assert_eq!(loaded("idle_seeding_limit", "036").session.idle_seeding_limit, Minutes(30));
        assert_eq!(loaded("idle_seeding_limit", 36).session.idle_seeding_limit, Minutes(36));
        assert_eq!(Minutes(36).save(), Variant::Int(36));
    }

    #[test]
    fn transports_agree_with_the_older_settings() {
        use PreferredTransport::{Tcp, Utp};
        let session = loaded("utp_enabled", false).session;
        assert_eq!(session.preferred_transports, [Tcp]);
        let session = loaded("preferred_transports", "utp").session;
        assert_eq!((session.utp_enabled, session.tcp_enabled), (true, false));
        let mut session = loaded("preferred_transports", vec!["tcp", "utp"]).session;
        assert_eq!(session.preferred_transports, [Tcp, Utp]);
        session.tcp_enabled = false;
        session.update_preferred_transports();
        session.tcp_enabled = true;
        session.update_preferred_transports();
        assert_eq!(session.preferred_transports, [Utp, Tcp]);
    }

    #[test]
    fn unknown_entries_are_kept_in_the_file() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let file = folder.path().join(FILE_NAME);
        std::fs::write(&file, br#"{"gui-thing": [1], "peer-port": 5, "speed-limit-up": 7}"#)
            .expect("written");
        let mut settings = Settings::default();
        settings.load(&load_map(folder.path(), Map::new()));
        assert_eq!((settings.session.peer_port, settings.session.speed_limit_up), (5, 7));

        settings.session.peer_port = 6;
        let app = [("watch_dir", "/watch")].into_iter().collect();
        save_file(folder.path(), &settings, app);
        let map = load_map(folder.path(), [("watch_dir", "/other")].into_iter().collect());
        assert_eq!(map.value::<u16>("peer_port"), Some(6));
        assert_eq!(map.str("watch_dir"), Some("/watch"));
        let text = std::fs::read_to_string(&file).expect("saved");
        assert!(text.contains("\"gui-thing\""), "{text}");
        assert!(text.contains("\"peer-port\": 6"), "{text}");
    }

    #[test]
    fn passwords_are_never_saved_in_plain_text() {
        let rpc = loaded("rpc_password", "secret").rpc;
        assert!(password::matches(&rpc.password, "secret"));
        let again = loaded("rpc_password", rpc.password.clone()).rpc;
        assert_eq!(again.password, rpc.password);
        assert_eq!(loaded("rpc_url", "/x").rpc.url, "/x/");
        assert!(!loaded("rpc_bind_address", "unix:/run/x").rpc.whitelist_enabled);
    }

    #[test]
    fn scripts_need_a_path() {
        let mut session =
            SessionSettings { script_torrent_done_enabled: true, ..Default::default() };
        assert_eq!(session.script(Script::OnTorrentDone), None);
        session.script_torrent_done_filename = "/bin/true".to_owned();
        assert_eq!(session.script(Script::OnTorrentDone), Some("/bin/true"));
        assert_eq!(session.script(Script::OnTorrentAdded), None);
    }
}
