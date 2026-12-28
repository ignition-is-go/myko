//! Local coordination for conflict-checked history operations.
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, PoisonError, RwLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use super::order::{self, Ordered, Place};
use crate::server::{HistoryEntityKey, OperationProvenance};

thread_local! {
    static HELD: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    /// How many access gates this thread holds.
    static GATES_HELD: Cell<usize> = const { Cell::new(0) };
    /// What this thread does once it holds no access gate.
    static PUT_OFF: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

pub struct TransactionCoordinator {
    gate: Ordered<RwLock<()>>,
    history_enabled: Arc<AtomicBool>,
    active: Arc<Mutex<HashMap<Arc<str>, Activity>>>,
    watches: Arc<Watches>,
}

/// The open watches of a server.
#[derive(Default)]
struct Watches {
    /// How many there are. A write reads only this when there is none.
    open: AtomicUsize,
    watches: Mutex<Vec<Weak<Watch>>>,
}

/// Notes what is written from the moment it was made. A caller that read the
/// history without a lock learns from it whether that still holds.
pub struct Watch {
    written: Mutex<Written>,
    all: Arc<Watches>,
}

#[derive(Default)]
pub struct Written {
    pub(crate) rows: HashSet<HistoryEntityKey>,
    pub(crate) users: HashSet<crate::identity::UserId>,
    pub(crate) transactions: HashSet<Arc<str>>,
}

/// What a watch has to know of one write.
pub struct Noted {
    row: Option<HistoryEntityKey>,
    user: Option<crate::identity::UserId>,
    transactions: Vec<Arc<str>>,
}

impl Noted {
    pub(crate) fn of(event: &crate::wire::MEvent, by: Option<&OperationProvenance>) -> Self {
        let id = event.item.get("id").and_then(serde_json::Value::as_str);
        Self {
            row: id.map(|id| HistoryEntityKey::new(event.item_type.clone(), id)),
            user: by.and_then(|by| by.actor_user_id.clone()),
            transactions: std::iter::once(event.tx.clone())
                .chain(by.map(|by| by.request_tx.clone()))
                .collect(),
        }
    }
}

impl Watch {
    pub(crate) fn written(&self) -> std::sync::MutexGuard<'_, Written> {
        self.written.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.all.open.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
struct Activity {
    commands: usize,
    deliveries: usize,
    provenance: Option<OperationProvenance>,
    completion: Option<(Arc<dyn crate::server::Persister>, crate::identity::UserId)>,
    invalid: bool,
    actor: Option<crate::identity::UserId>,
}

/// Keeps a causal command alive while it crosses an asynchronous saga stream.
pub struct CommandCausation {
    pub(crate) provenance: Option<OperationProvenance>,
    _activity: Arc<CommandActivity>,
}

pub struct CommandActivity {
    states: Arc<Mutex<HashMap<Arc<str>, Activity>>>,
    tx: Arc<str>,
}

impl Drop for CommandActivity {
    fn drop(&mut self) {
        let mut states = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = states.get_mut(&self.tx) {
            state.commands = state.commands.saturating_sub(1);
            if state.commands == 0
                && state.deliveries == 0
                && let Some(state) = states.remove(&self.tx)
                && !state.invalid
                && let Some((backend, user)) = state.completion
                && let Err(error) = backend.complete_transaction(&self.tx, &user)
            {
                tracing::error!(%error, "transaction completion could not be persisted");
            }
        }
        // Completion must be enqueued before a new context can reuse this tx.
        drop(states);
    }
}

struct Held(usize);
impl Drop for Held {
    fn drop(&mut self) {
        HELD.with(|held| {
            held.borrow_mut().retain(|key| *key != self.0);
        });
    }
}

/// Counts an access gate among those this thread holds.
struct GateHeld;
impl GateHeld {
    fn enter() -> Self {
        GATES_HELD.set(GATES_HELD.get().saturating_add(1));
        Self
    }
}
impl Drop for GateHeld {
    fn drop(&mut self) {
        GATES_HELD.set(GATES_HELD.get().saturating_sub(1));
    }
}

/// Runs what a thread put off while it held an access gate, once its first
/// hold has ended. It was admitted, so a hold that ends by a panic runs it
/// too, and the first panic goes on.
struct PutOff;
impl Drop for PutOff {
    fn drop(&mut self) {
        let is_unwinding = std::thread::panicking();
        for work in PUT_OFF.take() {
            if is_unwinding {
                drop(std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)));
            } else {
                work();
            }
        }
    }
}

