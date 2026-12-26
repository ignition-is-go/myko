//! Prevent reversal cascades from deleting entities introduced by later work.
use super::{
    UndoReadContext,
    ensured::{Item, Reversed},
    failure,
};
use crate::{
    command::CommandError,
    item::AnyItem,
    prelude::*,
    relationship::{FkExtractor, Relation, iter_relations},
    server::{MykoServerContext, Replacement},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// How the rows of `kind` name the row of `parent` that they go with.
pub(super) struct Link {
    pub kind: &'static str,
    pub parent: &'static str,
    pub extract: FkExtractor,
}

/// The links of one relation, all from the same type.
pub(super) fn links(relation: &Relation) -> Vec<Link> {
    match relation {
        Relation::BelongsTo {
            local_type,
            foreign_type,
            extract_fk,
            ..
        } => vec![Link {
            kind: local_type,
            parent: foreign_type,
            extract: *extract_fk,
        }],
        Relation::EnsureFor {
            local_type,
            dependencies,
            ..
        } => dependencies
            .iter()
            .map(|dependency| Link {
                kind: local_type,
                parent: dependency.foreign_type,
                extract: dependency.extract_fk,
            })
            .collect(),
        Relation::OwnsMany { .. } => Vec::new(),
    }
}

/// The rows that a reversal deletes, by type and id.
struct Deleted<'a>(HashMap<&'a str, HashMap<Arc<str>, &'a Item>>);

impl<'a> Deleted<'a> {
    fn new(deletes: &'a [Item]) -> Self {
        let mut all: HashMap<&str, HashMap<Arc<str>, &Item>> = HashMap::new();
        for item in deletes {
            all.entry(item.entity_type())
                .or_default()
                .insert(item.id(), item);
        }
        Self(all)
    }

    fn get(&self, kind: &str, id: &Arc<str>) -> Option<&'a Item> {
        self.0.get(kind)?.get(id).copied()
    }

    fn has_type(&self, kind: &str) -> bool {
        self.0.contains_key(kind)
    }
}

/// Reads the rows of each type once, however many rows are deleted.
pub(super) fn validate(
    ctx: &impl UndoReadContext,
    server: &MykoServerContext,
    Replacement { upserts, deletes }: &Replacement,
    reversed: Reversed<'_>,
) -> Result<(), CommandError> {
    let planned: HashSet<_> = upserts
        .iter()
        .chain(deletes)
        .map(|item| (item.entity_type(), item.id()))
        .collect();
    let deleted = Deleted::new(deletes);
    // The rows that `ensure_for` made for a deleted one go with it.
    let require = |row: &Item, parent: &Item| {
        if reversed.goes_with(server, row, std::slice::from_ref(parent)) {
            Ok(())
        } else {
            require_planned(ctx, server, &planned, row.entity_type(), &row.id())
        }
    };
    for registration in crate::relationship::iter_references() {
        if deletes.is_empty() {
            break;
        }
        for row in server.admitted_rows(registration.local_type) {
            for target in (registration.extract_refs)(row.as_any()) {
                if let Some(parent) = deleted.get(&target.entity_type, &target.id) {
                    require(&row, parent)?;
                }
            }
        }
    }
    for registration in iter_relations() {
        let mut links = links(&registration.relation);
        links.retain(|link| deleted.has_type(link.parent));
        if let Some(link) = links.first() {
            for row in server.admitted_rows(link.kind) {
                for link in &links {
                    if let Some(id) = (link.extract)(row.as_any())
                        && let Some(parent) = deleted.get(link.parent, &id)
                    {
                        require(&row, parent)?;
                    }
                }
            }
        }
    }
    for registration in iter_relations() {
        let Relation::OwnsMany {
            local_type,
            foreign_type,
            extract_ids,
            ..
        } = &registration.relation
        else {
            continue;
        };
        for parent in deletes {
            if parent.entity_type() == *local_type {
                for id in extract_ids(parent.as_any()).unwrap_or_default() {
                    if server.has_row(foreign_type, &id) {
                        require_planned(ctx, server, &planned, foreign_type, &id)?;
                    }
                }
            }
        }
        // Removing an owned child also rewrites its owning parent's ID array.
        if deleted.has_type(foreign_type) {
            for owner in server.admitted_rows(local_type) {
                let ids = extract_ids(owner.as_any()).unwrap_or_default();
                if ids.iter().any(|id| deleted.get(foreign_type, id).is_some()) {
                    require_planned(ctx, server, &planned, local_type, &owner.id())?;
                }
            }
        }
    }
    for parent in deletes {
        for row in reversed.keyed.in_the_way(server, parent) {
            require_planned(ctx, server, &planned, row.entity_type(), &row.id())?;
        }
        for graph in server
            .graphs()
            .into_iter()
            .filter(|graph| graph.coordinates(parent.as_ref(), MEventType::DEL))
        {
            let edges = graph
                .endpoint_delete_plan(&crate::graph::EntityRef::new(
                    parent.entity_type(),
                    parent.id(),
                ))
                .map_err(|error| failure(ctx, error))?
                .cascade_edges;
            for edge in edges {
                require_planned(ctx, server, &planned, edge.entity_type(), &edge.id())?;
            }
        }
    }
    validate_final_state(ctx, server, upserts, deletes)
}

