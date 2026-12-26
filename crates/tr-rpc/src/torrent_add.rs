//! `torrent_add`: adds a torrent.

use std::path::{Path, PathBuf};

use tr_base::types::{FileIndex, Priority};
use tr_core::session::{AddError, AddOptions, Session, Source};
use tr_crypto::encoding::from_base64;
use tr_metainfo::url::Url;
use tr_net::web;
use tr_variant::json_rpc::ErrorCode;
use tr_variant::{Map, Variant};

use crate::dispatch::{Failure, Hook, HookEvent, Outcome, Reply, http_failure};
use crate::torrent_fields::describe;
use crate::torrent_set::parse_labels;

const HTTP_OK: u16 = 200;
/// How FTP servers report success.
const FTP_OK: u16 = 221;

fn is_web_url(text: &str) -> bool {
    Url::parse(text).is_some_and(|url| matches!(url.scheme, "http" | "https" | "ftp" | "sftp"))
}

fn parse_options(params: &Map) -> Result<AddOptions, Failure> {
    let files = |key| -> Vec<FileIndex> {
        let files = params.list(key).unwrap_or_default().iter();
        files.filter_map(Variant::as_i64).filter_map(|file| file.try_into().ok()).collect()
    };
    let mut options = AddOptions {
        labels: parse_labels(params.list("labels").unwrap_or_default())?,
        priority: params.value("bandwidth_priority").and_then(Priority::from_i64),
        unwanted_files: files("files_unwanted"),
        wanted_files: files("files_wanted"),
        low_files: files("priority_low"),
        normal_files: files("priority_normal"),
        high_files: files("priority_high"),
        ..AddOptions::default()
    };
    if let Some(folder) = params.str("download_dir").filter(|folder| !folder.is_empty()) {
        if !Path::new(folder).is_absolute() {
            let message = "download directory path is not absolute";
            return Err(Failure::new(ErrorCode::PathNotAbsolute, message));
        }
        options.forced.download_dir = Some(PathBuf::from(folder));
    }
    options.forced.is_paused = params.value("paused");
    options.forced.peer_limit = params.value("peer_limit");
    options.forced.is_sequential = params.value("sequential_download");
    options.forced.sequential_from = params.value("sequential_download_from_piece");
    Ok(options)
}

fn add(
    session: &mut Session,
    hook: &Hook,
    source: Result<Source, AddError>,
    options: &AddOptions,
    failure: ErrorCode,
) -> Outcome {
    const FIELDS: [&str; 3] = ["id", "name", "hash_string"];
    let (key, id) = match source.and_then(|source| session.add(source, options)) {
        Ok(id) => {
            hook.call(HookEvent::TorrentAdded(id));
            ("torrent_added", id)
        }
        Err(AddError::Duplicate(id)) => ("torrent_duplicate", id),
        Err(AddError::Invalid(error)) => {
            log::debug!("Couldn't add a torrent: {error}");
            return Err(failure.into());
        }
    };
    let mut result = Map::new();
    result.insert(key, describe(session, id, &FIELDS));
    Ok(result)
}

pub(crate) fn run(session: &mut Session, hook: &Hook, params: &Map, reply: Reply) {
    let name = params.str("filename").unwrap_or_default();
    let encoded = params.str("metainfo").unwrap_or_default();
    if name.is_empty() && encoded.is_empty() {
        let message = "no filename or metainfo specified";
        reply.send(Err(Failure::new(ErrorCode::InvalidParams, message)));
        return;
    }
    let options = match parse_options(params) {
        Ok(options) => options,
        Err(failure) => {
            reply.send(Err(failure));
            return;
        }
    };
    if !is_web_url(name) {
        let source = if name.is_empty() {
            Source::from_contents(from_base64(encoded.as_bytes()))
        } else if Path::new(name).exists() {
            Source::from_file(Path::new(name))
        } else {
            Source::from_magnet(name)
        };
        reply.send(add(session, hook, source, &options, ErrorCode::UnrecognizedInfo));
        return;
    }

    let cookies = params.str("cookies").filter(|cookies| !cookies.is_empty()).map(str::to_owned);
    let request = web::Request { cookies, ..web::Request::new(name) };
    let (web, hook) = (session.web(), hook.clone());
    session.run_after(async move { web.fetch(request).await }, move |session, response| {
        reply.send(match response.status {
            HTTP_OK | FTP_OK => {
                let source = Source::from_contents(response.body);
                add(session, &hook, source, &options, ErrorCode::CorruptTorrent)
            }
            status => Err(http_failure("fetch torrent", status)),
        });
    });
}