/// Orders row write checks against every write that can change what they
/// read, across root and every partition. A partition's own gate excludes
/// only its own writes, and a check in one domain reads ancestry another
/// domain writes.
///
/// # Who holds it waits for nobody
///
/// A thread that holds the gate waits for no other thread to get on: not for
/// the thread of a partition, not for whoever delivers root's writes, not for
/// the turn of a partition's queue. Each of them can make a write that wants
/// the gate, and a holder that wants it alone keeps every new holder out, so
/// one wait under the gate closes a ring. The holder takes only the places
/// that come after the gate in the one order, [`Place`](super::order::Place).
/// A debug build panics when a holder waits, see [`super::order`].
///
/// So a wait comes before the gate is taken or after it is given back:
/// [`Self::after`] keeps it until then. Each wait has its place before the
/// gate in the [order](super::order), which stops a debug build that waits
/// under it.
pub struct AccessGate {
    gate: Ordered<RwLock<()>>,
}

impl Default for AccessGate {
    fn default() -> Self {
        Self {
            gate: Ordered::new(Place::AccessGate, RwLock::default()),
        }
    }
}

impl AccessGate {
    /// Run `action` holding the gate exclusively when `exclusive`, shared
    /// when `shared`, and not at all otherwise. A thread already holding it
    /// keeps what it holds.
    ///
    /// The gate is let go before what `action` wrote is delivered: a write
    /// that the delivery makes on another thread wants the gate, and the
    /// delivery waits for it. What `action` gave to [`Self::after`] runs when
    /// both are done.
    pub(crate) fn hold<T>(&self, exclusive: bool, shared: bool, action: impl FnOnce() -> T) -> T {
        if !exclusive && !shared {
            return action();
        }
        let key = std::ptr::from_ref(self).addr();
        if HELD.with(|held| held.borrow().contains(&key)) {
            return action();
        }
        // Declared before the batch, so it runs what was put off once the
        // batch has closed.
        let _put_off = (!Self::held()).then_some(PutOff);
        order::batch(|| {
            let _write;
            let _read;
            if exclusive {
                _write = self
                    .gate
                    .take(|gate| gate.write().unwrap_or_else(PoisonError::into_inner));
            } else {
                _read = self
                    .gate
                    .take(|gate| gate.read().unwrap_or_else(PoisonError::into_inner));
            }
            HELD.with(|held| held.borrow_mut().push(key));
            let _held = (Held(key), GateHeld::enter());
            action()
        })
    }

    /// Whether the calling thread holds an access gate.
    pub(crate) fn held() -> bool {
        GATES_HELD.get() > 0
    }

    /// Runs `work`, which waits for another thread, once the calling thread
    /// holds no access gate and has closed the batch of its hold. That is at
    /// once when it holds none.
    pub(crate) fn after(work: impl FnOnce() + 'static) {
        if Self::held() {
            PUT_OFF.with(|put_off| put_off.borrow_mut().push(Box::new(work)));
        } else {
            work();
        }
    }
}

impl Default for TransactionCoordinator {
    fn default() -> Self {
        Self {
            gate: Ordered::new(Place::Transactions, RwLock::default()),
            history_enabled: Arc::default(),
            active: Arc::default(),
            watches: Arc::default(),
        }
    }
}