/// A row that nothing stores holds no edit, so it is in nobody's way.
fn require_planned(
    ctx: &impl UndoReadContext,
    server: &MykoServerContext,
    planned: &HashSet<(&str, Arc<str>)>,
    kind: &str,
    id: &Arc<str>,
) -> Result<(), CommandError> {
    if planned.contains(&(kind, id.clone())) || !server.persists_durably(kind) {
        Ok(())
    } else {
        Err(failure(
            ctx,
            format!("undo would change a newer dependent {kind}:{id}"),
        ))
    }
}

fn validate_final_state(
    ctx: &impl UndoReadContext,
    server: &MykoServerContext,
    upserts: &[Arc<dyn AnyItem>],
    deletes: &[Arc<dyn AnyItem>],
) -> Result<(), CommandError> {
    let desired: HashMap<_, _> = upserts
        .iter()
        .map(|item| ((item.entity_type(), item.id()), item))
        .collect();
    let removed: HashSet<_> = deletes
        .iter()
        .map(|item| (item.entity_type(), item.id()))
        .collect();
    let exists = |kind: &str, id: &Arc<str>| {
        desired.contains_key(&(kind, id.clone()))
            || (!removed.contains(&(kind, id.clone())) && server.has_row(kind, id))
    };
    for item in upserts {
        for registration in crate::relationship::iter_references()
            .filter(|registration| registration.local_type == item.entity_type())
        {
            for target in (registration.extract_refs)(item.as_any()) {
                if !exists(&target.entity_type, &target.id) {
                    return Err(failure(
                        ctx,
                        format!(
                            "undo has a missing reference {}:{}",
                            target.entity_type, target.id
                        ),
                    ));
                }
            }
        }
        for registration in iter_relations() {
            let dependencies: Vec<_> = match &registration.relation {
                Relation::BelongsTo {
                    local_type,
                    foreign_type,
                    extract_fk,
                    ..
                } if *local_type == item.entity_type() => extract_fk(item.as_any())
                    .map(|id| (*foreign_type, id))
                    .into_iter()
                    .collect(),
                Relation::EnsureFor {
                    local_type,
                    dependencies,
                    ..
                } if *local_type == item.entity_type() => dependencies
                    .iter()
                    .filter_map(|dependency| {
                        (dependency.extract_fk)(item.as_any())
                            .map(|id| (dependency.foreign_type, id))
                    })
                    .collect(),
                Relation::OwnsMany {
                    local_type,
                    foreign_type,
                    extract_ids,
                    ..
                } if *local_type == item.entity_type() => extract_ids(item.as_any())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|id| (*foreign_type, id))
                    .collect(),
                _ => Vec::new(),
            };
            for (kind, id) in dependencies {
                if !exists(kind, &id) {
                    return Err(failure(
                        ctx,
                        format!("undo has a missing dependency {kind}:{id}"),
                    ));
                }
            }
        }
    }
    Ok(())
}
