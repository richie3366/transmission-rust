//! Checks the files of torrents in a thread of its own.

use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tr_base::block_info::BlockInfo;
use tr_base::types::{PieceIndex, Priority, Sha1Digest, TorrentId};
use tr_crypto::hash::Sha1;
use tr_fs::file::{open_sequential, read_exact_at};
use tr_fs::torrent_files;
use tr_metainfo::TorrentFiles;

const BUFFER_LEN: usize = 256 * 1024;

/// What to check.
pub struct Job {
    pub torrent: TorrentId,
    /// Different for each job. News may still be on its way when a job ends.
    pub number: u64,
    pub priority: Priority,
    pub block_info: BlockInfo,
    pub piece_hashes: Arc<[Sha1Digest]>,
    pub files: TorrentFiles,
    /// Where the files may be, the best place first.
    pub folders: Vec<PathBuf>,
}

/// News about a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Started,
    Piece { piece: PieceIndex, is_good: bool },
    Done,
}

/// Gets the torrent, the number of the job, and the news.
type Sink = Box<dyn Fn(TorrentId, u64, Event) + Send>;

#[derive(Default)]
struct State {
    waiting: Vec<Job>,
    current: Option<(TorrentId, Arc<AtomicBool>)>,
    /// How long to rest in each second.
    rest: Duration,
    is_closing: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    has_changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.has_changed.wait(state).unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Verifier {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Verifier {
    /// Starts the thread, which passes its news to `sink`. This must not call the verifier.
    #[must_use]
    pub fn new(sink: impl Fn(TorrentId, u64, Event) + Send + 'static) -> Self {
        let shared = Arc::new(Shared::default());
        let for_thread = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("verify".to_owned())
            .spawn(move || run(&for_thread, &(Box::new(sink) as Sink)))
            .inspect_err(|error| log::error!("Couldn't start a thread: {error}"));
        Self { shared, thread: thread.ok() }
    }

    /// Sets how many milliseconds of each second to rest, which leaves the disk to others.
    pub fn set_rest(&self, milliseconds: u64) {
        self.shared.lock().rest = Duration::from_millis(milliseconds.min(1000));
    }

    pub fn add(&self, job: Job) {
        self.shared.lock().waiting.push(job);
        self.shared.has_changed.notify_all();
    }

    /// Ends the job of a torrent. Its files may still be in use for a moment, see [`InUse`].
    pub fn remove(&self, torrent: TorrentId) {
        let mut state = self.shared.lock();
        state.waiting.retain(|job| job.torrent != torrent);
        if let Some((_, is_cancelled)) = state.current.as_ref().filter(|(id, _)| *id == torrent) {
            is_cancelled.store(true, Ordering::Relaxed);
            self.shared.has_changed.notify_all();
        }
    }

    /// Tells other threads when files are not in use any more.
    #[must_use]
    pub fn in_use(&self) -> InUse {
        InUse(Arc::clone(&self.shared))
    }
}

/// See [`Verifier::in_use`].
pub struct InUse(Arc<Shared>);

impl InUse {
    /// Waits until the files of a torrent are not in use. Its job must have been removed.
    pub fn wait_for(&self, torrent: TorrentId) {
        let mut state = self.0.lock();
        while state.current.as_ref().is_some_and(|(id, _)| *id == torrent) {
            state = self.0.wait(state);
        }
    }
}

impl Drop for Verifier {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.is_closing = true;
        state.waiting.clear();
        if let Some((_, is_cancelled)) = &state.current {
            is_cancelled.store(true, Ordering::Relaxed);
        }
        drop(state);
        self.shared.has_changed.notify_all();
        if let Some(thread) = self.thread.take() {
            // It only fails if the thread has panicked, which was reported already.
            let _ = thread.join();
        }
    }
}

/// Important torrents go first, then small ones, because they are done soon.
fn next_job(waiting: &mut Vec<Job>) -> Option<Job> {
    let best = waiting.iter().enumerate().min_by_key(|(_, job)| {
        (std::cmp::Reverse(job.priority), job.block_info.total_size(), job.torrent)
    });
    let index = best.map(|(index, _)| index)?;
    Some(waiting.remove(index))
}

fn run(shared: &Shared, sink: &Sink) {
    let mut state = shared.lock();
    while !state.is_closing {
        let Some(job) = next_job(&mut state.waiting) else {
            state = shared.wait(state);
            continue;
        };
        let is_cancelled = Arc::new(AtomicBool::new(false));
        state.current = Some((job.torrent, Arc::clone(&is_cancelled)));
        drop(state);

        let sink = |event| sink(job.torrent, job.number, event);
        sink(Event::Started);
        verify(&job, shared, &is_cancelled, sink);

        state = shared.lock();
        if !is_cancelled.load(Ordering::Relaxed) {
            sink(Event::Done);
        }
        state.current = None;
        shared.has_changed.notify_all();
    }
}

/// Reads the pieces of a torrent in order.
struct Reader<'a> {
    job: &'a Job,
    /// The current file. It is `None` if the file is missing.
    file: Option<File>,
    index: usize,
    offset: u64,
}

