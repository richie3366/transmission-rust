//! Access to a session from other threads.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tr_variant::Map;

use crate::session::Session;

pub enum Command {
    Run(Box<dyn FnOnce(&mut Session) + Send>),
    Close {
        /// How long to wait for trackers.
        timeout: Duration,
    },
}

/// The session has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the session has ended")]
pub struct Closed;

/// Can be cloned cheaply. The session ends when all handles are gone.
#[derive(Clone)]
pub struct SessionHandle {
    commands: mpsc::UnboundedSender<Command>,
    thread: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl SessionHandle {
    /// Starts a session in a thread of its own. See [`Session::new`].
    pub fn start(config_dir: PathBuf, settings: Map) -> io::Result<Self> {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (sender, is_ready) = std::sync::mpsc::channel();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let thread = std::thread::Builder::new().name("session".to_owned()).spawn(move || {
            runtime.block_on(async {
                let session = Session::new(config_dir, &settings);
                // The caller waits for this.
                let _ = sender.send(());
                session.run(receiver).await;
            });
            // Lookups of host names cannot be cancelled, and may take long.
            runtime.shutdown_background();
        })?;
        is_ready.recv().map_err(|_| io::Error::other("the session could not be started"))?;
        Ok(Self { commands, thread: Arc::new(Mutex::new(Some(thread))) })
    }

    /// Runs an action in the session's thread, without waiting for it.
    pub fn run(&self, action: impl FnOnce(&mut Session) + Send + 'static) {
        // Nothing can be done for a session that has ended.
        let _ = self.commands.send(Command::Run(Box::new(action)));
    }

    /// Runs an action in the session's thread and returns its result.
    ///
    /// This blocks. It must not be called from the session's thread.
    pub fn call<R: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Session) -> R + Send + 'static,
    ) -> Result<R, Closed> {
        let (sender, receiver) = std::sync::mpsc::channel();
        self.run(move |session| {
            let _ = sender.send(action(session));
        });
        receiver.recv().map_err(|_| Closed)
    }

    /// Like [`Self::call`], without blocking.
    pub async fn request<R: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Session) -> R + Send + 'static,
    ) -> Result<R, Closed> {
        let (sender, receiver) = oneshot::channel();
        self.run(move |session| {
            let _ = sender.send(action(session));
        });
        receiver.await.map_err(|_| Closed)
    }

    /// Ends the session and waits for it. Trackers get `timeout` to answer.
    pub fn close(&self, timeout: Duration) {
        let _ = self.commands.send(Command::Close { timeout });
        let thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(thread) = thread {
            // It only fails if the thread has panicked, which was reported already.
            let _ = thread.join();
        }
    }
}
