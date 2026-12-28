#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod dial;
mod events;
mod inbox;
mod link;
mod options;
mod thread;

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use iroh::{
    Endpoint, EndpointAddr, EndpointId, Watcher as _,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use myko_entry::{PublicKey, Root, Signer};
use myko_journal::{Journal, JournalError};
use myko_node::Node;
use myko_peer::{About, Front, Held, Hub, Origin, Outcome, Peer};
use tokio::{
    sync::{oneshot, watch},
    task::JoinHandle,
};

use events::Readers;
pub use events::{Events, Lost};
use inbox::Inbox;
pub use options::Options;
pub use thread::{Heard, Stepped, Stepper};

/// What this protocol is called when two endpoints agree on one.
pub const ALPN: &[u8] = b"myko/peer/1";

/// Why the node did not do what was asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The journal failed. The program must open the node again.
    #[error("the node stopped: {0}")]
    Stopped(JournalError),
    /// [`Peering::stop`] was called, or the node's thread is gone.
    #[error("the node is closed")]
    Closed,
}

/// The longest that each step of the node's thread took. While one runs, no
/// other is done and no program's work is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Load {
    /// One piece of the program's own work.
    pub work: Duration,
    /// One turn of a connection: what it takes to let it in, to hear one
    /// frame of it or to let it go.
    pub turn: Duration,
    /// Sorting what arrived since the last round, from all connections.
    pub arrivals: Duration,
    /// What is done at each tick.
    pub tick: Duration,
    /// Storing what was written.
    pub flush: Duration,
    /// Making what is sent then.
    pub release: Duration,
    /// All of it.
    pub round: Duration,
}

struct Dialer {
    to: watch::Sender<EndpointAddr>,
    task: JoinHandle<()>,
}

struct Shared<J: Journal, S: Signer> {
    endpoint: Endpoint,
    options: Options,
    inbox: Inbox<J, S>,
    readers: Readers,
    dialers: Mutex<BTreeMap<PublicKey, Dialer>>,
    /// Counts the times that every wait before a dial was ended.
    nudges: watch::Sender<u64>,
    watcher: Mutex<Option<JoinHandle<()>>>,
    load: Mutex<Load>,
}

impl<J: Journal, S: Signer> Shared<J, S> {
    fn nudge(&self) {
        self.nudges
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    fn note_load(&self, new: &Load) {
        let mut load = self.load.lock().unwrap_or_else(PoisonError::into_inner);
        *load = Load {
            work: load.work.max(new.work),
            turn: load.turn.max(new.turn),
            arrivals: load.arrivals.max(new.arrivals),
            tick: load.tick.max(new.tick),
            flush: load.flush.max(new.flush),
            release: load.release.max(new.release),
            round: load.round.max(new.round),
        };
    }

    async fn hub<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Hub<J, S>) -> T + Send + 'static,
    ) -> Result<T, Error> {
        let (sender, given) = oneshot::channel();
        self.inbox.work(Box::new(move |hub, _| {
            sender.send(work(hub)).ok();
        }));
        given.await.map_err(|_| Error::Closed)
    }

    /// Ends every task that dials.
    fn hang_up(&self) {
        let mut dialers = self.dialers.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, dialer) in std::mem::take(&mut *dialers) {
            dialer.task.abort();
        }
        drop(dialers);
        let mut watcher = self.watcher.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(task) = watcher.take() {
            task.abort();
        }
    }
}

/// Closes the node when the last handle on it is dropped.
struct Guard<J: Journal, S: Signer>(Arc<Shared<J, S>>);

impl<J: Journal, S: Signer> Drop for Guard<J, S> {
    fn drop(&mut self) {
        self.0.hang_up();
        self.0.inbox.stop();
    }
}

/// A node, its journal and its connections. A clone is another handle on the
/// same node.
pub struct Peering<J: Journal, S: Signer> {
    shared: Arc<Shared<J, S>>,
    guard: Arc<Guard<J, S>>,
}

impl<J: Journal, S: Signer> Clone for Peering<J, S> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            guard: Arc::clone(&self.guard),
        }
    }
}

impl<J: Journal, S: Signer> fmt::Debug for Peering<J, S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Peering")
            .field("endpoint", &self.shared.endpoint.id())
            .finish_non_exhaustive()
    }
}

impl<J: Journal + 'static, S: Signer + 'static> Peering<J, S> {
    /// Opens a node on a thread of its own and connects it through
    /// `endpoint`. The endpoint decides which relays, lookups and local
    /// addresses are used. Give a clone of what this returns to the
    /// endpoint's [`iroh::protocol::Router`] under [`ALPN`], so that peers
    /// can dial this node.
    ///
    /// `open` runs on that thread. It is given the options of the hub and
    /// the 16 random bytes that [`Hub::open`] wants, and is the place to
    /// call [`Hub::on`].
    ///
    /// # Errors
    ///
    /// The error of `open`.
    pub async fn start(
        endpoint: Endpoint,
        options: Options,
        open: impl FnOnce(myko_peer::Options, [u8; 16]) -> Result<Hub<J, S>, JournalError>
        + Send
        + 'static,
    ) -> Result<Self, Error> {
        thread::start(endpoint, options, open).await
    }

