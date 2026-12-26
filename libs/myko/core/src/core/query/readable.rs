//! The read gate: which rows of a protected type a request may see.
//!
//! Rows are filtered where a request-scoped read obtains them, so windows,
//! counts, by-id lookups and everything derived from a query see only
//! readable rows and nothing downstream filters again. A denied row is
//! indistinguishable from a missing one.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use hyphae::{Cell, CellMap, MapDiff, Mutable, Watchable};
use myko_auth::{Access, AuthSession, Content, EntityAction};

use super::FilteredCellMap;
use crate::{
    core::item::AnyItem,
    relationship::{
        AccessTree, AncestryIndex, Moved, RowLookup, content_of, row_allows, row_allows_under,
    },
    store::StoreRegistry,
};

/// Identifies a set of callers whose row decisions agree everywhere, so
/// they can share one filtered graph. Part of every graph cache key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadPartition(u128);

impl std::fmt::Display for ReadPartition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// What a request may read, as of the policy revision it was resolved at.
#[derive(Clone, Debug)]
pub enum ReadAccess {
    /// Internal requests, authorizers that do not restrict rows, and
    /// applications with no protected type. Graphs carry no filter node.
    Unrestricted,
    Restricted {
        access: Arc<Access>,
        partition: ReadPartition,
    },
}

impl ReadAccess {
    /// Resolve the caller's access now. A subscription keeps the graph built
    /// from this value; rebinding on a policy change resolves it again and
    /// compares [`Self::partition`].
    #[must_use]
    pub fn of(auth: Option<&AuthSession>) -> Self {
        let tree = AccessTree::registered();
        if !tree.protects_anything() {
            return Self::Unrestricted;
        }
        let Some(access) = auth.and_then(AuthSession::access) else {
            return Self::Unrestricted;
        };
        if access.is_unrestricted() {
            return Self::Unrestricted;
        }
        // A caller that reads every protected row (an admin) filters
        // nothing, so it keeps the shared unfiltered graphs. Row rules can
        // narrow any caller, so they rule this out.
        if !tree.has_row_rules()
            && tree
                .protected_types()
                .all(|entity_type| access.reads_every_row(entity_type))
        {
            return Self::Unrestricted;
        }
        // Row rules see `who`, which the access fingerprint leaves out.
        let partition = ReadPartition(if tree.has_row_rules() {
            myko_auth::fingerprint(&(access.fingerprint(), access.who()))
        } else {
            access.fingerprint()
        });
        Self::Restricted { access, partition }
    }

    #[must_use]
    pub const fn partition(&self) -> Option<ReadPartition> {
        match self {
            Self::Unrestricted => None,
            Self::Restricted { partition, .. } => Some(*partition),
        }
    }

    /// The access to filter `entity_type` by, `None` when its rows pass
    /// unfiltered.
    #[must_use]
    pub fn filtering(&self, entity_type: &str) -> Option<&Arc<Access>> {
        match self {
            Self::Restricted { access, .. }
                if AccessTree::registered().is_protected(entity_type) =>
            {
                Some(access)
            }
            _ => None,
        }
    }
}

/// `source` restricted to the rows of `entity_type` the caller may read.
///
/// Each row is judged against the access that holds after the whole step
/// that changed it, see [`gate`].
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
    let Some(rows) = ReadableRows::new(entity_type, read, registry) else {
        return CellMap::new().lock();
    };
    let watched = Watched {
        index: rows.index.clone(),
        own: true,
    };
    gate(&source, vec![watched], move |id, row, look| {
        rows.judge(id, row, look)
    })
}

/// The rows of one protected type, judged for one caller.
pub(super) struct ReadableRows {
    access: Arc<Access>,
    pub(super) index: Arc<AncestryIndex>,
    entity_type: Arc<str>,
    registry: Arc<StoreRegistry>,
}

impl ReadableRows {
    /// `None` when `read` does not filter `entity_type`.
    pub(super) fn new(
        entity_type: &str,
        read: &ReadAccess,
        registry: &Arc<StoreRegistry>,
    ) -> Option<Self> {
        Some(Self {
            access: read.filtering(entity_type)?.clone(),
            index: AncestryIndex::of(registry, entity_type)?,
            entity_type: entity_type.into(),
            registry: registry.clone(),
        })
    }

