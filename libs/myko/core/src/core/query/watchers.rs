//! Who is told that a stored row changed.
//!
//! An answer names each row that it holds. A change is then brought to the
//! answers that hold the row, and to no other. A row that an answer does not
//! hold can only come to it from its source.
//!
//! What a caller may do with a row is worked out once for all its answers,
//! see [`Reader`].

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use hyphae::{MapDiff, Materialize, Signal, SubscriptionGuard, Watchable, WeakCellMap};
use myko_auth::{Access, EntityAction};

use super::{ReadAccess, ReadPartition};
use crate::{
    core::item::AnyItem,
    relationship::{AncestryIndex, Moved, Placed, row_allows_under},
    store::{EntityStore, StoreRegistry},
};

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An answer that holds stored rows.
pub(super) trait Answer: Send + Sync {
    /// Look again at `rows`, as far as they are still held.
    fn look_at(&self, rows: &[Arc<str>]);
    /// Look again at every row.
    fn look_at_all(&self);
}

/// Names one answer to its [`Watchers`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct AnswerId(u64);

/// What an answer has to be told of the rows that it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Told {
    /// That a row sits somewhere else. Its source brings the row itself
    /// whenever it changes.
    Moves,
    /// That a row came or went, sits somewhere else, or can be judged another
    /// way by a rule. For an answer that no source brings rows to, and that
    /// gives only their ids.
    Places,
    /// Every change of a row.
    Changes,
}

/// What happened to a stored row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    /// A row above it moved it.
    Moved,
    /// It was written, and what may be done with it can differ.
    Placed,
    /// It was written, and who may read it stays.
    Written,
}

impl Told {
    const fn hears(self, change: Change) -> bool {
        match self {
            Self::Moves => matches!(change, Change::Moved),
            Self::Places => matches!(change, Change::Moved | Change::Placed),
            Self::Changes => true,
        }
    }
}

/// A set of answers. Most rows are in one answer or in none.
#[derive(Default)]
enum Answers {
    #[default]
    None,
    One(AnswerId),
    Many(BTreeSet<AnswerId>),
}

impl Answers {
    fn add(&mut self, answer: AnswerId) {
        match self {
            Self::None => *self = Self::One(answer),
            Self::One(one) => *self = Self::Many(BTreeSet::from([*one, answer])),
            Self::Many(many) => drop(many.insert(answer)),
        }
    }

    fn take_out(&mut self, answer: AnswerId) {
        match self {
            Self::None => {}
            Self::One(one) => {
                if *one == answer {
                    *self = Self::None;
                }
            }
            Self::Many(many) => {
                many.remove(&answer);
                if many.is_empty() {
                    *self = Self::None;
                }
            }
        }
    }

    const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    fn for_each(&self, mut each: impl FnMut(AnswerId)) {
        match self {
            Self::None => {}
            Self::One(one) => each(*one),
            Self::Many(many) => many.iter().copied().for_each(each),
        }
    }
}

/// The answers that hold one row.
#[derive(Default)]
struct Holders {
    of_moves: Answers,
    of_places: Answers,
    of_changes: Answers,
}

impl Holders {
    const fn told(&mut self, what: Told) -> &mut Answers {
        match what {
            Told::Moves => &mut self.of_moves,
            Told::Places => &mut self.of_places,
            Told::Changes => &mut self.of_changes,
        }
    }

    /// The answers that hear of `change`.
    fn for_each_told(&self, change: Change, mut each: impl FnMut(AnswerId)) {
        for (told, answers) in [
            (Told::Moves, &self.of_moves),
            (Told::Places, &self.of_places),
            (Told::Changes, &self.of_changes),
        ] {
            if told.hears(change) {
                answers.for_each(&mut each);
            }
        }
    }

    const fn is_empty(&self) -> bool {
        self.of_moves.is_none() && self.of_places.is_none() && self.of_changes.is_none()
    }
}

