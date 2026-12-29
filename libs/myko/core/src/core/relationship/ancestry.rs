//! Where a row sits in the securable tree.
//!
//! A row's [`Content`] is derived from relations the entity already declares:
//! each `#[belongs_to]` field that is part of the entity tree, each field
//! with `#[securable_via(Parent)]`, plus each `#[securable_via(..)]` join.
//! Other graph edges (`owns_many`, references, `ensure_for`) do not carry
//! access. The result names no caller, so one [`AncestryIndex`] map per type
//! serves every caller.
//!
//! # The root of a row
//!
//! The same tree says with which securable row a row is copied to other
//! nodes, see [`crate::item::kind`]. [`AccessTree::ways`] and
//! [`AccessTree::root_types`] are what a store reads for that.

use std::{
    any::Any,
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak},
};

use hyphae::{Cell, CellMutable, MapDiff, Mutable, SubscriptionGuard};
use myko_auth::{Access, AncestryPath, Content, EntityAction, PermissionCatalog, ResourceRef, Who};

use super::{FkExtractor, Relation, RelationRegistration};
use crate::{core::item::AnyItem, store::StoreRegistry};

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

/// Emitted by `#[securable_via(Parent)]` on a field of `entity_type`: the row
/// of `parent_type` that the field names is a parent, as for `#[belongs_to]`.
/// Nothing is removed with it.
pub struct SecurableLinkRegistration {
    pub entity_type: &'static str,
    pub parent_type: &'static str,
    /// The field's name in JSON.
    pub fk_field_json: &'static str,
    pub extract_fk: FkExtractor,
}
inventory::collect!(SecurableLinkRegistration);

