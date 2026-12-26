//! Torrent files (BEP 3).

use std::ops::{Deref, DerefMut, Range};

use tr_base::block_info::BlockInfo;
use tr_base::strings::to_utf8;
use tr_base::types::{Sha1Digest, Timestamp, TrackerTier};
use tr_crypto::hash::{sha1, sha256};
use tr_variant::benc::{self, Parser, Token};

use crate::files::{NameRules, TorrentFiles, sanitize_path};
use crate::magnet::Magnet;

const MAX_DEPTH: usize = 31;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Benc(#[from] benc::Error),
    #[error("a torrent must be a dictionary")]
    NotADictionary,
    #[error("missing v1 metadata")]
    MissingPieces,
    #[error("invalid duplicate 'pieces'")]
    DuplicatePieces,
    #[error("invalid 'pieces' size: {0}")]
    PiecesSize(usize),
    #[error("invalid path []")]
    EmptyPath,
    #[error("duplicate path [{0}]")]
    DuplicatePath(String),
    #[error("invalid file size: {0}")]
    FileSize(i64),
    #[error("no files found")]
    NoFiles,
    #[error("invalid 'piece length': {0}")]
    PieceLength(i64),
    #[error("'pieces' and torrent size mismatch: {expected}, {actual}")]
    PieceCount { expected: u64, actual: usize },
    #[error("no info_dict found")]
    MissingInfo,
}

/// Everything known about a torrent.
///
/// For a magnet link only the [`Magnet`] part is set, until peers send the rest.
#[derive(Clone, Debug, Default)]
pub struct Metainfo {
    pub magnet: Magnet,
    pub files: TorrentFiles,
    pub block_info: BlockInfo,
    pub piece_hashes: Vec<Sha1Digest>,
    pub comment: String,
    pub creator: String,
    /// Set by some private trackers to give their torrents a different hash.
    pub source: String,
    pub date_created: Timestamp,
    pub is_private: bool,
    /// The torrent also has version 2 metadata, which is ignored.
    pub is_v2: bool,
    /// Where the info dictionary is in the torrent file. Peers can ask for these bytes.
    pub info_dict: Range<usize>,
}

impl Deref for Metainfo {
    type Target = Magnet;

    fn deref(&self) -> &Magnet {
        &self.magnet
    }
}

impl DerefMut for Metainfo {
    fn deref_mut(&mut self) -> &mut Magnet {
        &mut self.magnet
    }
}

impl From<Magnet> for Metainfo {
    fn from(magnet: Magnet) -> Self {
        Self {
            magnet,
            ..Self::default()
        }
    }
}

impl Metainfo {
    /// Whether the file list is known. It is not for a magnet link.
    #[must_use]
    pub fn has_files(&self) -> bool {
        !self.files.is_empty()
    }

    /// Reads a torrent file, or a magnet link that Transmission 3 saved as a torrent file.
    pub fn parse(input: &[u8]) -> Result<Self, Error> {
        let mut reader = Reader::default();
        let mut parser = Parser::new(input, MAX_DEPTH);
        while let Some((token, range)) = parser.next_token()? {
            reader.token(&token, range, input)?;
        }
        reader.finish()
    }
}

/// A key in each open container, from the outside in. Lists have `None`.
type Path<'a> = [Option<&'a [u8]>];

macro_rules! path {
    ($($key:pat),*) => { [$($key),*] };
}

#[derive(Default)]
struct Reader<'a> {
    metainfo: Metainfo,
    path: Vec<Option<&'a [u8]>>,
    is_dictionary: bool,
    tier: TrackerTier,
    piece_length: i64,
    /// The size of the only file, if the torrent has just one.
    length: i64,
    info_begin: Option<usize>,
    has_legacy_magnet_hash: bool,
    /// The file being read from the `files` list.
    file_path: Vec<String>,
    file_length: i64,
    /// Set for a second `files` list, which is ignored.
    ignore_files: bool,
}

const INFO: Option<&[u8]> = Some(b"info");
const FILES: Option<&[u8]> = Some(b"files");

impl<'a> Reader<'a> {
    fn token(&mut self, token: &Token<'a>, range: Range<usize>, input: &[u8]) -> Result<(), Error> {
        match token {
            Token::Key(key) => {
                if let Some(current) = self.path.last_mut() {
                    *current = Some(key);
                }
            }
            Token::Int(value) => self.int(*value),
            Token::Bytes(value) => self.bytes(value)?,
            Token::MapStart => {
                self.is_dictionary |= self.path.is_empty();
                if self.path[..] == [INFO] {
                    self.info_begin = Some(range.start);
                }
                self.path.push(None);
            }
            Token::MapEnd => {
                self.path.pop();
                match self.path[..] {
                    path![INFO] => self.finish_info(range.end, input)?,
                    path![INFO, FILES, None] if !self.ignore_files => self.finish_file()?,
                    _ => {}
                }
            }
            Token::ListStart => {
                match self.path[..] {
                    path![INFO, FILES] => {
                        self.ignore_files = !self.metainfo.files.is_empty();
                        self.reset_file();
                    }
                    // This spelling is preferred over `path`, which may not be UTF-8.
                    path![INFO, FILES, None, Some(b"path.utf-8")] => self.file_path.clear(),
                    _ => {}
                }
                self.path.push(None);
            }
            Token::ListEnd => {
                self.path.pop();
                if let path![Some(b"announce-list"), None] = self.path[..] {
                    self.tier += 1;
                }
            }
        }
        Ok(())
    }

