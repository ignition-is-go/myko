//! What waits for the thread that owns the node.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::AtomicUsize},
};

use iroh::endpoint::Connection;
use myko_entry::{PublicKey, Signer};
use myko_journal::Journal;
use myko_peer::{Binding, Channel, Closing, Each, Hub, LinkId, Outcome, Proved};
use tokio::sync::{mpsc, oneshot, watch};

/// Who waits for the answer to an ask of the program's own.
pub type Waiting = BTreeMap<(PublicKey, u64), oneshot::Sender<Option<Outcome>>>;

pub type Work<J, S> = Box<dyn FnOnce(&mut Hub<J, S>, &mut Waiting) + Send>;

/// A connection that is new to the hub.
pub struct Fresh {
    pub connection: Connection,
    pub binding: Binding,
    pub dialed: Option<PublicKey>,
    pub frames: Each<mpsc::UnboundedSender<Vec<u8>>>,
    /// Told when the other channels may open.
    pub ready: oneshot::Sender<()>,
    /// How long a frame of the peer may be now.
    pub longest: Arc<AtomicUsize>,
}

/// What was read. The first frame of a connection is a proof, which the
/// reader checks, so that strangers cost the node's thread little.
pub enum Read {
    Proof(Proved),
    Frame(Vec<u8>),
}

/// A frame that was read. The reader reads no further on its channel before
/// it is told that this one was taken.
pub struct Arrived {
    pub read: Read,
    pub next: oneshot::Sender<()>,
}

/// What waits of one connection, in the order the hub must hear it.
#[derive(Default)]
pub struct Lane {
    pub fresh: Option<Fresh>,
    /// How many frames the writer took.
    pub taken: Each<usize>,
    pub frames: Each<Option<Arrived>>,
    /// How much there is of a frame that is not whole yet.
    pub moved: Each<Option<usize>>,
    pub broke: Option<Closing>,
    pub closed: bool,
}

impl Lane {
    pub fn has_frame(&self) -> bool {
        Channel::ALL
            .into_iter()
            .any(|channel| self.frames.of(channel).is_some())
    }
}

struct State<J: Journal, S: Signer> {
    works: VecDeque<Work<J, S>>,
    lanes: BTreeMap<LinkId, Lane>,
    next: u64,
    stopping: bool,
}

/// All that waited at one moment.
pub struct Batch<J: Journal, S: Signer> {
    pub works: VecDeque<Work<J, S>>,
    pub lanes: BTreeMap<LinkId, Lane>,
    pub stopping: bool,
}

pub struct Inbox<J: Journal, S: Signer> {
    state: Mutex<State<J, S>>,
    /// Wakes the thread that has the node, from whichever thread.
    wake: Box<dyn Fn() + Send + Sync>,
    over: watch::Sender<bool>,
    /// The peers that are named and connected.
    pub open: watch::Sender<BTreeSet<PublicKey>>,
}

impl<J: Journal, S: Signer> Inbox<J, S> {
    pub fn new(wake: Box<dyn Fn() + Send + Sync>) -> Self {
        Self {
            state: Mutex::new(State {
                works: VecDeque::new(),
                lanes: BTreeMap::new(),
                next: 0,
                stopping: false,
            }),
            wake,
            over: watch::Sender::new(false),
            open: watch::Sender::new(BTreeSet::new()),
        }
    }

    fn state(&self) -> MutexGuard<'_, State<J, S>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Leaves work for the node. After the node is gone it is dropped, and
    /// whoever waits for its answer finds out by that.
    pub fn work(&self, work: Work<J, S>) {
        let mut state = self.state();
        if !*self.over.borrow() {
            state.works.push_back(work);
        }
        drop(state);
        (self.wake)();
    }

    /// Leaves a new connection. `None` when the node is gone.
    pub fn attach(&self, fresh: Fresh) -> Option<LinkId> {
        let mut state = self.state();
        if *self.over.borrow() {
            return None;
        }
        state.next = state.next.wrapping_add(1);
        let id = LinkId(state.next);
        let lane = Lane {
            fresh: Some(fresh),
            ..Lane::default()
        };
        state.lanes.insert(id, lane);
        drop(state);
        (self.wake)();
        Some(id)
    }

    /// Changes what waits of a connection.
    pub fn lane(&self, id: LinkId, change: impl FnOnce(&mut Lane)) {
        let mut state = self.state();
        if !*self.over.borrow() {
            change(state.lanes.entry(id).or_default());
        }
        drop(state);
        (self.wake)();
    }

    /// Whether the node's thread is done.
    pub fn is_over(&self) -> bool {
        *self.over.borrow()
    }

    pub fn stop(&self) {
        self.state().stopping = true;
        (self.wake)();
    }

    /// Waits until the node's thread is done.
    pub async fn ended(&self) {
        let mut over = self.over.subscribe();
        over.wait_for(|over| *over).await.ok();
    }

    /// Called by the node's thread as its last act.
    pub fn end(&self) {
        let mut state = self.state();
        self.over.send_replace(true);
        state.works.clear();
        state.lanes.clear();
        drop(state);
        self.open.send_replace(BTreeSet::new());
    }

    /// Whether nothing waits.
    pub fn is_empty(&self) -> bool {
        let state = self.state();
        state.works.is_empty() && state.lanes.is_empty() && !state.stopping
    }

    /// Takes what waits of the connections. Work and the word to stop are left.
    pub fn take_lanes(&self) -> BTreeMap<LinkId, Lane> {
        std::mem::take(&mut self.state().lanes)
    }

    /// Takes all that waits.
    pub fn take(&self) -> Batch<J, S> {
        let mut state = self.state();
        Batch {
            works: std::mem::take(&mut state.works),
            lanes: std::mem::take(&mut state.lanes),
            stopping: state.stopping,
        }
    }
}
