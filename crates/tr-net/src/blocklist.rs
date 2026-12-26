//! Lists of addresses that may not connect to us.
//!
//! The user puts text files into a folder. Each gets a `.bin` file with the same content in a
//! form that loads quickly. The C++ version writes and reads the same files.

use std::cell::OnceCell;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tr_base::net::{AddressExt, parse_address};
use tr_crypto::encoding::to_base64;
use tr_fs::file;

/// The start of a `.bin` file. Another version number means another format.
const HEADER: &[u8] = b"-tr-blocklist-file-format-v3-";
const EXTENSION: &str = "bin";
/// The list that is downloaded from the address in the settings.
const PRIMARY_LIST: &str = "blocklist.bin";

/// A type byte, three unused bytes and 16 address bytes. IPv4 only uses the first four of these.
const ADDRESS_LEN: usize = 20;
const TYPE_V4: u8 = 0;
const TYPE_V6: u8 = 1;

/// The first and last address of a range.
type Range = (IpAddr, IpAddr);

fn encode_address(address: IpAddr) -> [u8; ADDRESS_LEN] {
    let mut out = [0; ADDRESS_LEN];
    match address {
        IpAddr::V4(ip) => out[4..8].copy_from_slice(&ip.octets()),
        IpAddr::V6(ip) => {
            out[0] = TYPE_V6;
            out[4..].copy_from_slice(&ip.octets());
        }
    }
    out
}

fn decode_address(bytes: &[u8]) -> Option<IpAddr> {
    match *bytes.first()? {
        TYPE_V4 => Some(IpAddr::from(*bytes.get(4..)?.first_chunk::<4>()?)),
        TYPE_V6 => Some(IpAddr::from(*bytes.get(4..)?.first_chunk::<16>()?)),
        _ => None,
    }
}

fn encode(ranges: &[Range]) -> Vec<u8> {
    let mut out = HEADER.to_vec();
    for &(first, last) in ranges {
        out.extend(encode_address(first));
        out.extend(encode_address(last));
    }
    out
}

/// Returns `None` if the file has another format or is damaged.
fn decode(contents: &[u8]) -> Option<Vec<Range>> {
    let (records, rest) = contents.strip_prefix(HEADER)?.as_chunks::<{ 2 * ADDRESS_LEN }>();
    if !rest.is_empty() {
        return None;
    }
    let ranges: Vec<_> = records
        .iter()
        .map(|record| {
            let (first, last) = record.split_at(ADDRESS_LEN);
            Some((decode_address(first)?, decode_address(last)?))
        })
        .collect::<Option<_>>()?;
    // Looking up an address relies on the order.
    let is_valid =
        ranges.iter().all(|(first, last)| first <= last) && ranges.is_sorted_by(|a, b| a.1 < b.0);
    is_valid.then_some(ranges)
}

/// PeerGuardian format: `comment:1.2.3.4-1.2.3.255`
fn parse_peer_guardian(line: &str) -> Option<Range> {
    let (_, range) = line.split_once(':')?;
    let (first, last) = range.split_once('-')?;
    Some((parse_address(first.trim())?, parse_address(last.trim())?))
}

/// eMule format: `001.002.003.000 - 001.002.003.255 , 000 , comment`
fn parse_emule(line: &str) -> Option<Range> {
    let (first, rest) = line.split_once(" - ")?;
    let (last, _) = rest.split_once(" , ")?;
    Some((parse_address(first.trim())?, parse_address(last.trim())?))
}

/// CIDR notation: `1.2.3.0/24`
fn parse_cidr(line: &str) -> Option<Range> {
    let (address, bits) = line.split_once('/')?;
    let IpAddr::V4(address) = parse_address(address.trim())? else {
        return None;
    };
    let bits: u32 = bits.split_whitespace().next()?.parse().ok().filter(|bits| *bits <= 32)?;
    let host_mask = u32::MAX.checked_shr(bits).unwrap_or(0);
    let address = address.to_bits();
    let ip = |bits| IpAddr::V4(Ipv4Addr::from_bits(bits));
    Some((ip(address & !host_mask), ip(address | host_mask)))
}

