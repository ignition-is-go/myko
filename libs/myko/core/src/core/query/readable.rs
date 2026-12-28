//! The read gate: which rows of a protected type a request may see.
//!
//! Rows are filtered where a request-scoped read obtains them, so windows,
//! counts, by-id lookups and everything derived from a query see only
//! readable rows and nothing downstream filters again. A denied row is
//! indistinguishable from a missing one.

//!
//! Every row is judged where the stores have it between steps, see
//! [`StoreRegistry::whole`]. A step is what one write stores, so a row never
//! goes out under a right that the step that wrote it takes away, and never
//! with the content it had before the step that gave the right.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use hyphae::{CellMap, MapDiff, SubscriptionGuard, Watchable, WeakCellMap};
use myko_auth::{Access, AuthSession, Content, EntityAction};

use super::{
    FilteredCellMap,
    watchers::{Answer, AnswerId, Reader, Told, Watchers},
};
use crate::{
    core::item::AnyItem,
    relationship::{AccessTree, AncestryIndex, Placed, content_of, row_allows_under, same},
    store::{EntityStore, StoreRegistry, Whole},
};

/// Identifies a set of callers whose row decisions agree everywhere under
/// one revision of the policy, so they can share one filtered graph. Part of
/// every graph cache key.
///
/// The revision is part of it. Two callers that agree under one policy can
/// differ under the next one, and a graph holds rows that were judged a
/// while ago. So a graph serves one revision: after the policy moved its
/// gates show nothing more, and a caller binds again, to a graph of the
/// revision in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadPartition(u128);

impl std::fmt::Display for ReadPartition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// What a request may read, and the policy revision it was resolved at.
#[derive(Clone)]
pub struct ReadAccess {
    rights: Rights,
    /// Whose access this is, `None` when no policy decides it.
    from: Option<Resolved>,
}

#[derive(Clone)]
enum Rights {
    /// Internal requests, authorizers that do not restrict rows, and
    /// applications with no protected type. Graphs carry no filter node.
    Unrestricted,
    Restricted {
        access: Arc<Access>,
        partition: ReadPartition,
    },
}

#[derive(Clone)]
struct Resolved {
    auth: AuthSession,
    /// Read before the access was resolved.
    revision: u64,
}

impl std::fmt::Debug for ReadAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.partition() {
            Some(partition) => write!(f, "ReadAccess({partition})"),
            None => f.write_str("ReadAccess(unrestricted)"),
        }
    }
}

/// How often a one-shot read resolves the caller's access again before it
/// keeps the writers out.
const TRIES: usize = 4;

impl ReadAccess {
    /// Every row, whatever the policy says. For internal requests.
    #[must_use]
    pub const fn unrestricted() -> Self {
        Self {
            rights: Rights::Unrestricted,
            from: None,
        }
    }

    /// Resolve the caller's access now. A subscription keeps the graph built
    /// from this value; rebinding on a policy change resolves it again and
    /// compares [`Self::partition`].
    #[must_use]
    pub fn of(auth: Option<&AuthSession>) -> Self {
        let tree = AccessTree::registered();
        let Some(auth) = auth.filter(|_| tree.protects_anything()) else {
            return Self::unrestricted();
        };
        // The revision first. The rights are then of that revision or of a
        // later one, and `is_current` tells which. Read the other way round,
        // rights from before a step could pass for the rights after it.
        let revision = auth.policy_revision();
        crate::store::hooks::reach(crate::store::hooks::Place::RevisionRead);
        let rights = Self::rights(tree, auth, revision);
        Self {
            rights,
            from: Some(Resolved {
                auth: auth.clone(),
                revision,
            }),
        }
    }

    fn rights(tree: &AccessTree, auth: &AuthSession, revision: u64) -> Rights {
        let Some(access) = auth.access() else {
            return Rights::Unrestricted;
        };
        if access.is_unrestricted() {
            return Rights::Unrestricted;
        }
        // A caller that reads every protected row (an admin) filters
        // nothing, so it keeps the shared unfiltered graphs. Row rules can
        // narrow any caller, so they rule this out.
        if !tree.has_row_rules()
            && tree
                .protected_types()
                .all(|entity_type| access.reads_every_row(entity_type))
        {
            return Rights::Unrestricted;
        }
        // Row rules see `who`, which the access fingerprint leaves out.
        let partition = ReadPartition(if tree.has_row_rules() {
            myko_auth::fingerprint(&(access.fingerprint(), access.who(), revision))
        } else {
            myko_auth::fingerprint(&(access.fingerprint(), revision))
        });
        Rights::Restricted { access, partition }
    }