    fn int(&mut self, value: i64) {
        match self.path[..] {
            path![Some(b"creation date")] | path![INFO, Some(b"creation date")] => {
                self.metainfo.date_created = value;
            }
            path![Some(b"piece length")] | path![INFO, Some(b"piece length")] => {
                self.piece_length = value;
            }
            path![INFO, Some(b"private")] => self.metainfo.is_private = value != 0,
            path![INFO, Some(b"length")] => self.length = value,
            path![INFO, Some(b"meta version")] => self.metainfo.is_v2 = value == 2,
            path![INFO, FILES, None, Some(b"length")] => self.file_length = value,
            _ => {}
        }
    }

    fn bytes(&mut self, value: &[u8]) -> Result<(), Error> {
        let path: &Path<'_> = &self.path;
        let metainfo = &mut self.metainfo;
        match path {
            path![Some(b"comment" | b"comment.utf-8")] => metainfo.comment = to_utf8(value),
            path![Some(b"created by" | b"created by.utf-8")] => metainfo.creator = to_utf8(value),
            // BitComet uses "publisher" for the same purpose.
            path![Some(b"source" | b"publisher" | b"publisher.utf-8")]
            | path![INFO, Some(b"source" | b"publisher" | b"publisher.utf-8")] => {
                metainfo.source = to_utf8(value);
            }
            path![Some(b"announce")] | path![Some(b"announce-list"), ..] => {
                if let Ok(announce) = std::str::from_utf8(value) {
                    metainfo.trackers.add_to_tier(announce, self.tier);
                }
            }
            path![Some(b"url-list")] | path![Some(b"url-list" | b"httpseeds"), None] => {
                if let Ok(url) = std::str::from_utf8(value) {
                    metainfo.add_webseed(url);
                }
            }
            path![INFO, Some(b"name" | b"name.utf-8")] => metainfo.name = to_utf8(value),
            path![INFO, Some(b"pieces")] => {
                if !metainfo.piece_hashes.is_empty() {
                    return Err(Error::DuplicatePieces);
                }
                let (hashes, rest) = value.as_chunks();
                if !rest.is_empty() {
                    return Err(Error::PiecesSize(value.len()));
                }
                metainfo.piece_hashes = hashes.to_vec();
            }
            path![INFO, FILES, None, Some(b"path" | b"path.utf-8"), None] => {
                self.file_path
                    .push(sanitize_path(&to_utf8(value), NameRules::ThisSystem));
            }
            // Transmission 3 saved magnet links like this.
            path![Some(b"magnet-info"), Some(b"display-name")] if metainfo.name.is_empty() => {
                metainfo.name = to_utf8(value);
            }
            path![Some(b"magnet-info"), Some(b"info_hash")] => {
                if let Ok(hash) = value.try_into() {
                    metainfo.info_hash = hash;
                    self.has_legacy_magnet_hash = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn reset_file(&mut self) {
        self.file_path.clear();
        self.file_length = 0;
    }

    fn finish_file(&mut self) -> Result<(), Error> {
        let parts: Vec<_> = self
            .file_path
            .iter()
            .map(String::as_str)
            .filter(|part| !part.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(Error::EmptyPath);
        }
        let size =
            u64::try_from(self.file_length).map_err(|_| Error::FileSize(self.file_length))?;
        self.metainfo.files.add(parts.join("/"), size);
        self.reset_file();
        Ok(())
    }

    fn finish_info(&mut self, end: usize, input: &[u8]) -> Result<(), Error> {
        let begin = self.info_begin.ok_or(Error::MissingInfo)?;
        let metainfo = &mut self.metainfo;
        if metainfo.piece_hashes.is_empty() {
            return Err(Error::MissingPieces);
        }
        if let Some(path) = metainfo.files.duplicate_path() {
            return Err(Error::DuplicatePath(path.to_owned()));
        }

        let root = sanitize_path(&metainfo.name, NameRules::ThisSystem);
        if !root.is_empty() {
            metainfo.files.prepend_folder(&root);
        }

        // The hash covers the original bytes: some torrents do not sort their keys.
        let info = &input[begin..end];
        metainfo.info_hash = sha1(&[info]);
        metainfo.info_hash_v2 = Some(sha256(&[info]));
        metainfo.info_dict = begin..end;
        Ok(())
    }

    fn finish(mut self) -> Result<Metainfo, Error> {
        if !self.is_dictionary {
            return Err(Error::NotADictionary);
        }
        let metainfo = &mut self.metainfo;
        if metainfo.info_dict.is_empty() {
            return if self.has_legacy_magnet_hash {
                Ok(self.metainfo)
            } else {
                Err(Error::MissingInfo)
            };
        }

        if metainfo.files.is_empty() && self.length != 0 && !metainfo.name.is_empty() {
            let size = u64::try_from(self.length).map_err(|_| Error::FileSize(self.length))?;
            metainfo
                .files
                .add(sanitize_path(&metainfo.name, NameRules::ThisSystem), size);
        }
        if metainfo.files.is_empty() {
            return Err(Error::NoFiles);
        }

        let piece_length = u32::try_from(self.piece_length)
            .ok()
            .filter(|length| *length != 0)
            .ok_or(Error::PieceLength(self.piece_length))?;
        let total_size = metainfo.files.iter().try_fold(0_u64, |sum, (_, size)| {
            sum.checked_add(size).ok_or(Error::FileSize(i64::MAX))
        })?;
        let expected = total_size.div_ceil(u64::from(piece_length));
        let actual = metainfo.piece_hashes.len();
        if expected != actual as u64 {
            return Err(Error::PieceCount { expected, actual });
        }
        metainfo.block_info = BlockInfo::new(total_size, piece_length);
        Ok(self.metainfo)
    }
}
