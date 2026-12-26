//! Makes the router forward our port, so that peers can connect to us.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tr_base::types::PortForwardingState as State;

use crate::nat_pmp::NatPmp;
use crate::upnp::Upnp;

const RETRY_INTERVAL: Duration = Duration::from_secs(60);
/// How long the program waits for the router when it ends.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Our port, and the one that the router uses for it on the Internet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ports {
    pub local: u16,
    pub public: u16,
}

pub(crate) struct Mapping {
    /// The router may choose another public port than we asked for.
    pub ports: Ports,
    pub renew_after: Duration,
}

/// A protocol for talking to routers.
pub(crate) trait Mapper: Default + Send + 'static {
    type Error: std::fmt::Display + Send;
    const NAME: &str;
    /// Whether the router may map another public port than the wanted one.
    const ROUTER_CHOOSES_PORT: bool;

    fn discover(&mut self, bind_to: IpAddr)
    -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn map(&mut self, ports: Ports) -> impl Future<Output = Result<Mapping, Self::Error>> + Send;
    fn is_mapped(&mut self, ports: Ports) -> impl Future<Output = bool> + Send;
    fn unmap(&mut self, ports: Ports) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub is_enabled: bool,
    pub ports: Ports,
    /// The local address to use for finding routers.
    pub bind_to: IpAddr,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            is_enabled: false,
            ports: Ports { local: 0, public: 0 },
            bind_to: Ipv4Addr::UNSPECIFIED.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    StateChanged(State),
    /// The router chose this public port. [`Options::ports`] should be updated.
    Forwarded(Ports),
}

/// The state of each protocol. The better one counts.
struct Shared {
    states: Mutex<[State; 2]>,
    events: mpsc::UnboundedSender<Event>,
}

impl Shared {
    fn state(&self) -> State {
        let states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        states[0].max(states[1])
    }

    fn set(&self, index: usize, state: State) {
        let (old, new) = {
            let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
            let old = states[0].max(states[1]);
            states[index] = state;
            (old, states[0].max(states[1]))
        };
        if old != new {
            log::info!("State changed from '{}' to '{}'", describe(old), describe(new));
            // Nobody listens any more when the program ends.
            let _ = self.events.send(Event::StateChanged(new));
        }
    }
}

fn describe(state: State) -> &'static str {
    match state {
        State::Error => "???",
        State::Unmapped => "Not forwarded",
        State::Unmapping => "Stopping",
        State::Mapping => "Starting",
        State::Mapped => "Forwarded",
    }
}

/// Forwards a port in the background, with NAT-PMP and UPnP at the same time.
pub struct PortForwarding {
    options: watch::Sender<Options>,
    shared: Arc<Shared>,
    tasks: JoinSet<()>,
}

impl PortForwarding {
    /// Starts the background tasks. This must be called within a Tokio runtime.
    #[must_use]
    pub fn new(options: Options, events: mpsc::UnboundedSender<Event>) -> Self {
        Self::with_mappers(options, events, NatPmp::default(), Upnp::default())
    }

    fn with_mappers(
        options: Options,
        events: mpsc::UnboundedSender<Event>,
        first: impl Mapper,
        second: impl Mapper,
    ) -> Self {
        let shared = Arc::new(Shared { states: Mutex::new([State::Unmapped; 2]), events });
        let (sender, receiver) = watch::channel(options);
        let mut tasks = JoinSet::new();
        tasks.spawn(run(first, 0, receiver.clone(), shared.clone()));
        tasks.spawn(run(second, 1, receiver, shared.clone()));
        Self { options: sender, shared, tasks }
    }

    pub fn set_options(&self, options: Options) {
        self.options.send_if_modified(|current| {
            let is_new = *current != options;
            *current = options;
            is_new
        });
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.options.borrow().is_enabled
    }

    #[must_use]
    pub fn state(&self) -> State {
        self.shared.state()
    }