    fn allows(&self, row: &dyn AnyItem, content: &Content) -> bool {
        row_allows_under(&self.access, EntityAction::Read, row, content)
    }

    /// Whether the caller may read `row` where the store has row `id`.
    fn allows_now(&self, id: &Arc<str>, row: &dyn AnyItem) -> bool {
        self.registry
            .row(&self.entity_type, id)
            .is_some_and(|it| self.allows(row, &content_of(it.as_ref(), self.registry.as_ref())))
    }

    /// Whether the caller may have `row`, which a map holds for `id`.
    pub(super) fn judge(&self, id: &Arc<str>, row: &Arc<dyn AnyItem>, look: Look) -> Verdict {
        let (Some(content), Some(delivered)) = (self.index.content(id), self.index.delivered(id))
        else {
            return Verdict::Hidden;
        };
        if same(&delivered, row) {
            if !self.allows(row.as_ref(), &content) {
                return Verdict::Hidden;
            }
            // Outside a drain a delivery can be half done. In a partition a
            // change of a shared row arrives some time after it was made.
            let sure = look != Look::First && !self.registry.lags_root();
            return if sure {
                Verdict::Shown
            } else {
                stored_and(&self.registry, &self.entity_type, id, row, || {
                    self.allows_now(id, row.as_ref())
                })
            };
        }
        if self
            .registry
            .row(&self.entity_type, id)
            .is_some_and(|it| same(&it, row))
        {
            // Read from the store before its change was delivered. The rows
            // around it can be ahead or behind, so both have to allow it.
            let content = content_of(row.as_ref(), self.index.as_ref());
            return if self.allows(row.as_ref(), &content) {
                stored_and(&self.registry, &self.entity_type, id, row, || {
                    self.allows_now(id, row.as_ref())
                })
            } else {
                Verdict::NotYet
            };
        }
        if !self.allows(row.as_ref(), &content) {
            return Verdict::Hidden;
        }
        // While a change of the row is on its way, this can be the row of a
        // step that has passed.
        match stored_and(&self.registry, &self.entity_type, id, &delivered, || {
            self.allows_now(id, row.as_ref())
        }) {
            Verdict::Shown => Verdict::Another,
            // The map may have nothing to tell of the change that is on its
            // way, so the index has to.
            Verdict::NotYet if self.index.expect(id, &self.registry) => self.judge(id, row, look),
            other => other,
        }
    }

    /// Whether the caller may read row `id`, both as delivered and now.
    pub(super) fn allows_id(&self, id: &Arc<str>) -> bool {
        self.index
            .delivered(id)
            .zip(self.index.content(id))
            .is_some_and(|(row, content)| {
                self.allows(row.as_ref(), &content)
                    && self
                        .registry
                        .row(&self.entity_type, id)
                        .is_some_and(|now| self.allows_now(id, now.as_ref()))
            })
    }
}

/// [`Verdict::Shown`] when `allowed` holds and the store has `row`, with no
/// step in between that did both. A step can store the right before the row,
/// or the row before it takes the right.
pub(super) fn stored_and(
    registry: &StoreRegistry,
    entity_type: &str,
    id: &Arc<str>,
    row: &Arc<dyn AnyItem>,
    allowed: impl FnOnce() -> bool,
) -> Verdict {
    registry.finish_steps();
    let allowed = allowed();
    registry.finish_steps();
    if !registry
        .row(entity_type, id)
        .is_some_and(|it| same(&it, row))
    {
        Verdict::NotYet
    } else if allowed {
        Verdict::Shown
    } else {
        Verdict::NotNow
    }
}

fn same(a: &Arc<dyn AnyItem>, b: &Arc<dyn AnyItem>) -> bool {
    Arc::ptr_eq(a, b) || a == b
}

/// What a caller may do with a row that a map holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Shown,
    Hidden,
    /// Hidden by the change of another row that is not yet delivered here.
    NotNow,
    /// Hidden while a change of the row itself is not yet delivered here.
    NotYet,
    /// Readable, and not the row that the store holds. Either the map makes
    /// rows of its own, or the row in it is an old one.
    Another,
}