    /// The same for a program with a thread that has more to do than this. That
    /// thread calls this one and then steps the node, see [`Stepper`]. `open` runs
    /// at once.
    ///
    /// `wake` is called whenever something came that the thread should not sleep
    /// on. It is called from other threads, also between [`Stepper::rest`] and the
    /// sleep that follows, and must end such a sleep too. It must not block, and
    /// must not call the node.
    ///
    /// # Errors
    ///
    /// The error of `open`.
    ///
    /// # Panics
    ///
    /// Panics when it is called outside of a tokio runtime. A thread of its own
    /// enters one with [`tokio::runtime::Handle::enter`].
    pub fn stepped(
        endpoint: Endpoint,
        options: Options,
        wake: impl Fn() + Send + Sync + 'static,
        open: impl FnOnce(myko_peer::Options, [u8; 16]) -> Result<Hub<J, S>, JournalError>,
    ) -> Result<(Self, Stepper<J, S>), Error> {
        let mut run = [0; 16];
        getrandom::fill(&mut run)
            .map_err(|error| Error::Stopped(JournalError(format!("no random bytes: {error}"))))?;
        let options = options.without_zeros();
        let shared = Arc::new(Shared {
            inbox: Inbox::new(Box::new(wake)),
            readers: Readers::new(options.events),
            dialers: Mutex::new(BTreeMap::new()),
            nudges: watch::Sender::new(0),
            watcher: Mutex::new(None),
            load: Mutex::default(),
            endpoint,
            options,
        });
        let stepper = Stepper::new(Arc::clone(&shared), run, open)?;
        let mut addresses = shared.endpoint.watch_addr();
        let watched = Arc::clone(&shared);
        // NOTE(ts): with other addresses of its own, a node may reach what
        // it could not reach before.
        let task = tokio::spawn(async move {
            while addresses.updated().await.is_ok() {
                watched.nudge();
            }
        });
        *shared
            .watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(task);
        let peering = Self {
            guard: Arc::new(Guard(Arc::clone(&shared))),
            shared,
        };
        Ok((peering, stepper))
    }

    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.shared.endpoint
    }

    /// Connects to a peer, and again whenever the connection is gone. `to`
    /// says where its endpoint is, `peer` is the key its node must prove,
    /// and `about` is what this node asks it. Called again for the same
    /// peer, it replaces the address and what is asked.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub async fn dial(
        &self,
        peer: PublicKey,
        to: impl Into<EndpointAddr>,
        about: About,
    ) -> Result<(), Error> {
        let to = to.into();
        self.name(peer, about).await?;
        self.expect(peer, to.id).await?;
        let mut dialers = self
            .shared
            .dialers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(dialer) = dialers.get(&peer) {
            dialer.to.send_replace(to);
        } else {
            let (sender, address) = watch::channel(to);
            let shared = Arc::clone(&self.shared);
            let task = tokio::spawn(dial::keep(shared, peer, address));
            dialers.insert(peer, Dialer { to: sender, task });
        }
        drop(dialers);
        Ok(())
    }

    /// Keeps a connection with a peer whom the thread that steps the node
    /// names itself, with [`Hub::name`] and [`Hub::expect`]. Unlike
    /// [`Peering::dial`] it tells the hub nothing, so it waits for no round.
    /// Called again for the same peer, it replaces the address.
    ///
    /// # Panics
    ///
    /// Panics when it is called outside of a tokio runtime.
    pub fn keep_dialing(&self, peer: PublicKey, to: impl Into<EndpointAddr>) {
        let to = to.into();
        let mut dialers = self
            .shared
            .dialers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(dialer) = dialers.get(&peer) {
            dialer.to.send_replace(to);
        } else {
            let (sender, address) = watch::channel(to);
            let shared = Arc::clone(&self.shared);
            let task = tokio::spawn(dial::keep(shared, peer, address));
            dialers.insert(peer, Dialer { to: sender, task });
        }
    }

    /// Lets a peer in that this node does not dial, and says what to ask it.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub async fn name(&self, peer: PublicKey, about: About) -> Result<(), Error> {
        let shared = Arc::clone(&self.shared);
        self.hub(move |hub| {
            hub.name(peer, about);
            // NOTE(ts): a guest that is connected already is not dialed, and
            // nothing else says that it is no guest any more.
            if hub.connected().any(|connected| connected == peer) {
                let open = &shared.inbox.open;
                open.send_if_modified(|open| open.insert(peer));
            }
        })
        .await
    }

    /// Says which endpoint a named peer will dial from, so that strangers
    /// cannot take its place while it proves its key. A peer that this node
    /// dials needs no more than [`Peering::dial`]. For one that only dials
    /// this node, a program keeps [`Peer::origin`] over a restart.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub async fn expect(&self, peer: PublicKey, endpoint: EndpointId) -> Result<(), Error> {
        let origin = Origin(*endpoint.as_bytes());
        self.hub(move |hub| hub.expect(peer, origin)).await
    }

    /// Sets what a walk may cost this node from now on. A walk that ended since
    /// one of these was too small, as [`myko_peer::Event::TooSmall`] says, or since
    /// the peer was slow, as [`myko_peer::Event::Slow`] says, begins again.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub async fn set_walk_limits(
        &self,
        idle: u64,
        unproved: usize,
        reading: usize,
    ) -> Result<(), Error> {
        self.hub(move |hub| hub.set_walk_limits(idle, unproved, reading))
            .await
    }

    /// The longest that each step of the node's thread took since this was
    /// last called.
    #[must_use]
    pub fn load(&self) -> Load {
        std::mem::take(
            &mut *self
                .shared
                .load
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Stops dialing a peer and closes the connection with it.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub async fn forget(&self, peer: PublicKey) -> Result<(), Error> {
        let dialer = self
            .shared
            .dialers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&peer);
        self.hub(move |hub| hub.forget(&peer)).await?;
        if let Some(dialer) = dialer {
            dialer.task.abort();
        }
        Ok(())
    }

    /// Dials every peer that is not connected now, whatever it was waiting
    /// for.
    pub fn nudge(&self) {
        self.shared.nudge();
    }

    /// Runs `work` on the node. What it writes is stored when this returns.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal failed or the node is closed.
    pub async fn with<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Node<Held<J>, S>) -> T + Send + 'static,
    ) -> Result<T, Error> {
        self.hub(move |hub| hub.local(work))
            .await?
            .map_err(|stopped| Error::Stopped(stopped.0))
    }

    async fn hub<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Hub<J, S>) -> T + Send + 'static,
    ) -> Result<T, Error> {
        self.shared.hub(work).await
    }

    /// Asks a peer something of a kind of the program's own. `None` when it
    /// could not be asked or its answer did not come before the connection
    /// was gone.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub async fn ask(
        &self,
        peer: PublicKey,
        kind: impl Into<String>,
        body: Vec<u8>,
    ) -> Result<Option<Outcome>, Error> {
        let kind = kind.into();
        let (sender, given) = oneshot::channel();
        self.shared.inbox.work(Box::new(move |hub, waiting| {
            match hub.ask(&peer, &kind, body) {
                Some(id) => {
                    waiting.insert((peer, id), sender);
                }
                None => {
                    sender.send(None).ok();
                }
            }
        }));
        given.await.map_err(|_| Error::Closed)
    }

    /// Tells a peer something that wants no answer. Answers whether it was
    /// taken, as [`Hub::tell`] does.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub async fn tell(
        &self,
        peer: PublicKey,
        kind: impl Into<String>,
        body: Vec<u8>,
    ) -> Result<bool, Error> {
        let kind = kind.into();
        self.hub(move |hub| hub.tell(&peer, &kind, body)).await
    }

    /// Every peer that is named, connected or was seen.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub async fn peers(&self) -> Result<Vec<Peer>, Error> {
        self.hub(|hub| hub.peers())
            .await?
            .map_err(|stopped| Error::Stopped(stopped.0))
    }

    /// How far the node is with a root, as [`Hub::known_front`] tells it. It
    /// is looked up and not worked out, so it costs next to nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub async fn known_front(&self, root: Root) -> Result<Option<Front>, Error> {
        self.hub(move |hub| hub.known_front(&root))
            .await?
            .map_err(|stopped| Error::Stopped(stopped.0))
    }

    /// What happens from now on. A reader that falls behind by more than
    /// [`Options::events`] is told how many it missed.
    #[must_use]
    pub fn events(&self) -> Events {
        self.shared.readers.add(self.shared.inbox.is_over())
    }

    /// Closes the connections and the node. Its journal is closed when this
    /// returns.
    pub async fn stop(&self) {
        self.shared.hang_up();
        self.shared.inbox.stop();
        self.shared.inbox.ended().await;
    }
}

impl<J: Journal + 'static, S: Signer + 'static> ProtocolHandler for Peering<J, S> {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        link::run(&self.shared, connection, None).await;
        Ok(())
    }

    async fn shutdown(&self) {
        self.stop().await;
    }
}