#[derive(Default)]
struct Held {
    by_row: HashMap<Arc<str>, Holders, ahash::RandomState>,
    answers: HashMap<AnswerId, (Told, Weak<dyn Answer>), ahash::RandomState>,
    last: u64,
}

/// An answer to tell, and the rows to tell it of.
type ToldOf = (Arc<dyn Answer>, Vec<Arc<str>>);

impl Held {
    /// The answers that hold one of `rows` and hear of what happened to it,
    /// each with those rows.
    fn to_tell(&self, rows: &[(Arc<str>, Change)]) -> Vec<ToldOf> {
        let mut of = HashMap::<AnswerId, Vec<Arc<str>>, ahash::RandomState>::default();
        for (row, change) in rows {
            if let Some(holders) = self.by_row.get(row) {
                holders.for_each_told(*change, |answer| {
                    of.entry(answer).or_default().push(row.clone());
                });
            }
        }
        of.into_iter()
            .filter_map(|(answer, rows)| Some((self.answers.get(&answer)?.1.upgrade()?, rows)))
            .collect()
    }
}

/// The rows of one entity type and the answers of one registry that hold
/// them.
pub(super) struct Watchers {
    pub(super) index: Arc<AncestryIndex>,
    held: Mutex<Held>,
    /// The moves of the index that were told.
    told: Mutex<u64>,
    readers: Mutex<HashMap<ReadPartition, Weak<Reader>>>,
    _guards: [SubscriptionGuard; 2],
}

impl Watchers {
    /// `None` for an unprotected type.
    pub(super) fn of(registry: &Arc<StoreRegistry>, entity_type: &str) -> Option<Arc<Self>> {
        let index = AncestryIndex::of(registry, entity_type)?;
        Some(
            registry.index(entity_type, format!("watchers:{entity_type}"), |_| {
                Self::build(index, registry, entity_type)
            }),
        )
    }

