//! Where a row sits in the securable tree.
//!
//! A row's [`Content`] is derived from relations the entity already declares:
//! each `#[belongs_to]` field that is part of the entity tree, plus each
//! `#[securable_via(..)]` join. Other graph edges (`owns_many`, references,
//! `ensure_for`) do not carry access. The result names no caller, so one
//! [`AncestryIndex`] map per type serves every caller.

use std::{
    any::Any,
    collections::{BTreeSet, HashMap},
    sync::{Arc, OnceLock, Weak},
};

use hyphae::{CellImmutable, CellMap, MapDiff};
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
        Self {
            securable,
            edges,
            protected,
            rules: by_type,
        }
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

    /// Whether writing a row of `entity_type` can also write one that
    /// [`Self::affects_access`], by a relation or as an edge that goes with
    /// its end. Such a write takes the access gate before it holds anything
    /// else. Taken only for the row that comes with it, the gate would be
    /// waited for with a transaction gate held.
    #[must_use]
    pub fn reaches_access(&self, entity_type: &str) -> bool {
        static REACHES: OnceLock<BTreeSet<&'static str>> = OnceLock::new();
        self.affects_access(entity_type)
            || REACHES
                .get_or_init(|| {
                    let relations = inventory::iter::<RelationRegistration>;
                    Self::registered().reaching(
                        &relations
                            .into_iter()
                            .map(|registration| &registration.relation),
                    )
                })
                .contains(entity_type)
    }

    /// The types from which a relation of `relations`, or a registered edge,
    /// leads to one that affects access.
    fn reaching<'a>(
        &self,
        relations: &(impl Iterator<Item = &'a Relation> + Clone),
    ) -> BTreeSet<&'static str> {
        let mut steps = Vec::new();
        for relation in relations.clone() {
            match relation {
                Relation::BelongsTo {
                    local_type,
                    foreign_type,
                    ..
                } => steps.push((*foreign_type, *local_type)),
                Relation::OwnsMany {
                    local_type,
                    foreign_type,
                    ..
                } => steps.extend([(*foreign_type, *local_type), (*local_type, *foreign_type)]),
                Relation::EnsureFor {
                    local_type,
                    dependencies,
                    ..
                } => steps.extend(
                    dependencies
                        .iter()
                        .map(|dependency| (dependency.foreign_type, *local_type)),
                ),
            }
        }
        for item in inventory::iter::<crate::item::ItemRegistration> {
            for edge in inventory::iter::<crate::graph::EdgeRegistration> {
                if edge.goes_with(item.entity_type) {
                    steps.push((item.entity_type, edge.edge_type));
                }
            }
        }
        let mut found = BTreeSet::new();
        loop {
            let before = found.len();
            for (from, to) in &steps {
                if self.affects_access(to) || found.contains(to) {
                    found.insert(*from);
                }
            }
            if found.len() == before {
                return found;
            }
        }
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

/// Reactive [`content_of`], shared by every caller of one registry.
///
/// One map per protected entity type, keyed by row id. A change to any row the
/// content can depend on (the type itself, its ancestors, its joins)
/// re-derives the map, so moving a Scene re-derives the rows below it.
#[derive(Clone)]
pub struct AncestryIndex {
    registry: Arc<StoreRegistry>,
}

struct AncestryMap {
    map: CellMap<Arc<str>, Content>,
}

impl AncestryIndex {
    #[must_use]
    pub const fn new(registry: Arc<StoreRegistry>) -> Self {
        Self { registry }
    }

    /// `None` for an unprotected type: there is nothing to filter by.
    #[must_use]
    pub fn contents(
        &self,
        entity_type: &'static str,
    ) -> Option<CellMap<Arc<str>, Content, CellImmutable>> {
        let tree = AccessTree::registered();
        if !tree.is_protected(entity_type) {
            return None;
        }
        let weak = Arc::downgrade(&self.registry);
        let built = self
            .registry
            .index(entity_type, format!("ancestry:{entity_type}"), |_| {
                Arc::new(Self::build(tree, entity_type, &weak))
            });
        Some(built.map.clone().lock())
    }

    fn build(
        tree: &'static AccessTree,
        entity_type: &'static str,
        registry: &Weak<StoreRegistry>,
    ) -> AncestryMap {
        let map = CellMap::new();
        let Some(strong) = registry.upgrade() else {
            return AncestryMap { map };
        };
        for dependency in tree.dependencies(entity_type) {
            let (weak_map, registry) = (map.downgrade(), registry.clone());
            let guard = strong.get_or_create(dependency).subscribe_diffs(
                move |_: &MapDiff<Arc<str>, Arc<dyn AnyItem>>| {
                    if let (Some(map), Some(registry)) = (weak_map.upgrade(), registry.upgrade()) {
                        rederive(tree, entity_type, &registry, &map);
                    }
                },
            );
            map.own_guard(guard);
        }
        AncestryMap { map }
    }
}

fn rederive(
    tree: &AccessTree,
    entity_type: &'static str,
    registry: &StoreRegistry,
    map: &CellMap<Arc<str>, Content>,
) {
    let next: HashMap<Arc<str>, Content> = registry
        .get(entity_type)
        .map(|store| store.snapshot())
        .unwrap_or_default()
        .into_iter()
        .map(|(id, row)| (id, tree.content_of(row.as_ref(), registry)))
        .collect();
    for id in map.keys_snapshot() {
        if !next.contains_key(&id) {
            map.remove(&id);
        }
    }
    for (id, content) in next {
        if map.get_value(&id).as_ref() != Some(&content) {
            map.insert(id, content);
        }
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