fn parse_line(line: &str) -> Option<Range> {
    let range =
        parse_peer_guardian(line).or_else(|| parse_emule(line)).or_else(|| parse_cidr(line));
    range.filter(|(first, last)| first.family() == last.family())
}

/// Sorts ranges and joins those that overlap.
fn normalize(mut ranges: Vec<Range>) -> Vec<Range> {
    for (first, last) in &mut ranges {
        if first > last {
            std::mem::swap(first, last);
        }
    }
    ranges.sort_unstable();
    ranges.dedup_by(|next, kept| {
        let overlaps = next.0 <= kept.1;
        if overlaps {
            kept.1 = kept.1.max(next.1);
        }
        overlaps
    });
    ranges
}

/// Parses a list. Returns `None` if it has content but no valid line.
fn parse(text: &[u8]) -> Option<Vec<Range>> {
    let text = String::from_utf8_lossy(text);
    let mut ranges = Vec::new();
    let mut is_empty = true;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        is_empty = false;
        match parse_line(line) {
            Some(range) => ranges.push(range),
            None => {
                log::warn!("Couldn't parse line {}: {}", index + 1, to_base64(line.as_bytes()));
            }
        }
    }
    (is_empty || !ranges.is_empty()).then(|| normalize(ranges))
}

fn read_text(path: &Path) -> Option<Vec<Range>> {
    match fs::read(path) {
        Ok(text) => parse(&text),
        Err(error) => {
            log::warn!("Couldn't read '{}': {error}", path.display());
            None
        }
    }
}

fn log_count(path: &Path, count: usize) {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let noun = if count == 1 { "entry" } else { "entries" };
    log::info!("Blocklist '{name}' has {count} {noun}");
}

fn save(path: &Path, ranges: &[Range]) {
    match file::save(path, &encode(ranges)) {
        Ok(()) => log_count(path, ranges.len()),
        Err(error) => log::warn!("Couldn't save '{}': {error}", path.display()),
    }
}

/// One `.bin` file. It is only read when needed.
struct List {
    path: PathBuf,
    ranges: OnceCell<Vec<Range>>,
}

impl List {
    fn ranges(&self) -> &[Range] {
        self.ranges.get_or_init(|| {
            let contents = match fs::read(&self.path) {
                Ok(contents) => contents,
                Err(error) => {
                    log::warn!("Couldn't read '{}': {error}", self.path.display());
                    return Vec::new();
                }
            };
            if let Some(ranges) = decode(&contents) {
                log_count(&self.path, ranges.len());
                return ranges;
            }
            let source = self.path.with_extension("");
            if !source.exists() {
                return Vec::new();
            }
            let name = self.path.file_name().unwrap_or_default().to_string_lossy();
            log::info!("Rewriting old blocklist file {name} to new format");
            // An empty file is saved too, so that a bad list is not parsed at every start.
            let ranges = read_text(&source).unwrap_or_default();
            save(&self.path, &ranges);
            ranges
        })
    }

    fn contains(&self, address: IpAddr) -> bool {
        let ranges = self.ranges();
        let index = ranges.partition_point(|(_, last)| *last < address);
        ranges.get(index).is_some_and(|(first, _)| *first <= address)
    }
}

/// All lists of a folder.
#[derive(Default)]
pub struct Blocklists {
    folder: PathBuf,
    is_enabled: bool,
    lists: Vec<List>,
}

fn files_in(folder: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

fn is_binary(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == EXTENSION)
}

fn modified(path: &Path) -> io::Result<SystemTime> {
    path.metadata()?.modified()
}

