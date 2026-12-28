//! A search that is open for a reader whose rows are limited.
//!
//! It is a fixed list of ids, best first, and for each whether its reader may
//! read the row now. A change is told to it only for a row on the list, and
//! then only that row is judged again.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use hyphae::{Cell, CellImmutable, CellMutable, Mutable, SubscriptionGuard, WeakCell};

use super::{
    ReadAccess, readable_id,
    watchers::{Answer, AnswerId, Reader, Told, Watchers},
};
use crate::store::StoreRegistry;

type Ids = Vec<Arc<str>>;

struct OpenSearch {
    read: ReadAccess,
    reader: Arc<Reader>,
    registry: Arc<StoreRegistry>,
    me: AnswerId,
    /// What was found, best first.
    found: Ids,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The ids of the rows that the reader may read.
    reach: HashSet<Arc<str>, ahash::RandomState>,
    out: Option<WeakCell<Arc<Ids>, CellMutable>>,
}

impl OpenSearch {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Judge `ids`, which are on the list. Whether one of them came into
    /// reach or left it.
    fn judge<'a>(&self, state: &mut State, ids: impl IntoIterator<Item = &'a Arc<str>>) -> bool {
        let mut changed = false;
        for id in ids {
            let allowed = self
                .reader
                .stored(&self.registry, id)
                .is_some_and(|(_, allowed)| allowed);
            // Asked after the row was read, see `ReadableRows`. After the
            // policy moved the answer changes no more.
            if self.read.is_current() {
                changed |= if allowed {
                    state.reach.insert(id.clone())
                } else {
                    state.reach.remove(id)
                };
            }
        }
        changed
    }

    fn answer(&self, state: &State) -> Arc<Ids> {
        let in_reach = |id: &&Arc<str>| state.reach.contains(*id);
        Arc::new(self.found.iter().filter(in_reach).cloned().collect())
    }

    // The state is held until the batch has the change, so that two looks
    // write the answer in the order in which they judged.
    #[allow(clippy::significant_drop_tightening)]
    fn look<'a>(&self, ids: impl IntoIterator<Item = &'a Arc<str>>) {
        let mut state = self.lock();
        if !self.judge(&mut state, ids) {
            return;
        }
        let Some(out) = state.out.as_ref().and_then(WeakCell::upgrade) else {
            return;
        };
        let answer = self.answer(&state);
        hyphae::batch(move || {
            out.set(answer);
            drop(state);
        });
    }
}

impl Answer for OpenSearch {
    fn look_at(&self, rows: &[Arc<str>]) {
        self.look(rows);
    }

    fn look_at_all(&self) {
        self.look(&self.found);
    }
}

impl Drop for OpenSearch {
    fn drop(&mut self) {
        self.reader
            .watchers
            .leave(self.me, Told::Places, &self.found);
    }
}

/// The ids of `found` whose rows of `entity_type` the caller of `read` may
/// read, now and later. An id that comes back into reach comes back to its
/// place. `None` when `read` does not limit the type.
pub fn open_search(
    entity_type: &str,
    found: &[Arc<str>],
    read: &ReadAccess,
    registry: &Arc<StoreRegistry>,
) -> Option<Cell<Arc<Ids>, CellImmutable>> {
    let access = read.filtering(entity_type)?;
    let reader = Watchers::of(registry, entity_type)?.reader(read, access)?;
    let search = Arc::new_cyclic(|this: &Weak<OpenSearch>| OpenSearch {
        read: read.clone(),
        me: reader.watchers.join(Told::Places, this.clone()),
        reader,
        registry: registry.clone(),
        found: found.to_vec(),
        state: Mutex::default(),
    });
    // Before the first look: a change that is stored after it finds the rows
    // here.
    let watchers = &search.reader.watchers;
    watchers.hold(search.me, Told::Places, &search.found);
    let mut state = search.lock();
    search.judge(&mut state, &search.found);
    if !read.is_current() {
        // The answer will change no more. It begins with the rights of now.
        let mut read = read.clone();
        let mut now = |id: &&Arc<str>| readable_id(entity_type, id, &mut read, registry).is_some();
        state.reach = search.found.iter().filter(&mut now).cloned().collect();
    }
    let out = Cell::new(search.answer(&state));
    state.out = Some(out.downgrade());
    drop(state);
    out.own(SubscriptionGuard::from_callback(move || {
        let _held = &search;
    }));
    Some(out.lock())
}