    fn build(
        index: Arc<AncestryIndex>,
        registry: &Arc<StoreRegistry>,
        entity_type: &str,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this: &Weak<Self>| {
            let (to, stores) = (this.clone(), Arc::downgrade(registry));
            let moves = index.noted().subscribe(move |_| {
                if let (Some(this), Some(registry)) = (to.upgrade(), stores.upgrade()) {
                    this.tell_moves(&registry);
                }
            });
            let to = this.clone();
            // Without the rows of now: none is held yet.
            let changes = registry
                .get_or_create(entity_type)
                .diffs()
                .materialize()
                .subscribe(move |signal| {
                    if let (Signal::Value(diff), Some(this)) = (signal, to.upgrade()) {
                        this.tell_changes(diff);
                    }
                });
            Self {
                index,
                held: Mutex::default(),
                told: Mutex::default(),
                readers: Mutex::default(),
                _guards: [moves, changes],
            }
        })
    }

    /// Bring what the delivered changes moved to the answers that hold it.
    fn tell_moves(&self, registry: &StoreRegistry) {
        let moved = {
            let mut told = lock(&self.told);
            self.index.commit(registry);
            self.index.moved_since(&mut told)
        };
        match moved {
            Moved::None => {}
            Moved::Rows(rows) => {
                self.tell(
                    &rows
                        .into_iter()
                        .map(|row| (row, Change::Moved))
                        .collect::<Vec<_>>(),
                );
            }
            Moved::Any => self.tell_all(Change::Moved),
        }
    }

    fn tell_changes(&self, diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>) {
        let mut rows = Vec::new();
        if self.changed_rows(diff, &mut rows) {
            self.tell(&rows);
        } else {
            self.tell_all(Change::Placed);
        }
    }

    /// The rows that `diff` names. `false` when it can be about every row.
    fn changed_rows(
        &self,
        diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>,
        rows: &mut Vec<(Arc<str>, Change)>,
    ) -> bool {
        match diff {
            MapDiff::Initial { .. } => return false,
            MapDiff::Insert { key, .. } | MapDiff::Remove { key, .. } => {
                rows.push((key.clone(), Change::Placed));
            }
            MapDiff::Update {
                key,
                old_value,
                new_value,
            } => {
                let stays = self
                    .index
                    .judges_alike(old_value.as_ref(), new_value.as_ref());
                let change = if stays {
                    Change::Written
                } else {
                    Change::Placed
                };
                rows.push((key.clone(), change));
            }
            MapDiff::Batch { changes } => {
                return changes.iter().all(|change| self.changed_rows(change, rows));
            }
        }
        true
    }

    /// Have the answers that hold one of `rows` look at it. No lock is held
    /// while they look.
    fn tell(&self, rows: &[(Arc<str>, Change)]) {
        // Its own statement, so that the lock is let go before the first look.
        let told = lock(&self.held).to_tell(rows);
        each_apart(told, |(answer, rows)| answer.look_at(&rows));
    }

    /// Have every answer that hears of `change` look at every row it holds.
    fn tell_all(&self, change: Change) {
        let told: Vec<_> = lock(&self.held)
            .answers
            .values()
            .filter(|(told, _)| told.hears(change))
            .filter_map(|(_, answer)| answer.upgrade())
            .collect();
        each_apart(told, |answer| answer.look_at_all());
    }

    /// A new answer, which holds no row yet.
    pub(super) fn join(&self, told: Told, answer: Weak<dyn Answer>) -> AnswerId {
        let mut held = lock(&self.held);
        held.last = held.last.wrapping_add(1);
        let id = AnswerId(held.last);
        held.answers.insert(id, (told, answer));
        id
    }

    /// `answer` holds `rows` from now on. Called before it reads them from
    /// the stores: a change that is stored after that read then finds it here.
    pub(super) fn hold<'a>(
        &self,
        answer: AnswerId,
        told: Told,
        rows: impl IntoIterator<Item = &'a Arc<str>>,
    ) {
        let mut held = lock(&self.held);
        for row in rows {
            held.by_row
                .entry(row.clone())
                .or_default()
                .told(told)
                .add(answer);
        }
    }

    /// `answer` holds `rows` no more.
    pub(super) fn let_go<'a>(
        &self,
        answer: AnswerId,
        told: Told,
        rows: impl IntoIterator<Item = &'a Arc<str>>,
    ) {
        let mut held = lock(&self.held);
        for row in rows {
            if let Some(holders) = held.by_row.get_mut(row) {
                holders.told(told).take_out(answer);
                if holders.is_empty() {
                    held.by_row.remove(row);
                }
            }
        }
    }

    /// `answer` is gone, and held `rows`.
    pub(super) fn leave<'a>(
        &self,
        answer: AnswerId,
        told: Told,
        rows: impl IntoIterator<Item = &'a Arc<str>>,
    ) {
        self.let_go(answer, told, rows);
        let gone = lock(&self.held).answers.remove(&answer);
        drop(gone);
    }

    /// What all answers for the caller of `access` share. `None` when `read`
    /// does not limit it.
    pub(super) fn reader(
        self: &Arc<Self>,
        read: &ReadAccess,
        access: &Arc<Access>,
    ) -> Option<Arc<Reader>> {
        let partition = read.partition()?;
        let mut readers = lock(&self.readers);
        if let Some(reader) = readers.get(&partition).and_then(Weak::upgrade) {
            return Some(reader);
        }
        let reader = Arc::new(Reader {
            watchers: self.clone(),
            partition,
            access: access.clone(),
            verdicts: Mutex::default(),
            store: Mutex::default(),
        });
        readers.insert(partition, Arc::downgrade(&reader));
        drop(readers);
        Some(reader)
    }
}