    /// Removes the forwarding and ends the background tasks.
    pub async fn stop(self) {
        let Self { options, mut tasks, .. } = self;
        // The tasks end when nobody can change the options any more.
        drop(options);
        let finish = async { while tasks.join_next().await.is_some() {} };
        if timeout(STOP_TIMEOUT, finish).await.is_err() {
            log::debug!("The router took too long to stop port forwarding");
        }
    }
}

/// Keeps one protocol going until the sender of `options` is dropped.
async fn run<M: Mapper>(
    mut mapper: M,
    index: usize,
    mut options: watch::Receiver<Options>,
    shared: Arc<Shared>,
) {
    let mut is_discovered = false;
    let mut mapping: Option<Mapping> = None;
    // Later attempts happen quietly.
    let mut is_first_attempt = true;
    loop {
        let wanted = *options.borrow_and_update();
        let is_closed = options.has_changed().is_err();
        let is_enabled = wanted.is_enabled && !is_closed;

        if let Some(old) = mapping.take_if(|mapping| {
            let is_other_public = mapping.ports.public != wanted.ports.public;
            !is_enabled
                || mapping.ports.local != wanted.ports.local
                || (is_other_public && !M::ROUTER_CHOOSES_PORT)
        }) {
            shared.set(index, State::Unmapping);
            if let Err(error) = mapper.unmap(old.ports).await {
                log::debug!("{}: {error}", M::NAME);
            }
            shared.set(index, State::Unmapped);
        }
        if is_closed {
            return;
        }
        if !is_enabled {
            is_discovered = false;
            is_first_attempt = true;
            // An error means that the sender was dropped, which the next round handles.
            let _ = options.changed().await;
            continue;
        }

        if mapping.is_none() && is_first_attempt {
            shared.set(index, State::Mapping);
        }
        if !is_discovered {
            let result = tokio::select! {
                result = mapper.discover(wanted.bind_to) => result,
                _ = options.changed() => continue,
            };
            is_discovered = result.is_ok();
            if let Err(error) = result {
                log::debug!("{}: {error}", M::NAME);
            }
        }
        let still_works = match &mapping {
            Some(mapping) => mapper.is_mapped(mapping.ports).await,
            None => false,
        };
        if is_discovered && !still_works {
            match mapper.map(wanted.ports).await {
                Ok(new) => {
                    let Ports { local, public } = new.ports;
                    log::info!("{}: Forwarded local port {local} to {public}", M::NAME);
                    if public != wanted.ports.public {
                        // Nobody listens any more when the program ends.
                        let _ = shared.events.send(Event::Forwarded(new.ports));
                    }
                    mapping = Some(new);
                }
                Err(error) => {
                    log::debug!("{}: {error}", M::NAME);
                    mapping = None;
                    // The router may have been replaced.
                    is_discovered = false;
                }
            }
        }
        is_first_attempt = false;
        shared.set(index, if mapping.is_some() { State::Mapped } else { State::Unmapped });
        let interval = mapping.as_ref().map_or(RETRY_INTERVAL, |mapping| mapping.renew_after);
        wait(interval, &mut options).await;
    }
}

