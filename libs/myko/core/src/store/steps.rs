//! Whole steps.
//!
//! A step is what one write stores: one row, or the rows of a batch. While a
//! step is being stored the stores hold part of it. Whoever judges who may
//! read a row has to see every step whole, or it pairs a row with the place
//! that another step gave it.
//!
//! [`StoreRegistry::whole`] is the one way to read rows for that. A writer
//! stores its rows inside [`StoreRegistry::step`].
//!
//! # Lock order
//!
//! [`StoreRegistry::hold_rows`] has the order of all locks. The step is the
//! last and innermost of a write. A writer takes it after every gate and row
//! hold of the write path, around its calls to the store maps and around
//! nothing else. A reader takes it holding only locks that no writer takes:
//! the state of an answer, then an index of places. Under it a reader reads
//! store maps and nothing else.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use super::{
    StoreRegistry, hooks,
    order::{Kept, Ordered, Place},
};
use crate::{
    core::item::AnyItem,
    relationship::{AccessTree, FkExtractor, Placed, RowLookup},
};

/// The low bits of [`Steps::state`]: the steps that are being stored now.
const STORING: u64 = (1 << 20) - 1;
/// One step begun, in the high bits of [`Steps::state`].
const BEGUN: u64 = 1 << 20;
/// How often a read tries without the lock before it takes it.
const TRIES: usize = 4;

/// The steps of one server. A partition's registry uses root's.
pub struct Steps {
    /// Shared by a writer while it stores, exclusive for a reader that has
    /// tried often enough.
    lock: Ordered<parking_lot::RwLock<()>>,
    /// The count of steps begun, and of those being stored now.
    state: AtomicU64,
    /// Counts the changes of what a policy is made of.
    policy: AtomicU64,
}

impl Default for Steps {
    fn default() -> Self {
        Self {
            lock: Ordered::new(Place::Step, parking_lot::RwLock::default()),
            state: AtomicU64::default(),
            policy: AtomicU64::default(),
        }
    }
}

impl Steps {
    pub(crate) fn policy(&self) -> u64 {
        self.policy.load(Ordering::SeqCst)
    }

    pub(crate) fn policy_moved(&self) {
        self.policy.fetch_add(1, Ordering::SeqCst);
    }
}

/// Held while the rows of one step go into the stores.
struct Step<'a> {
    steps: &'a Steps,
    _storing: Kept<parking_lot::RwLockReadGuard<'a, ()>>,
}

impl Drop for Step<'_> {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        STORING_HERE.with(|depth| depth.set(depth.get().saturating_sub(1)));
        // Before the lock is let go, so that whoever takes it next for
        // writing finds no step counted.
        self.steps.state.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(debug_assertions)]
thread_local! {
    /// The steps that this thread is storing.
    static STORING_HERE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The stores between steps. Every step that it shows is stored whole, and
/// a policy read from these rows is the one that the steps made.
pub struct Whole<'a> {
    registry: &'a StoreRegistry,
    stamp: u64,
}

impl Whole<'_> {
    /// One stored row.
    #[must_use]
    pub fn row(&self, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>> {
        hooks::reach(hooks::Place::ReadRow);
        self.registry.get(entity_type)?.get_value(&Arc::from(id))
    }

    /// Every stored row of one type.
    #[must_use]
    pub fn rows(&self, entity_type: &str) -> Vec<Arc<dyn AnyItem>> {
        self.registry
            .get(entity_type)
            .map(|store| store.items_snapshot())
            .unwrap_or_default()
    }

    /// The stored row `id` and where it sits, as one pair.
    #[must_use]
    pub fn placed(&self, entity_type: &str, id: &str) -> Option<Placed> {
        let row = self.row(entity_type, id)?;
        Some(Placed {
            content: Arc::new(AccessTree::registered().content_of(row.as_ref(), self)),
            row,
        })
    }

    /// Names the steps that this read saw. What was read under one stamp is
    /// what the stores hold for as long as [`StoreRegistry::stamp`] gives the
    /// same.
    #[must_use]
    pub const fn stamp(&self) -> u64 {
        self.stamp
    }
}

impl crate::relationship::ancestry::sealed::Sealed for Whole<'_> {}

impl RowLookup for Whole<'_> {
    fn row(&self, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>> {
        Whole::row(self, entity_type, id)
    }

    fn referencing(&self, entity_type: &str, fk: FkExtractor, id: &str) -> Vec<Arc<dyn AnyItem>> {
        // A scan. The join types this serves are small next to the rows they
        // protect; an index is the next step if that stops being true.
        let mut out = Vec::new();
        if let Some(store) = self.registry.get(entity_type) {
            store.for_each(|_, join| {
                if fk(join.as_any()).is_some_and(|key| &*key == id) {
                    out.push(join.clone());
                }
            });
        }
        out
    }
}