impl TransactionCoordinator {
    /// The coordinator of one partition. It has a gate of its own, so writes
    /// in one partition do not wait for another. A command can write in root
    /// and in every partition, so all of them know the same commands.
    pub(crate) fn beside(root: &Self) -> Self {
        Self {
            gate: Ordered::new(Place::PartitionTransactions, RwLock::default()),
            history_enabled: Arc::clone(&root.history_enabled),
            active: Arc::clone(&root.active),
            watches: Arc::clone(&root.watches),
        }
    }

    pub(crate) fn enable_history(&self) {
        self.history_enabled.store(true, Ordering::Release);
    }

    pub(crate) fn coordinate<T>(&self, exclusive: bool, action: impl FnOnce() -> T) -> T {
        self.coordinate_guarded(exclusive, false, action)
    }

    /// [`Self::coordinate`], holding at least the shared gate when `guarded`,
    /// so the write cannot land inside an exclusive one.
    pub(crate) fn coordinate_guarded<T>(
        &self,
        exclusive: bool,
        guarded: bool,
        action: impl FnOnce() -> T,
    ) -> T {
        if !exclusive && !guarded && !self.history_enabled.load(Ordering::Acquire) {
            return action();
        }
        let key = std::ptr::from_ref(self).addr();
        if HELD.with(|held| held.borrow().contains(&key)) {
            return action();
        }
        // Release authority before the reactive batch drains callbacks.
        order::batch(|| {
            if exclusive {
                let _guard = self
                    .gate
                    .take(|gate| gate.write().unwrap_or_else(PoisonError::into_inner));
                HELD.with(|held| held.borrow_mut().push(key));
                let _held = Held(key);
                action()
            } else {
                let _guard = self
                    .gate
                    .take(|gate| gate.read().unwrap_or_else(PoisonError::into_inner));
                HELD.with(|held| held.borrow_mut().push(key));
                let _held = Held(key);
                action()
            }
        })
    }