impl Reader<'_> {
    fn open(&mut self) {
        let folders: Vec<_> = self.job.folders.iter().map(PathBuf::as_path).collect();
        let found = torrent_files::find(&self.job.files, self.index, &folders);
        self.file = found.and_then(|found| open_sequential(&found.path).ok());
    }

    /// Reads up to `buffer.len()` bytes from one file. Returns how many it were, and whether they
    /// could be read.
    fn read(&mut self, buffer: &mut [u8]) -> (usize, bool) {
        while self.index < self.job.files.len() && self.offset >= self.job.files.size(self.index) {
            self.index += 1;
            self.offset = 0;
            self.file = None;
            if self.index < self.job.files.len() {
                self.open();
            }
        }
        if self.index >= self.job.files.len() {
            return (buffer.len(), false);
        }
        let left = self.job.files.size(self.index) - self.offset;
        let len = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
        let is_ok = self
            .file
            .as_ref()
            .is_some_and(|file| read_exact_at(file, &mut buffer[..len], self.offset).is_ok());
        self.offset += len as u64;
        (len, is_ok)
    }
}

fn verify(job: &Job, shared: &Shared, is_cancelled: &AtomicBool, sink: impl Fn(Event) + Copy) {
    let mut buffer = vec![0; BUFFER_LEN];
    let mut reader = Reader { job, file: None, index: 0, offset: 0 };
    reader.open();
    let mut rested_at = Instant::now();
    for (piece, expected) in (0..job.block_info.piece_count()).zip(&*job.piece_hashes) {
        let mut hash = Sha1::new();
        let mut is_readable = true;
        let mut left = job.block_info.piece_size(piece) as usize;
        while left > 0 {
            if is_cancelled.load(Ordering::Relaxed) {
                return;
            }
            let part = left.min(BUFFER_LEN);
            let (len, is_ok) = reader.read(&mut buffer[..part]);
            is_readable &= is_ok;
            if is_readable {
                hash.update(&buffer[..len]);
            }
            left -= len;
        }
        sink(Event::Piece { piece, is_good: is_readable && hash.finish() == *expected });

        if rested_at.elapsed() >= Duration::from_secs(1) {
            let state = shared.lock();
            if !state.rest.is_zero() && !is_cancelled.load(Ordering::Relaxed) {
                // Unlike sleeping, this ends at once when the job is cancelled.
                let rest = state.rest;
                drop(shared.has_changed.wait_timeout(state, rest));
            }
            rested_at = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::mpsc;

    use tr_crypto::hash::sha1;

    use super::*;

    const PIECE_SIZE: u32 = 32 * 1024;
    const TIMEOUT: Duration = Duration::from_secs(10);

    /// A torrent with files of these sizes, which are all there.
    fn job(torrent: TorrentId, folder: &Path, sizes: &[usize]) -> Job {
        let mut files = TorrentFiles::new();
        let mut contents = Vec::new();
        for (index, size) in sizes.iter().enumerate() {
            let data: Vec<u8> =
                (0..*size).map(|i| u8::try_from((i + index) % 251).expect("small")).collect();
            let name = format!("{torrent}-{index}");
            std::fs::write(folder.join(&name), &data).expect("written");
            files.add(name, *size as u64);
            contents.extend(data);
        }
        Job {
            torrent,
            number: 7,
            priority: Priority::Normal,
            block_info: BlockInfo::new(contents.len() as u64, PIECE_SIZE),
            piece_hashes: contents
                .chunks(PIECE_SIZE as usize)
                .map(|piece| sha1(&[piece]))
                .collect(),
            files,
            folders: vec![folder.join("missing"), folder.to_owned()],
        }
    }

    fn verifier() -> (Verifier, mpsc::Receiver<(TorrentId, Event)>) {
        let (sender, receiver) = mpsc::channel();
        // Nobody may listen any more at the end of a test.
        let sink = move |id, number, event| {
            assert_eq!(number, 7);
            let _ = sender.send((id, event));
        };
        (Verifier::new(sink), receiver)
    }

    /// The pieces that are bad.
    fn bad_pieces(events: &mpsc::Receiver<(TorrentId, Event)>, count: u32) -> Vec<PieceIndex> {
        assert_eq!(events.recv_timeout(TIMEOUT).expect("news").1, Event::Started);
        let mut bad = Vec::new();
        for expected in 0..count {
            let event = events.recv_timeout(TIMEOUT).expect("news").1;
            let Event::Piece { piece, is_good } = event else {
                panic!("{event:?}");
            };
            assert_eq!(piece, expected);
            if !is_good {
                bad.push(piece);
            }
        }
        assert_eq!(events.recv_timeout(TIMEOUT).expect("news").1, Event::Done);
        bad
    }

    #[test]
    fn good_and_bad_pieces_are_told_apart() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let (verifier, events) = verifier();
        // Ten pieces. Some span several files, and one file is empty.
        let sizes = [50_000, 0, 10, 200_000, 77_670];
        verifier.add(job(1, folder.path(), &sizes));
        assert!(bad_pieces(&events, 10).is_empty());

        let job_with_damage = job(1, folder.path(), &sizes);
        std::fs::write(folder.path().join("1-3"), vec![0; 40_000]).expect("damaged");
        verifier.add(job_with_damage);
        assert_eq!(bad_pieces(&events, 10), [1, 2, 3, 4, 5, 6, 7]);

        let job_without_file = job(1, folder.path(), &sizes);
        std::fs::remove_file(folder.path().join("1-0")).expect("removed");
        verifier.add(job_without_file);
        assert_eq!(bad_pieces(&events, 10), [0, 1]);
    }

    #[test]
    fn important_and_small_torrents_go_first() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let mut waiting: Vec<_> = [(1, 500), (2, 100), (3, 900), (4, 100)]
            .into_iter()
            .map(|(id, size)| job(id, folder.path(), &[size]))
            .collect();
        waiting[2].priority = Priority::High;
        waiting[1].priority = Priority::Low;
        let order: Vec<_> =
            std::iter::from_fn(|| next_job(&mut waiting)).map(|job| job.torrent).collect();
        assert_eq!(order, [3, 4, 1, 2]);
    }

    #[test]
    fn jobs_can_be_removed() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let (verifier, events) = verifier();
        verifier.set_rest(1000);
        verifier.add(job(1, folder.path(), &[50_000_000]));
        assert_eq!(events.recv_timeout(TIMEOUT).expect("news"), (1, Event::Started));
        verifier.add(job(2, folder.path(), &[100]));
        verifier.add(job(3, folder.path(), &[100]));
        verifier.remove(2);
        verifier.remove(1);
        verifier.remove(9);
        let rest: Vec<_> = std::iter::from_fn(|| events.recv_timeout(TIMEOUT).ok())
            .skip_while(|(id, _)| *id == 1)
            .take(3)
            .collect();
        assert!(rest.iter().all(|(id, _)| *id == 3), "{rest:?}");
        assert_eq!(rest.last(), Some(&(3, Event::Done)));
    }

    #[test]
    fn dropping_ends_everything() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let (verifier, events) = verifier();
        verifier.add(job(1, folder.path(), &[50_000_000]));
        events.recv_timeout(TIMEOUT).expect("started");
        drop(verifier);
        assert!(!events.iter().any(|(_, event)| event == Event::Done));
    }
}
