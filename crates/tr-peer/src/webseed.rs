//! Downloads from a web server that has the files of a torrent
//! ([BEP 19](https://www.bittorrent.org/beps/bep_0019.html)).
//!
//! This decides what to fetch, and splits the answers into blocks. The caller does the HTTP part.

use std::collections::{HashMap, VecDeque};
use std::ops::{Range, RangeInclusive};

use tr_base::block_info::BlockInfo;
use tr_base::types::{BlockIndex, ByteIndex, Timestamp};
use tr_metainfo::url::percent_encode_path;

const MAX_TASKS: usize = 4;
/// Large requests are more efficient.
const BLOCKS_PER_TASK: usize = 64;
/// After this many failures in a row, the server gets a rest.
const MAX_FAILURES: usize = 4;
const REST_SECONDS: Timestamp = 120;

/// The HTTP status of an answer to a request for a part of a file.
pub const PARTIAL_CONTENT: u16 = 206;

/// The place of a byte in the files of a torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePosition {
    /// The path within the torrent.
    pub path: String,
    pub offset: u64,
    pub file_size: u64,
}

pub trait Torrent {
    fn block_info(&self) -> &BlockInfo;
    fn has_block(&self, block: BlockIndex) -> bool;
    fn file_position(&self, byte: ByteIndex) -> Option<FilePosition>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskId(u64);

/// An HTTP request that the caller has to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetch {
    pub task: TaskId,
    pub url: String,
    pub range: RangeInclusive<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Block {
        block: BlockIndex,
        data: Vec<u8>,
    },
    /// These blocks will not arrive.
    Rejected(Range<BlockIndex>),
}

/// Fetches consecutive blocks. They may be in several files, which takes one request for each.
struct Task {
    blocks: Range<BlockIndex>,
    /// The start of a block that is not complete yet.
    data: Vec<u8>,
    /// How many bytes the current request asks for.
    requested: u64,
}

pub struct Webseed {
    url: String,
    tasks: HashMap<TaskId, Task>,
    last_task: u64,
    failures: usize,
    resting_until: Timestamp,
    is_banned: bool,
    /// Whether the last answer was good.
    is_working: bool,
    fetches: VecDeque<Fetch>,
    events: VecDeque<Event>,
}

impl Webseed {
    #[must_use]
    pub fn new(url: String) -> Self {
        Self {
            url,
            tasks: HashMap::new(),
            last_task: 0,
            failures: 0,
            resting_until: 0,
            is_banned: false,
            is_working: false,
            fetches: VecDeque::new(),
            events: VecDeque::new(),
        }
    }

    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    #[must_use]
    pub fn is_downloading(&self) -> bool {
        !self.tasks.is_empty()
    }

    /// Whether the server has shown that it has the torrent. Many addresses in old torrents are
    /// dead.
    #[must_use]
    pub fn is_working(&self) -> bool {
        self.is_working && !self.is_banned
    }

    /// How many more tasks to start now, and how many blocks to choose for all of them.
    #[must_use]
    pub fn wanted(&self, now: Timestamp) -> (usize, usize) {
        if self.is_banned || self.resting_until > now {
            return (0, 0);
        }
        // One request is enough to find out whether the server works again.
        let max = if self.failures > 0 { 1 } else { MAX_TASKS };
        let count = max.saturating_sub(self.tasks.len());
        (count, count * BLOCKS_PER_TASK)
    }

    pub fn start(&mut self, blocks: Range<BlockIndex>, torrent: &impl Torrent) {
        if blocks.is_empty() || self.is_banned {
            return;
        }
        self.last_task += 1;
        let task = Task { blocks, data: Vec::new(), requested: 0 };
        self.fetch_next(TaskId(self.last_task), task, torrent);
    }

    /// Stops using this server, because it has sent bad data.
    pub fn ban(&mut self) {
        self.is_banned = true;
        self.stop();
    }

    /// Gives up all tasks. Answers that arrive later are ignored.
    pub fn stop(&mut self) {
        self.fetches.clear();
        for (_, task) in self.tasks.drain() {
            self.events.push_back(Event::Rejected(task.blocks));
        }
    }

