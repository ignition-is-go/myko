//! Answers that wait until what they are about is on the disk.
//!
//! A command changes rows in memory and hands them to a store, which writes
//! them on a thread of its own. Its caller gets the answer once they are
//! stored. [`Operation::run`] marks the thread while the command runs. A
//! store that takes a write in that time joins the operation, and tells it
//! later what became of its writes. The thread itself waits for nothing.
//!
//! A command that wrote nothing has an answer too, such as "not found" or
//! "none deleted". It can rest on a change that is in memory and not yet on
//! the disk. So it waits until all that waited when it ended is stored. With
//! nothing waiting it is answered at once.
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

/// Whether this process has a store that joins operations.
static JOINED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static CURRENT: RefCell<Option<Operation>> = const { RefCell::new(None) };
}

/// Names one operation for as long as the process runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OperationId(u64);

impl OperationId {
    /// An id that no operation has. A store takes one for somebody who waits
    /// and is no operation.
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
    /// The operation wrote nothing. What was written before its end is not
    /// known to be stored, and a kill can take it back.
    Before(String),
}

impl fmt::Display for NotStored {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => write!(formatter, "the change was refused, not stored: {why}"),
            Self::Unknown(why) => write!(
                formatter,
                "the change is not known to be on the disk, and may still be stored: {why}"
            ),
            Self::Before(why) => write!(
                formatter,
                "what was written before this answer is not known to be on the disk: {why}"
            ),
        }
    }
}

impl std::error::Error for NotStored {}

/// What runs once a store knows what became of an operation.
pub type WhenStored = Box<dyn FnOnce(Result<(), NotStored>) + Send>;

/// A store whose writes an answer waits for.
pub trait StoresOperations: Send + Sync {
    /// The operation `id` writes nothing more here. Calls `then` once all it
    /// wrote is on the disk, or with why that is not so. It must not block.
    fn ended(&self, id: OperationId, then: WhenStored);

    /// Calls `then` once all that waits now is on the disk, or with why that
    /// is not so. The operation wrote nothing here. It must not block.
    fn ended_without_a_write(&self, id: OperationId, then: WhenStored);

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
    /// What to call it.
    name: OnceLock<Arc<str>>,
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
        // Nobody hears an answer, so nobody has to know what it rests on.
        if then.is_none() {
            read_from.clear();
        }
        read_from.retain(|store| !holds(&wrote_to, store));
        let ends = wrote_to
            .into_iter()
            .map(|store| (store, true))
            .chain(read_from.into_iter().map(|store| (store, false)));
        let then = then.unwrap_or_else(|| Box::new(drop));
        end(self.id, ends.collect(), then);
    }
}

fn holds(stores: &[Arc<dyn StoresOperations>], store: &Arc<dyn StoresOperations>) -> bool {
    stores.iter().any(|held| Arc::ptr_eq(held, store))
}

/// Tells each store that the operation is at its end and whether it wrote
/// there, and calls `then` once all of them answered.
fn end(id: OperationId, mut stores: Vec<(Arc<dyn StoresOperations>, bool)>, then: WhenStored) {
    struct Left {
        then: Option<WhenStored>,
        stores: usize,
        outcome: Result<(), NotStored>,
    }
    let tell = |(store, wrote): (Arc<dyn StoresOperations>, bool), then| {
        if wrote {
            store.ended(id, then);
        } else {
            store.ended_without_a_write(id, then);
        }
    };
    if stores.len() <= 1 {
        match stores.pop() {
            Some(store) => tell(store, then),
            None => then(Ok(())),
        }
        return;
    }
    let left = Arc::new(Mutex::new(Left {
        then: Some(then),
        stores: stores.len(),
        outcome: Ok(()),
    }));
    for store in stores {
        let left = Arc::clone(&left);
        tell(
            store,
            Box::new(move |outcome: Result<(), NotStored>| {
                let mut left = left.lock().unwrap_or_else(PoisonError::into_inner);
                left.stores = left.stores.saturating_sub(1);
                left.outcome = match (std::mem::replace(&mut left.outcome, Ok(())), outcome) {
                    (Err(NotStored::Before(why)), Ok(()))
                    | (Ok(()), Err(NotStored::Before(why))) => Err(NotStored::Before(why)),
                    // One store refused its part and another may have the
                    // rest, so nobody can say that nothing is stored.
                    (Err(first), Ok(())) | (Ok(()), Err(first)) => {
                        Err(NotStored::Unknown(first.to_string()))
                    }
                    // What it says of its own writes comes first.
                    (Err(NotStored::Before(_)), Err(own)) => Err(own),
                    (Err(first), Err(_)) => Err(first),
                    (Ok(()), Ok(())) => Ok(()),
                };
                if left.stores > 0 {
                    return;
                }
                let done = left.then.take().map(|then| (then, left.outcome.clone()));
                drop(left);
                if let Some((then, outcome)) = done {
                    then(outcome);
                }
            }),
        );
    }
}

impl Operation {
    fn new() -> Self {
        Self(Arc::new(Shared {
            id: OperationId::fresh(),
            name: OnceLock::new(),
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

    /// Names it, unless it has a name.
    pub(crate) fn set_name(&self, name: &Arc<str>) {
        self.0.name.get_or_init(|| Arc::clone(name));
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
        if CURRENT.with(|current| current.borrow().is_some()) {
            return (work(), Unstored(None));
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
        let _restore = Restore(CURRENT.with(|current| current.replace(operation)));
        work()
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
        fn ended(&self, id: OperationId, then: WhenStored) {
            self.0.lock().unwrap().push((id, then));
        }

        fn ended_without_a_write(&self, id: OperationId, then: WhenStored) {
            self.ended(id, then);
        }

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
        one.answer(Err(NotStored::Before("late".into())));
        assert_eq!(told.try_recv(), Ok(Err(NotStored::Before("late".into()))));
        // A store it wrote to is asked once, and its own writes come first.
        let told = heard(
            Operation::run(|| {
                reads();
                join(&first);
            })
            .1,
        );
        assert_eq!((one.count(), two.count()), (1, 1));
        two.answer(Err(NotStored::Before("late".into())));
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
