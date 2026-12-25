//! Answers that wait until what they are about is on the disk.
//!
//! A command changes rows in memory and hands them to a store, which writes
//! them on a thread of its own. Its caller gets the answer once they are
//! stored. [`Operation::run`] marks the thread while the command runs. A
//! store that takes a write in that time joins the operation, and tells it
//! later what became of its writes. The thread itself waits for nothing.
//!
//! A command also rests on what it read. Others see a change as soon as it is
//! in memory, and a kill can take it back until it is on the disk. So the
//! operation notes what it reads, see [`Reads`], and tells the stores at its
//! end. Each saves the operation with, or after, every change that it can have
//! seen. A command that wrote nothing has an answer too, such as "not found"
//! or "none deleted", and waits for the same.
//!
//! A store that never joins makes nobody wait. The Postgres persister is one.

use std::{
    cell::RefCell,
    fmt,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use crate::store::{Reads, RestsOn, reads};

/// Whether this process has a store that joins operations.
static JOINED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static CURRENT: RefCell<Option<Operation>> = const { RefCell::new(None) };
}

/// Names one operation for as long as the process runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OperationId(u64);

impl OperationId {
    /// One that no other has.
    #[must_use]
    pub fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Why an operation is not known to be stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotStored {
    /// The store took none of it and never will.
    Refused(String),
    /// Nothing says that it is stored, and the store may still store it.
    Unknown(String),
    /// The operation wrote nothing. What it read can hold changes of others
    /// that a kill takes back, and nothing says that they are stored.
    RestsOn(String),
}

impl fmt::Display for NotStored {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => write!(formatter, "the change was refused, not stored: {why}"),
            Self::Unknown(why) => write!(
                formatter,
                "the change is not known to be on the disk, and may still be stored: {why}"
            ),
            Self::RestsOn(why) => write!(
                formatter,
                "the answer rests on changes that are not known to be on the disk: {why}"
            ),
        }
    }
}

impl std::error::Error for NotStored {}

/// What runs once a store knows what became of an operation.
pub type WhenStored = Box<dyn FnOnce(Result<(), NotStored>) + Send>;

/// How an operation, or a part of it, is at its end.
#[derive(Clone, Debug)]
pub struct End {
    /// Whether it wrote something here.
    pub wrote: bool,
    /// What it read, or changed after it had seen it.
    pub rests_on: Arc<RestsOn>,
}

/// A store whose writes an answer waits for.
pub trait StoresOperations: Send + Sync {
    /// The operation `id` writes nothing more here. All it wrote is stored
    /// with, or after, every change of another operation that `end` says it
    /// rests on. Calls `then` once both are on the disk, or with why that is
    /// not so. It must not block.
    fn ended(&self, id: OperationId, end: End, then: WhenStored);

    /// What the operation wrote so far is a whole of its own. The store saves
    /// it as if the operation were at its end, and what it writes later after
    /// it.
    fn stands(&self, id: OperationId, end: End);

    /// Whether nothing waits for the disk.
    fn is_settled(&self) -> bool;

    /// Whether so many writes wait that a caller should see its last operation
    /// stored before it begins another.
    fn is_crowded(&self) -> bool {
        false
    }
}

/// The work done for one caller, and the stores that took writes of it.
///
/// Work that runs elsewhere for the same caller holds a clone. The operation
/// is at its end once every clone is dropped.
#[derive(Clone)]
pub struct Operation(Arc<Shared>);

type Stores = Mutex<Vec<Arc<dyn StoresOperations>>>;

struct Shared {
    id: OperationId,
    /// What to call it, for those who wait for it.
    name: OnceLock<Arc<str>>,
    /// What it read so far.
    reads: Arc<Reads>,
    stores: Stores,
    /// The stores of the rows it can have read.
    rests_on: Stores,
    then: Mutex<Option<WhenStored>>,
}

/// Adds `store` when it is not there yet.
fn add(stores: &Stores, store: &Arc<dyn StoresOperations>) {
    let mut stores = stores.lock().unwrap_or_else(PoisonError::into_inner);
    if !holds(&stores, store) {
        stores.push(Arc::clone(store));
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let take = |stores: &mut Mutex<Vec<_>>| {
            std::mem::take(stores.get_mut().unwrap_or_else(PoisonError::into_inner))
        };
        let wrote_to = take(&mut self.stores);
        let mut read_from = take(&mut self.rests_on);
        let then = self
            .then
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // One that wrote nothing and that nobody hears of is done.
        if then.is_none() && wrote_to.is_empty() {
            read_from.clear();
        }
        read_from.retain(|store| !holds(&wrote_to, store));
        if wrote_to.is_empty() && read_from.is_empty() {
            if let Some(then) = then {
                then(Ok(()));
            }
            return;
        }
        let rests_on = Arc::new(self.reads.rests_on());
        end(self.id, wrote_to, read_from, &rests_on, then);
    }
}

