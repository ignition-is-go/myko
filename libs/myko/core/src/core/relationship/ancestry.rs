//! Where a row sits in the securable tree.
//!
//! A row's [`Content`] is derived from relations the entity already declares:
//! each `#[belongs_to]` field that is part of the entity tree, plus each
//! `#[securable_via(..)]` join. Other graph edges (`owns_many`, references,
//! `ensure_for`) do not carry access. The result names no caller, so one
//! [`AncestryIndex`] map per type serves every caller.

use std::{
    any::Any,
    collections::{BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak},
};

use hyphae::{
    Cell, CellImmutable, CellMutable, MapDiff, MapExt, Materialize, Mutable, SubscriptionGuard,
    Watchable,
};
use myko_auth::{Access, AncestryPath, Content, EntityAction, PermissionCatalog, ResourceRef, Who};

use super::{FkExtractor, Relation, RelationRegistration};
use crate::{
    core::item::AnyItem,
    store::{EntityStore, StoreRegistry},
};

/// Emitted by `#[myko_item(securable)]`: grants may be attached to rows
/// of this type, and rows below it inherit them.
pub struct SecurableRegistration {
    pub entity_type: &'static str,
}
inventory::collect!(SecurableRegistration);

/// Emitted by `#[securable_via(Join, child_field -> parent_field)]` on
/// `entity_type`: every `Join` row whose `child_field` names a row of
/// `entity_type` makes the row named by its `parent_field` a parent.
///
/// The parent's type is the `#[belongs_to]` target of `parent_field`, so the
/// join declares it once.
pub struct SecurableViaRegistration {
    pub entity_type: &'static str,
    pub via_type: &'static str,
    pub child_fk: FkExtractor,
    pub parent_fk: FkExtractor,
    pub parent_fk_json: &'static str,
}
inventory::collect!(SecurableViaRegistration);

/// Application code consulted after the policy has allowed a row action.
/// Its answer is AND-ed with that allow, so it can narrow access but never
/// grant it.
pub type RowRule = fn(&dyn Any, EntityAction, &Who) -> bool;

/// Emitted by `#[myko_item(row_rule = path)]`.
pub struct RowRuleRegistration {
    pub entity_type: &'static str,
    pub rule: RowRule,
}
inventory::collect!(RowRuleRegistration);

inventory::submit! {
    myko_auth::ProtectionRegistration { is_protected: registered_is_protected }
}

fn registered_is_protected(entity_type: &str) -> bool {
    AccessTree::registered().is_protected(entity_type)
}

#[derive(Clone, Copy)]
enum Edge {
    BelongsTo {
        parent: &'static str,
        fk: FkExtractor,
    },
    Via {
        via_type: &'static str,
        child_fk: FkExtractor,
        parent_fk: FkExtractor,
        /// `None` when the join's parent field is not a `belongs_to`. The
        /// declaring type stays protected and the edge yields no parent, so
        /// its rows fall back to Root (fail closed).
        parent: Option<&'static str>,
    },
}

/// The type-level shape of access, derived once from registrations.
pub struct AccessTree {
    securable: BTreeSet<&'static str>,
    edges: HashMap<&'static str, Vec<Edge>>,
    protected: BTreeSet<&'static str>,
    /// Types with a row that can sit under another row of the same type.
    recursive: BTreeSet<&'static str>,
    rules: HashMap<&'static str, Vec<RowRule>>,
}

impl AccessTree {
    /// Every entity type whose rows are row-gated.
    pub fn protected_types(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.protected.iter().copied()
    }