    /// Whether the policy is still the one this was resolved from. Whoever
    /// hands out a row that was judged with this checks it after the row was
    /// read: a step can change the row and the policy together.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.from
            .as_ref()
            .is_none_or(|from| from.auth.policy_revision() == from.revision)
    }

    /// Whether `other` lets the same caller read the same rows. The revision
    /// of the policy can differ.
    pub(super) fn same_rights(&self, other: &Self) -> bool {
        match (&self.rights, &other.rights) {
            (Rights::Unrestricted, Rights::Unrestricted) => true,
            (Rights::Restricted { access: left, .. }, Rights::Restricted { access: right, .. }) => {
                left.fingerprint() == right.fingerprint() && left.who() == right.who()
            }
            _ => false,
        }
    }

    /// The same caller's access, resolved now.
    #[must_use]
    pub fn again(&self) -> Self {
        Self::of(self.from.as_ref().map(|from| &from.auth))
    }

    #[must_use]
    pub const fn partition(&self) -> Option<ReadPartition> {
        match &self.rights {
            Rights::Unrestricted => None,
            Rights::Restricted { partition, .. } => Some(*partition),
        }
    }

    /// The access to filter `entity_type` by, `None` when its rows pass
    /// unfiltered.
    #[must_use]
    pub fn filtering(&self, entity_type: &str) -> Option<&Arc<Access>> {
        match &self.rights {
            Rights::Restricted { access, .. }
                if AccessTree::registered().is_protected(entity_type) =>
            {
                Some(access)
            }
            _ => None,
        }
    }

    /// Whether a policy decides which rows of `entity_type` the caller reads,
    /// also when at present it gives all of them.
    #[must_use]
    pub fn judges(&self, entity_type: &str) -> bool {
        self.from.is_some() && AccessTree::registered().is_protected(entity_type)
    }

    /// Whether the caller may read `row` where `content` says it sits.
    #[must_use]
    pub fn allows(&self, row: &dyn AnyItem, content: &Content) -> bool {
        self.filtering(row.entity_type())
            .is_none_or(|access| row_allows_under(access, EntityAction::Read, row, content))
    }

    /// Read the stores between steps, for the access that the caller has
    /// there. For a one-shot read.
    ///
    /// `collect` gathers rows and where they sit. It can run more than once
    /// and judges nothing: what it returns is judged with [`Self::allows`]
    /// afterwards, against this access, which is then the one of the policy
    /// that the same steps made.
    pub fn read_whole<R>(
        &mut self,
        registry: &StoreRegistry,
        mut collect: impl FnMut(&Whole<'_>, &Self) -> R,
    ) -> R {
        for _ in 0..TRIES {
            let (found, current) = registry.whole(|whole| {
                let found = collect(whole, self);
                (found, self.is_current())
            });
            if current {
                return found;
            }
            *self = self.again();
        }
        // The policy keeps changing. No step starts while it is resolved
        // once more and the rows are read.
        registry.whole_alone(|whole| {
            *self = self.again();
            collect(whole, self)
        })
    }

    /// As [`Self::read_whole`], for each of `items`. Each is read between
    /// steps of its own, so that a long list keeps no writer out. The access
    /// is the one in force after the last of them was read, and it is good
    /// for all of them: had it moved meanwhile, all would be read again.
    pub(super) fn read_each<T, R>(
        &mut self,
        registry: &StoreRegistry,
        items: &[T],
        collect: impl Fn(&Whole<'_>, &T) -> R,
    ) -> Vec<R> {
        for _ in 0..TRIES {
            let found = items
                .iter()
                .map(|item| registry.whole(|whole| collect(whole, item)))
                .collect();
            if self.is_current() {
                return found;
            }
            *self = self.again();
        }
        // No step starts while the policy is resolved once more.
        registry.whole_alone(|whole| {
            *self = self.again();
            items.iter().map(|item| collect(whole, item)).collect()
        })
    }

    /// What `answer` gives for one access that was in force from its start to
    /// its end. It is made again for as long as the policy moves meanwhile.
    pub(crate) fn steadily<R>(mut self, mut answer: impl FnMut(&mut Self) -> R) -> R {
        loop {
            let began = self.clone();
            let given = answer(&mut self);
            if self.is_current() && self.same_rights(&began) {
                return given;
            }
            self = self.again();
        }
    }

    /// Whether every row of `entity_type` goes to the caller, by the policy in
    /// force. Rows that were read before this was asked need no other look.
    pub(super) fn takes_all_now(&mut self, entity_type: &str) -> bool {
        if !self.is_current() {
            *self = self.again();
        }
        self.filtering(entity_type).is_none() && self.is_current()
    }
}

/// `source` restricted to the rows of `entity_type` the caller may read.
///
/// Each row is judged where the stores have it between steps, see [`gate`].
/// The answer is for the access in `read` and for the revision of the policy
/// that gave it. Once the policy moved the answer changes no more, so every
/// row in it was readable under that access where the stores had it. A
/// caller that wants the rows of the policy in force asks again.
#[must_use]
pub fn readable(
    source: FilteredCellMap,
    entity_type: &str,
    read: &ReadAccess,
    registry: &Arc<StoreRegistry>,
) -> FilteredCellMap {
    if read.filtering(entity_type).is_none() {
        return source;
    }
    readable_rows(&source, entity_type, read, registry).lock()
}

/// As [`readable`], for a type that `read` filters.
fn readable_rows(
    source: &FilteredCellMap,
    entity_type: &str,
    read: &ReadAccess,
    registry: &Arc<StoreRegistry>,
) -> EntityStore {
    let Some(rows) = ReadableRows::new(entity_type, read, registry) else {
        return CellMap::new();
    };
    rows.of(source)
}

/// Every row of `entity_type` that the caller may read, `None` when `read`
/// does not filter the type. All builds for one caller use one map.
pub(super) fn readable_store(
    entity_type: &str,
    read: &ReadAccess,
    registry: &Arc<StoreRegistry>,
) -> Option<EntityStore> {
    let rows = ReadableRows::new(entity_type, read, registry)?;
    let reader = rows.reader.clone();
    Some(reader.store(|| {
        let every = registry.get_or_create(entity_type).as_ref().clone().lock();
        // Whoever asks first, it lives where the stores live.
        registry.born_here(|| rows.of(&every))
    }))
}

/// As [`readable_store`], judged now and for one build.
pub(super) fn readable_store_now(
    entity_type: &str,
    read: &ReadAccess,
    registry: &Arc<StoreRegistry>,
) -> Option<EntityStore> {
    let rows = ReadableRows::new(entity_type, read, registry)?;
    let every = registry.get_or_create(entity_type).as_ref().clone().lock();
    Some(registry.born_here(|| rows.of(&every)))
}

/// What a build made, without the rows that its caller may not have. For a
/// type that `read` filters.
///
/// While everything that the build read was judged for the caller, a row
/// whose id the stores have goes out when the caller may read the stored row,
/// with whatever content the build gave it. A row whose id no store has goes
/// out as it is, unless the stores had it while the build held it.
///
/// `marks` says when the build was given anything else. From then on its rows
/// are judged as [`readable`] judges them, so only rows that the stores have
/// go out.
///
/// The answer keeps `stores`, which were made for the build.
pub(super) fn readable_output(
    built: &FilteredCellMap,
    entity_type: &str,
    read: &ReadAccess,
    registry: &Arc<StoreRegistry>,
    marks: Arc<Marks>,
    stores: Vec<Arc<EntityStore>>,
) -> FilteredCellMap {
    let Some(rows) = ReadableRows::new(entity_type, read, registry) else {
        return CellMap::new().lock();
    };
    let follows = Follows::Rows {
        watchers: rows.reader.watchers.clone(),
        told: Told::Changes,
        every_time: rows.outside,
    };
    let out = gate(built, follows, move |id, row| {
        rows.judge_made(id, row, &marks)
    });
    if !stores.is_empty() {
        out.own(SubscriptionGuard::from_callback(move || {
            let _held = &stores;
        }));
    }
    out.lock()
}

/// The rows of one protected type, judged for one caller.
struct ReadableRows {
    read: ReadAccess,
    reader: Arc<Reader>,
    registry: Arc<StoreRegistry>,
    /// A source of its own makes the rows, and no store has them.
    outside: bool,
}

impl ReadableRows {
    /// `None` when `read` does not filter `entity_type`.
    fn new(entity_type: &str, read: &ReadAccess, registry: &Arc<StoreRegistry>) -> Option<Self> {
        let access = read.filtering(entity_type)?;
        Some(Self {
            read: read.clone(),
            reader: Watchers::of(registry, entity_type)?.reader(read, access)?,
            registry: registry.clone(),
            outside: super::has_entity_source(entity_type),
        })
    }

    /// `source`, which holds rows as they are stored and brings each change
    /// of them, without what the caller may not read.
    fn of(self, source: &FilteredCellMap) -> EntityStore {
        let follows = Follows::Rows {
            watchers: self.reader.watchers.clone(),
            told: Told::Moves,
            every_time: self.outside,
        };
        gate(source, follows, move |id, row| self.judge(id, row))
    }

    /// Whether the caller may have `held`, which a map holds for `id`.
    fn judge(&self, id: &Arc<str>, held: &Arc<dyn AnyItem>) -> Verdict {
        self.under_this_policy(self.judge_stored(id, held, self.outside))
    }

    /// Whether the caller may have `held`, which a build made for `id`.
    fn judge_made(&self, id: &Arc<str>, held: &Arc<dyn AnyItem>, marks: &Marks) -> Verdict {
        self.under_this_policy(if marks.any() {
            self.judge_stored(id, held, self.outside && !marks.told())
        } else {
            match self.reader.stored(&self.registry, id) {
                Some((_, true)) => Verdict::Shown,
                Some((_, false)) => Verdict::Hidden,
                None => Verdict::Made,
            }
        })
    }

    /// `verdict`, if the policy that gave this access is still in force.
    fn under_this_policy(&self, verdict: Verdict) -> Verdict {
        // Asked after the row was read. The revision only goes up, so when
        // it is still the one of this access, the row was read under the
        // policy that gave the access.
        if self.read.is_current() {
            verdict
        } else {
            Verdict::Later
        }
    }

    fn judge_stored(&self, id: &Arc<str>, held: &Arc<dyn AnyItem>, outside: bool) -> Verdict {
        if outside {
            // Judged by its own parents, since no store has the row.
            let content = self
                .registry
                .whole(|whole| content_of(held.as_ref(), whole));
            let allowed = row_allows_under(
                self.reader.access(),
                EntityAction::Read,
                held.as_ref(),
                &content,
            );
            return if allowed {
                Verdict::Shown
            } else {
                Verdict::Hidden
            };
        }
        match self.reader.stored(&self.registry, id) {
            Some((stored, true)) => {
                if same(&stored.row, held) {
                    Verdict::Shown
                } else {
                    Verdict::Later
                }
            }
            _ => Verdict::Hidden,
        }
    }
}

/// What a caller may do with a row that a map holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The stores have this row, and the caller may read it.
    Shown,
    /// The caller may not read the row that the stores have, or they have
    /// none.
    Hidden,
    /// Nothing can be told now, and what is out stays. Either the caller may
    /// read the row that the stores have, and it is another one than the map
    /// holds, which the map brings when its change is delivered. Or the
    /// policy moved, and this access is not the caller's any more.
    Later,
    /// No store has a row with this id, and all that made the row was judged
    /// for the caller. It goes out unless the stores had one while the map
    /// held the row.
    Made,
}