/// Waits for some time, or until the options change.
async fn wait(duration: Duration, options: &mut watch::Receiver<Options>) {
    tokio::select! {
        () = sleep(duration) => {}
        _ = options.changed() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A router whose behaviour a test controls.
    #[derive(Clone, Default)]
    struct Router(Arc<Mutex<RouterState>>);

    #[derive(Default)]
    struct RouterState {
        is_missing: bool,
        chosen_port: Option<u16>,
        mappings: Vec<Ports>,
        map_requests: usize,
    }

    impl Router {
        fn state(&self) -> std::sync::MutexGuard<'_, RouterState> {
            self.0.lock().expect("not poisoned")
        }
    }

    #[derive(Default)]
    struct Fake<const CHOOSES_PORT: bool>(Router);

    impl<const CHOOSES_PORT: bool> Mapper for Fake<CHOOSES_PORT> {
        type Error = &'static str;
        const NAME: &str = "fake";
        const ROUTER_CHOOSES_PORT: bool = CHOOSES_PORT;

        async fn discover(&mut self, _bind_to: IpAddr) -> Result<(), Self::Error> {
            if self.0.state().is_missing { Err("no router") } else { Ok(()) }
        }

        async fn map(&mut self, ports: Ports) -> Result<Mapping, Self::Error> {
            let mut state = self.0.state();
            state.map_requests += 1;
            let ports = Ports { public: state.chosen_port.unwrap_or(ports.public), ..ports };
            state.mappings.push(ports);
            Ok(Mapping { ports, renew_after: Duration::from_secs(60) })
        }

        async fn is_mapped(&mut self, ports: Ports) -> bool {
            self.0.state().mappings.contains(&ports)
        }

        async fn unmap(&mut self, ports: Ports) -> Result<(), Self::Error> {
            self.0.state().mappings.retain(|mapping| *mapping != ports);
            Ok(())
        }
    }

    fn options(local: u16, public: u16) -> Options {
        Options { is_enabled: true, ports: Ports { local, public }, ..Options::default() }
    }

    fn start<const CHOOSES_PORT: bool>(
        router: &Router,
    ) -> (PortForwarding, mpsc::UnboundedReceiver<Event>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let missing = Router::default();
        missing.state().is_missing = true;
        let forwarding = PortForwarding::with_mappers(
            Options::default(),
            sender,
            Fake::<CHOOSES_PORT>(router.clone()),
            Fake::<false>(missing),
        );
        (forwarding, receiver)
    }

    #[tokio::test(start_paused = true)]
    async fn ports_follow_the_options() {
        let router = Router::default();
        let (forwarding, mut events) = start::<false>(&router);
        sleep(Duration::from_secs(1)).await;
        assert_eq!(forwarding.state(), State::Unmapped);
        assert_eq!(router.state().map_requests, 0);

        forwarding.set_options(options(1, 2));
        assert_eq!(events.recv().await, Some(Event::StateChanged(State::Mapping)));
        while events.recv().await != Some(Event::StateChanged(State::Mapped)) {}
        assert_eq!(router.state().mappings, [Ports { local: 1, public: 2 }]);

        forwarding.set_options(options(3, 4));
        sleep(Duration::from_secs(1)).await;
        assert_eq!(router.state().mappings, [Ports { local: 3, public: 4 }]);

        forwarding.stop().await;
        assert!(router.state().mappings.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_forgotten_mapping_is_restored() {
        let router = Router::default();
        let (forwarding, _events) = start::<false>(&router);
        forwarding.set_options(options(1, 1));
        sleep(Duration::from_secs(300)).await;
        assert_eq!(router.state().map_requests, 1);
        router.state().mappings.clear();
        sleep(Duration::from_secs(61)).await;
        assert_eq!(router.state().mappings, [Ports { local: 1, public: 1 }]);
        forwarding.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_router_may_choose_the_public_port() {
        let router = Router::default();
        router.state().chosen_port = Some(40_000);
        let (forwarding, mut events) = start::<true>(&router);
        forwarding.set_options(options(1, 1));
        let ports = Ports { local: 1, public: 40_000 };
        loop {
            if events.recv().await.expect("running") == Event::Forwarded(ports) {
                break;
            }
        }
        forwarding.set_options(Options { ports, ..options(1, 1) });
        sleep(Duration::from_secs(30)).await;
        assert_eq!(router.state().map_requests, 1);
        assert_eq!(forwarding.state(), State::Mapped);
        forwarding.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_router_is_searched_again() {
        let router = Router::default();
        router.state().is_missing = true;
        let (forwarding, _events) = start::<false>(&router);
        forwarding.set_options(options(1, 1));
        sleep(Duration::from_secs(30)).await;
        assert_eq!(forwarding.state(), State::Unmapped);
        router.state().is_missing = false;
        sleep(Duration::from_secs(60)).await;
        assert_eq!(forwarding.state(), State::Mapped);
        forwarding.set_options(Options::default());
        sleep(Duration::from_secs(1)).await;
        assert_eq!(forwarding.state(), State::Unmapped);
        assert!(router.state().mappings.is_empty());
        forwarding.stop().await;
    }
}
