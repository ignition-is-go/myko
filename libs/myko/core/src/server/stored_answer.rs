//! Answers that wait until what they are about is on the disk.
//!
//! A command changes rows in memory and hands them to a store, which writes
//! them on a thread of its own. Its caller gets the answer once they are
//! stored. [`Operation::run`] marks the thread while the command runs. A
//! store that takes a write in that time joins the operation, and tells it
//! later what became of its writes. The thread itself waits for nothing.
//!
//! A store that never joins makes nobody wait. The Postgres persister is one.

use std::{
    cell::RefCell,
    fmt,
    sync::{
        Arc, Mutex, PoisonError,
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

/// Why an operation is not known to be stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotStored {
    /// The store took none of it and never will.
    Refused(String),
    /// Nothing says that it is stored, and the store may still store it.
    Unknown(String),
}

impl fmt::Display for NotStored {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => write!(formatter, "the change was refused, not stored: {why}"),
            Self::Unknown(why) => write!(
                formatter,
                "the change is not known to be on the disk, and may still be stored: {why}"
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

struct Shared {
    id: OperationId,
    stores: Mutex<Vec<Arc<dyn StoresOperations>>>,
    then: Mutex<Option<WhenStored>>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        let stores = std::mem::take(
            self.stores
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let then = self
            .then
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        end(self.id, stores, then.unwrap_or_else(|| Box::new(drop)));
    }
}

/// Tells each store that the operation is at its end, and calls `then` once
/// all of them answered.
fn end(id: OperationId, stores: Vec<Arc<dyn StoresOperations>>, then: WhenStored) {
    struct Left {
        then: Option<WhenStored>,
        stores: usize,
        outcome: Result<(), NotStored>,
    }
    if stores.len() <= 1 {
        match stores.first() {
            Some(store) => store.ended(id, then),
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
        store.ended(
            id,
            Box::new(move |outcome| {
                let mut left = left.lock().unwrap_or_else(PoisonError::into_inner);
                left.stores = left.stores.saturating_sub(1);
                left.outcome = match (std::mem::replace(&mut left.outcome, Ok(())), outcome) {
                    // One store refused its part and another may have the
                    // rest, so nobody can say that nothing is stored.
                    (Err(first), Ok(())) | (Ok(()), Err(first)) => {
                        Err(NotStored::Unknown(first.to_string()))
                    }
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
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(Arc::new(Shared {
            id: OperationId(NEXT.fetch_add(1, Ordering::Relaxed)),
            stores: Mutex::default(),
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

    /// Adds `store` to those the operation waits for. A store calls this for
    /// each write it takes from the thread of an operation.
    pub fn join(&self, store: &Arc<dyn StoresOperations>) {
        let mut stores = self.0.stores.lock().unwrap_or_else(PoisonError::into_inner);
        if !stores.iter().any(|joined| Arc::ptr_eq(joined, store)) {
            stores.push(Arc::clone(store));
        }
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
    fn stores<R>(&self, read: impl FnOnce(&[Arc<dyn StoresOperations>]) -> R) -> R {
        let stores = self.0.as_ref().map(|operation| {
            let stores = operation.0.stores.lock();
            stores.unwrap_or_else(PoisonError::into_inner).clone()
        });
        read(&stores.unwrap_or_default())
    }

    /// Whether there is nothing to wait for.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        // The clones first: the work of one that is gone has joined its stores.
        let works_on = self
            .0
            .as_ref()
            .is_some_and(|operation| Arc::strong_count(&operation.0) > 1);
        self.stores(<[_]>::is_empty) && !(works_on && JOINED.load(Ordering::Acquire))
    }

    /// Whether the caller should see this stored before it does more.
    #[must_use]
    pub fn is_crowded(&self) -> bool {
        self.stores(|stores| stores.iter().any(|store| store.is_crowded()))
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
        stored.recv().unwrap_or_else(|_| {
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
    struct Held(Mutex<Vec<(OperationId, WhenStored)>>);

    impl StoresOperations for Held {
        fn ended(&self, id: OperationId, then: WhenStored) {
            self.0.lock().unwrap().push((id, then));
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
