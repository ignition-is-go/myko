//! The hub of the store, and what drives it.
//!
//! The thread of the store owns the node. The node is inside a
//! [`myko_peer::Hub`], which knows the connections with other nodes. A store
//! that is alone has a hub without connections. A store that is joined hands
//! its hub to a [`Driver`], which hears the peers when the thread tells it to
//! and sends what the hub gives out. The transport is in a crate of its own,
//! so a store that is alone links none.
//!
//! One round of a joined store: the local writes are built, the peers are
//! heard for one slice, all of it is stored in one commit, and only then is
//! anything sent.

use std::{
    any::Any,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use myko::{server::NetworkHealth, wire::MEvent};
use myko_entry::{Access, PrincipalId, PublicKey, Signer};
use myko_journal::Journal;
use myko_node::Node;
use myko_peer::{Event, Held, Hub};

/// Hears the peers of a hub and sends to them, when the thread of the store
/// says so. It does nothing by itself.
pub trait Driver<J: Journal, S: Signer> {
    fn hub(&self) -> &Hub<J, S>;

    fn hub_mut(&mut self) -> &mut Hub<J, S>;

    /// Hears the peers for one slice and has the hub flush. Nothing is sent.
    fn hear(&mut self);

    /// Sends what rests on what the journal holds now, and gives what
    /// happened. The caller made the journal durable since [`Driver::hear`].
    fn send(&mut self) -> Vec<Event>;

    /// How long the thread may sleep before the next round, unless it is
    /// woken.
    fn rest(&mut self) -> Duration;

    /// Where peers reach this node, when the transport says.
    fn address(&self) -> Option<String>;

    /// Puts another hub in the place of the one that is here, after the
    /// journal failed and was opened again. Every connection is closed, and
    /// the peers are named to the new hub as they were to the old one.
    fn replace(&mut self, hub: Hub<J, S>);
}

/// What a driver is given when it takes a hub over.
pub struct Start {
    /// The secret of the node's key, for a transport that is reached under
    /// the same key.
    pub secret: [u8; 32],
    pub key: PublicKey,
    /// Ends the sleep of the store's thread. It may be called from any
    /// thread, and it never blocks.
    pub wake: Box<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for Start {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Start")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Makes the driver of a store that joins a network. `myko-network` has the
/// one implementation.
pub trait Join: Send + 'static {
    /// Takes the hub over. It runs on the thread of the store.
    ///
    /// # Errors
    ///
    /// Returns the hub and why it was not taken. The store goes on alone.
    /// Without the hub, the store opens another from its journal.
    #[allow(clippy::type_complexity, reason = "the hub comes back with the reason")]
    fn join<J: Journal + 'static, S: Signer + 'static>(
        self,
        hub: Hub<J, S>,
        start: Start,
    ) -> Result<Box<dyn Driver<J, S>>, (Option<Box<Hub<J, S>>>, String)>;
}

/// [`Join`] for one journal and one signer, so that it can be a trait object.
pub(crate) trait JoinFor<J: Journal, S: Signer>: Send {
    #[allow(clippy::type_complexity, reason = "the hub comes back with the reason")]
    fn join_for(
        self: Box<Self>,
        hub: Hub<J, S>,
        start: Start,
    ) -> Result<Box<dyn Driver<J, S>>, (Option<Box<Hub<J, S>>>, String)>;
}

pub(crate) struct Typed<N>(pub N);

impl<N: Join, J: Journal + 'static, S: Signer + 'static> JoinFor<J, S> for Typed<N> {
    fn join_for(
        self: Box<Self>,
        hub: Hub<J, S>,
        start: Start,
    ) -> Result<Box<dyn Driver<J, S>>, (Option<Box<Hub<J, S>>>, String)> {
        self.0.join(hub, start)
    }
}

/// The hub, alone or with what drives it.
pub(crate) enum Net<J: Journal, S: Signer> {
    Alone(Box<Hub<J, S>>),
    Joined(Box<dyn Driver<J, S>>),
}

impl<J: Journal, S: Signer> Net<J, S> {
    pub fn hub(&self) -> &Hub<J, S> {
        match self {
            Self::Alone(hub) => hub,
            Self::Joined(driver) => driver.hub(),
        }
    }

    pub fn hub_mut(&mut self) -> &mut Hub<J, S> {
        match self {
            Self::Alone(hub) => hub,
            Self::Joined(driver) => driver.hub_mut(),
        }
    }

    pub fn node(&self) -> &Node<Held<J>, S> {
        self.hub().node()
    }

    /// The node, to write. The hub notes what was written when it is next
    /// asked to send.
    pub fn node_mut(&mut self) -> &mut Node<Held<J>, S> {
        self.hub_mut().node_mut()
    }

    pub fn address(&self) -> Option<String> {
        match self {
            Self::Alone(_) => None,
            Self::Joined(driver) => driver.address(),
        }
    }

    pub const fn is_joined(&self) -> bool {
        matches!(self, Self::Joined(_))
    }

    /// Sends what rests on what the journal holds now, and gives what
    /// happened. A hub that is alone only forgets what it noted for peers.
    pub fn send(&mut self, now: u64) -> Vec<Event> {
        match self {
            Self::Alone(hub) => hub.release(now).events,
            Self::Joined(driver) => driver.send(),
        }
    }

    /// Puts a hub that was opened again in the place of the one that failed.
    pub fn replace(&mut self, hub: Hub<J, S>) {
        match self {
            Self::Alone(held) => **held = hub,
            Self::Joined(driver) => driver.replace(hub),
        }
    }
}

/// A network that waits for the thread of the store, with its types hidden.
/// It holds a `Box<dyn JoinFor<_, _>>` for the journal that the caller named.
pub(crate) type Asked = Box<dyn Any + Send>;

/// Who is given access to a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To {
    /// The node that signs with this key.
    Node(PublicKey),
    /// Every node of this principal.
    Principal(PrincipalId),
}

/// A change of who may read or write under one root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessChange {
    /// The row that is the root, by the name of its type and its id.
    pub root: (Arc<str>, Arc<str>),
    pub to: To,
    /// What is given. `None` takes away what was given before.
    pub access: Option<Access>,
    /// The one type it is for, by its name here. `None` is the whole root.
    pub only: Option<Arc<str>>,
}