/// One field of a type that names a parent in the securable tree.
#[derive(Clone, Copy)]
pub struct Way {
    pub parent: &'static str,
    /// The field's name in JSON.
    pub field: &'static str,
    pub fk: FkExtractor,
}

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
    /// A `#[belongs_to]` field, or one with `#[securable_via(Parent)]`.
    BelongsTo {
        parent: &'static str,
        field: &'static str,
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
    /// Every type with a row that can change who may read a row: the
    /// protected types and the joins that a `securable_via` reads.
    affecting: HashSet<&'static str>,
    /// Types with a row that can sit under another row of the same type.
    recursive: BTreeSet<&'static str>,
    rules: HashMap<&'static str, Vec<RowRule>>,
    /// The fields of each type that name a parent which can be under the root
    /// of a securable row.
    ways: HashMap<&'static str, Vec<Way>>,
    /// The types of the root rows that a row of each type can be under.
    root_types: HashMap<&'static str, Vec<&'static str>>,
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
                inventory::iter::<SecurableLinkRegistration>.into_iter(),
                inventory::iter::<SecurableViaRegistration>.into_iter(),
                inventory::iter::<RowRuleRegistration>.into_iter(),
            )
        })
    }

    /// The edges of each type: its relations that are in the tree, its field
    /// links, and its joins.
    fn edges<'a>(
        relations: &(impl Iterator<Item = &'a Relation> + Clone),
        links: impl Iterator<Item = &'a SecurableLinkRegistration>,
        via: impl Iterator<Item = &'a SecurableViaRegistration>,
    ) -> HashMap<&'static str, Vec<Edge>> {
        let mut edges = HashMap::<_, Vec<_>>::new();
        for relation in relations.clone() {
            if let Relation::BelongsTo {
                local_type,
                foreign_type,
                fk_field_json,
                extract_fk,
                exclude_from_tree: false,
            } = relation
            {
                edges.entry(*local_type).or_default().push(Edge::BelongsTo {
                    parent: foreign_type,
                    field: fk_field_json,
                    fk: *extract_fk,
                });
            }
        }
        for link in links {
            let edge = Edge::BelongsTo {
                parent: link.parent_type,
                field: link.fk_field_json,
                fk: link.extract_fk,
            };
            edges.entry(link.entity_type).or_default().push(edge);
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
        edges
    }

    fn build<'a>(
        securable: impl Iterator<Item = &'a SecurableRegistration>,
        relations: &(impl Iterator<Item = &'a Relation> + Clone),
        links: impl Iterator<Item = &'a SecurableLinkRegistration>,
        via: impl Iterator<Item = &'a SecurableViaRegistration>,
        rules: impl Iterator<Item = &'a RowRuleRegistration>,
    ) -> Self {
        let securable: BTreeSet<_> = securable.map(|s| s.entity_type).collect();
        let edges = Self::edges(relations, links, via);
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
        let affecting = protected
            .iter()
            .copied()
            .chain(edges.values().flatten().filter_map(|edge| match edge {
                Edge::Via { via_type, .. } => Some(*via_type),
                Edge::BelongsTo { .. } => None,
            }))
            .collect();
        let mut tree = Self {
            securable,
            edges,
            protected,
            affecting,
            recursive: BTreeSet::new(),
            rules: by_type,
            ways: HashMap::new(),
            root_types: HashMap::new(),
        };
        tree.root_types = tree.found_root_types();
        tree.ways = tree.found_ways();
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

    /// The types that the fields of `entity_type` lead to, at any height. The
    /// type itself is among them when a row of it can name another.
    fn above(&self, entity_type: &'static str) -> BTreeSet<&'static str> {
        let mut seen = BTreeSet::new();
        let mut pending: Vec<_> = self.field_parents(entity_type).collect();
        while let Some(next) = pending.pop() {
            if seen.insert(next) {
                pending.extend(self.field_parents(next));
            }
        }
        seen
    }

    /// The types that a field of `entity_type` names. A join names none: a
    /// row that only a join reaches is copied with no securable row.
    fn field_parents(&self, entity_type: &str) -> impl Iterator<Item = &'static str> + '_ {
        let edges = self.edges.get(entity_type).into_iter().flatten();
        edges.filter_map(|edge| match edge {
            Edge::BelongsTo { parent, .. } => Some(*parent),
            Edge::Via { .. } => None,
        })
    }

    fn found_root_types(&self) -> HashMap<&'static str, Vec<&'static str>> {
        let types = self.edges.keys().chain(&self.securable).copied();
        let above: HashMap<_, _> = types.map(|ty| (ty, self.above(ty))).collect();
        // A securable type with no other securable type above it. Its rows
        // are the topmost securable rows.
        let is_root = |ty: &'static str| {
            self.securable.contains(ty)
                && above.get(ty).is_none_or(|above| {
                    !above
                        .iter()
                        .any(|other| *other != ty && self.securable.contains(other))
                })
        };
        let mut found = HashMap::new();
        for (ty, above) in &above {
            let roots: Vec<_> = std::iter::once(*ty)
                .chain(above.iter().copied().filter(|other| other != ty))
                .filter(|ty| is_root(ty))
                .collect();
            if !roots.is_empty() {
                found.insert(*ty, roots);
            }
        }
        found
    }

    fn found_ways(&self) -> HashMap<&'static str, Vec<Way>> {
        let mut found = HashMap::new();
        for (ty, edges) in &self.edges {
            let ways: Vec<_> = edges
                .iter()
                .filter_map(|edge| match *edge {
                    Edge::BelongsTo { parent, field, fk }
                        if self.root_types.contains_key(parent) =>
                    {
                        Some(Way { parent, field, fk })
                    }
                    _ => None,
                })
                .collect();
            if !ways.is_empty() {
                found.insert(*ty, ways);
            }
        }
        found
    }

    /// The fields of `entity_type` that name a parent which can be under the
    /// root of a securable row.
    #[must_use]
    pub fn ways(&self, entity_type: &str) -> &[Way] {
        self.ways.get(entity_type).map_or(&[], Vec::as_slice)
    }

    /// The types of the root rows that a row of `entity_type` can be under: a
    /// securable type with no other securable type above it, when it is the
    /// type itself or a field leads to it. Empty for a type whose rows are
    /// under no securable row.
    #[must_use]
    pub fn root_types(&self, entity_type: &str) -> &[&'static str] {
        self.root_types.get(entity_type).map_or(&[], Vec::as_slice)
    }

    /// Whether each row of `entity_type` with no parent is a root of its own.
    #[must_use]
    pub fn is_root_type(&self, entity_type: &str) -> bool {
        self.root_types(entity_type)
            .first()
            .is_some_and(|root| *root == entity_type)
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
        self.affecting.contains(entity_type)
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
                Edge::BelongsTo { parent, fk, .. } => {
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

pub(crate) mod sealed {
    /// Keeps [`RowLookup`](super::RowLookup) to this crate.
    pub trait Sealed {}
}

/// How ancestry reads other rows.
///
/// Sealed. The stores are read through [`Whole`](crate::store::Whole), which
/// [`StoreRegistry::whole`] gives, so that who walks the parents of a row
/// sees every step whole. A registry is no `RowLookup` by itself.
pub trait RowLookup: sealed::Sealed {
    fn row(&self, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>>;
    /// Rows of `entity_type` whose `fk` names `id`.
    fn referencing(&self, entity_type: &str, fk: FkExtractor, id: &str) -> Vec<Arc<dyn AnyItem>>;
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

/// A row and where it sits, both read from the stores between the same
/// steps.
#[derive(Clone)]
pub struct Placed {
    pub row: Arc<dyn AnyItem>,
    pub content: Arc<Content>,
}

/// Where the rows of one entity type sit, shared by every caller of one
/// registry.
///
/// It keeps a [`Placed`] for each row that was asked for, read whole from the
/// stores and kept with the stamp of that read. A delivered change only says
/// that rows have to be read again. It never brings a row or a place itself:
/// the stores can hold more than was delivered, and two writers can deliver
/// in another order than they stored.
pub struct AncestryIndex {
    tree: &'static AccessTree,
    entity_type: &'static str,
    state: Mutex<Pairs>,
    /// One caller reads the rows again and the others wait for it, so that
    /// all of them see what it found.
    committing: Mutex<()>,
    /// Set when a delivered change says that a row can sit elsewhere.
    noted: Cell<(), CellMutable>,
    _guards: Vec<SubscriptionGuard>,
}

#[derive(Default)]
struct Pairs {
    by_id: HashMap<Arc<str>, (Placed, u64)>,
    /// What the delivered changes said to read again.
    pending: Pending,
    /// The steps begun when the delivered changes were last taken up. A
    /// read from before that can lack a step whose change is taken up
    /// already, so nothing would tell that its row moved.
    taken_up: u64,
    /// Counts the rows found somewhere else than before, or gone.
    version: u64,
    /// The last of them, each with the version that it made.
    moved: VecDeque<(u64, Arc<str>)>,
    /// Counts the delivered changes after which a row of this type can read
    /// differently for a row of another type that names it: the row changed,
    /// or it can sit elsewhere.
    turns: u64,
}

/// How many moved rows are remembered. Who missed more looks at every row.
const REMEMBERED: usize = 1024;

#[derive(Default)]
enum Pending {
    #[default]
    Nothing,
    /// Rows that were removed.
    Rows(Vec<Arc<str>>),
    /// Every row can sit elsewhere.
    All,
}

/// What moved since a caller last asked.
pub enum Moved {
    None,
    /// Rows that sit somewhere else now, or are gone.
    Rows(Vec<Arc<str>>),
    /// More than is remembered. Any row can be one of them.
    Any,
}

/// What one delivered change means for an index.
#[derive(Default)]
struct Noted {
    /// Every kept row can sit elsewhere.
    all: bool,
    /// A row of this type reads differently from another type.
    turn: bool,
    removed: Vec<Arc<str>>,
}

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
        Arc::new_cyclic(|index: &Weak<Self>| {
            // Nothing is copied here. A row is read when it is first asked
            // for, so a step that is half stored now cannot be kept.
            let guards = tree
                .dependencies(entity_type)
                .into_iter()
                .map(|dependency| {
                    let index = index.clone();
                    let store = registry.get_or_create(dependency);
                    store.subscribe_diffs(move |diff| {
                        if let Some(index) = index.upgrade() {
                            index.note(dependency, diff);
                        }
                    })
                })
                .collect();
            Self {
                tree,
                entity_type,
                state: Mutex::default(),
                committing: Mutex::new(()),
                noted: Cell::new(()),
                _guards: guards,
            }
        })
    }

    /// Set each time a delivered change says that a row can sit elsewhere, or
    /// reads differently from another type.
    #[must_use]
    pub const fn noted(&self) -> &Cell<(), CellMutable> {
        &self.noted
    }

    fn note(&self, dependency: &'static str, diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>) {
        let mut noted = Noted::default();
        self.read(dependency, diff, &mut noted);
        if !noted.all && !noted.turn && noted.removed.is_empty() {
            return;
        }
        let mut state = self.lock();
        if noted.turn || noted.all {
            state.turns = state.turns.wrapping_add(1);
        }
        if noted.all {
            state.pending = Pending::All;
        } else if !noted.removed.is_empty() {
            match &mut state.pending {
                Pending::All => {}
                Pending::Rows(rows) => rows.append(&mut noted.removed),
                Pending::Nothing => state.pending = Pending::Rows(noted.removed),
            }
        }
        drop(state);
        crate::store::hooks::reach(crate::store::hooks::Place::Noted);
        self.noted.set(());
    }

    /// What `diff`, a delivered change of `dependency`, means here.
    fn read(
        &self,
        dependency: &'static str,
        diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>,
        noted: &mut Noted,
    ) {
        let own = dependency == self.entity_type;
        match diff {
            // Every row of the store at once, as a store tells that it lost
            // all its rows. No row is named, so every kept row can have
            // moved. The one that starts the subscription comes before there
            // is an index to tell.
            MapDiff::Initial { .. } => {
                noted.turn |= own;
                noted.all = true;
                return;
            }
            MapDiff::Batch { changes } => {
                for change in changes {
                    self.read(dependency, change, noted);
                }
                return;
            }
            MapDiff::Update {
                old_value,
                new_value,
                ..
            } if self
                .tree
                .keeps_place(dependency, old_value.as_ref(), new_value.as_ref()) =>
            {
                // No row sits elsewhere for it. A row rule can read any
                // field of the row.
                noted.turn |= own && !self.tree.rules(self.entity_type).is_empty();
                return;
            }
            MapDiff::Remove { key, .. } if own => noted.removed.push(key.clone()),
            MapDiff::Update { .. } | MapDiff::Insert { .. } | MapDiff::Remove { .. } => {}
        }
        noted.turn |= own;
        // A changed row of this type moves another row of it only when a row
        // can sit under one of its own kind. The change of the row itself
        // comes to whoever holds it from the store.
        noted.all |= !own || self.tree.has_own_ancestors(self.entity_type);
    }

    fn lock(&self) -> MutexGuard<'_, Pairs> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read again the rows that the delivered changes can have moved, from
    /// `registry`, the one this index was made for. Safe on any thread and at
    /// any time. What it finds moved is told by [`Self::moved_since`].
    pub fn commit(&self, registry: &StoreRegistry) {
        // Before the look at what is pending: whoever was woken by a change
        // that another thread has taken up waits here until that thread has
        // read the rows again. Else it would find nothing moved, and nothing
        // would wake it a second time.
        let _one = self
            .committing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ids: Vec<Arc<str>> = {
            let mut state = self.lock();
            let pending = std::mem::take(&mut state.pending);
            if matches!(pending, Pending::Nothing) {
                return;
            }
            // With the rows to read in one hold of the state: a pair that is
            // kept after this is from a read that is not older.
            state.taken_up = registry.begun();
            match pending {
                Pending::Nothing => return,
                Pending::Rows(rows) => rows,
                Pending::All => state.by_id.keys().cloned().collect(),
            }
        };
        for id in ids {
            let _ = self.current(registry, &id);
        }
    }

    /// Row `id` and where it sits, as the stores of `registry` have it
    /// between steps. `None` when there is no such row.
    ///
    /// What is kept is given again while no step has started since it was
    /// read. Else the row is read again, so this is never behind the stores.
    #[must_use]
    pub fn current(&self, registry: &StoreRegistry, id: &Arc<str>) -> Option<Placed> {
        let now = registry.stamp();
        if let Some((kept, stamp)) = self.lock().by_id.get(id)
            && *stamp == now
        {
            return Some(kept.clone());
        }
        let (found, stamp) = registry.placed(self.entity_type, id);
        crate::store::hooks::reach(crate::store::hooks::Place::RowRead);
        let mut state = self.lock();
        let (found, stamp) = if stamp < state.taken_up {
            // The delivered changes were taken up after this read began. With
            // the state held nobody takes up more, so this read is the last.
            registry.placed(self.entity_type, id)
        } else {
            (found, stamp)
        };
        let moved = match (state.by_id.get(id), &found) {
            // Another thread read later than this one. Its pair is the one
            // to act on: the next change is told against what is kept, so
            // whoever acted on an older pair would never hear of the step
            // between the two.
            (Some((later, kept)), _) if *kept > stamp => return Some(later.clone()),
            (Some((old, _)), Some(new)) => old.content != new.content,
            (Some(_), None) => true,
            // Nobody was told where it sat.
            (None, _) => false,
        };
        match &found {
            Some(found) => drop(state.by_id.insert(id.clone(), (found.clone(), stamp))),
            None => drop(state.by_id.remove(id)),
        }
        if moved {
            state.version = state.version.wrapping_add(1);
            let version = state.version;
            state.moved.push_back((version, id.clone()));
            if state.moved.len() > REMEMBERED {
                state.moved.pop_front();
            }
        }
        drop(state);
        found
    }

    /// The rows found moved since the version `seen`, which moves to the
    /// present one.
    #[must_use]
    pub fn moved_since(&self, seen: &mut u64) -> Moved {
        let state = self.lock();
        let last = std::mem::replace(seen, state.version);
        if last == state.version {
            return Moved::None;
        }
        match state.moved.front() {
            Some((oldest, _)) if *oldest <= last.wrapping_add(1) => Moved::Rows(
                state
                    .moved
                    .iter()
                    .filter(|(version, _)| *version > last)
                    .map(|(_, id)| id.clone())
                    .collect(),
            ),
            _ => Moved::Any,
        }
    }

    /// Whether a change was delivered since the count `seen`, which moves to
    /// the present one, after which a row of this type can read differently
    /// for a row of another type.
    #[must_use]
    pub fn turned_since(&self, seen: &mut u64) -> bool {
        let turns = self.lock().turns;
        std::mem::replace(seen, turns) != turns
    }
}

/// Whether two rows are one row: the same allocation, or equal content.
#[must_use]
pub fn same(a: &Arc<dyn AnyItem>, b: &Arc<dyn AnyItem>) -> bool {
    Arc::ptr_eq(a, b) || a == b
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
            [].iter(),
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