    pub fn next_fetch(&mut self) -> Option<Fetch> {
        self.fetches.pop_front()
    }

    pub fn next_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    fn fetch_next(&mut self, id: TaskId, mut task: Task, torrent: &impl Torrent) {
        let info = torrent.block_info();
        let start = info.block_loc(task.blocks.start).byte + task.data.len() as u64;
        let end = info.byte_span_for_block(task.blocks.end - 1).end;
        let position = torrent.file_position(start);
        let Some(position) = position.filter(|at| at.offset < at.file_size && start < end) else {
            self.events.push_back(Event::Rejected(task.blocks));
            return;
        };
        task.requested = (position.file_size - position.offset).min(end - start);
        // Without a slash, the address is that of the only file.
        let mut url = self.url.clone();
        if url.ends_with('/') {
            url.push_str(&percent_encode_path(&position.path));
        }
        let range = position.offset..=position.offset + task.requested - 1;
        self.fetches.push_back(Fetch { task: id, url, range });
        self.tasks.insert(id, task);
    }

    /// Takes the answer to a [`Fetch`].
    pub fn on_fetched(
        &mut self,
        id: TaskId,
        status: u16,
        body: &[u8],
        torrent: &impl Torrent,
        now: Timestamp,
    ) {
        let Some(mut task) = self.tasks.remove(&id) else {
            return;
        };
        // An empty answer would otherwise be requested again and again.
        if status != PARTIAL_CONTENT || body.is_empty() {
            log::debug!("{}: the answer has status {status}", self.url);
            self.failures += 1;
            self.is_working = false;
            if self.failures >= MAX_FAILURES {
                self.resting_until = now + REST_SECONDS;
            }
            self.events.push_back(Event::Rejected(task.blocks));
            return;
        }
        self.failures = 0;
        self.is_working = true;

        // Servers may send more than was asked for.
        let len = usize::try_from(task.requested).map_or(body.len(), |len| len.min(body.len()));
        task.data.extend_from_slice(&body[..len]);
        let mut rest = &task.data[..];
        while !task.blocks.is_empty() {
            let block = task.blocks.start;
            let size = torrent.block_info().block_size(block) as usize;
            let Some((data, after)) = rest.split_at_checked(size) else {
                break;
            };
            if !torrent.has_block(block) {
                self.events.push_back(Event::Block { block, data: data.to_vec() });
            }
            rest = after;
            task.blocks.start += 1;
        }
        task.data = rest.to_vec();
        if !task.blocks.is_empty() {
            self.fetch_next(id, task, torrent);
        }
    }
}

#[cfg(test)]
mod tests {
    use tr_base::block_info::BLOCK_SIZE;

    use super::*;

    const BLOCK: u64 = BLOCK_SIZE as u64;

    struct Fake {
        info: BlockInfo,
        files: Vec<(&'static str, u64)>,
        blocks: Vec<BlockIndex>,
    }