impl StoreRegistry {
    /// Put the rows of one step into the stores. Every write of a row goes
    /// through here: `store` makes the calls to the store maps and nothing
    /// else, so nothing that reads a row is called before the step is whole.
    /// `types` names the types of the rows.
    ///
    /// A step that can change who may read a row is counted and keeps whole
    /// readers out while it stores. Any other step costs a lookup of each of
    /// its types and nothing else.
    pub fn step<'a, R>(
        &self,
        types: impl IntoIterator<Item = &'a str>,
        store: impl FnOnce() -> R,
    ) -> R {
        let Some(step) = self.begin(types) else {
            return store();
        };
        // The rows are delivered when the batch closes, which is after the
        // step is let go.
        self.staged(|| {
            let stored = store();
            drop(step);
            hooks::reach(hooks::Place::Stored);
            stored
        })
    }

    /// Run `store` so that no write it makes to a store of this registry is
    /// delivered before it returns.
    fn staged<R>(&self, store: impl FnOnce() -> R) -> R {
        let root = hyphae::scheduler::Domain::root();
        match self.partition_domain() {
            Some(partition) => root.batch(|| partition.batch(store)),
            None => root.batch(store),
        }
    }

    fn begin<'a>(&self, types: impl IntoIterator<Item = &'a str>) -> Option<Step<'_>> {
        let tree = AccessTree::registered();
        let policy_types = self.policy_types();
        if !tree.protects_anything() && policy_types.is_empty() {
            return None;
        }
        let (mut counts, mut policy) = (false, false);
        for entity_type in types {
            if policy_types.contains(&entity_type) {
                policy = true;
            } else {
                counts |= tree.affects_access(entity_type);
            }
        }
        if !counts && !policy {
            return None;
        }
        let steps = self.steps();
        let storing = steps.lock.take(parking_lot::RwLock::read);
        steps.state.fetch_add(BEGUN | 1, Ordering::SeqCst);
        #[cfg(debug_assertions)]
        STORING_HERE.with(|depth| depth.set(depth.get().saturating_add(1)));
        if policy {
            // Before the rows, so that whoever still sees the old count has
            // read none of them.
            steps.policy_moved();
        }
        Some(Step {
            steps,
            _storing: storing,
        })
    }

    /// Read the stores between steps.
    ///
    /// `read` can run more than once, and all but its last run can have seen
    /// half a step, so it returns what it found and changes nothing. It runs
    /// a few times beside the writers. Then it keeps them out for one run,
    /// which is how it ends under writers that never stop. A read that finds
    /// a step half stored waits for it at the lock, since that is where the
    /// step ends. It reads store maps and calls nothing that writes a row or
    /// waits for a delivery.
    pub fn whole<R>(&self, mut read: impl FnMut(&Whole<'_>) -> R) -> R {
        let steps = self.steps();
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            STORING_HERE.with(std::cell::Cell::get),
            0,
            "a whole read inside the step of its own thread"
        );
        for _ in 0..TRIES {
            let before = steps.state.load(Ordering::SeqCst);
            if before & STORING != 0 {
                break;
            }
            let found = read(&Whole {
                registry: self,
                stamp: before,
            });
            if steps.state.load(Ordering::SeqCst) == before {
                return found;
            }
        }
        self.whole_alone(read)
    }

    /// As [`Self::whole`], and no step starts while `read` runs. `read` runs
    /// once. Writers wait for it, so it is the last resort of a read.
    pub fn whole_alone<R>(&self, read: impl FnOnce(&Whole<'_>) -> R) -> R {
        let steps = self.steps();
        let _between = steps.lock.take(parking_lot::RwLock::write);
        read(&Whole {
            registry: self,
            stamp: steps.state.load(Ordering::SeqCst),
        })
    }

    /// Names the steps stored so far. It differs from the stamp of every
    /// earlier read once a step has started since.
    #[must_use]
    pub fn stamp(&self) -> u64 {
        self.steps().state.load(Ordering::SeqCst)
    }

    /// The stamp that a read has at least once every step begun by now is
    /// stored.
    #[must_use]
    pub fn begun(&self) -> u64 {
        self.stamp() & !STORING
    }

    /// The stored row `id` of `entity_type` and where it sits, with the stamp
    /// of the read.
    #[must_use]
    pub fn placed(&self, entity_type: &str, id: &str) -> (Option<Placed>, u64) {
        self.whole(|whole| (whole.placed(entity_type, id), whole.stamp()))
    }

    /// Name the types whose rows a policy is made of. A step that stores one
    /// moves [`Self::policy_step`]. The first call stays.
    pub fn policy_made_of(&self, types: &[&'static str]) {
        match self.root() {
            Some(root) => root.policy_made_of(types),
            None => drop(self.policy_types.set(types.into())),
        }
    }

    fn policy_types(&self) -> &[&'static str] {
        self.root().map_or_else(
            || self.policy_types.get().map_or(&[][..], |types| types),
            |root| root.policy_types(),
        )
    }

    /// Counts the changes of what a policy is made of. It moves when a step
    /// that stores such a row starts, so a policy read whole under one count
    /// is the policy for as long as the count stays.
    #[must_use]
    pub fn policy_step(&self) -> u64 {
        self.steps().policy()
    }

    pub(crate) fn steps(&self) -> &Steps {
        self.root().map_or(&self.steps, |root| root.steps())
    }
}
