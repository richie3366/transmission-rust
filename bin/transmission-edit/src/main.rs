//! Changes the trackers and source of torrent files.

use std::path::Path;
use std::process::ExitCode;

use tr_cli::{Program, out};
use tr_getopt::{Arg, Opt, Parsed, Parser};
use tr_metainfo::raw::RawTorrent;
use tr_variant::Variant;

const PROGRAM: Program<char> = Program {
    name: "transmission-edit",
    usage: "Usage: transmission-edit [options] torrent-file(s)",
    options: &[
        Opt {
            id: 'a',
            long: "add",
            short: "a",
            description: "Add a tracker's announce URL",
            arg: Arg::Required("<url>"),
        },
        Opt {
            id: 'd',
            long: "delete",
            short: "d",
            description: "Delete a tracker's announce URL",
            arg: Arg::Required("<url>"),
        },
        Opt {
            id: 'r',
            long: "replace",
            short: "r",
            description: "Search and replace a substring in the announce URLs",
            arg: Arg::Required("<old> <new>"),
        },
        Opt {
            id: 's',
            long: "source",
            short: "s",
            description: "Set the source",
            arg: Arg::Required("<source>"),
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
    files: Vec<String>,
    add: Option<String>,
    delete: Option<String>,
    replace: Option<(String, String)>,
    source: Option<String>,
    show_version: bool,
}

/// `None` if an argument is missing.
fn parse_options(args: &[String]) -> Option<Options> {
    let mut options = Options::default();
    let mut parser = Parser::new(PROGRAM.options, args);
    while let Some(parsed) = parser.next() {
        match parsed {
            Parsed::Unknown(file) => options.files.push(file.to_owned()),
            Parsed::MissingArgument => return None,
            Parsed::Option(id, value) => {
                let value = value.unwrap_or_default().to_owned();
                match id {
                    'a' => options.add = Some(value),
                    'd' => options.delete = Some(value),
                    's' => options.source = Some(value),
                    'V' => options.show_version = true,
                    // This option takes two values.
                    'r' => match parser.next() {
                        Some(Parsed::Unknown(new)) => {
                            options.replace = Some((value, new.to_owned()));
                        }
                        _ => return None,
                    },
                    _ => {}
                }
            }
        }
    }
    Some(options)
}

/// The tracker entries of a torrent, kept as they are so that unusual ones survive.
struct Trackers {
    announce: Option<String>,
    /// Tiers that hold URLs.
    list: Option<Vec<Variant>>,
}

impl Trackers {
    fn read(torrent: &RawTorrent) -> Self {
        Self {
            announce: torrent.get("announce").and_then(|value| value.as_str().map(str::to_owned)),
            list: match torrent.get("announce-list") {
                Some(Variant::List(list)) => Some(list),
                _ => None,
            },
        }
    }

    fn write(self, torrent: &mut RawTorrent) {
        match self.announce {
            Some(announce) => torrent.set("announce", &announce.into()),
            None => torrent.remove("announce"),
        }
        match self.list {
            Some(list) => torrent.set("announce-list", &Variant::List(list)),
            None => torrent.remove("announce-list"),
        }
    }

    fn remove(&mut self, url: &str) -> bool {
        let mut changed = false;
        if self.announce.as_deref() == Some(url) {
            out!("\tRemoved '{url}' from 'announce'\n");
            self.announce = None;
            changed = true;
        }

        if let Some(list) = &mut self.list {
            let mut number = 1;
            list.retain_mut(|tier| {
                let Some(urls) = tier.as_list_mut() else {
                    number += 1;
                    return true;
                };
                urls.retain(|item| {
                    let is_match = item.as_str() == Some(url);
                    if is_match {
                        out!("\tRemoved '{url}' from 'announce-list' tier #{number}\n");
                        changed = true;
                    }
                    !is_match
                });
                if urls.is_empty() {
                    out!("\tNo URLs left in tier #{number}... removing tier\n");
                    return false;
                }
                number += 1;
                true
            });
            if list.is_empty() {
                out!("\tNo tiers left... removing announce-list\n");
                self.list = None;
            }
        }

        // Older clients read only `announce`, so another tracker takes its place.
        if changed && self.announce.is_none() {
            let first = self
                .list
                .as_ref()
                .and_then(|list| list.first()?.as_list()?.first()?.as_str())
                .map(str::to_owned);
            if let Some(first) = first {
                out!("\tAdded '{first}' to announce\n");
                self.announce = Some(first);
            }
        }
        changed
    }

    fn add(&mut self, url: &str) -> bool {
        if self.announce.is_none() && self.list.is_none() {
            out!("\tAdded '{url}' in 'announce'\n");
            self.announce = Some(url.to_owned());
            return true;
        }

        let mut changed = false;
        let list = self.list.get_or_insert_with(|| {
            changed = self.announce.is_some();
            self.announce.iter().map(|old| Variant::from(vec![old.as_str()])).collect()
        });
        let is_listed = list
            .iter()
            .filter_map(Variant::as_list)
            .flatten()
            .any(|item| item.as_str() == Some(url));
        if !is_listed {
            list.push(vec![url].into());
            out!("\tAdded '{url}' to 'announce-list' tier #{}\n", list.len());
            changed = true;
        }
        changed
    }

    fn replace(&mut self, old: &str, new: &str) -> bool {
        // Searching for nothing would match everywhere.
        if old.is_empty() {
            return false;
        }
        let mut changed = false;
        if let Some(announce) = self.announce.as_mut().filter(|url| url.contains(old)) {
            let replaced = announce.replace(old, new);
            out!("\tReplaced in 'announce': '{announce}' --> '{replaced}'\n");
            *announce = replaced;
            changed = true;
        }
        for (i, tier) in self.list.iter_mut().flatten().enumerate() {
            for item in tier.as_list_mut().into_iter().flatten() {
                if let Some(url) = item.as_str().filter(|url| url.contains(old)) {
                    let replaced = url.replace(old, new);
                    out!(
                        "\tReplaced in 'announce-list' tier #{}: '{url}' --> '{replaced}'\n",
                        i + 1
                    );
                    *item = replaced.into();
                    changed = true;
                }
            }
        }
        changed
    }
}

fn set_source(torrent: &mut RawTorrent, source: &str) -> bool {
    let current = torrent.get("source");
    match current.as_ref().and_then(Variant::as_str) {
        Some(current) if current == source => return false,
        Some(current) => out!("\tUpdated source: '{current}' -> '{source}'\n"),
        None => out!("\tAdded '{source}' as source\n"),
    }
    torrent.set("source", &source.into());
    true
}

/// Returns whether the file was changed, or a message for the user.
fn edit(path: &Path, options: &Options) -> Result<bool, String> {
    let read_error = |text: &str| format!("Error reading file: {text}");
    let contents = std::fs::read(path).map_err(|error| {
        let text = tr_base::error_text::describe(&error);
        read_error(text.rsplit_once(" (").map_or(&text, |(text, _)| text))
    })?;
    let mut torrent =
        RawTorrent::parse(&contents).map_err(|error| read_error(&error.to_string()))?;

    let mut trackers = Trackers::read(&torrent);
    let mut changed = false;
    if let Some(url) = &options.delete {
        changed |= trackers.remove(url);
    }
    if let Some(url) = &options.add {
        changed |= trackers.add(url);
    }
    if let Some((old, new)) = &options.replace {
        changed |= trackers.replace(old, new);
    }
    if changed {
        trackers.write(&mut torrent);
    }
    if let Some(source) = &options.source {
        changed |= set_source(&mut torrent, source);
    }

    if changed {
        tr_fs::file::save(path, &torrent.to_bytes()).map_err(|error| {
            format!("Error saving file: {}", tr_base::error_text::describe(&error))
        })?;
    }
    Ok(changed)
}

fn main() -> ExitCode {
    let args = PROGRAM.start();
    let Some(options) = parse_options(&args) else { return ExitCode::FAILURE };
    if options.show_version {
        return PROGRAM.show_version();
    }
    if options.files.is_empty() {
        return PROGRAM.fail_with_usage("No torrent files specified.");
    }
    if options.add.is_none()
        && options.delete.is_none()
        && options.replace.is_none()
        && options.source.is_none()
    {
        return PROGRAM.fail_with_usage("Must specify -a, -d, -r or -s");
    }

    let mut count = 0;
    for file in &options.files {
        out!("{file}\n");
        match edit(Path::new(file), &options) {
            Ok(changed) => count += u32::from(changed),
            Err(message) => out!("\t{message}\n"),
        }
    }
    out!("Changed {count} files\n");
    ExitCode::SUCCESS
}