impl Blocklists {
    /// Loads a folder, after updating the `.bin` files of lists that changed.
    #[must_use]
    pub fn load(folder: &Path, is_enabled: bool) -> Self {
        for source in files_in(folder).into_iter().filter(|path| !is_binary(path)) {
            let mut binary = source.clone().into_os_string();
            binary.push(".");
            binary.push(EXTENSION);
            let binary = PathBuf::from(binary);
            let is_current = match (modified(&source), modified(&binary)) {
                (Ok(source), Ok(binary)) => binary > source,
                _ => false,
            };
            if !is_current && let Some(ranges) = read_text(&source) {
                save(&binary, &ranges);
            }
        }
        let lists = files_in(folder)
            .into_iter()
            .filter(|path| is_binary(path))
            .map(|path| List { path, ranges: OnceCell::new() })
            .collect();
        Self { folder: folder.to_owned(), is_enabled, lists }
    }

    pub fn set_enabled(&mut self, is_enabled: bool) {
        self.is_enabled = is_enabled;
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lists.is_empty()
    }

    /// The number of ranges in all lists, whether they are enabled or not.
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.lists.iter().map(|list| list.ranges().len()).sum()
    }

    /// Whether an address is blocked.
    #[must_use]
    pub fn contains(&self, address: IpAddr) -> bool {
        self.is_enabled && self.lists.iter().any(|list| list.contains(address))
    }

    /// Replaces the downloaded list. Returns its number of ranges.
    ///
    /// Returns `None` and keeps the current list if the new one is unusable.
    pub fn update(&mut self, text: &[u8]) -> Option<usize> {
        let ranges = parse(text)?;
        let path = self.folder.join(PRIMARY_LIST);
        // The binary file must be newer than the text, so the text comes first.
        let source = path.with_extension("");
        if let Err(error) = file::save(&source, text) {
            log::warn!("Couldn't save '{}': {error}", source.display());
            return None;
        }
        save(&path, &ranges);
        let count = ranges.len();
        self.lists.retain(|list| list.path != path);
        self.lists.push(List { path, ranges: OnceCell::from(ranges) });
        Some(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "10.5.6.7/8\n\
        Austin Law Firm:216.16.1.144-216.16.1.151\n\
        Sargent Controls and Aerospace:216.19.18.0-216.19.18.255\n\
        Corel Corporation:216.21.157.192-216.21.157.223\n\
        Fox Speed Channel:216.79.131.192-216.79.131.223\n\
        IPv6 example:2001:db8::-2001:db8:ffff:ffff:ffff:ffff:ffff:ffff\n";

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("valid")
    }

    #[test]
    fn addresses_are_blocked() {
        let folder = tempfile::tempdir().expect("a folder");
        assert!(Blocklists::load(folder.path(), true).is_empty());
        fs::write(folder.path().join("level1"), LIST).expect("written");
        let mut lists = Blocklists::load(folder.path(), false);
        assert!(!lists.is_empty());
        assert_eq!(lists.rule_count(), 6);
        assert!(!lists.contains(ip("10.1.2.3")));
        lists.set_enabled(true);
        for (text, expected) in [
            ("0.0.0.1", false),
            ("10.1.2.3", true),
            ("216.16.1.143", false),
            ("216.16.1.144", true),
            ("216.16.1.148", true),
            ("216.16.1.151", true),
            ("216.16.1.152", false),
            ("217.0.0.1", false),
            ("255.0.0.1", false),
            ("2001:db8:dead:beef:dead:beef:dead:beef", true),
            ("2001:db8:ffff:ffff:ffff:ffff:ffff:fffe", true),
            ("fe80:1:1:1:1:1:1:1337", false),
            ("1::1", false),
            ("ffff::ffff", false),
        ] {
            assert_eq!(lists.contains(ip(text)), expected, "{text}");
        }
    }

    #[test]
    fn changed_files_are_loaded_again() {
        let folder = tempfile::tempdir().expect("a folder");
        let count = |text: &str| {
            fs::write(folder.path().join("level1"), text).expect("written");
            Blocklists::load(folder.path(), true).rule_count()
        };
        assert_eq!(count(LIST), 6);
        assert_eq!(count(""), 0);
        assert_eq!(
            count(&format!("# comment\n// comment\n{LIST}x:216.88.88.0-216.88.88.255\n")),
            7
        );
        assert_eq!(count("sdfsdjkfasfildbg\n"), 7, "a bad file does not replace the old one");
        assert_eq!(count(" \t\r\n\x0c\n"), 0);
    }

    #[test]
    fn the_downloaded_list_is_replaced() {
        let folder = tempfile::tempdir().expect("a folder");
        let mut lists = Blocklists::load(folder.path(), true);
        assert_eq!(lists.update(LIST.as_bytes()), Some(6));
        assert_eq!(lists.update(b"1.2.3.4/32\n"), Some(1));
        assert_eq!(lists.update(b"sdfsdjkfasfildbg\n"), None);
        assert_eq!(lists.rule_count(), 1);
        assert_eq!(Blocklists::load(folder.path(), true).rule_count(), 1);
        assert_eq!(lists.update(b""), Some(0));
        assert_eq!(lists.rule_count(), 0);
    }

    #[test]
    fn all_formats_are_understood() {
        let range = |first, last| Some((ip(first), ip(last)));
        assert_eq!(
            parse_line("001.002.003.000 - 001.002.003.255 , 000 , invalid ip"),
            range("1.2.3.0", "1.2.3.255")
        );
        assert_eq!(parse_line("a: b:1.2.3.4-1.2.3.9"), None);
        assert_eq!(parse_line("a:1.2.3.4-1.2.3.9"), range("1.2.3.4", "1.2.3.9"));
        assert_eq!(parse_line("a:1.2.3.4-::1"), None);
        assert_eq!(parse_line("1.2.3.4/32"), range("1.2.3.4", "1.2.3.4"));
        assert_eq!(parse_line("1.2.3.4/0"), range("0.0.0.0", "255.255.255.255"));
        assert_eq!(parse_line("1.2.3.4/33"), None);
        assert_eq!(parse_line("::1/64"), None);
    }

    #[test]
    fn overlapping_ranges_are_joined() {
        let ranges =
            parse(b"a:3.0.0.0-4.0.0.0\nb:1.0.0.0-3.5.0.0\nc:9.0.0.9-9.0.0.1\nd:9.0.0.2-9.0.0.3\n");
        let expected = [(ip("1.0.0.0"), ip("4.0.0.0")), (ip("9.0.0.1"), ip("9.0.0.9"))];
        assert_eq!(ranges.as_deref(), Some(&expected[..]));
    }

    #[test]
    fn binary_files_round_trip() {
        let ranges = parse(LIST.as_bytes()).expect("valid");
        let bytes = encode(&ranges);
        assert_eq!(bytes.len(), HEADER.len() + 6 * 40);
        assert_eq!(bytes[HEADER.len()..][..8], [0, 0, 0, 0, 10, 0, 0, 0]);
        assert_eq!(decode(&bytes), Some(ranges));
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode(b"-tr-blocklist-file-format-v2-"), None);
        let swapped = encode(&[(ip("2.0.0.0"), ip("1.0.0.0"))]);
        assert_eq!(decode(&swapped), None);
    }

    /// The C++ daemon made this file. Its unused bytes are not zero.
    #[test]
    fn files_from_the_cpp_version_are_read() {
        let ranges = decode(include_bytes!("blocklist/from_cpp.bin"));
        assert_eq!(ranges, parse(include_bytes!("blocklist/from_cpp.txt")));
        assert_eq!(ranges.map(|ranges| ranges.len()), Some(4));
    }

    #[test]
    fn damaged_files_are_rebuilt() {
        let folder = tempfile::tempdir().expect("a folder");
        fs::write(folder.path().join("level1"), LIST).expect("written");
        assert_eq!(Blocklists::load(folder.path(), true).rule_count(), 6);
        fs::write(folder.path().join("level1.bin"), "old format").expect("written");
        assert_eq!(Blocklists::load(folder.path(), true).rule_count(), 6);
        assert_eq!(Blocklists::load(folder.path(), true).rule_count(), 6);
    }
}