fn holds(stores: &[Arc<dyn StoresOperations>], store: &Arc<dyn StoresOperations>) -> bool {
    stores.iter().any(|held| Arc::ptr_eq(held, store))
}

/// Tells each store that the operation is at its end, and calls `then` once
/// all of them answered.
///
/// Those it only read from are first. Its writes in one store must not be on
/// the disk before the changes in another that they rest on.
fn end(
    id: OperationId,
    wrote_to: Vec<Arc<dyn StoresOperations>>,
    read_from: Vec<Arc<dyn StoresOperations>>,
    rests_on: &Arc<RestsOn>,
    then: Option<WhenStored>,
) {
    let then = then.unwrap_or_else(|| Box::new(drop));
    let read = End {
        wrote: false,
        rests_on: Arc::clone(rests_on),
    };
    let wrote = End {
        wrote: true,
        rests_on: Arc::clone(rests_on),
    };
    if wrote_to.is_empty() || read_from.is_empty() {
        let (stores, end) = if wrote_to.is_empty() {
            (read_from, read)
        } else {
            (wrote_to, wrote)
        };
        tell(id, stores, &end, then);
        return;
    }
    tell(
        id,
        read_from,
        &read,
        Box::new(move |rests| {
            tell(
                id,
                wrote_to,
                &wrote,
                Box::new(move |own| then(both(own, rests))),
            );
        }),
    );
}

/// Tells `stores` how the operation is at its end, and calls `then` once all
/// of them answered.
fn tell(id: OperationId, mut stores: Vec<Arc<dyn StoresOperations>>, end: &End, then: WhenStored) {
    struct Left {
        then: Option<WhenStored>,
        stores: usize,
        outcome: Option<Result<(), NotStored>>,
    }
    if stores.len() == 1
        && let Some(store) = stores.pop()
    {
        store.ended(id, end.clone(), then);
        return;
    }
    let left = Arc::new(Mutex::new(Left {
        then: Some(then),
        stores: stores.len(),
        outcome: None,
    }));
    for store in stores {
        let left = Arc::clone(&left);
        store.ended(
            id,
            end.clone(),
            Box::new(move |outcome: Result<(), NotStored>| {
                let mut left = left.lock().unwrap_or_else(PoisonError::into_inner);
                left.stores = left.stores.saturating_sub(1);
                let outcome = match left.outcome.take() {
                    Some(earlier) => both(earlier, outcome),
                    None => outcome,
                };
                let then = if left.stores == 0 {
                    left.then.take()
                } else {
                    None
                };
                left.outcome = Some(outcome.clone());
                drop(left);
                if let Some(then) = then {
                    then(outcome);
                }
            }),
        );
    }
}

/// What two stores say of one operation, in one.
fn both(first: Result<(), NotStored>, second: Result<(), NotStored>) -> Result<(), NotStored> {
    match (first, second) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(NotStored::RestsOn(why)), Ok(())) | (Ok(()), Err(NotStored::RestsOn(why))) => {
            Err(NotStored::RestsOn(why))
        }
        // One store refused its part and another may have the rest, so nobody
        // can say that nothing is stored.
        (Err(why), Ok(())) | (Ok(()), Err(why)) => Err(NotStored::Unknown(why.to_string())),
        // What it says of its own writes comes first.
        (Err(NotStored::RestsOn(_)), Err(own)) => Err(own),
        (Err(first), Err(_)) => Err(first),
    }
}

impl Operation {
    fn new() -> Self {
        Self(Arc::new(Shared {
            id: OperationId::fresh(),
            name: OnceLock::new(),
            reads: Arc::default(),
            stores: Mutex::default(),
            rests_on: Mutex::default(),
            then: Mutex::default(),
        }))
    }

    /// Says that this process has a store that joins operations. A store calls
    /// it when it opens. From then on an answer also waits for the work that
    /// other threads still do for its operation, which may write to the store.
    pub fn expect_stores() {
        JOINED.store(true, Ordering::Release);
    }

    /// The operation this thread works for.
    #[must_use]
    pub fn current() -> Option<Self> {
        CURRENT.with(|current| current.borrow().clone())
    }

    #[must_use]
    pub fn id(&self) -> OperationId {
        self.0.id
    }

    /// What to call it. The first name stays, which is that of the command
    /// that somebody sent.
    #[must_use]
    pub fn name(&self) -> Option<Arc<str>> {
        self.0.name.get().cloned()
    }

