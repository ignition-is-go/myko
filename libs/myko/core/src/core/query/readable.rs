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
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use hyphae::{CellMap, MapDiff, Materialize, Signal, Watchable};
use myko_auth::{Access, AuthSession, Content, EntityAction};

use super::FilteredCellMap;
use crate::{
    core::item::AnyItem,
    relationship::{AccessTree, AncestryIndex, Moved, Placed, content_of, row_allows_under, same},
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
pub(super) fn readable_rows(
    source: &FilteredCellMap,
    entity_type: &str,
    read: &ReadAccess,
    registry: &Arc<StoreRegistry>,
) -> EntityStore {
    let Some(rows) = ReadableRows::new(entity_type, read, registry) else {
        return CellMap::new();
    };
    let watched = Watched {
        index: rows.index.clone(),
        own: true,
        store: None,
    };
    let outside = rows.outside;
    gate(source, registry, vec![watched], outside, move |id, row| {
        rows.judge(id, row)
    })
}

/// What a build made, without the rows that its caller may not have.
///
/// While everything that the build read was judged for the caller, a row
/// whose id the stores have goes out when the caller may read the stored row,
/// with whatever content the build gave it. A row whose id no store has goes
/// out as it is, unless the stores had it while the build held it.
///
/// `marks` says when the build was given anything else. From then on its rows
/// are judged as [`readable`] judges them, so only rows that the stores have
/// go out.
pub(super) fn readable_output(
    built: FilteredCellMap,
    entity_type: &str,
    read: &ReadAccess,
    registry: &Arc<StoreRegistry>,
    marks: Arc<Marks>,
) -> FilteredCellMap {
    let Some(rows) = ReadableRows::new(entity_type, read, registry) else {
        return built;
    };
    let watched = Watched {
        index: rows.index.clone(),
        own: true,
        store: Some(registry.get_or_create(entity_type)),
    };
    let outside = rows.outside;
    gate(&built, registry, vec![watched], outside, move |id, row| {
        rows.judge_made(id, row, &marks)
    })
    .lock()
}

/// The rows of one protected type, judged for one caller.
pub(super) struct ReadableRows {
    read: ReadAccess,
    access: Arc<Access>,
    pub(super) index: Arc<AncestryIndex>,
    registry: Arc<StoreRegistry>,
    /// A source of its own makes the rows, and no store has them.
    outside: bool,
}

impl ReadableRows {
    /// `None` when `read` does not filter `entity_type`.
    pub(super) fn new(
        entity_type: &str,
        read: &ReadAccess,
        registry: &Arc<StoreRegistry>,
    ) -> Option<Self> {
        Some(Self {
            read: read.clone(),
            access: read.filtering(entity_type)?.clone(),
            index: AncestryIndex::of(registry, entity_type)?,
            registry: registry.clone(),
            outside: super::has_entity_source(entity_type),
        })
    }

    fn allows(&self, placed: &Placed) -> bool {
        row_allows_under(
            &self.access,
            EntityAction::Read,
            placed.row.as_ref(),
            &placed.content,
        )
    }

    /// Whether the caller may have `held`, which a map holds for `id`.
    pub(super) fn judge(&self, id: &Arc<str>, held: &Arc<dyn AnyItem>) -> Verdict {
        self.under_this_policy(self.judge_stored(id, held, self.outside))
    }

    /// Whether the caller may have `held`, which a build made for `id`.
    fn judge_made(&self, id: &Arc<str>, held: &Arc<dyn AnyItem>, marks: &Marks) -> Verdict {
        self.under_this_policy(if marks.any() {
            self.judge_stored(id, held, self.outside && !marks.told())
        } else {
            match self.index.current(&self.registry, id) {
                Some(stored) if self.allows(&stored) => Verdict::Shown,
                Some(_) => Verdict::Hidden,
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
            let allowed =
                row_allows_under(&self.access, EntityAction::Read, held.as_ref(), &content);
            return if allowed {
                Verdict::Shown
            } else {
                Verdict::Hidden
            };
        }
        match self.index.current(&self.registry, id) {
            Some(stored) if self.allows(&stored) => {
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

/// An index a judge reads.
pub(super) struct Watched {
    pub(super) index: Arc<AncestryIndex>,
    /// Whether the index is about the judged rows themselves. A change of
    /// any other index can change the verdict on every row.
    pub(super) own: bool,
    /// The store of the judged rows, when the source does not bring every
    /// change of a stored row that it holds.
    pub(super) store: Option<Arc<EntityStore>>,
}

#[derive(Default)]
struct GateState {
    /// What the source holds, as delivered.
    rows: HashMap<Arc<str>, Arc<dyn AnyItem>>,
    /// Rows the source changed since they were last judged.
    changed: Vec<Arc<str>>,
    /// The ids in `rows` that the stores had when they were judged. Kept only
    /// where a row that no store has can go out.
    once_stored: HashSet<Arc<str>>,
    /// What was last seen of each watched index.
    seen: Vec<u64>,
}

impl GateState {
    fn take(&mut self, diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>) {
        match diff {
            MapDiff::Initial { entries } => {
                self.changed.extend(self.rows.drain().map(|(id, _)| id));
                self.changed
                    .extend(entries.iter().map(|(id, _)| id.clone()));
                self.rows.extend(entries.iter().cloned());
                let rows = &self.rows;
                self.once_stored.retain(|id| rows.contains_key(id));
            }
            MapDiff::Insert { key, value }
            | MapDiff::Update {
                key,
                new_value: value,
                ..
            } => {
                self.rows.insert(key.clone(), value.clone());
                self.changed.push(key.clone());
            }
            MapDiff::Remove { key, .. } => {
                self.rows.remove(key);
                self.once_stored.remove(key);
                self.changed.push(key.clone());
            }
            MapDiff::Batch { changes } => changes.iter().for_each(|change| self.take(change)),
        }
    }

    /// Have the rows judged again that `diff`, a change of their store, names.
    fn stored(&mut self, diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>) {
        match diff {
            MapDiff::Initial { .. } => self.changed.extend(self.rows.keys().cloned()),
            MapDiff::Insert { key, .. }
            | MapDiff::Update { key, .. }
            | MapDiff::Remove { key, .. } => {
                if self.rows.contains_key(key) {
                    self.changed.push(key.clone());
                }
            }
            MapDiff::Batch { changes } => changes.iter().for_each(|change| self.stored(change)),
        }
    }
}

struct Gate<J> {
    state: Mutex<GateState>,
    registry: Arc<StoreRegistry>,
    watched: Vec<Watched>,
    /// Judge every row at every look. For rows that no store has, so that no
    /// index can say which of them moved.
    every_time: bool,
    /// Keep [`GateState::once_stored`].
    remembers: bool,
    judge: J,
}

impl<J: Fn(&Arc<str>, &Arc<dyn AnyItem>) -> Verdict> Gate<J> {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Judge the rows that a delivered change named, and bring `out` to the
    /// verdicts in one change.
    // The state is held until the batch has the change, so that two looks
    // write `out` in the order in which they judged.
    #[allow(clippy::significant_drop_tightening)]
    fn look(&self, out: &CellMap<Arc<str>, Arc<dyn AnyItem>>) {
        let mut state = self.lock();
        let mut ids = std::mem::take(&mut state.changed);
        let mut every = self.every_time;
        for (watched, seen) in self.watched.iter().zip(&mut state.seen) {
            if !watched.own {
                every |= watched.index.turned_since(seen);
                continue;
            }
            watched.index.commit(&self.registry);
            match watched.index.moved_since(seen) {
                Moved::None => {}
                Moved::Rows(moved) => ids.extend(moved),
                Moved::Any => every = true,
            }
        }
        if every {
            // Beside the rows that changed, which the source can have taken
            // away.
            ids.extend(state.rows.keys().cloned());
        }
        if ids.len() > 1 {
            let mut once = HashSet::with_capacity(ids.len());
            ids.retain(|id| once.insert(id.clone()));
        }
        if ids.is_empty() {
            return;
        }
        // Holds back who reads `out` until the state is let go.
        crate::store::order::batch(move || {
            let mut diffs = Vec::new();
            for id in ids {
                let before = out.get_value(&id);
                let row = match state.rows.get(&id).cloned() {
                    None => None,
                    Some(held) => {
                        let verdict = (self.judge)(&id, &held);
                        if self.remembers && matches!(verdict, Verdict::Shown | Verdict::Hidden) {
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
                    (Some(old_value), None) => {
                        diffs.push(MapDiff::Remove { key: id, old_value });
                    }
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
            if diffs.len() == 1
                && let Some(change) = diffs.pop()
            {
                out.apply_diff_owned(change);
            } else if !diffs.is_empty() {
                out.apply_batch(diffs);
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
    registry: &Arc<StoreRegistry>,
    watched: Vec<Watched>,
    every_time: bool,
    judge: impl Fn(&Arc<str>, &Arc<dyn AnyItem>) -> Verdict + Send + Sync + 'static,
) -> EntityStore {
    let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
    let gate = Arc::new(Gate {
        state: Mutex::new(GateState {
            seen: vec![0; watched.len()],
            ..GateState::default()
        }),
        registry: registry.clone(),
        remembers: watched.iter().any(|watched| watched.store.is_some()),
        watched,
        every_time,
        judge,
    });
    for watched in &gate.watched {
        let (looker, to) = (gate.clone(), out.downgrade());
        out.own(watched.index.noted().subscribe(move |_| {
            if let Some(out) = to.upgrade() {
                looker.look(&out);
            }
        }));
        if let Some(store) = &watched.store {
            let (looker, to) = (gate.clone(), out.downgrade());
            // Without the rows of now: none is held yet.
            out.own(store.diffs().materialize().subscribe(move |signal| {
                let Signal::Value(diff) = signal else { return };
                looker.lock().stored(diff);
                if let Some(out) = to.upgrade() {
                    looker.look(&out);
                }
            }));
        }
    }
    // The first look is the one that the start of this subscription sets off.
    let (looker, to) = (gate, out.downgrade());
    out.own(source.subscribe_diffs(move |diff| {
        looker.lock().take(diff);
        if let Some(out) = to.upgrade() {
            looker.look(&out);
        }
    }));
    out
}

/// `row` as the stores have it now, if the caller may read it there. For a
/// one-shot read, which finds a row at one moment and judges it at another.
/// `read` is resolved again when the policy moved meanwhile.
#[must_use]
pub fn readable_now(
    row: Arc<dyn AnyItem>,
    read: &mut ReadAccess,
    registry: &StoreRegistry,
) -> Option<Arc<dyn AnyItem>> {
    let entity_type = row.entity_type();
    if !read.judges(entity_type) {
        return Some(row);
    }
    // A source of its own makes rows that no store has.
    if super::has_entity_source(entity_type) {
        let content = read.read_whole(registry, |whole, _| content_of(row.as_ref(), whole));
        return read.allows(row.as_ref(), &content).then_some(row);
    }
    let id = row.id();
    readable_id(entity_type, &id, read, registry)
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
        let registry = Arc::new(StoreRegistry::new());
        let source = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        drop(source.insert("a".into(), row("a")));
        let shown = |_: &Arc<str>, _: &Arc<dyn AnyItem>| Verdict::Shown;
        let out = gate(&source.clone().lock(), &registry, Vec::new(), true, shown).lock();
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