    impl Fake {
        fn new(files: &[(&'static str, u64)]) -> Self {
            let total_size = files.iter().map(|(_, size)| size).sum();
            let info = BlockInfo::new(total_size, BLOCK_SIZE * 4);
            Self { info, files: files.to_vec(), blocks: Vec::new() }
        }
    }

    impl Torrent for Fake {
        fn block_info(&self) -> &BlockInfo {
            &self.info
        }
        fn has_block(&self, block: BlockIndex) -> bool {
            self.blocks.contains(&block)
        }
        fn file_position(&self, byte: ByteIndex) -> Option<FilePosition> {
            let mut offset = byte;
            for (path, file_size) in &self.files {
                if offset < *file_size {
                    let (path, file_size) = ((*path).to_owned(), *file_size);
                    return Some(FilePosition { path, offset, file_size });
                }
                offset -= file_size;
            }
            None
        }
    }

    fn answer(webseed: &mut Webseed, torrent: &Fake, extra: usize) -> Fetch {
        let fetch = webseed.next_fetch().expect("a request");
        let len = usize::try_from(fetch.range.end() - fetch.range.start() + 1).expect("small");
        webseed.on_fetched(fetch.task, 206, &vec![7; len + extra], torrent, 0);
        fetch
    }

    fn events(webseed: &mut Webseed) -> Vec<String> {
        std::iter::from_fn(|| webseed.next_event())
            .map(|event| match event {
                Event::Block { block, data } => format!("{block}: {}", data.len()),
                Event::Rejected(blocks) => format!("{blocks:?} rejected"),
            })
            .collect()
    }

    #[test]
    fn blocks_are_fetched_across_files() {
        let mut torrent = Fake::new(&[
            ("a/one #2?", BLOCK + 100),
            ("a/empty", 0),
            ("a/é", 50),
            ("a/last", BLOCK),
        ]);
        torrent.blocks = vec![0];
        let mut webseed = Webseed::new("http://x/y/".to_owned());
        webseed.start(0..3, &torrent);
        assert!(webseed.is_downloading());

        let first = answer(&mut webseed, &torrent, 1000);
        assert_eq!(first.url, "http://x/y/a/one%20%232%3F");
        assert_eq!(first.range, 0..=BLOCK + 99);
        assert_eq!(answer(&mut webseed, &torrent, 0).url, "http://x/y/a/%C3%A9");
        assert_eq!(events(&mut webseed), [""; 0]);
        assert_eq!(answer(&mut webseed, &torrent, 0).range, 0..=BLOCK - 1);
        assert_eq!(events(&mut webseed), ["1: 16384", "2: 150"]);
        assert!(!webseed.is_downloading());
    }

    #[test]
    fn short_answers_are_continued() {
        let torrent = Fake::new(&[("file", 2 * BLOCK)]);
        let mut webseed = Webseed::new("http://x/other-name".to_owned());
        webseed.start(0..2, &torrent);
        let first = webseed.next_fetch().expect("a request");
        assert_eq!(first.url, "http://x/other-name");
        webseed.on_fetched(first.task, 206, &vec![0; 20_000], &torrent, 0);
        assert_eq!(events(&mut webseed), ["0: 16384"]);
        let second = answer(&mut webseed, &torrent, 0);
        assert_eq!(second.range, 20_000..=2 * BLOCK - 1);
        assert_eq!(events(&mut webseed), ["1: 16384"]);
    }

    #[test]
    fn failing_servers_get_a_rest() {
        let torrent = Fake::new(&[("file", 1000 * BLOCK)]);
        let mut webseed = Webseed::new("http://x/".to_owned());
        assert_eq!(webseed.wanted(0), (4, 256));
        for (status, body) in [(404, &b"x"[..]), (200, b"x"), (0, b""), (206, b"")] {
            assert_ne!(webseed.wanted(0), (0, 0));
            webseed.start(5..10, &torrent);
            let fetch = webseed.next_fetch().expect("a request");
            webseed.on_fetched(fetch.task, status, body, &torrent, 0);
            assert_eq!(events(&mut webseed), ["5..10 rejected"]);
        }
        assert_eq!(webseed.wanted(REST_SECONDS - 1), (0, 0));
        assert_eq!(webseed.wanted(REST_SECONDS), (1, 64));
        webseed.start(5..10, &torrent);
        answer(&mut webseed, &torrent, 0);
        assert_eq!(webseed.wanted(REST_SECONDS), (4, 256));
    }

    #[test]
    fn stopped_tasks_ignore_answers() {
        let torrent = Fake::new(&[("file", 1000 * BLOCK)]);
        let mut webseed = Webseed::new("http://x/".to_owned());
        webseed.start(0..5, &torrent);
        let fetch = webseed.next_fetch().expect("a request");
        webseed.ban();
        assert_eq!(events(&mut webseed), ["0..5 rejected"]);
        webseed.on_fetched(fetch.task, 206, &[0; 100], &torrent, 0);
        webseed.start(0..5, &torrent);
        assert_eq!(events(&mut webseed), [""; 0]);
        assert_eq!(webseed.wanted(0), (0, 0));
        assert_eq!(webseed.next_fetch(), None);
    }
}
