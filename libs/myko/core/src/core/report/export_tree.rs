//! Entity tree export report.
//!
//! BFS walks the relationship graph from a root entity, collecting all
//! descendant entities into a flat `EntityTreeExport` structure.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::Arc,
};

use anyhow::{Context, ensure};
use chrono::Utc;
use hyphae::{Cell, Definite, Materialize};
use myko_macros::{myko_report, myko_report_output};
use serde_json::Value;

use crate::core::capability::{HistoryReading as _, RegistryScoped, Replaying};
// The BFS traversal + report handler are server-only (they pull in hyphae and
// the store registry); their imports are gated alongside them below.
use crate::{
    common::to_value::ToValue,
    item::{AnyItem, lookup_item_registration, validate_item_registrations},
    query::{ReadAccess, readable_id},
    relationship::{Relation, iter_relations},
    request::RequestCacheScope,
    store::StoreRegistry,
};

// ─────────────────────────────────────────────────────────────────────────────
// Output types
// ─────────────────────────────────────────────────────────────────────────────

/// A single exported entity within the tree.
#[myko_report_output]
#[derive(Eq)]
pub struct ExportedEntity {
    /// The entity type name (e.g., "Scene", "Binding").
    pub entity_type: Arc<str>,
    /// The full serialized entity data.
    pub data: Value,
}

/// The complete tree export containing all entities reachable from the root.
#[myko_report_output]
#[derive(Eq)]
pub struct EntityTreeExport {
    /// Export format version.
    pub version: u32,
    /// Entity type of the root (e.g., "Project").
    pub root_type: Arc<str>,
    /// ID of the root entity.
    pub root_id: Arc<str>,
    /// ISO 8601 timestamp of when the export was created.
    pub exported_at: String,
    /// All entities in the tree, flattened.
    pub entities: Vec<ExportedEntity>,
    /// The package that defines each entity type here, and the major its rows
    /// are at. Empty in an export of a build that did not say.
    #[serde(default)]
    pub written_at: BTreeMap<Arc<str>, WrittenAt>,
}

/// A package, and the major its rows are written at.
#[myko_report_output]
#[derive(Eq)]
pub struct WrittenAt {
    pub package: Arc<str>,
    pub major: u32,
}

impl EntityTreeExport {
    /// The entities as this build defines their types, through the readers
    /// that a store uses. An importer takes them from here.
    ///
    /// # Errors
    ///
    /// Names the first entity that nothing here reads.
    pub fn read(self) -> Result<Vec<ExportedEntity>, String> {
        let written_at = self.written_at;
        self.entities
            .into_iter()
            .map(|entity| {
                let written = written_at
                    .get(&entity.entity_type)
                    .map(|at| (&*at.package, at.major));
                let Value::Object(row) = entity.data else {
                    return Err(format!("a {} is not an object", entity.entity_type));
                };
                let (now, row) = crate::stored::read_row(written, &entity.entity_type, row)?;
                Ok(ExportedEntity {
                    entity_type: now.into(),
                    data: Value::Object(row),
                })
            })
            .collect()
    }

