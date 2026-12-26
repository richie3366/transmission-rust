//! Downloads a single torrent in the terminal.

mod options;
mod status;

use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use tokio::time::MissedTickBehavior;
use tr_base::error_text::describe;
use tr_base::types::TorrentId;
use tr_base::version::long_version;
use tr_cli::{err, out};
use tr_core::handle::SessionHandle;
use tr_core::resume::Overrides;
use tr_core::session::{AddOptions, Source};
use tr_core::settings::load_map;
use tr_core::torrent::Activity;
use tr_fs::platform::Platform;
use tr_metainfo::url;
use tr_net::web::Request;
use tr_rpc::Hook;
use tr_rpc::server::RpcServer;
use tr_variant::Map;

use crate::options::{PROGRAM, Problem};

/// This program shares its folder with the desktop client.
const CONFIG_NAME: &str = "transmission";
const LINE_WIDTH: usize = 80;
const UPDATE_INTERVAL: Duration = Duration::from_millis(200);
/// How long trackers may take to answer before the program ends.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(15);

enum Signal {
    Stop,
    #[cfg(unix)]
    Announce,
}

/// Waits for signals. Those that end the program let it save its state first.
struct Signals {
    #[cfg(unix)]
    signals: [tokio::signal::unix::Signal; 3],
}

impl Signals {
    #[cfg(unix)]
    fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        let kinds = [SignalKind::interrupt(), SignalKind::terminate(), SignalKind::hangup()];
        let [interrupt, terminate, hangup] = kinds.map(signal);
        Ok(Self { signals: [interrupt?, terminate?, hangup?] })
    }

    #[cfg(unix)]
    async fn next(&mut self) -> Signal {
        let [interrupt, terminate, hangup] = &mut self.signals;
        tokio::select! {
            _ = interrupt.recv() => Signal::Stop,
            _ = terminate.recv() => Signal::Stop,
            _ = hangup.recv() => Signal::Announce,
        }
    }

    #[cfg(not(unix))]
    fn new() -> io::Result<Self> {
        Ok(Self {})
    }

    #[cfg(not(unix))]
    async fn next(&mut self) -> Signal {
        match tokio::signal::ctrl_c().await {
            Ok(()) => Signal::Stop,
            Err(_) => std::future::pending().await,
        }
    }
}

fn main() -> ExitCode {
    out!("{} {}\n", PROGRAM.name, long_version());
    let args = PROGRAM.start();
    if args.is_empty() {
        PROGRAM.print_usage();
        return ExitCode::FAILURE;
    }
    let config_dir =
        options::config_dir(&args).unwrap_or_else(|| Platform::default().config_dir(CONFIG_NAME));
    let mut settings = load_map(&config_dir, Map::new());
    let choices = match options::parse(&args, &mut settings) {
        Ok(choices) => choices,
        Err(Problem::MissingArgument) => {
            err!("An option needs a value\n");
            return ExitCode::FAILURE;
        }
        Err(Problem::NotANumber(text)) => {
            err!("Not a number: '{text}'\n");
            return ExitCode::FAILURE;
        }
    };
    if choices.shows_version {
        return ExitCode::SUCCESS;
    }
    let Some(torrent) = choices.torrent else {
        err!("No torrent specified!\n");
        return ExitCode::FAILURE;
    };

    let started = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|runtime| Ok((runtime, SessionHandle::start(config_dir, settings.clone())?)));
    let (runtime, session) = match started {
        Ok(started) => started,
        Err(error) => {
            err!("Couldn't start: {}\n", describe(&error));
            return ExitCode::FAILURE;
        }
    };
    // Only runs if the settings say so.
    let server = RpcServer::start(&session, Hook::default());
    let result = runtime.block_on(run(&session, &torrent, choices.verifies));
    if result.is_ok() {
        let _ = session.call(move |session| session.save_settings(settings));
        out!("\n");
    }
    drop(server);
    session.close(CLOSE_TIMEOUT);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            err!("{message}\n");
            ExitCode::FAILURE
        }
    }
}

/// Finds out what kind of torrent `text` is, and loads it.
async fn load(session: &SessionHandle, text: &str) -> Result<Source, String> {
    let failed = || format!("Failed opening torrent file `{text}'");
    if Path::new(text).exists() {
        return Source::from_file(Path::new(text))
            .map_err(|error| format!("{}: {error}", failed()));
    }
    if let Ok(source) = Source::from_magnet(text) {
        return Ok(source);
    }
    if !url::is_valid(text) {
        return Err(format!(
            "ERROR: Unrecognized torrent \"{text}\".\n * If you're trying to create a torrent, use \
             transmission-create.\n * If you're trying to see a torrent's info, use \
             transmission-show."
        ));
    }
    let web = session.request(|session| session.web()).await.map_err(|error| error.to_string())?;
    let response = web.fetch(Request::new(text)).await;
    Source::from_contents(response.body).map_err(|error| format!("{}: {error}", failed()))
}

/// Downloads until the torrent stops by itself or because of the user.
async fn run(session: &SessionHandle, torrent: &str, verifies: bool) -> Result<(), String> {
    let mut signals = Signals::new().map_err(|error| describe(&error))?;
    let source = load(session, torrent).await?;
    let id = session
        .request(move |session| {
            let forced = Overrides { is_paused: Some(false), ..Overrides::default() };
            let id = session.add(source, &AddOptions { forced, ..AddOptions::default() })?;
            session.start(id);
            if verifies {
                session.verify(id);
            }
            Ok(id)
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error: tr_core::session::AddError| {
            format!("Failed opening torrent file `{torrent}': {error}")
        })?;

    let mut update = tokio::time::interval(UPDATE_INTERVAL);
    update.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_problem = None;
    loop {
        tokio::select! {
            signal = signals.next() => on_signal(session, id, &signal).await,
            _ = update.tick() => {
                let stat = session.request(move |session| session.stat(id)).await;
                let Some(stat) = stat.ok().flatten() else {
                    return Ok(());
                };
                let problem = status::problem(&stat);
                if problem != last_problem {
                    if let Some(text) = &problem {
                        err!("\n{text}\n");
                    }
                    last_problem = problem;
                }
                if stat.activity == Activity::Stopped {
                    return Ok(());
                }
                out!("\r{:LINE_WIDTH$}", status::describe(&stat));
            }
        }
    }
}

async fn on_signal(session: &SessionHandle, id: TorrentId, signal: &Signal) {
    match signal {
        Signal::Stop => {
            out!("\nStopping torrent...\n");
            let _ = session.request(move |session| session.stop(id)).await;
        }
        #[cfg(unix)]
        Signal::Announce => {
            let is_possible = session.request(move |session| {
                let is_possible = session.can_reannounce(id);
                if is_possible {
                    session.reannounce(id);
                }
                is_possible
            });
            if is_possible.await == Ok(true) {
                err!("\nReceived SIGHUP: manual update scheduled\n");
            } else {
                err!("\nReceived SIGHUP, but can't send a manual update now\n");
            }
        }
    }
}