/// What a build was given that nobody judged for its caller. It can be given
/// more after it returned, so this is read when a row is judged.
#[derive(Default)]
pub(super) struct Marks {
    /// Every row of the stores.
    stored: AtomicBool,
    /// Content of a report or of the history, which can be of any row, also
    /// of one that is gone or as it was before.
    told: AtomicBool,
}

impl Marks {
    pub(super) fn give_stored(&self) {
        self.stored.store(true, Ordering::SeqCst);
    }

    pub(super) fn tell(&self) {
        self.told.store(true, Ordering::SeqCst);
    }

    pub(super) fn stored(&self) -> bool {
        self.stored.load(Ordering::SeqCst)
    }

    pub(super) fn told(&self) -> bool {
        self.told.load(Ordering::SeqCst)
    }

    pub(super) fn any(&self) -> bool {
        self.stored() || self.told()
    }
}

/// What tells a gate to look again at rows that its source did not change.
pub(super) enum Follows {
    /// The gate judges rows of one type, and is told of the rows it holds.
    Rows {
        watchers: Arc<Watchers>,
        told: Told,
        /// Judge every row at every look, and look whenever a row can sit
        /// elsewhere. For rows that no store has, so that nothing can say
        /// which of them moved.
        every_time: bool,
    },
    /// A change that one of these tells of can change the verdict on every
    /// row.
    Turns(Vec<Arc<AncestryIndex>>),
}

