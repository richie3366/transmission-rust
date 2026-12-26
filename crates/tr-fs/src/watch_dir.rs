//! Reports new files in a folder.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecursiveMode, Watcher};
use tr_base::error_text::describe;

/// What the callback thinks of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The file was handled, or is not interesting. It will not be reported again.
    Done,
    /// The file may still be incomplete. It will be reported again shortly.
    Retry,
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Looks at the folder at fixed intervals. Needed for network folders, where systems do not
    /// report changes.
    pub force_polling: bool,
    pub poll_interval: Duration,
    pub retry_interval: Duration,
    /// How long to retry before giving up on a file.
    pub retry_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            force_polling: false,
            poll_interval: Duration::from_secs(1),
            retry_interval: Duration::from_secs(5),
            retry_timeout: Duration::from_secs(15),
        }
    }
}

enum Message {
    Changed,
    Stop,
}

/// Watches until dropped. Hidden files and folders are not reported.
pub struct WatchDir {
    sender: Sender<Message>,
    thread: Option<JoinHandle<()>>,
}

impl WatchDir {
    /// Calls `callback` from another thread with each file's path. Files that are there already
    /// are reported too.
    pub fn new(
        folder: &Path,
        options: Options,
        callback: impl FnMut(&Path) -> Action + Send + 'static,
    ) -> Self {
        let (sender, receiver) = channel();
        let watcher = if options.force_polling { None } else { watch(folder, &sender) };
        let is_polling = watcher.is_none();
        let folder = folder.to_owned();
        let thread = std::thread::spawn(move || {
            let _watcher = watcher;
            let mut scanner = Scanner {
                folder,
                options,
                callback,
                handled: HashSet::new(),
                pending: HashMap::new(),
                abandoned: HashMap::new(),
            };
            scanner.run(&receiver, is_polling);
        });
        Self { sender, thread: Some(thread) }
    }
}

impl Drop for WatchDir {
    fn drop(&mut self) {
        let _ = self.sender.send(Message::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `None` if the system cannot watch this folder.
fn watch(folder: &Path, sender: &Sender<Message>) -> Option<notify::RecommendedWatcher> {
    let sender = sender.clone();
    let result = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // Our own scans read the folder. Reacting to that would never end.
        let is_read = matches!(
            event.map(|event| event.kind),
            Ok(EventKind::Access(kind)) if kind != AccessKind::Close(AccessMode::Write)
        );
        if !is_read {
            let _ = sender.send(Message::Changed);
        }
    })
    .and_then(|mut watcher| {
        watcher.watch(folder, RecursiveMode::NonRecursive)?;
        Ok(watcher)
    });
    result.inspect_err(|error| log::error!("Couldn't watch '{}': {error}", folder.display())).ok()
}

struct Pending {
    first_try: Instant,
    next_try: Instant,
}

struct Scanner<F> {
    folder: PathBuf,
    options: Options,
    callback: F,
    handled: HashSet<PathBuf>,
    pending: HashMap<PathBuf, Pending>,
    /// Files that never became valid, with the time they last changed.
    abandoned: HashMap<PathBuf, Option<SystemTime>>,
}

impl<F: FnMut(&Path) -> Action> Scanner<F> {
    fn run(&mut self, receiver: &Receiver<Message>, is_polling: bool) {
        loop {
            self.scan();
            let now = Instant::now();
            let next_retry = self.pending.values().map(|pending| pending.next_try).min();
            let next_poll = is_polling.then(|| now + self.options.poll_interval);
            // Not every system reports a change inside a file that already existed.
            let next_check =
                (!self.abandoned.is_empty()).then(|| now + self.options.retry_interval);
            let message = match [next_retry, next_poll, next_check].into_iter().flatten().min() {
                Some(time) => receiver.recv_timeout(time.saturating_duration_since(now)),
                None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match message {
                Ok(Message::Changed) => {
                    // One change can cause several messages, and one scan handles them all.
                    while let Ok(message) = receiver.try_recv() {
                        if matches!(message, Message::Stop) {
                            return;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn scan(&mut self) {
        let entries = match fs::read_dir(&self.folder) {
            Ok(entries) => entries,
            Err(error) => {
                log::warn!("Couldn't read '{}': {}", self.folder.display(), describe(&error));
                return;
            }
        };
        let is_hidden = |path: &Path| {
            path.file_name().is_none_or(|name| name.as_encoded_bytes().starts_with(b"."))
        };
        let mut files: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| !is_hidden(path) && path.is_file())
            .collect();
        files.sort();

        // A name can be used again once its file is gone.
        self.handled.retain(|path| files.binary_search(path).is_ok());
        self.pending.retain(|path, _| files.binary_search(path).is_ok());
        // A slow download or copy can finish after we gave up on it.
        self.abandoned.retain(|path, modified| {
            files.binary_search(path).is_ok() && *modified == modified_time(path)
        });
        for path in files {
            self.process(path);
        }
    }

    fn process(&mut self, path: PathBuf) {
        let now = Instant::now();
        if self.handled.contains(&path)
            || self.abandoned.contains_key(&path)
            || self.pending.get(&path).is_some_and(|pending| pending.next_try > now)
        {
            return;
        }

        let modified = modified_time(&path);
        let action = (self.callback)(&path);
        let first_try = self.pending.remove(&path).map_or(now, |pending| pending.first_try);
        if action == Action::Done {
            self.handled.insert(path);
        } else if now - first_try <= self.options.retry_timeout {
            let next_try = now + self.options.retry_interval;
            self.pending.insert(path, Pending { first_try, next_try });
        } else {
            log::warn!("Couldn't add torrent file '{}'", path.display());
            self.abandoned.insert(path, modified);
        }
    }
}

fn modified_time(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}