/// What other threads ask of the thread of the store about the network.
#[derive(Default)]
pub(crate) struct Asks {
    /// Whether a peer sent something.
    pub woken: bool,
    pub join: Option<(Asked, flume::Sender<Result<(), String>>)>,
    pub access: Vec<(AccessChange, flume::Sender<Result<(), String>>)>,
    /// Rows of peers that the server passed over and asks for again.
    pub again: Vec<(Arc<str>, Arc<str>)>,
}

impl Asks {
    pub fn is_pending(&self) -> bool {
        self.woken || self.join.is_some() || !self.access.is_empty() || !self.again.is_empty()
    }
}

/// What the thread of the store says of the network to every other thread.
pub(crate) struct Shared {
    health: Mutex<NetworkHealth>,
    rows: (flume::Sender<Vec<MEvent>>, flume::Receiver<Vec<MEvent>>),
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            health: Mutex::default(),
            rows: flume::unbounded(),
        }
    }
}

impl Shared {
    pub fn health(&self) -> NetworkHealth {
        self.health
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether the store is joined to a network.
    pub fn is_on(&self) -> bool {
        let health = self.health.lock().unwrap_or_else(PoisonError::into_inner);
        health.on
    }

    pub fn set_health(&self, health: NetworkHealth) {
        *self.health.lock().unwrap_or_else(PoisonError::into_inner) = health;
    }

    /// Hands rows of peers to whoever shows them.
    pub fn show(&self, rows: Vec<MEvent>) {
        drop(self.rows.0.send(rows));
    }

    /// The next rows of peers, when they come within `wait`.
    pub fn next_rows(&self, wait: Duration) -> Option<Vec<MEvent>> {
        self.rows.1.recv_timeout(wait).ok()
    }
}

/// How long the owner of a root waits for a peer that is away to hear that
/// it may write less under the root, in milliseconds.
///
/// The owner asks the peer to write no more and takes what it wrote until
/// then. The statement that takes the right away is written when the peer
/// has answered and the owner has what it wrote.
///
/// A peer that is connected is waited for until then, however slow it is, so
/// it loses nothing that it was answered for. This time counts only while
/// the peer is not connected, from when its connection was gone, and it
/// starts again when the peer was back in between. A peer that is not
/// connected is asked as soon as it is. After this time the statement is
/// written without the peer, and what the peer wrote and the owner does not
/// have does not count.
///
/// A peer whose process hangs is away once its connection is lost. That is
/// when the connection was silent for as long as the idle time of the
/// network says, `MYKO_NETWORK_IDLE_MS`, which is 10 seconds when it is not
/// set. So such a peer is cut that idle time plus this time after it stopped.
/// With an idle time of 0 it is away only when the transport gives up.
///
/// 0 is no limit: the owner waits until the peer has answered, also while
/// the peer is away, and the change of access is not answered before.
pub const PART_WAIT_ENV: &str = "MYKO_NETWORK_PART_WAIT_MS";

/// What [`PART_WAIT_ENV`] is when it is not set.
const PART_WAIT_MS: u64 = 2000;

/// The limit that [`PART_WAIT_ENV`] sets. `None` is no limit.
pub(crate) fn part_wait() -> Option<std::time::Duration> {
    let millis = std::env::var(PART_WAIT_ENV)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(PART_WAIT_MS);
    (millis > 0).then(|| std::time::Duration::from_millis(millis))
}