#[derive(Default)]
struct GateState {
    /// What the source holds, as delivered.
    rows: HashMap<Arc<str>, Arc<dyn AnyItem>, ahash::RandomState>,
    /// Rows to judge.
    changed: Vec<Arc<str>>,
    /// Judge every row.
    every: bool,
    /// The ids in `rows` that the stores had when they were judged. Kept only
    /// where a row that no store has can go out.
    once_stored: HashSet<Arc<str>>,
    /// What was last seen of each index that the gate follows.
    seen: Vec<u64>,
}

type HashSet<T> = std::collections::HashSet<T, ahash::RandomState>;

impl GateState {
    /// Take what `diff` says of the source, and tell `came` of the rows that
    /// are held from now on and `went` of those that are not any more.
    fn take(
        &mut self,
        diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>,
        came: &mut Vec<Arc<str>>,
        went: &mut Vec<Arc<str>>,
    ) {
        match diff {
            MapDiff::Initial { entries } => {
                let before = std::mem::take(&mut self.rows);
                self.rows.extend(entries.iter().cloned());
                let rows = &self.rows;
                came.extend(rows.keys().filter(|id| !before.contains_key(*id)).cloned());
                went.extend(before.keys().filter(|id| !rows.contains_key(*id)).cloned());
                self.once_stored.retain(|id| rows.contains_key(id));
                self.changed.extend(before.into_keys());
                self.changed
                    .extend(entries.iter().map(|(id, _)| id.clone()));
            }
            MapDiff::Insert { key, value }
            | MapDiff::Update {
                key,
                new_value: value,
                ..
            } => {
                if self.rows.insert(key.clone(), value.clone()).is_none() {
                    came.push(key.clone());
                }
                self.changed.push(key.clone());
            }
            MapDiff::Remove { key, .. } => {
                if self.rows.remove(key).is_some() {
                    went.push(key.clone());
                }
                self.once_stored.remove(key);
                self.changed.push(key.clone());
            }
            MapDiff::Batch { changes } => changes
                .iter()
                .for_each(|change| self.take(change, came, went)),
        }
    }
}