    #[must_use]
    pub fn registered() -> &'static Self {
        static TREE: OnceLock<AccessTree> = OnceLock::new();
        TREE.get_or_init(|| {
            Self::build(
                inventory::iter::<SecurableRegistration>.into_iter(),
                &inventory::iter::<RelationRegistration>
                    .into_iter()
                    .map(|registration| &registration.relation),
                inventory::iter::<SecurableViaRegistration>.into_iter(),
                inventory::iter::<RowRuleRegistration>.into_iter(),
            )
        })
    }

    fn build<'a>(
        securable: impl Iterator<Item = &'a SecurableRegistration>,
        relations: &(impl Iterator<Item = &'a Relation> + Clone),
        via: impl Iterator<Item = &'a SecurableViaRegistration>,
        rules: impl Iterator<Item = &'a RowRuleRegistration>,
    ) -> Self {
        let securable: BTreeSet<_> = securable.map(|s| s.entity_type).collect();
        let mut edges = HashMap::<_, Vec<_>>::new();
        for relation in relations.clone() {
            if let Relation::BelongsTo {
                local_type,
                foreign_type,
                extract_fk,
                exclude_from_tree: false,
                ..
            } = relation
            {
                edges.entry(*local_type).or_default().push(Edge::BelongsTo {
                    parent: foreign_type,
                    fk: *extract_fk,
                });
            }
        }
        for declared in via {
            let parent = relations.clone().find_map(|relation| match relation {
                Relation::BelongsTo {
                    local_type,
                    foreign_type,
                    fk_field_json,
                    ..
                } if *local_type == declared.via_type
                    && *fk_field_json == declared.parent_fk_json =>
                {
                    Some(*foreign_type)
                }
                _ => None,
            });
            if parent.is_none() {
                tracing::error!(
                    entity_type = declared.entity_type,
                    via_type = declared.via_type,
                    field = declared.parent_fk_json,
                    "securable_via parent field is not a belongs_to; rows fall back to Root"
                );
            }
            edges
                .entry(declared.entity_type)
                .or_default()
                .push(Edge::Via {
                    via_type: declared.via_type,
                    child_fk: declared.child_fk,
                    parent_fk: declared.parent_fk,
                    parent,
                });
        }
        let mut protected = securable.clone();
        loop {
            let grown: Vec<_> = edges
                .iter()
                .filter(|(child, _)| !protected.contains(*child))
                .filter(|(_, parents)| {
                    parents.iter().any(|edge| match edge {
                        Edge::BelongsTo { parent, .. } => protected.contains(parent),
                        Edge::Via { parent, .. } => parent.is_none_or(|p| protected.contains(p)),
                    })
                })
                .map(|(child, _)| *child)
                .collect();
            if grown.is_empty() {
                break;
            }
            protected.extend(grown);
        }
        let mut by_type = HashMap::<_, Vec<_>>::new();
        for registration in rules {
            by_type
                .entry(registration.entity_type)
                .or_default()
                .push(registration.rule);
        }
        let mut tree = Self {
            securable,
            edges,
            protected,
            recursive: BTreeSet::new(),
            rules: by_type,
        };
        tree.recursive = tree
            .protected
            .iter()
            .copied()
            .filter(|entity_type| {
                tree.parent_types(entity_type)
                    .any(|parent| tree.dependencies(parent).contains(entity_type))
            })
            .collect();
        tree
    }

    /// The types that the edges of `entity_type` lead to.
    fn parent_types(&self, entity_type: &str) -> impl Iterator<Item = &'static str> + '_ {
        self.edges
            .get(entity_type)
            .into_iter()
            .flatten()
            .filter_map(|edge| match edge {
                Edge::BelongsTo { parent, .. } => Some(*parent),
                Edge::Via { parent, .. } => *parent,
            })
    }

    /// Whether a securable type is at or above `entity_type`.
    #[must_use]
    pub fn is_protected(&self, entity_type: &str) -> bool {
        self.protected.contains(entity_type)
    }

    /// The registered name of a protected type, `None` when it is unprotected.
    #[must_use]
    pub fn protected_name(&self, entity_type: &str) -> Option<&'static str> {
        self.protected.get(entity_type).copied()
    }

    /// Whether writing a row of `entity_type` can change what some row's
    /// content is or what the policy decides for it: a protected type, or a
    /// join a `securable_via` reads.
    #[must_use]
    pub fn affects_access(&self, entity_type: &str) -> bool {
        self.is_protected(entity_type)
            || self
                .edges
                .values()
                .flatten()
                .any(|edge| matches!(edge, Edge::Via { via_type, .. } if *via_type == entity_type))
    }

    /// Whether any registered type is protected at all.
    #[must_use]
    pub fn protects_anything(&self) -> bool {
        !self.protected.is_empty()
    }

    /// Whether a registered [`RowRule`] can make a decision depend on who
    /// the caller is beyond what [`Access::fingerprint`] covers.
    #[must_use]
    pub fn has_row_rules(&self) -> bool {
        !self.rules.is_empty()
    }

    #[must_use]
    pub fn is_securable(&self, entity_type: &str) -> bool {
        self.securable.contains(entity_type)
    }

    /// Every type whose rows can change the content of an `entity_type` row.
    fn dependencies(&self, entity_type: &'static str) -> BTreeSet<&'static str> {
        let mut seen = BTreeSet::new();
        let mut pending = vec![entity_type];
        while let Some(next) = pending.pop() {
            if !seen.insert(next) {
                continue;
            }
            for edge in self.edges.get(next).into_iter().flatten() {
                match edge {
                    Edge::BelongsTo { parent, .. } => pending.push(parent),
                    Edge::Via {
                        via_type, parent, ..
                    } => {
                        seen.insert(via_type);
                        pending.extend(*parent);
                    }
                }
            }
        }
        seen
    }

    /// Whether a row of `entity_type` can sit under another row of it.
    fn has_own_ancestors(&self, entity_type: &'static str) -> bool {
        self.recursive.contains(entity_type)
    }

    /// Whether `new` names the same rows as `old` wherever ancestry reads a
    /// row of `entity_type`, so that putting it in place of `old` moves
    /// nothing.
    fn keeps_place(&self, entity_type: &str, old: &dyn AnyItem, new: &dyn AnyItem) -> bool {
        let same = |fk: FkExtractor| fk(old.as_any()) == fk(new.as_any());
        self.edges
            .get(entity_type)
            .into_iter()
            .flatten()
            .all(|edge| match edge {
                Edge::BelongsTo { fk, .. } => same(*fk),
                Edge::Via { .. } => true,
            })
            && self.edges.values().flatten().all(|edge| match edge {
                Edge::Via {
                    via_type,
                    child_fk,
                    parent_fk,
                    ..
                } if *via_type == entity_type => same(*child_fk) && same(*parent_fk),
                _ => true,
            })
    }

    /// See [`content_of`].
    pub fn content_of(&self, row: &dyn AnyItem, rows: &dyn RowLookup) -> Content {
        let entity_type = row.entity_type();
        if !self.is_protected(entity_type) {
            return Content::Unprotected;
        }
        let mut visiting = Vec::new();
        let mut paths = self.paths(row, rows, &mut visiting);
        paths.sort_unstable();
        paths.dedup();
        Content::Under(paths.into_iter().map(AncestryPath::from).collect())
    }

    fn paths(
        &self,
        row: &dyn AnyItem,
        rows: &dyn RowLookup,
        visiting: &mut Vec<(&'static str, Arc<str>)>,
    ) -> Vec<Vec<ResourceRef>> {
        let (entity_type, id) = (row.entity_type(), row.id());
        let own = self.is_securable(entity_type).then(|| ResourceRef {
            entity_type,
            id: id.clone(),
        });
        visiting.push((entity_type, id.clone()));
        let mut out = Vec::new();
        for parent in self.parents(entity_type, row, &id, rows) {
            let key = (parent.entity_type(), parent.id());
            if !self.is_protected(key.0) || visiting.contains(&key) {
                continue;
            }
            for above in self.paths(parent.as_ref(), rows, visiting) {
                out.push(own.iter().cloned().chain(above).collect());
            }
        }
        visiting.pop();
        if out.is_empty()
            && let Some(own) = own
        {
            out.push(vec![own]);
        }
        out
    }

    fn parents(
        &self,
        entity_type: &str,
        row: &dyn AnyItem,
        id: &str,
        rows: &dyn RowLookup,
    ) -> Vec<Arc<dyn AnyItem>> {
        let mut out = Vec::new();
        for edge in self.edges.get(entity_type).into_iter().flatten() {
            match *edge {
                Edge::BelongsTo { parent, fk } => {
                    out.extend(fk(row.as_any()).and_then(|fk| rows.row(parent, &fk)));
                }
                Edge::Via {
                    via_type,
                    child_fk,
                    parent_fk,
                    parent: Some(parent),
                } => {
                    for join in rows.referencing(via_type, child_fk, id) {
                        out.extend(parent_fk(join.as_any()).and_then(|fk| rows.row(parent, &fk)));
                    }
                }
                Edge::Via { parent: None, .. } => {}
            }
        }
        out
    }

    fn rules(&self, entity_type: &str) -> &[RowRule] {
        self.rules.get(entity_type).map_or(&[], Vec::as_slice)
    }
}

/// How ancestry reads other rows.
pub trait RowLookup {
    fn row(&self, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>>;
    /// Rows of `entity_type` whose `fk` names `id`.
    fn referencing(&self, entity_type: &str, fk: FkExtractor, id: &str) -> Vec<Arc<dyn AnyItem>>;
}

impl RowLookup for StoreRegistry {
    fn row(&self, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>> {
        self.get(entity_type)?.get_value(&Arc::from(id))
    }

    fn referencing(&self, entity_type: &str, fk: FkExtractor, id: &str) -> Vec<Arc<dyn AnyItem>> {
        // A scan. The join types this serves are small next to the rows they
        // protect; an index is the next step if that stops being true.
        self.get(entity_type)
            .map(|store| {
                store
                    .items_snapshot()
                    .into_iter()
                    .filter(|join| fk(join.as_any()).is_some_and(|key| &*key == id))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The single definition of where a row sits. Pure.
///
/// One nearest-first path of securable rows per parent chain that reaches
/// one; a securable row heads each of its own paths. Parents that reach no
/// securable row are dropped. Cycles in data are cut where they close, so
/// the affected chain is truncated (fail closed).
pub fn content_of(row: &dyn AnyItem, rows: &dyn RowLookup) -> Content {
    AccessTree::registered().content_of(row, rows)
}

/// The row decision for one caller: the compiled policy over the row's
/// content, then every registered [`RowRule`]. A rule is reached only after
/// the policy allowed, so it cannot grant.
pub fn row_allows(
    access: &Access,
    action: EntityAction,
    row: &dyn AnyItem,
    rows: &dyn RowLookup,
) -> bool {
    row_allows_under(
        access,
        action,
        row,
        &AccessTree::registered().content_of(row, rows),
    )
}

/// [`row_allows`] for a row whose content is already known.
pub fn row_allows_under(
    access: &Access,
    action: EntityAction,
    row: &dyn AnyItem,
    content: &Content,
) -> bool {
    let entity_type = row.entity_type();
    let Some(scope) = PermissionCatalog::registered().entity_scope(entity_type, action) else {
        return false;
    };
    access.is_unrestricted()
        || (access.allows(scope, content)
            && AccessTree::registered()
                .rules(entity_type)
                .iter()
                .all(|rule| rule(row.as_any(), action, access.who())))
}

/// Where the rows of one entity type sit, shared by every caller of one
/// registry.
///
/// It follows the changes that have been delivered, not the stores. A store
/// holds a row as soon as it is written, also while the rest of its step is
/// still being stored, and also while the readers of the type have not been
/// told of it. What this says of a row is brought up to date only behind the
/// delivery of whole steps, see [`Self::commit`]. A row and its content are
/// therefore of one step, whoever asks and whenever.
pub struct AncestryIndex {
    tree: &'static AccessTree,
    entity_type: &'static str,
    /// The rows of every type the content of a row can depend on.
    delivered: HashMap<&'static str, EntityStore>,
    state: Mutex<Placements>,
    /// Set when a delivered change can move a row.
    moved: Cell<(), CellMutable>,
    /// Set after everything a delivery sets off has run. See [`Self::late`].
    late: Cell<(), CellImmutable>,
    _guards: Vec<SubscriptionGuard>,
}

/// A row and where it sits, both after the same step.
#[derive(Clone)]
pub struct Placed {
    pub row: Arc<dyn AnyItem>,
    pub content: Content,
}

#[derive(Default)]
struct Placements {
    by_id: HashMap<Arc<str>, Placed>,
    /// Rows that changed and stayed where they are.
    changed: HashSet<Arc<str>>,
    /// Rows whose content has to be derived again.
    pending: Pending,
    /// Whether to tell of the next delivery, whatever it is.
    expecting: bool,
    /// Counts the times that the content of a row changed.
    version: u64,
    /// The rows that the last of them moved.
    moved: Arc<[Arc<str>]>,
}

enum Pending {
    Rows(HashSet<Arc<str>>),
    All,
}

impl Default for Pending {
    fn default() -> Self {
        Self::Rows(HashSet::new())
    }
}

/// The rows whose content changed since a caller last asked.
pub enum Moved {
    None,
    Rows(Arc<[Arc<str>]>),
    /// More than is remembered. Any row can be one of them.
    Any,
}

/// The delivered rows of one type, shared by the indexes of its descendants.
struct DeliveredRows(EntityStore);

/// How many cells may lie between a store and a map built from it before
/// [`AncestryIndex::late`] comes too early for that map.
const LATE_AFTER: usize = 32;

impl AncestryIndex {
    /// The index over `entity_type` for `registry`, made on first use. `None`
    /// for an unprotected type, which has nothing to filter by.
    #[must_use]
    pub fn of(registry: &StoreRegistry, entity_type: &str) -> Option<Arc<Self>> {
        let tree = AccessTree::registered();
        let entity_type = tree.protected_name(entity_type)?;
        Some(
            registry.index(entity_type, format!("ancestry:{entity_type}"), |_| {
                Self::build(tree, entity_type, registry)
            }),
        )
    }

    fn build(
        tree: &'static AccessTree,
        entity_type: &'static str,
        registry: &StoreRegistry,
    ) -> Arc<Self> {
        let delivered: HashMap<_, _> = tree
            .dependencies(entity_type)
            .into_iter()
            .map(|dependency| {
                let rows = registry.index(dependency, format!("delivered:{dependency}"), |_| {
                    let store = registry.get_or_create(dependency).as_ref().clone();
                    let copy = EntityStore::new();
                    let to = copy.downgrade();
                    copy.own_guard(store.subscribe_diffs(move |diff| {
                        if let Some(to) = to.upgrade() {
                            to.apply_diff_owned(diff.clone());
                        }
                    }));
                    Arc::new(DeliveredRows(copy))
                });
                (dependency, rows.0.clone())
            })
            .collect();
        let mut late = Cell::new(()).lock();
        for _ in 0..LATE_AFTER {
            late = late.map(|()| ()).materialize();
        }
        let settled = Cell::new(());
        // Behind the changes from the start, see [`Self::commit`].
        settled.own(Cell::new(()).subscribe(|_| {}));
        let index = Arc::new_cyclic(|index: &Weak<Self>| {
            let mut guards: Vec<_> = delivered
                .iter()
                .map(|(dependency, rows)| {
                    let (index, dependency) = (index.clone(), *dependency);
                    let settled = settled.clone();
                    // What comes before the index is made is in `delivered`,
                    // and the first commit derives every row.
                    rows.subscribe_diffs(move |diff| {
                        if let Some(index) = index.upgrade() {
                            index.note(dependency, diff);
                            settled.set(());
                        }
                    })
                })
                .collect();
            let weak = index.clone();
            guards.push(settled.subscribe(move |_| {
                if let Some(index) = weak.upgrade() {
                    index.commit();
                }
            }));
            Self {
                tree,
                entity_type,
                delivered,
                state: Mutex::new(Placements {
                    pending: Pending::All,
                    ..Placements::default()
                }),
                moved: Cell::new(()),
                late,
                _guards: guards,
            }
        });
        // Nobody asks before this. What it takes of a step that is half
        // delivered is judged by the store as well, see `ReadableRows::judge`.
        index.commit();
        index
    }

    /// Set each time a delivered change can move a row of this type.
    #[must_use]
    pub const fn moved(&self) -> &Cell<(), CellMutable> {
        &self.moved
    }

    /// A cell that lies behind everything that can stand between a store and
    /// a map built from it. A cell that depends on it runs after them all.
    #[must_use]
    pub const fn late(&self) -> &Cell<(), CellImmutable> {
        &self.late
    }

    /// Take down what `diff`, a delivered change of `dependency`, can have
    /// changed.
    fn note(&self, dependency: &'static str, diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>) {
        let mut rows = Vec::new();
        let mut state = self.lock();
        let all = self.moves(dependency, diff, &mut rows, &mut state.changed);
        let tell = std::mem::take(&mut state.expecting) || all || !rows.is_empty();
        match &mut state.pending {
            Pending::All => {}
            Pending::Rows(_) if all => state.pending = Pending::All,
            Pending::Rows(pending) => pending.extend(rows),
        }
        drop(state);
        if tell {
            self.moved.set(());
        }
    }

    /// Whether `diff` can move any row, and else the rows it can move.
    fn moves(
        &self,
        dependency: &'static str,
        diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>,
        rows: &mut Vec<Arc<str>>,
        changed: &mut HashSet<Arc<str>>,
    ) -> bool {
        let own = dependency == self.entity_type;
        let alone = own && !self.tree.has_own_ancestors(self.entity_type);
        let key = match diff {
            MapDiff::Initial { .. } => return true,
            MapDiff::Batch { changes } => {
                let mut all = false;
                for change in changes {
                    all |= self.moves(dependency, change, rows, changed);
                }
                return all;
            }
            MapDiff::Update {
                key,
                old_value,
                new_value,
            } => {
                // A row rule reads the row itself, so for whoever looks at
                // this row from another one, each change of it counts.
                let ruled = own && !self.tree.rules(dependency).is_empty();
                let (old, new) = (old_value.as_ref(), new_value.as_ref());
                if !ruled && self.tree.keeps_place(dependency, old, new) {
                    if own {
                        changed.insert(key.clone());
                    }
                    return false;
                }
                key
            }
            MapDiff::Insert { key, .. } | MapDiff::Remove { key, .. } => key,
        };
        if alone {
            rows.push(key.clone());
        }
        !alone
    }

    fn lock(&self) -> MutexGuard<'_, Placements> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bring every row and its content up to all that was delivered. For
    /// those who run behind the delivery of whole steps, and only for them.
    pub fn commit(&self) {
        let Some(rows) = self.delivered.get(self.entity_type) else {
            return;
        };
        let mut guard = self.lock();
        let state = &mut *guard;
        let every_change_counts = !self.tree.rules(self.entity_type).is_empty();
        let place = |row: Arc<dyn AnyItem>| Placed {
            content: self.tree.content_of(row.as_ref(), self),
            row,
        };
        let same = |old: Option<&Placed>, new: Option<&Placed>| match (old, new) {
            (Some(old), Some(new)) => {
                old.content == new.content
                    && (!every_change_counts || Arc::ptr_eq(&old.row, &new.row))
            }
            (None, None) => true,
            _ => false,
        };
        let mut moved: Vec<Arc<str>> = Vec::new();
        let changed = std::mem::take(&mut state.changed);
        match std::mem::take(&mut state.pending) {
            Pending::Rows(pending) => {
                for id in changed {
                    if let Some(placed) = state.by_id.get_mut(&id)
                        && let Some(row) = rows.get_value(&id)
                    {
                        placed.row = row;
                    }
                }
                for id in pending {
                    let placed = rows.get_value(&id).map(place);
                    if !same(state.by_id.get(&id), placed.as_ref()) {
                        moved.push(id.clone());
                    }
                    match placed {
                        Some(placed) => drop(state.by_id.insert(id, placed)),
                        None => drop(state.by_id.remove(&id)),
                    }
                }
            }
            Pending::All => {
                let next: HashMap<Arc<str>, Placed> = rows
                    .snapshot()
                    .into_iter()
                    .map(|(id, row)| (id, place(row)))
                    .collect();
                moved.extend(
                    next.iter()
                        .filter(|(id, placed)| !same(state.by_id.get(*id), Some(placed)))
                        .map(|(id, _)| id.clone()),
                );
                moved.extend(
                    state
                        .by_id
                        .keys()
                        .filter(|id| !next.contains_key(*id))
                        .cloned(),
                );
                state.by_id = next;
            }
        }
        if !moved.is_empty() {
            state.version = state.version.wrapping_add(1);
            state.moved = moved.into();
        }
        drop(guard);
    }

    /// The rows whose content changed since the version `seen`, which moves
    /// to the present one.
    #[must_use]
    pub fn moved_since(&self, seen: &mut u64) -> Moved {
        let state = self.lock();
        let last = std::mem::replace(seen, state.version);
        if last == state.version {
            Moved::None
        } else if last.wrapping_add(1) == state.version {
            Moved::Rows(state.moved.clone())
        } else {
            Moved::Any
        }
    }

    /// Row `id` and its content, `None` when there is no such row.
    #[must_use]
    pub fn placed(&self, id: &str) -> Option<Placed> {
        self.lock().by_id.get(id).cloned()
    }

    /// Set [`Self::moved`] when the change of row `id` that the store has and
    /// that is not yet delivered arrives. `true` when it arrived meanwhile.
    pub(crate) fn expect(&self, id: &Arc<str>, registry: &StoreRegistry) -> bool {
        self.lock().expecting = true;
        self.placed(id).map(|placed| placed.row) == registry.row(self.entity_type, id)
    }
}

/// Ancestry resolved against the delivered rows.
impl RowLookup for AncestryIndex {
    fn row(&self, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>> {
        self.delivered.get(entity_type)?.get_value(&Arc::from(id))
    }

    fn referencing(&self, entity_type: &str, fk: FkExtractor, id: &str) -> Vec<Arc<dyn AnyItem>> {
        let mut out = Vec::new();
        if let Some(rows) = self.delivered.get(entity_type) {
            rows.for_each(|_, join| {
                if fk(join.as_any()).is_some_and(|key| &*key == id) {
                    out.push(join.clone());
                }
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nothing(_: &dyn Any) -> Option<Arc<str>> {
        None
    }

    #[test]
    fn protection_follows_belongs_to_and_via_but_not_excluded_edges() {
        let belongs =
            |local_type, foreign_type, fk_field_json, exclude_from_tree| Relation::BelongsTo {
                local_type,
                foreign_type,
                fk_field_json,
                extract_fk: nothing,
                exclude_from_tree,
            };
        let relations = [
            belongs("Scene", "Project", "projectId", false),
            belongs("Cue", "Scene", "sceneId", false),
            belongs("Log", "Project", "projectId", true),
            belongs("Link", "Project", "projectId", false),
        ];
        let via = [
            SecurableViaRegistration {
                entity_type: "Source",
                via_type: "Link",
                child_fk: nothing,
                parent_fk: nothing,
                parent_fk_json: "projectId",
            },
            SecurableViaRegistration {
                entity_type: "Broken",
                via_type: "Link",
                child_fk: nothing,
                parent_fk: nothing,
                parent_fk_json: "missing",
            },
        ];
        let tree = AccessTree::build(
            [SecurableRegistration {
                entity_type: "Project",
            }]
            .iter(),
            &relations.iter(),
            via.iter(),
            [].iter(),
        );
        for protected in ["Project", "Scene", "Cue", "Source", "Broken"] {
            assert!(tree.is_protected(protected), "{protected}");
        }
        for unprotected in ["Log", "Machine"] {
            assert!(!tree.is_protected(unprotected), "{unprotected}");
        }
        assert_eq!(
            tree.dependencies("Source"),
            BTreeSet::from(["Source", "Link", "Project"])
        );
    }
}

#[cfg(test)]
#[path = "ancestry/fixture_tests.rs"]
mod fixture_tests;