/// When a gate looks at what changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Look {
    /// While the gate is built, on any thread and at any time.
    First,
    /// Behind the delivery of whole steps.
    Settled,
    /// Behind all that the delivery sets off.
    Late,
}

/// An index a judge reads.
pub(super) struct Watched {
    pub(super) index: Arc<AncestryIndex>,
    /// Whether the index is about the judged rows themselves. A change of
    /// any other index can change the verdict on every row.
    pub(super) own: bool,
}

#[derive(Default)]
struct GateState {
    /// What the source holds, as delivered.
    rows: HashMap<Arc<str>, Arc<dyn AnyItem>>,
    /// Rows the source changed since they were last judged.
    changed: Vec<Arc<str>>,
    /// Rows to judge again at the next look, though nothing names them.
    again: HashSet<Arc<str>>,
    /// The version last seen of each watched index.
    seen: Vec<u64>,
}

impl GateState {
    fn take(&mut self, diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>) {
        match diff {
            MapDiff::Initial { entries } => {
                self.changed.extend(self.rows.drain().map(|(id, _)| id));
                self.changed.extend(entries.iter().map(|(id, _)| id.clone()));
                self.rows.extend(entries.iter().cloned());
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
                self.changed.push(key.clone());
            }
            MapDiff::Batch { changes } => changes.iter().for_each(|change| self.take(change)),
        }
    }
}

struct Gate<J> {
    state: Mutex<GateState>,
    watched: Vec<Watched>,
    judge: J,
}

impl<J: Fn(&Arc<str>, &Arc<dyn AnyItem>, Look) -> Verdict> Gate<J> {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Judge what changed and bring `out` to it, in one change. Returns
    /// whether a row waits for the late look.
    fn look(&self, out: &CellMap<Arc<str>, Arc<dyn AnyItem>>, look: Look) -> bool {
        // Holds back who reads `out` until the state is let go.
        hyphae::batch(|| {
            let mut state = self.lock();
            let changed = std::mem::take(&mut state.changed);
            let mut others: Vec<Arc<str>> = state.again.drain().collect();
            let mut every = false;
            for (watched, seen) in self.watched.iter().zip(&mut state.seen) {
                match watched.index.moved_since(seen) {
                    Moved::None => {}
                    Moved::Rows(ids) if watched.own => others.extend(ids.iter().cloned()),
                    Moved::Rows(_) | Moved::Any => every = true,
                }
            }
            if every {
                others.extend(state.rows.keys().cloned());
            }
            let mut judged = HashSet::new();
            let once = changed.len().saturating_add(others.len()) == 1;
            let mut changes = Vec::new();
            let mut waits = false;
            let fresh = changed.into_iter().map(|id| (id, true));
            for (id, fresh) in fresh.chain(others.into_iter().map(|id| (id, false))) {
                if !once && !judged.insert(id.clone()) {
                    continue;
                }
                let before = out.get_value(&id);
                let mut row = state.rows.get(&id).cloned();
                if let Some(held) = &row {
                    let hidden = match (self.judge)(&id, held, look) {
                        Verdict::Shown => false,
                        Verdict::Hidden => true,
                        Verdict::NotNow | Verdict::NotYet => {
                            state.again.insert(id.clone());
                            true
                        }
                        // The right came first and the source may be about
                        // to bring the row that goes with it.
                        Verdict::Another
                            if before.is_none()
                                && (look == Look::First || (look == Look::Settled && !fresh)) =>
                        {
                            state.again.insert(id.clone());
                            waits = true;
                            true
                        }
                        Verdict::Another => false,
                    };
                    if hidden {
                        row = None;
                    }
                }
                match (before, row) {
                    (None, None) => {}
                    (None, Some(value)) => changes.push(MapDiff::Insert { key: id, value }),
                    (Some(old_value), None) => {
                        changes.push(MapDiff::Remove { key: id, old_value });
                    }
                    (Some(old_value), Some(new_value)) => {
                        if !Arc::ptr_eq(&old_value, &new_value) {
                            changes.push(MapDiff::Update {
                                key: id,
                                old_value,
                                new_value,
                            });
                        }
                    }
                }
            }
            if changes.len() == 1
                && let Some(change) = changes.pop()
            {
                out.apply_diff_owned(change);
            } else {
                out.apply_batch(changes);
            }
            drop(state);
            waits
        })
    }
}