struct Gate<J> {
    state: Mutex<GateState>,
    out: WeakCellMap<Arc<str>, Arc<dyn AnyItem>>,
    follows: Follows,
    /// This gate as its watchers know it.
    me: AnswerId,
    judge: J,
}

impl<J> Drop for Gate<J> {
    fn drop(&mut self) {
        if let Follows::Rows { watchers, told, .. } = &self.follows {
            let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
            watchers.leave(self.me, *told, state.rows.keys());
        }
    }
}

impl<J: Fn(&Arc<str>, &Arc<dyn AnyItem>) -> Verdict + Send + Sync> Answer for Gate<J> {
    fn look_at(&self, rows: &[Arc<str>]) {
        self.look(|state| {
            let held = rows.iter().filter(|id| state.rows.contains_key(*id));
            state.changed.extend(held.cloned());
        });
    }

    fn look_at_all(&self) {
        self.look(|state| state.every = true);
    }
}

impl<J: Fn(&Arc<str>, &Arc<dyn AnyItem>) -> Verdict> Gate<J> {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take a change of the source and look at the rows that it names.
    fn follow(&self, diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>) {
        self.look(|state| {
            let (mut came, mut went) = (Vec::new(), Vec::new());
            state.take(diff, &mut came, &mut went);
            // Before the look, and with the state held, so that these follow
            // each other as the changes of the source did.
            if let Follows::Rows { watchers, told, .. } = &self.follows {
                if !went.is_empty() {
                    // A row can go and come again in one change.
                    went.retain(|id| !state.rows.contains_key(id));
                    watchers.let_go(self.me, *told, &went);
                }
                if !came.is_empty() {
                    came.retain(|id| state.rows.contains_key(id));
                    watchers.hold(self.me, *told, &came);
                }
            }
        });
    }