/// Tell each of `answers`, also when one before it panicked, as the rule of a
/// row can. Else the answers of other readers would keep what the change took
/// from them. The first panic goes on once all are told.
pub(super) fn each_apart<T>(answers: Vec<T>, tell: impl Fn(T)) {
    let mut first = None;
    for answer in answers {
        let told = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tell(answer)));
        first = first.or_else(|| told.err());
    }
    if let Some(panic) = first {
        std::panic::resume_unwind(panic);
    }
}

/// One caller under one revision of the policy, for one entity type. All
/// answers that are for this caller share it, and it goes with the last.
pub(super) struct Reader {
    pub(super) watchers: Arc<Watchers>,
    partition: ReadPartition,
    access: Arc<Access>,
    verdicts: Mutex<Verdicts>,
    /// The rows that the caller may read, while a build uses them.
    store: Mutex<Option<WeakStore>>,
}

type WeakStore = WeakCellMap<Arc<str>, Arc<dyn AnyItem>>;

/// What was decided since the stores last changed.
#[derive(Default)]
struct Verdicts {
    /// The steps that the stores had, see [`StoreRegistry::stamp`]. No
    /// verdict from before them is kept.
    stamp: u64,
    /// Each with the very row and place that it is about, and good for no
    /// other.
    by_id: HashMap<Arc<str>, (Placed, bool), ahash::RandomState>,
}

impl Verdicts {
    /// Keep `verdict` on row `id`, from a read at `stamp`, unless later ones
    /// are kept. Returns those from before it.
    fn keep(&mut self, id: &Arc<str>, verdict: (Placed, bool), stamp: u64) -> Self {
        let mut old = Self::default();
        if self.stamp < stamp {
            old.stamp = stamp;
            std::mem::swap(self, &mut old);
        }
        if self.stamp == stamp
            && let Some(replaced) = self.by_id.insert(id.clone(), verdict)
        {
            old.by_id.insert(id.clone(), replaced);
        }
        old
    }
}

impl Reader {
    /// Row `id` as the stores of `registry` have it between steps, and
    /// whether the caller may read it there.
    pub(super) fn stored(&self, registry: &StoreRegistry, id: &Arc<str>) -> Option<(Placed, bool)> {
        let (placed, stamp) = self.watchers.index.current_at(registry, id);
        let placed = placed?;
        let kept = lock(&self.verdicts)
            .by_id
            .get(id)
            .filter(|(about, _)| about.is(&placed))
            .map(|(_, allowed)| *allowed);
        if let Some(allowed) = kept {
            return Some((placed, allowed));
        }
        // A row rule is code of the application. No lock is held for it.
        let allowed = row_allows_under(
            &self.access,
            EntityAction::Read,
            placed.row.as_ref(),
            &placed.content,
        );
        let old = lock(&self.verdicts).keep(id, (placed.clone(), allowed), stamp);
        // It can hold the last of a row, which goes without the lock.
        drop(old);
        Some((placed, allowed))
    }

    pub(super) fn access(&self) -> &Access {
        &self.access
    }

    /// The rows that the caller may read. One map for all builds that use it
    /// at a time, made by `judged`.
    pub(super) fn store(&self, judged: impl FnOnce() -> EntityStore) -> EntityStore {
        let found = lock(&self.store).as_ref().and_then(WeakStore::upgrade);
        if let Some(found) = found {
            return found;
        }
        // Without the lock, since it judges every row.
        let made = judged();
        let mut kept = lock(&self.store);
        // Another thread can have made one meanwhile.
        let earlier = kept.as_ref().and_then(WeakStore::upgrade);
        if earlier.is_none() {
            *kept = Some(made.downgrade());
        }
        drop(kept);
        earlier.unwrap_or(made)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let mut readers = lock(&self.watchers.readers);
        // Another one can be in its place already.
        if readers
            .get(&self.partition)
            .is_some_and(|reader| std::ptr::eq(reader.as_ptr(), self))
        {
            readers.remove(&self.partition);
        }
    }
}
