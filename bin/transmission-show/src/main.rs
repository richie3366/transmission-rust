//! Shows what is in a torrent file.

use std::fmt::Write;
use std::process::ExitCode;

use jiff::Timestamp as Time;
use jiff::tz::TimeZone;
use tr_base::error_text::describe;
use tr_base::types::Timestamp;
use tr_base::values::{Memory, Storage};
use tr_cli::{Program, err, out};
use tr_getopt::{Arg, Opt, Parsed, Parser};
use tr_metainfo::Metainfo;
use tr_metainfo::url::http_status_text;
use tr_net::web;
use tr_tracker::{SCRAPE_TIMEOUT, ScrapeRequest, ScrapeResponse, http};

const fn flag(
    id: char,
    long: &'static str,
    short: &'static str,
    description: &'static str,
) -> Opt<char> {
    Opt { id, long, short, description, arg: Arg::None }
}

const PROGRAM: Program<char> = Program {
    name: "transmission-show",
    usage: "Usage: transmission-show [options] <torrent-file>",
    options: &[
        flag('d', "header", "d", "Show only header section"),
        flag('i', "info", "i", "Show only info section"),
        flag('t', "trackers", "t", "Show only trackers section"),
        flag('f', "files", "f", "Show only file list"),
        flag('D', "no-header", "D", "Do not show header section"),
        flag('I', "no-info", "I", "Do not show info section"),
        flag('T', "no-trackers", "T", "Do not show trackers section"),
        flag('F', "no-files", "F", "Do not show files section"),
        flag('b', "bytes", "b", "Show file sizes in bytes"),
        flag('m', "magnet", "m", "Give a magnet link for the specified torrent"),
        flag(
            's',
            "scrape",
            "s",
            "Ask the torrent's trackers how many peers are in the torrent's swarm",
        ),
        flag('u', "unsorted", "u", "Do not sort files by name"),
        flag('V', "version", "V", "Show version number and exit"),
    ],
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Header,
    Info,
    Trackers,
    Files,
}

struct Options {
    file: Option<String>,
    sections: Vec<Section>,
    scrape: bool,
    show_magnet: bool,
    show_version: bool,
    unsorted: bool,
    in_bytes: bool,
}

fn parse_options(args: &[String]) -> Options {
    let mut options = Options {
        file: None,
        sections: vec![Section::Header, Section::Info, Section::Trackers, Section::Files],
        scrape: false,
        show_magnet: false,
        show_version: false,
        unsorted: false,
        in_bytes: false,
    };
    for parsed in Parser::new(PROGRAM.options, args) {
        let id = match parsed {
            Parsed::Option(id, _) => id,
            Parsed::Unknown(file) => {
                options.file = Some(file.to_owned());
                continue;
            }
            // No option here takes a value.
            Parsed::MissingArgument => continue,
        };
        let mut only = |section| options.sections = vec![section];
        match id {
            'd' => only(Section::Header),
            'i' => only(Section::Info),
            't' => only(Section::Trackers),
            'f' => only(Section::Files),
            'D' => options.sections.retain(|section| *section != Section::Header),
            'I' => options.sections.retain(|section| *section != Section::Info),
            'T' => options.sections.retain(|section| *section != Section::Trackers),
            'F' => options.sections.retain(|section| *section != Section::Files),
            'b' => options.in_bytes = true,
            'm' => options.show_magnet = true,
            's' => options.scrape = true,
            'u' => options.unsorted = true,
            'V' => options.show_version = true,
            _ => {}
        }
    }
    options
}

fn format_date(time: Timestamp) -> String {
    if time == 0 {
        return "Unknown".to_owned();
    }
    match Time::from_second(time) {
        Ok(time) => time.to_zoned(TimeZone::system()).strftime("%a %b %d %H:%M:%S %Y").to_string(),
        Err(_) => "Unknown".to_owned(),
    }
}

/// Writes one line. Writing to a string cannot fail.
macro_rules! line {
    ($out:expr) => { $out.push('\n') };
    ($out:expr, $($arg:tt)*) => {{ let _ = writeln!($out, $($arg)*); }};
}