    /// Judge the rows that `named` adds to those to judge, and bring the
    /// answer to the verdicts in one change.
    // The state is held until the batch has the change, so that two looks
    // write the answer in the order in which they judged.
    #[allow(clippy::significant_drop_tightening)]
    fn look(&self, named: impl FnOnce(&mut GateState)) {
        let Some(out) = self.out.upgrade() else {
            return;
        };
        let mut state = self.lock();
        named(&mut state);
        let mut ids = std::mem::take(&mut state.changed);
        let mut every = std::mem::take(&mut state.every);
        let remembers = match &self.follows {
            Follows::Rows {
                told, every_time, ..
            } => {
                every |= every_time;
                *told == Told::Changes
            }
            Follows::Turns(indexes) => {
                for (index, seen) in indexes.iter().zip(&mut state.seen) {
                    every |= index.turned_since(seen);
                }
                false
            }
        };
        if every {
            // Beside the rows that changed, which the source can have taken
            // away.
            ids.extend(state.rows.keys().cloned());
        }
        if ids.len() > 1 {
            let mut once = HashSet::with_capacity_and_hasher(ids.len(), ahash::RandomState::new());
            ids.retain(|id| once.insert(id.clone()));
        }
        if ids.is_empty() {
            return;
        }
        let mut diffs = Vec::new();
        for id in ids {
            let before = out.get_value(&id);
            let row = match state.rows.get(&id).cloned() {
                None => None,
                Some(held) => {
                    let verdict = (self.judge)(&id, &held);
                    if remembers && matches!(verdict, Verdict::Shown | Verdict::Hidden) {
                        state.once_stored.insert(id.clone());
                    }
                    match verdict {
                        Verdict::Shown => Some(held),
                        Verdict::Hidden => None,
                        Verdict::Later => continue,
                        Verdict::Made => (!state.once_stored.contains(&id)).then_some(held),
                    }
                }
            };
            match (before, row) {
                (None, None) => {}
                (None, Some(value)) => diffs.push(MapDiff::Insert { key: id, value }),
                (Some(old_value), None) => diffs.push(MapDiff::Remove { key: id, old_value }),
                (Some(old_value), Some(new_value)) => {
                    if !Arc::ptr_eq(&old_value, &new_value) {
                        diffs.push(MapDiff::Update {
                            key: id,
                            old_value,
                            new_value,
                        });
                    }
                }
            }
        }
        if diffs.is_empty() {
            return;
        }
        // Holds back who reads the answer until the state is let go.
        hyphae::batch(|| {
            match diffs.pop() {
                Some(change) if diffs.is_empty() => out.apply_diff_owned(change),
                last => {
                    diffs.extend(last);
                    out.apply_batch(diffs);
                }
            }
            drop(state);
        });
    }
}