    /// Runs `action` holding the gate of each of `coordinators` exclusively.
    /// They are taken in the order given, which has to be the same for all.
    pub(crate) fn hold_each<'a, T>(
        coordinators: impl Iterator<Item = &'a Self>,
        action: impl FnOnce() -> T,
    ) -> T {
        // Release authority before the reactive batch drains callbacks.
        order::batch(|| {
            let _gates: Vec<_> = coordinators
                .enumerate()
                .filter_map(|(nth, coordinator)| {
                    let key = std::ptr::from_ref(coordinator).addr();
                    if HELD.with(|held| held.borrow().contains(&key)) {
                        return None;
                    }
                    let gate = coordinator.gate.take_nth(nth.saturating_add(1), |gate| {
                        gate.write().unwrap_or_else(PoisonError::into_inner)
                    });
                    HELD.with(|held| held.borrow_mut().push(key));
                    Some((Held(key), gate))
                })
                .collect();
            action()
        })
    }

    /// Notes every write from now on, in root and in every partition. No
    /// reversal is half made at that moment. Another write is noted after it
    /// was handed to its store, so each one is either noted or with its store.
    pub(crate) fn watch(&self) -> Arc<Watch> {
        self.coordinate(true, || {
            let watch = Arc::new(Watch {
                written: Mutex::default(),
                all: Arc::clone(&self.watches),
            });
            self.watches.open.fetch_add(1, Ordering::AcqRel);
            let mut watches = self
                .watches
                .watches
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            watches.retain(|watch| watch.strong_count() > 0);
            watches.push(Arc::downgrade(&watch));
            drop(watches);
            watch
        })
    }

    /// Notes a row that another node wrote, also one that changes nothing in
    /// memory. The store has it already, so who read before has to read again.
    /// Call it with the gate held.
    pub(crate) fn shown(&self, event: &crate::wire::MEvent) {
        if self.is_watched() {
            self.note(&Noted::of(event, None));
        }
    }

    fn is_watched(&self) -> bool {
        self.watches.open.load(Ordering::Acquire) > 0
    }

    /// Notes a write that its store has.
    pub(crate) fn note(&self, noted: &Noted) {
        if !self.is_watched() {
            return;
        }
        let watches: Vec<_> = self
            .watches
            .watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for watch in watches {
            let mut written = watch.written();
            written.rows.extend(noted.row.clone());
            written.users.extend(noted.user.clone());
            written.transactions.extend(noted.transactions.clone());
            drop(written);
        }
    }

    pub(crate) fn begin(
        &self,
        tx: Arc<str>,
        actor: Option<crate::identity::UserId>,
    ) -> Arc<CommandActivity> {
        {
            let mut states = self
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let state = states.entry(tx.clone()).or_default();
            if let Some(actor) = actor {
                if state
                    .actor
                    .as_ref()
                    .is_some_and(|previous| *previous != actor)
                {
                    state.invalid = true;
                } else {
                    state.actor = Some(actor);
                }
            }
            state.commands = state.commands.saturating_add(1);
            drop(states);
        }
        Arc::new(CommandActivity {
            states: self.active.clone(),
            tx,
        })
    }

    pub(crate) fn busy(&self, tx: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(tx)
            .is_some_and(|state| state.commands > 0 || state.deliveries > 0)
    }

    pub(crate) fn busy_user(&self, user: &crate::identity::UserId, except: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(tx, state)| {
                tx.as_ref() != except
                    && state.actor.as_ref() == Some(user)
                    && (state.commands > 0 || state.deliveries > 0)
            })
    }

    /// Notes a write that its store has, and who completes its transaction.
    pub(crate) fn recorded(
        &self,
        record: &crate::server::EventRecord,
        backend: Arc<dyn crate::server::Persister>,
    ) {
        if self.is_watched() {
            self.note(&Noted::of(&record.event, record.provenance.as_ref()));
        }
        self.completed_by(record, backend);
    }

    /// Has `backend` store the end of the transaction that `record` is of.
    pub(crate) fn completed_by(
        &self,
        record: &crate::server::EventRecord,
        backend: Arc<dyn crate::server::Persister>,
    ) {
        // A store that keeps nothing has no part in where a command ends.
        if record.provenance.is_none() || !backend.durable() {
            return;
        }
        let mut states = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(state) = states.get_mut(&record.event.tx) {
            let user = record
                .provenance
                .as_ref()
                .and_then(|p| p.actor_user_id.as_ref());
            if let Some(user) = user.filter(|_| backend.supports_provenance()) {
                if state.actor.is_none() {
                    state.actor = Some(user.clone());
                }
                if state.completion.as_ref().is_some_and(|(previous, actor)| {
                    !Arc::ptr_eq(previous, &backend) || actor != user
                }) {
                    state.invalid = true;
                } else if state.completion.is_none() {
                    state.completion = Some((backend, user.clone()));
                }
            } else {
                state.invalid = true;
            }
        }
        drop(states);
    }

    pub(crate) fn queue(
        &self,
        tx: Arc<str>,
        provenance: Option<OperationProvenance>,
        count: usize,
    ) {
        if count == 0 {
            return;
        }
        let mut states = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = states.entry(tx).or_default();
        if state.deliveries > 0
            && state
                .provenance
                .as_ref()
                .and_then(|p| p.actor_user_id.as_ref())
                != provenance.as_ref().and_then(|p| p.actor_user_id.as_ref())
        {
            state.invalid = true;
            state.provenance = None;
        } else if !state.invalid {
            state.provenance = provenance;
        }
        state.deliveries = state.deliveries.saturating_add(count);
        drop(states);
    }

    pub(crate) fn receive(&self, tx: &Arc<str>) -> CommandCausation {
        let activity = self.begin(tx.clone(), None);
        let mut states = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let provenance = states.get_mut(tx).and_then(|state| {
            state.deliveries = state.deliveries.saturating_sub(1);
            state.provenance.clone()
        });
        drop(states);
        CommandCausation {
            provenance,
            _activity: activity,
        }
    }
}