fn show_info(out: &mut String, metainfo: &Metainfo) {
    line!(out, "GENERAL\n");
    line!(out, "  Name: {}", metainfo.name);
    if !metainfo.piece_hashes.is_empty() {
        line!(out, "  Hash v1: {}", metainfo.info_hash_string());
    }
    if let Some(hash) = metainfo.info_hash_v2_string().filter(|_| metainfo.is_v2) {
        line!(out, "  Hash v2: {hash}");
    }
    let creator = if metainfo.creator.is_empty() { "Unknown" } else { &metainfo.creator };
    line!(out, "  Created by: {creator}");
    line!(out, "  Created on: {}\n", format_date(metainfo.date_created));
    if !metainfo.comment.is_empty() {
        line!(out, "  Comment: {}", metainfo.comment);
    }
    if !metainfo.source.is_empty() {
        line!(out, "  Source: {}", metainfo.source);
    }
    let block_info = &metainfo.block_info;
    line!(out, "  Piece Count: {}", block_info.piece_count());
    let piece_size = Memory::from_base(block_info.standard_piece_size().into());
    line!(out, "  Piece Size: {piece_size}");
    line!(out, "  Total Size: {}", Storage::from_base(block_info.total_size()));
    let privacy = if metainfo.is_private { "Private" } else { "Public" };
    line!(out, "  Privacy: {privacy} torrent");
}

fn show_trackers(out: &mut String, metainfo: &Metainfo) {
    line!(out, "\nTRACKERS");
    for (i, tier) in metainfo.trackers.tiers().enumerate() {
        line!(out, "\n  Tier #{}", i + 1);
        for tracker in tier {
            line!(out, "  {}", tracker.announce);
        }
    }
    if !metainfo.webseeds.is_empty() {
        line!(out, "\nWEBSEEDS\n");
        for webseed in &metainfo.webseeds {
            line!(out, "  {webseed}");
        }
    }
}

fn show_files(out: &mut String, metainfo: &Metainfo, options: &Options) {
    let mut files: Vec<_> = metainfo.files.iter().collect();
    if options.in_bytes {
        if !options.unsorted {
            files.sort_by_key(|(path, _)| *path);
        }
        for (path, size) in files {
            line!(out, "{size} {path}");
        }
        return;
    }

    line!(out, "\nFILES\n");
    let mut lines: Vec<_> = files
        .into_iter()
        .map(|(path, size)| format!("  {path} ({})", Storage::from_base(size)))
        .collect();
    if !options.unsorted {
        lines.sort();
    }
    for text in lines {
        line!(out, "{text}");
    }
}

/// Asks each tracker for the number of peers.
fn scrape(metainfo: &Metainfo) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            err!("ERROR: {}\n", describe(&error));
            return ExitCode::FAILURE;
        }
    };
    let client = web::Client::new(web::Options::default());
    for scrape_url in metainfo.trackers.iter().filter_map(|tracker| tracker.scrape.clone()) {
        let request = ScrapeRequest { scrape_url, info_hashes: vec![metainfo.info_hash] };
        let url = http::scrape_url(&request);
        out!("{url} ... ");
        let page = web::Request { timeout: SCRAPE_TIMEOUT, ..web::Request::new(url) };
        let page = runtime.block_on(client.fetch(page));
        if page.status != 200 {
            let text = http_status_text(page.status);
            out!("error: unexpected response {} '{text}'\n", page.status);
            continue;
        }
        let mut response = ScrapeResponse::new(&request);
        http::parse_scrape(&page.body, &mut response);
        match response.rows.first() {
            Some(row) if row.seeders.is_some() || row.leechers.is_some() => {
                let (seeders, leechers) = (row.seeders.unwrap_or(-1), row.leechers.unwrap_or(-1));
                out!("{seeders} seeders, {leechers} leechers\n");
            }
            _ => out!("no match\n"),
        }
    }
    out!("\n");
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args = PROGRAM.start();
    let options = parse_options(&args);
    if options.show_version {
        return PROGRAM.show_version();
    }
    let Some(file) = &options.file else {
        return PROGRAM.fail_with_usage("No torrent file specified.");
    };

    let metainfo = std::fs::read(file)
        .map_err(|error| describe(&error))
        .and_then(|contents| Metainfo::parse(&contents).map_err(|error| error.to_string()));
    let metainfo = match metainfo {
        Ok(metainfo) => metainfo,
        Err(message) => {
            err!("Error parsing torrent file '{file}': {message}\n");
            return ExitCode::FAILURE;
        }
    };

    let mut out = String::new();
    if options.show_magnet {
        out += &metainfo.link();
    } else {
        for section in &options.sections {
            match section {
                Section::Header => line!(out, "Name: {}\nFile: {file}\n", metainfo.name),
                _ if options.scrape => {}
                Section::Info => show_info(&mut out, &metainfo),
                Section::Trackers => show_trackers(&mut out, &metainfo),
                Section::Files => show_files(&mut out, &metainfo, &options),
            }
        }
    }
    if options.scrape && !options.show_magnet {
        out!("{out}");
        return scrape(&metainfo);
    }
    out!("{out}\n");
    ExitCode::SUCCESS
}