    /// Names it, and says whether it had no name before.
    pub(crate) fn set_name(&self, name: &Arc<str>) -> bool {
        self.0.name.set(Arc::clone(name)).is_ok()
    }

    /// Whether `store` has writes of the operation.
    #[must_use]
    pub fn wrote_to(&self, store: &Arc<dyn StoresOperations>) -> bool {
        let stores = self.0.stores.lock().unwrap_or_else(PoisonError::into_inner);
        holds(&stores, store)
    }

    /// Says that what the operation wrote so far is a whole of its own.
    pub(crate) fn stands(&self) {
        let stores = self
            .0
            .stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if stores.is_empty() {
            return;
        }
        let end = End {
            wrote: true,
            rests_on: Arc::new(self.0.reads.rests_on()),
        };
        for store in stores {
            store.stands(self.0.id, end.clone());
        }
    }

    /// Adds `store` to those the operation waits for. A store calls this for
    /// each write it takes from the thread of an operation.
    pub fn join(&self, store: &Arc<dyn StoresOperations>) {
        add(&self.0.stores, store);
    }

    /// Adds `store` to those whose rows the operation can read. A server calls
    /// this for each of its stores.
    pub fn rest_on(&self, store: &Arc<dyn StoresOperations>) {
        add(&self.0.rests_on, store);
    }

    /// Runs `work` as one operation, and returns what it wrote and nobody has
    /// waited for. Inside another operation it is a part of that one, which
    /// then has all to wait for.
    pub fn run<R>(work: impl FnOnce() -> R) -> (R, Unstored) {
        if let Some(operation) = Self::current() {
            // Also when it is called by what a write set off.
            let reads = Arc::clone(&operation.0.reads);
            drop(operation);
            return (reads::reading_for(Some(reads), work), Unstored(None));
        }
        let operation = Self::new();
        let done = Self::within(Some(operation.clone()), work);
        (done, Unstored(Some(operation)))
    }

    /// Runs `work` as a part of `operation`, on any thread. With `None` it is
    /// a part of none.
    pub fn within<R>(operation: Option<Self>, work: impl FnOnce() -> R) -> R {
        /// Puts back what was there, also when the work panics.
        struct Restore(Option<Operation>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let outer = self.0.take();
                let inner = CURRENT.with(|current| current.replace(outer));
                // Dropped after the borrow: it can be the last clone, and
                // then calls the stores.
                drop(inner);
            }
        }
        let reads = operation.as_ref().map(|it| Arc::clone(&it.0.reads));
        let _restore = Restore(CURRENT.with(|current| current.replace(operation)));
        reads::reading_for(reads, work)
    }
}

/// The writes of an operation that nobody has waited for. When this is
/// dropped, they are stored all the same, and nobody hears of it.
#[must_use = "the caller of the operation is to be answered once this is stored"]
pub struct Unstored(Option<Operation>);

impl Unstored {
    fn stores(&self, which: fn(&Shared) -> &Stores) -> Vec<Arc<dyn StoresOperations>> {
        self.0.as_ref().map_or_else(Vec::new, |operation| {
            let stores = which(&operation.0).lock();
            stores.unwrap_or_else(PoisonError::into_inner).clone()
        })
    }