    fn origins(entities: &[ExportedEntity]) -> BTreeMap<Arc<str>, WrittenAt> {
        let types: HashSet<_> = entities.iter().map(|entity| &entity.entity_type).collect();
        types
            .into_iter()
            .filter_map(|name| {
                let origin = crate::item::item_origin(name)?;
                let at = WrittenAt {
                    package: origin.package.into(),
                    major: origin.major,
                };
                Some((Arc::clone(name), at))
            })
            .collect()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Report definition
// ─────────────────────────────────────────────────────────────────────────────

/// Export the full entity tree rooted at a given entity.
///
/// Performs a BFS walk over the relationship graph, collecting every
/// reachable descendant. Respects `exclude_from_tree` on `BelongsTo`
/// relations and follows `EnsureFor` on a single-axis basis to prevent
/// Cartesian explosion. The v1 wire format returns zero rows on failure,
/// including refusal of any reachable row. A valid export includes its root.
/// Use [`ExportEntityTree::try_export`] for diagnostics and required types.
#[myko_report(EntityTreeExport)]
pub struct ExportEntityTree {
    /// Entity type of the root (e.g., "Project").
    pub root_type: Arc<str>,
    /// ID of the root entity.
    pub root_id: Arc<str>,
    /// ISO 8601 timestamp — when set, replays events up to this time
    /// into a temporary store and exports from that instead of the live store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub as_of: Option<Arc<str>>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Adjacency map
// ─────────────────────────────────────────────────────────────────────────────

/// Describes how to find children of a given parent entity type.
pub struct ChildRelation {
    /// The child entity type.
    pub child_type: &'static str,
    /// How to discover child IDs from the parent.
    pub kind: ChildKind,
}
pub enum ChildKind {
    /// `BelongsTo`: scan the child store for entities whose FK matches the parent ID.
    BelongsTo {
        extract_fk: crate::relationship::FkExtractor,
    },
    /// `OwnsMany`: extract child IDs directly from the parent entity.
    OwnsMany {
        extract_ids: crate::relationship::ArrayExtractor,
    },
    /// `EnsureFor`: scan the local (ensured) store for entities whose FK matches the parent ID.
    EnsureFor {
        extract_fk: crate::relationship::FkExtractor,
    },
}

/// Build a map from parent entity type -> list of child relations.
///
/// This processes all registered relationships once and inverts them into
/// a lookup table suitable for BFS traversal.
#[must_use]
pub fn build_adjacency_map() -> HashMap<&'static str, Vec<ChildRelation>> {
    let mut map: HashMap<&'static str, Vec<ChildRelation>> = HashMap::new();

    for reg in iter_relations() {
        match &reg.relation {
            Relation::BelongsTo {
                local_type,
                foreign_type,
                extract_fk,
                exclude_from_tree,
                ..
            } => {
                if *exclude_from_tree {
                    continue;
                }
                // Parent is foreign_type, child is local_type.
                map.entry(foreign_type).or_default().push(ChildRelation {
                    child_type: local_type,
                    kind: ChildKind::BelongsTo {
                        extract_fk: *extract_fk,
                    },
                });
            }
            Relation::OwnsMany {
                local_type,
                foreign_type,
                extract_ids,
                exclude_from_tree,
                ..
            } => {
                if *exclude_from_tree {
                    continue;
                }
                // Parent is local_type, child is foreign_type.
                map.entry(local_type).or_default().push(ChildRelation {
                    child_type: foreign_type,
                    kind: ChildKind::OwnsMany {
                        extract_ids: *extract_ids,
                    },
                });
            }
            Relation::EnsureFor {
                local_type,
                dependencies,
                exclude_from_tree,
                ..
            } => {
                if *exclude_from_tree {
                    continue;
                }
                // For each dependency, the dependency's foreign_type is a parent
                // that can reach local_type children (single-axis to avoid Cartesian).
                for dep in *dependencies {
                    map.entry(dep.foreign_type)
                        .or_default()
                        .push(ChildRelation {
                            child_type: local_type,
                            kind: ChildKind::EnsureFor {
                                extract_fk: dep.extract_fk,
                            },
                        });
                }
            }
        }
    }

    map
}

// ─────────────────────────────────────────────────────────────────────────────
// BFS walk
// ─────────────────────────────────────────────────────────────────────────────

/// Walk the entity tree via BFS starting from `(root_type, root_id)`.
///
/// Best-effort, unfiltered traversal for trusted callers. Missing rows are
/// skipped. Use [`export_tree_checked`] for an importable snapshot.
#[must_use]
pub fn walk_tree<S>(
    root_type: &str,
    root_id: &str,
    registry: &StoreRegistry,
    adjacency: &HashMap<&'static str, Vec<ChildRelation>, S>,
) -> Vec<ExportedEntity>
where
    S: std::hash::BuildHasher,
{
    let mut stored = |entity_type: &str, id: &Arc<str>| registry.get(entity_type)?.get_value(id);
    traverse(
        root_type,
        root_id,
        registry,
        adjacency,
        Rows::Any(&mut stored),
    )
    .unwrap_or_default()
}

/// Export the locally registered ownership tree, including the root.
///
/// `required_types` lets the application declare the expected domain types
/// independently of this binary's inventory. A type must have a registered
/// ownership path from the root even when it has no rows. An empty list
/// checks the local graph only. This cannot discover unknown remote schemas
/// or infer references from arbitrary string fields. For point-in-time
/// consistency, pass an immutable replay registry. A live walk can overlap
/// concurrent writes.
///
/// # Errors
/// Rejects a missing domain, partition-only data at the root, unavailable
/// rows and rows that cannot round-trip through their registered codec.
/// Keep diagnostics server-side. Never return partial rows on failure.
pub fn export_tree_checked(
    root_type: &str,
    root_id: &str,
    registry: &StoreRegistry,
    read: &ReadAccess,
    required_types: &[&str],
) -> anyhow::Result<Vec<ExportedEntity>> {
    let mut read = read.clone();
    // The row that is exported is the one that was judged, as the stores have
    // it between steps.
    export_rows_checked(root_type, root_id, registry, required_types, |name, id| {
        readable_id(name, id, &mut read, registry)
    })
}

/// [`export_tree_checked`] with the rows that `readable` gives of `registry`.
fn export_rows_checked(
    root_type: &str,
    root_id: &str,
    registry: &StoreRegistry,
    required_types: &[&str],
    mut readable: impl FnMut(&str, &Arc<str>) -> Option<Arc<dyn AnyItem>>,
) -> anyhow::Result<Vec<ExportedEntity>> {
    validate_item_registrations()?;
    let adjacency = build_adjacency_map();
    let mut reachable = HashSet::new();
    let mut pending = vec![root_type];
    while let Some(name) = pending.pop() {
        if reachable.insert(name) {
            ensure!(
                lookup_item_registration(name).is_some(),
                "unregistered tree type {name}"
            );
            ensure!(
                !registry.requires_partition(name),
                "tree type {name} requires a partition"
            );
            if let Some(children) = adjacency.get(name) {
                pending.extend(children.iter().map(|child| child.child_type));
            }
        }
    }
    for name in required_types {
        ensure!(
            reachable.contains(name),
            "no export path from {root_type} to {name}"
        );
    }
    traverse(
        root_type,
        root_id,
        registry,
        &adjacency,
        Rows::Checked(&mut readable),
    )
}

type RowById<'a> = &'a mut dyn FnMut(&str, &Arc<str>) -> Option<Arc<dyn AnyItem>>;

/// How a walk gets its rows.
enum Rows<'a> {
    /// A row that is missing or lossy is left out.
    Any(RowById<'a>),
    /// Such a row fails the walk.
    Checked(RowById<'a>),
}

fn checked_data(entity: &dyn AnyItem, name: &str, id: &str) -> anyhow::Result<Value> {
    ensure!(
        entity.entity_type() == name && entity.id().as_ref() == id,
        "tree row identity mismatch for {name}"
    );
    let registration = lookup_item_registration(name).context("missing tree codec")?;
    let value = serde_json::to_value(entity).with_context(|| format!("cannot serialize {name}"))?;
    ensure!(
        value.get("id").and_then(Value::as_str) == Some(id),
        "missing or invalid exported {name} ID"
    );
    let restored =
        (registration.parse)(value.clone()).with_context(|| format!("cannot restore {name}"))?;
    ensure!(
        entity.equals(restored.as_ref()),
        "lossy tree export for {name}"
    );
    Ok(value)
}

fn traverse<S: std::hash::BuildHasher>(
    root_type: &str,
    root_id: &str,
    registry: &StoreRegistry,
    adjacency: &HashMap<&'static str, Vec<ChildRelation>, S>,
    rows: Rows<'_>,
) -> anyhow::Result<Vec<ExportedEntity>> {
    let mut result = Vec::new();
    let mut visited: HashSet<(Arc<str>, Arc<str>)> = HashSet::new();
    let mut queue: VecDeque<(Arc<str>, Arc<str>)> = VecDeque::new();
    // NOTE(ts): Index each FK on first use rather than rescanning the whole
    // child store for every parent, which makes large exports quadratic.
    let mut child_indices = HashMap::<_, HashMap<Arc<str>, Vec<Arc<str>>>>::new();

    let root_type: Arc<str> = root_type.into();
    let root_id: Arc<str> = root_id.into();

    queue.push_back((root_type.clone(), root_id.clone()));
    visited.insert((root_type, root_id));

    let (row, checked) = match rows {
        Rows::Any(row) => (row, false),
        Rows::Checked(row) => (row, true),
    };
    while let Some((entity_type, entity_id)) = queue.pop_front() {
        let Some(entity) = row(&entity_type, &entity_id) else {
            ensure!(!checked, "tree row unavailable");
            continue;
        };
        let data = if checked {
            checked_data(entity.as_ref(), &entity_type, &entity_id)?
        } else {
            entity.to_value()
        };
        result.push(ExportedEntity {
            entity_type: entity_type.clone(),
            data,
        });

        // Find children via adjacency map
        let Some(children) = adjacency.get(entity_type.as_ref()) else {
            continue;
        };

        for (relation_index, child_rel) in children.iter().enumerate() {
            match &child_rel.kind {
                ChildKind::BelongsTo { extract_fk } | ChildKind::EnsureFor { extract_fk } => {
                    let by_parent = child_indices
                        .entry((entity_type.clone(), relation_index))
                        .or_insert_with(|| {
                            let mut index = HashMap::<_, Vec<_>>::new();
                            if let Some(store) = registry.get(child_rel.child_type) {
                                for (id, item) in store.snapshot() {
                                    if let Some(parent) = extract_fk(item.as_any()) {
                                        index.entry(parent).or_default().push(id);
                                    }
                                }
                            }
                            index
                        });
                    if let Some(ids) = by_parent.get(&entity_id) {
                        for child_id in ids {
                            let key = (Arc::<str>::from(child_rel.child_type), child_id.clone());
                            if visited.insert(key.clone()) {
                                queue.push_back(key);
                            }
                        }
                    }
                }
                ChildKind::OwnsMany { extract_ids } => {
                    // Extract child IDs directly from the parent entity
                    let ids = extract_ids(entity.as_any());
                    ensure!(
                        !checked || ids.is_some(),
                        "invalid ownership extractor for {entity_type}"
                    );
                    if let Some(ids) = ids {
                        for child_id in ids {
                            let key = (Arc::<str>::from(child_rel.child_type), child_id);
                            if visited.insert(key.clone()) {
                                queue.push_back(key);
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(result)
}

// ─────────────────────────────────────────────────────────────────────────────
// ReportHandler impl
// ─────────────────────────────────────────────────────────────────────────────

// Handlers compile on every target so downstream entity crates do not need to
// duplicate target gates. Report computation still runs server-side in practice.
impl crate::report::ReportHandler for ExportEntityTree {
    type Output = EntityTreeExport;

    fn request_cache_scope() -> RequestCacheScope {
        RequestCacheScope::PerClient
    }

    fn compute(
        &self,
        ctx: crate::report::ReportContext,
    ) -> impl Materialize<Arc<Self::Output>, Definite> {
        // The v1 report has no error field. An empty tree is the only failure
        // sentinel: a successful export always contains at least its root.
        let entities = self.try_export(&ctx, &[]).unwrap_or_else(|error| {
            tracing::warn!(%error, "entity tree export refused");
            Vec::new()
        });
        Cell::new(Arc::new(EntityTreeExport {
            version: 1,
            root_type: self.root_type.clone(),
            root_id: self.root_id.clone(),
            exported_at: Utc::now().to_rfc3339(),
            written_at: EntityTreeExport::origins(&entities),
            entities,
        }))
        .lock()
    }
}

impl ExportEntityTree {
    /// Run an export with caller permissions and explicit domain requirements.
    ///
    /// # Errors
    /// Returns replay errors and [`export_tree_checked`] failures.
    pub fn try_export(
        &self,
        ctx: &crate::report::ReportContext,
        required_types: &[&str],
    ) -> anyhow::Result<Vec<ExportedEntity>> {
        let mut read = ctx.req.read_access();
        let Some(until) = &self.as_of else {
            let registry = ctx.__registry();
            return export_tree_checked(
                &self.root_type,
                &self.root_id,
                registry,
                &read,
                required_types,
            );
        };
        let past = ctx.replay_store(until).map_err(anyhow::Error::msg)?;
        // Rights are of now. Where a row sat at that time gives none.
        let readable = |name: &str, id: &Arc<str>| {
            let row = past.get(name)?.get_value(id)?;
            let key = crate::server::HistoryEntityKey::new(name, id.clone());
            let in_reach = !read.judges(name)
                || ctx
                    .__history_reader(key)
                    .and_then(|(reader, _)| reader.in_reach(&mut read))
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "could not judge a row of the past");
                        false
                    });
            in_reach.then_some(row)
        };
        export_rows_checked(
            &self.root_type,
            &self.root_id,
            &past,
            required_types,
            readable,
        )
    }
}