/// `source` restricted to the rows that `judge` shows.
///
/// A delivered change says which rows to look at. It is not what is judged:
/// `judge` reads the stores between steps, which hold every step whole and
/// can hold more than was delivered. So a look is right whenever it is made,
/// in the middle of a delivery too, and one kind of look serves the first
/// answer and every later one. A look waits for no delivery.
pub(super) fn gate(
    source: &FilteredCellMap,
    follows: Follows,
    judge: impl Fn(&Arc<str>, &Arc<dyn AnyItem>) -> Verdict + Send + Sync + 'static,
) -> EntityStore {
    let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
    let gate = Arc::new_cyclic(|this: &Weak<Gate<_>>| {
        let (me, seen) = match &follows {
            Follows::Rows { watchers, told, .. } => (watchers.join(*told, this.clone()), 0),
            Follows::Turns(indexes) => (AnswerId::default(), indexes.len()),
        };
        Gate {
            state: Mutex::new(GateState {
                seen: vec![0; seen],
                ..GateState::default()
            }),
            out: out.downgrade(),
            follows,
            me,
            judge,
        }
    });
    let turns = match &gate.follows {
        Follows::Rows {
            watchers,
            every_time: true,
            ..
        } => std::slice::from_ref(&watchers.index),
        Follows::Rows { .. } => &[],
        Follows::Turns(indexes) => indexes,
    };
    for index in turns {
        let looker = gate.clone();
        out.own(index.noted().subscribe(move |_| looker.look(|_| {})));
    }
    // The first look is the one that the start of this subscription sets off.
    let looker = gate;
    out.own(source.subscribe_diffs(move |diff| looker.follow(diff)));
    out
}

/// `row` as the stores have it now, if the caller may read it there.
///
/// For a one-shot read, which finds a row at one moment and judges it at
/// another. `read` is resolved again when the policy moved meanwhile. For more than
/// one row see [`readable_rows_now`].
#[must_use]
pub fn readable_now(
    row: Arc<dyn AnyItem>,
    read: &mut ReadAccess,
    registry: &StoreRegistry,
) -> Option<Arc<dyn AnyItem>> {
    let entity_type = row.entity_type();
    readable_rows_now(vec![row], entity_type, read, registry).pop()
}

/// `rows` of one type as the stores have them now, those that the caller may
/// read there. All are judged with the rights in force once the last was
/// read, so none goes out for a right that was gone by then.
#[must_use]
pub fn readable_rows_now(
    rows: Vec<Arc<dyn AnyItem>>,
    entity_type: &str,
    read: &mut ReadAccess,
    registry: &StoreRegistry,
) -> Vec<Arc<dyn AnyItem>> {
    if read.takes_all_now(entity_type) {
        return rows;
    }
    // A source of its own makes rows that no store has.
    let outside = super::has_entity_source(entity_type);
    let places = read.read_each(registry, &rows, |whole, row| {
        if outside {
            Some(Placed {
                row: row.clone(),
                content: Arc::new(content_of(row.as_ref(), whole)),
            })
        } else {
            whole.placed(entity_type, &row.id())
        }
    });
    places
        .into_iter()
        .flatten()
        .filter(|place| read.allows(place.row.as_ref(), &place.content))
        .map(|place| place.row)
        .collect()
}

/// Row `id` as the stores have it now, if there is one and the caller may
/// read it there.
#[must_use]
pub fn readable_id(
    entity_type: &str,
    id: &str,
    read: &mut ReadAccess,
    registry: &StoreRegistry,
) -> Option<Arc<dyn AnyItem>> {
    if !read.judges(entity_type) {
        return registry.get(entity_type)?.get_value(&Arc::from(id));
    }
    let stored = read.read_whole(registry, |whole, _| whole.placed(entity_type, id))?;
    read.allows(stored.row.as_ref(), &stored.content)
        .then_some(stored.row)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub mod thing {
        #[allow(clippy::wildcard_imports)]
        use crate::prelude::*;
        #[myko_item]
        pub struct GateThing {
            pub text: String,
        }
    }
    use thing::GateThing;

    fn row(id: &str) -> Arc<dyn AnyItem> {
        Arc::new(GateThing {
            id: id.into(),
            text: id.into(),
        })
    }

    /// A source can replace all its rows in one change. The answer then
    /// holds the rows of that change and none from before it.
    #[test]
    fn an_answer_follows_a_source_that_replaces_its_rows() {
        let source = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        drop(source.insert("a".into(), row("a")));
        let shown = |_: &Arc<str>, _: &Arc<dyn AnyItem>| Verdict::Shown;
        let out = gate(&source.clone().lock(), Follows::Turns(Vec::new()), shown).lock();
        assert!(out.get_value(&"a".into()).is_some());
        source.apply_diff_owned(MapDiff::Initial {
            entries: vec![("b".into(), row("b"))],
        });
        assert!(
            out.get_value(&"a".into()).is_none(),
            "a row from before is left"
        );
        assert!(out.get_value(&"b".into()).is_some());
    }
}
