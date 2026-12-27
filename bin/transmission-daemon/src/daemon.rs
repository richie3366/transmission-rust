//! Runs the session until somebody asks it to end.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tr_base::error_text::describe;
use tr_base::types::Direction;
use tr_base::values::Scale;
use tr_cli::out;
use tr_core::handle::{Closed, SessionHandle};
use tr_core::resume::Overrides;
use tr_core::session::AddOptions;
use tr_core::settings::load_map;
use tr_fs::platform::raise_open_file_limit;
use tr_rpc::server::RpcServer;
use tr_rpc::{Hook, HookEvent};
use tr_variant::{Map, Variant};

use crate::logger;
use crate::notify::notify;
use crate::platform::{self, Signals};
use crate::watch;

/// How long trackers may take to answer before the program ends.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(15);
const STATUS_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Stop,
    /// Reads the settings again.
    Reload,
}

pub struct Config {
    pub config_dir: PathBuf,
    pub settings: Map,
    pub is_foreground: bool,
}

/// Reads the settings. Those of the daemon get their defaults here.
pub fn load_settings(config_dir: &Path) -> Map {
    let mut defaults = Map::new();
    defaults.insert("pidfile", "");
    defaults.insert("rpc_enabled", true);
    defaults.insert("start_paused", false);
    defaults.insert("watch_dir", "");
    defaults.insert("watch_dir_enabled", false);
    defaults.insert("watch_dir_force_generic", false);
    load_map(config_dir, defaults)
}

fn is_on(settings: &Map, key: &str) -> bool {
    settings.value(key).unwrap_or(false)
}

fn text<'a>(settings: &'a Map, key: &str) -> Option<&'a str> {
    settings.str(key).filter(|text| !text.is_empty())
}

/// The file with our process ID. It is removed at the end.
struct PidFile(PathBuf);

impl PidFile {
    fn create(path: &str) -> Option<Self> {
        match fs::write(path, std::process::id().to_string()) {
            Ok(()) => {
                log::info!("Saved pidfile '{path}'");
                Some(Self(path.into()))
            }
            Err(error) => {
                log::error!("Couldn't save '{path}': {}", describe(&error));
                None
            }
        }
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Runs until `controls` or a signal says to stop. `sender` belongs to `controls`.
pub fn run(
    config: Config,
    sender: mpsc::UnboundedSender<Control>,
    controls: mpsc::UnboundedReceiver<Control>,
) -> ExitCode {
    notify(&format!("MAINPID={}\n", std::process::id()));
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
    let result = runtime.and_then(|runtime| runtime.block_on(serve(config, sender, controls)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::error!("Couldn't initialize daemon: {}", describe(&error));
            ExitCode::FAILURE
        }
    }
}

async fn serve(
    config: Config,
    sender: mpsc::UnboundedSender<Control>,
    mut controls: mpsc::UnboundedReceiver<Control>,
) -> io::Result<()> {
    let Config { config_dir, settings, is_foreground } = config;
    // Signals that arrive while the session starts are handled afterwards.
    let mut signals = Signals::new(is_foreground)?;
    raise_open_file_limit();
    let session = SessionHandle::start(config_dir.clone(), settings.clone())?;
    log::info!("Loading settings from '{}'", config_dir.display());
    let app_settings = settings.clone();
    let owns_folder = session.call(move |session| {
        session.save_settings(app_settings);
        session.owns_config_dir()
    });
    if owns_folder == Ok(false) {
        log::warn!(
            "Couldn't claim '{}'. If another Transmission session is using it, the two will \
             overwrite each other's settings, resume files and stats.",
            config_dir.display()
        );
    }
    let pid_file = text(&settings, "pidfile").and_then(PidFile::create);
    if is_on(&settings, "rpc_authentication_required") {
        log::info!("Requiring authentication");
    }

    // Clients should not see an empty list, so this comes before the server.
    let is_paused = is_on(&settings, "start_paused").then_some(true);
    let forced = Overrides { is_paused, ..Overrides::default() };
    let options = AddOptions { forced, ..AddOptions::default() };
    let _ = session.call(move |session| session.load_torrents(&options));

    let hook = Hook::new(move |event| {
        if matches!(event, HookEvent::SessionClose) {
            // The program is about to end already if nobody listens.
            let _ = sender.send(Control::Stop);
        }
        false
    });
    let mut server = RpcServer::start(&session, hook);
    let watcher = text(&settings, "watch_dir")
        .filter(|_| is_on(&settings, "watch_dir_enabled"))
        .map(|folder| {
            let force_polling = is_on(&settings, "watch_dir_force_generic");
            watch::start(session.clone(), Path::new(folder), force_polling)
        });
    notify("READY=1\n");

    let mut status = tokio::time::interval(STATUS_INTERVAL);
    status.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let control = tokio::select! {
            control = signals.next() => control,
            Some(control) = controls.recv() => control,
            _ = status.tick() => {
                report_status(&session).await;
                continue;
            }
        };
        match control {
            Control::Stop => break,
            Control::Reload => {
                // An error means that the session has ended.
                let _ = reload(&session, &mut server, &config_dir).await;
            }
        }
    }

    notify("STATUS=Closing transmission session...\n");
    out!("Closing transmission session...");
    drop(watcher);
    let _ = session.request(move |session| session.save_settings(settings)).await;
    drop(server);
    session.close(CLOSE_TIMEOUT);
    out!(" done.\n");
    drop(pid_file);
    notify("STATUS=\n");
    Ok(())
}

async fn report_status(session: &SessionHandle) {
    let speeds = session
        .request(|session| {
            [Direction::Up, Direction::Down].map(|direction| session.raw_speed(direction))
        })
        .await;
    let Ok([up, down]) = speeds else {
        return;
    };
    if up.is_zero() && down.is_zero() {
        notify("STATUS=Idle.\n");
    } else {
        let (up, down) = (up.count(Scale::Kilo), down.count(Scale::Kilo));
        notify(&format!("STATUS=Uploading {up:.2} KBps, Downloading {down:.2} KBps.\n"));
    }
}

async fn reload(
    session: &SessionHandle,
    server: &mut RpcServer,
    config_dir: &Path,
) -> Result<(), Closed> {
    notify(&format!(
        "STATUS=Reloading...\nRELOADING=1\nMONOTONIC_USEC={}\n",
        platform::monotonic_microseconds()
    ));
    if let Err(error) = logger::reopen() {
        log::error!("Couldn't open the log file: {}", describe(&error));
    }
    log::info!("Reloading settings from '{}'", config_dir.display());
    let settings = load_settings(config_dir);
    let is_rpc_changed = session
        .request(move |session| {
            let old = session.settings().rpc;
            session.load_settings(&settings);
            session.reload_blocklists();
            session.settings().rpc != old
        })
        .await?;
    // This would interrupt clients, so it is only done if needed.
    if is_rpc_changed {
        server.restart();
    }
    notify("STATUS=Reload complete.\nREADY=1\n");
    Ok(())
}

/// The settings as text, for `--dump-settings`.
pub fn dump(settings: Map) -> String {
    let text = tr_variant::json::to_pretty(&Variant::Map(settings));
    String::from_utf8_lossy(&text).into_owned()
}