/// `source` restricted to the rows that `judge` shows.
///
/// A step can change a row and, in the same or in another type, what says
/// who may read it. Those changes arrive one after the other. So nothing is
/// judged when a change arrives. It is taken down, and all that arrived is
/// judged once, on a cell that runs after every change of the step was
/// delivered. A row therefore never goes out under a right that the step
/// that wrote it takes away, and never with the content that it had before
/// the step that gave the right.
pub(super) fn gate(
    source: &FilteredCellMap,
    watched: Vec<Watched>,
    judge: impl Fn(&Arc<str>, &Arc<dyn AnyItem>, Look) -> Verdict + Send + Sync + 'static,
) -> FilteredCellMap {
    let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
    let gate = Arc::new(Gate {
        state: Mutex::new(GateState {
            seen: vec![0; watched.len()],
            ..GateState::default()
        }),
        watched,
        judge,
    });
    // Each owns what it runs after, which puts it behind that in a drain.
    let settled = Cell::new(());
    let late = Cell::new(());
    // It has to be behind the changes before the first of them can set it. A
    // drain on another thread can be about to tell it of one.
    settled.own(Cell::new(()).subscribe(|_| {}));
    let taker = gate.clone();
    let wake = settled.downgrade();
    settled.own(source.subscribe_diffs(move |diff| {
        taker.lock().take(diff);
        if let Some(settled) = wake.upgrade() {
            settled.set(());
        }
    }));
    for watched in &gate.watched {
        let wake = settled.downgrade();
        settled.own(watched.index.moved().subscribe(move |_| {
            if let Some(settled) = wake.upgrade() {
                settled.set(());
            }
        }));
        late.own(watched.index.late().subscribe(|_| {}));
    }
    // A subscription calls back at once, which is no look of its own.
    let built = Arc::new(AtomicBool::new(false));
    let (looker, to, wake) = (gate.clone(), out.downgrade(), late.clone());
    let ready = built.clone();
    out.own(settled.subscribe(move |_| {
        if ready.load(Ordering::SeqCst)
            && let Some(out) = to.upgrade()
            && looker.look(&out, Look::Settled)
        {
            wake.set(());
        }
    }));
    let (looker, to, ready) = (gate.clone(), out.downgrade(), built.clone());
    out.own(late.subscribe(move |_| {
        if ready.load(Ordering::SeqCst)
            && let Some(out) = to.upgrade()
        {
            looker.look(&out, Look::Late);
        }
    }));
    built.store(true, Ordering::SeqCst);
    // The late look is made here, unless a drain is under way. Then what it
    // looks at is not whole yet, and it is made at the end of that drain.
    if gate.look(&out, Look::First) {
        late.set(());
    }
    out.lock()
}

/// The point form of [`readable`], for one-shot reads.
#[must_use]
pub fn readable_row(row: &dyn AnyItem, read: &ReadAccess, rows: &dyn RowLookup) -> bool {
    read.filtering(row.entity_type())
        .is_none_or(|access| row_allows(access, EntityAction::Read, row, rows))
}

/// `row` as the store has it now, if the caller may read it now. For a
/// one-shot read, which finds a row at one moment and judges it at another.
#[must_use]
pub(crate) fn readable_now(
    mut row: Arc<dyn AnyItem>,
    read: &ReadAccess,
    registry: &StoreRegistry,
) -> Option<Arc<dyn AnyItem>> {
    let entity_type = row.entity_type();
    if read.filtering(entity_type).is_none() {
        return Some(row);
    }
    let id = row.id();
    // A source of its own makes rows that no store has.
    if super::has_entity_source(entity_type) {
        registry.finish_steps();
        return readable_row(row.as_ref(), read, registry).then_some(row);
    }
    loop {
        registry.finish_steps();
        let allowed = readable_row(row.as_ref(), read, registry);
        registry.finish_steps();
        let now = registry.row(entity_type, &id)?;
        if same(&now, &row) {
            return allowed.then_some(row);
        }
        row = now;
    }
}
