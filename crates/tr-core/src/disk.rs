//! Threads for all work with the files of torrents.
//!
//! A disk can take a minute to answer when it is busy. The session must not wait for that, because
//! clients and peers would wait too.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use tokio::sync::mpsc;
use tr_base::types::Sha1Digest;
use tr_fs::open_files::OpenFiles;

use crate::session::Session;

/// One torrent whose disk is slow must not hold up all others.
const THREAD_COUNT: usize = 8;

/// Peers have to wait while more than this many bytes wait for the disk.
const MAX_WAITING_BYTES: usize = 64 * 1024 * 1024;

type Task = Box<dyn FnOnce(&OpenFiles) + Send>;

/// What the session does with the result of a task.
pub(crate) type Continuation = Box<dyn FnOnce(&mut Session) + Send>;

#[derive(Default)]
struct State {
    /// The tasks of each torrent, by info-hash. A torrent is missing here if it has no task,
    /// waiting or running.
    lanes: HashMap<Sha1Digest, VecDeque<Task>>,
    /// The torrents with waiting tasks of which none is running.
    ready: VecDeque<Sha1Digest>,
    is_closing: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    has_changed: Condvar,
    files: OpenFiles,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Runs the tasks of one torrent one after the other, and those of different torrents at the same
/// time.
///
/// The order is by info-hash, so that a torrent that is removed and added again does not lose its
/// new files to the old removal.
pub(crate) struct Disk {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    results: mpsc::UnboundedSender<Continuation>,
    /// Tasks whose results the session has not handled yet.
    pending: usize,
    /// The size of all blocks that are not stored yet.
    pub waiting_bytes: usize,
}

impl Disk {
    /// Starts the threads. The session must run everything that `results` gets, and call
    /// [`Self::on_result`] for each.
    pub fn new(results: mpsc::UnboundedSender<Continuation>) -> Self {
        let shared = Arc::new(Shared::default());
        let start = |_| {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("disk".to_owned())
                .spawn(move || work(&shared))
                .inspect_err(|error| log::error!("Couldn't start a thread: {error}"))
                .ok()
        };
        let threads = (0..THREAD_COUNT).filter_map(start).collect();
        Self { shared, threads, results, pending: 0, waiting_bytes: 0 }
    }

    /// Runs `task` after all earlier ones of the same torrent, and then `then` in the session.
    pub fn run<T: Send + 'static>(
        &mut self,
        info_hash: Sha1Digest,
        task: impl FnOnce(&OpenFiles) -> T + Send + 'static,
        then: impl FnOnce(&mut Session, T) + Send + 'static,
    ) {
        self.pending += 1;
        let results = self.results.clone();
        let task: Task = Box::new(move |files| {
            let result = task(files);
            // Nobody listens any more when the program ends.
            let _ = results.send(Box::new(move |session| then(session, result)));
        });
        let mut state = self.shared.lock();
        if let Some(lane) = state.lanes.get_mut(&info_hash) {
            lane.push_back(task);
            return;
        }
        state.lanes.insert(info_hash, VecDeque::from([task]));
        state.ready.push_back(info_hash);
        self.shared.has_changed.notify_one();
    }

    pub fn on_result(&mut self) {
        self.pending -= 1;
    }

    pub fn is_idle(&self) -> bool {
        self.pending == 0
    }

    /// Whether blocks arrive faster than they can be stored.
    pub fn is_full(&self) -> bool {
        self.waiting_bytes > MAX_WAITING_BYTES
    }
}

impl Drop for Disk {
    /// Finishes all tasks first.
    fn drop(&mut self) {
        self.shared.lock().is_closing = true;
        self.shared.has_changed.notify_all();
        for thread in self.threads.drain(..) {
            // It only fails if the thread has panicked, which was reported already.
            let _ = thread.join();
        }
    }
}

fn work(shared: &Shared) {
    let mut state = shared.lock();
    loop {
        let Some(info_hash) = state.ready.pop_front() else {
            if state.is_closing {
                return;
            }
            state = shared.has_changed.wait(state).unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let task = state.lanes.get_mut(&info_hash).and_then(VecDeque::pop_front);
        drop(state);
        if let Some(task) = task {
            task(&shared.files);
        }
        state = shared.lock();
        if state.lanes.get(&info_hash).is_some_and(|lane| !lane.is_empty()) {
            // The others get their turn first.
            state.ready.push_back(info_hash);
            shared.has_changed.notify_one();
        } else {
            state.lanes.remove(&info_hash);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;
    use std::time::Duration;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(10);

    #[test]
    fn only_tasks_of_the_same_torrent_wait_for_each_other() {
        let (results, mut done) = mpsc::unbounded_channel();
        let mut disk = Disk::new(results);
        let (release, is_released) = channel::<()>();
        let (sender, order) = channel();
        let mut add =
            |torrent: u8, name: &'static str, wait: Option<std::sync::mpsc::Receiver<()>>| {
                let sender = sender.clone();
                let task = move |_: &OpenFiles| {
                    if let Some(wait) = wait {
                        wait.recv_timeout(LIMIT).expect("released");
                    }
                    sender.send(name).expect("a listener");
                };
                disk.run([torrent; 20], task, |_, ()| {});
            };
        add(1, "slow", Some(is_released));
        add(1, "after slow", None);
        add(2, "other", None);
        assert_eq!(order.recv_timeout(LIMIT), Ok("other"));
        assert!(order.try_recv().is_err());
        release.send(()).expect("a listener");
        assert_eq!(order.recv_timeout(LIMIT), Ok("slow"));
        assert_eq!(order.recv_timeout(LIMIT), Ok("after slow"));

        assert!(!disk.is_idle());
        for _ in 0..3 {
            assert!(done.blocking_recv().is_some());
            disk.on_result();
        }
        assert!(disk.is_idle());
    }

    #[test]
    fn nothing_is_lost_at_the_end() {
        let (results, _done) = mpsc::unbounded_channel();
        let mut disk = Disk::new(results);
        let (sender, order) = channel();
        for number in 0..1000_u32 {
            let sender = sender.clone();
            let torrent = [u8::try_from(number % 20).expect("small"); 20];
            disk.run(torrent, move |_| sender.send(number).expect("a listener"), |_, ()| {});
        }
        drop(disk);
        let numbers: Vec<_> = order.try_iter().collect();
        assert_eq!(numbers.len(), 1000);
        for torrent in 0..20 {
            let own = numbers.iter().filter(|number| *number % 20 == torrent);
            assert!(own.is_sorted());
        }
    }
}