    /// Whether there is nothing to wait for.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        // The clones first: the work of one that is gone has joined its stores.
        let works_on = self
            .0
            .as_ref()
            .is_some_and(|operation| Arc::strong_count(&operation.0) > 1);
        self.stores(|shared| &shared.stores).is_empty()
            && !(works_on && JOINED.load(Ordering::Acquire))
            && self
                .stores(|shared| &shared.rests_on)
                .iter()
                .all(|store| store.is_settled())
    }

    /// Whether the caller should see this stored before it does more.
    #[must_use]
    pub fn is_crowded(&self) -> bool {
        self.stores(|shared| &shared.stores)
            .iter()
            .any(|store| store.is_crowded())
    }

    /// Calls `then` once all is stored, or with why it is not. It runs at once
    /// when there is nothing to wait for, and otherwise on a thread of the
    /// store, so it must be short and must not block.
    pub fn when_stored(mut self, then: impl FnOnce(Result<(), NotStored>) + Send + 'static) {
        if self.is_empty() {
            then(Ok(()));
            return;
        }
        if let Some(operation) = self.0.take() {
            *operation
                .0
                .then
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(then));
        }
    }

    /// Blocks until all is stored. The store sets how long that can take.
    ///
    /// # Errors
    ///
    /// Returns why the writes are not known to be stored.
    pub fn wait(self) -> Result<(), NotStored> {
        if self.is_empty() {
            return Ok(());
        }
        let (done, stored) = flume::bounded(1);
        self.when_stored(move |outcome| drop(done.send(outcome)));
        super::aside(|| stored.recv()).unwrap_or_else(|_| {
            Err(NotStored::Unknown(
                "the store went away and gave no answer".to_owned(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Keeps each end until the test says what became of it.
    #[derive(Default)]
    struct Held(Mutex<Vec<(OperationId, WhenStored)>>, AtomicBool);

    impl StoresOperations for Held {
        fn ended(&self, id: OperationId, _: End, then: WhenStored) {
            self.0.lock().unwrap().push((id, then));
        }

        fn stands(&self, _: OperationId, _: End) {}

        fn is_settled(&self) -> bool {
            !self.1.load(Ordering::Relaxed)
        }
    }

    impl Held {
        fn count(&self) -> usize {
            self.0.lock().unwrap().len()
        }

        fn answer(&self, outcome: Result<(), NotStored>) {
            let (_, then) = self.0.lock().unwrap().remove(0);
            then(outcome);
        }
    }

    fn store() -> (Arc<Held>, Arc<dyn StoresOperations>) {
        let held = Arc::new(Held::default());
        (held.clone(), held)
    }

    fn join(store: &Arc<dyn StoresOperations>) {
        Operation::current().unwrap().join(store);
    }

    fn heard(unstored: Unstored) -> flume::Receiver<Result<(), NotStored>> {
        let (tell, told) = flume::unbounded();
        unstored.when_stored(move |outcome| tell.send(outcome).unwrap());
        told
    }

    #[test]
    fn an_operation_that_wrote_nothing_is_answered_at_once() {
        let ((), unstored) = Operation::run(|| ());
        assert!(unstored.is_empty());
        assert_eq!(heard(unstored).try_recv(), Ok(Ok(())));
        assert!(Operation::current().is_none());
    }

    #[test]
    fn an_answer_that_rests_on_what_waits_does_so_too_and_only_then() {
        let ((one, first), (two, second)) = (store(), store());
        let reads = || {
            let operation = Operation::current().unwrap();
            operation.rest_on(&first);
            operation.rest_on(&second);
        };
        assert_eq!(heard(Operation::run(reads).1).try_recv(), Ok(Ok(())));
        one.1.store(true, Ordering::Relaxed);
        // Nobody asks.
        drop(Operation::run(reads));
        assert_eq!((one.count(), two.count()), (0, 0));
        let told = heard(Operation::run(reads).1);
        two.answer(Ok(()));
        assert!(told.try_recv().is_err());
        one.answer(Err(NotStored::RestsOn("late".into())));
        assert_eq!(told.try_recv(), Ok(Err(NotStored::RestsOn("late".into()))));
        // A store it wrote to is asked once, and after those it read from. What
        // it says of its own writes comes first.
        let told = heard(
            Operation::run(|| {
                reads();
                join(&first);
            })
            .1,
        );
        assert_eq!((one.count(), two.count()), (0, 1));
        two.answer(Err(NotStored::RestsOn("late".into())));
        assert_eq!(one.count(), 1);
        one.answer(Err(NotStored::Unknown("own".into())));
        assert_eq!(told.try_recv(), Ok(Err(NotStored::Unknown("own".into()))));
    }

    #[test]
    fn an_answer_waits_for_every_store_and_every_part() {
        let ((one, first), (two, second)) = (store(), store());
        let (elsewhere, unstored) = Operation::run(|| {
            join(&first);
            join(&first);
            let ((), inner) = Operation::run(|| join(&second));
            assert!(inner.is_empty(), "the outer operation waits for it");
            Operation::current()
        });
        let told = heard(unstored);
        assert_eq!(one.count(), 0, "a part of it still runs");
        Operation::within(elsewhere, || join(&first));
        assert_eq!((one.count(), two.count()), (1, 1));
        one.answer(Ok(()));
        assert!(told.try_recv().is_err(), "a store has not answered");
        two.answer(Err(NotStored::Refused("no".into())));
        assert!(matches!(told.try_recv(), Ok(Err(NotStored::Unknown(_)))));
    }

    #[test]
    fn a_panic_and_a_drop_end_the_operation_too() {
        let (held, joined) = store();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Operation::run(|| {
                join(&joined);
                std::panic::resume_unwind(Box::new(()));
            })
        }));
        assert!(panicked.is_err());
        assert_eq!(held.count(), 1);
        assert!(Operation::current().is_none());
        drop(Operation::run(|| join(&joined)));
        assert_eq!(held.count(), 2);
    }
}
