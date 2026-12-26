//! Prevent reversal cascades from deleting entities introduced by later work.
use super::{UndoReadContext, ensured::Reversed, failure};
use crate::{
    command::CommandError,
    item::AnyItem,
    prelude::*,
    relationship::{Relation, iter_relations},
    server::{MykoServerContext, Replacement},
};
use std::collections::HashMap;
use std::{collections::HashSet, sync::Arc};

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
    for parent in deletes {
        for registration in crate::relationship::iter_references() {
            for item in dependents(server, registration.local_type, parent, reversed) {
                if (registration.extract_refs)(item.as_any())
                    .iter()
                    .any(|target| {
                        target.entity_type.as_ref() == parent.entity_type()
                            && target.id == parent.id()
                    })
                {
                    require_planned(ctx, server, &planned, registration.local_type, &item.id())?;
                }
            }
        }
        for registration in iter_relations() {
            for (kind, id) in related_children(server, parent, &registration.relation, reversed) {
                require_planned(ctx, server, &planned, kind, &id)?;
            }
            // Removing an owned child also rewrites its owning parent's ID array.
            if let Relation::OwnsMany {
                local_type,
                foreign_type,
                extract_ids,
                ..
            } = &registration.relation
                && *foreign_type == parent.entity_type()
            {
                for owner in server.admitted_rows(local_type) {
                    if extract_ids(owner.as_any()).is_some_and(|ids| ids.contains(&parent.id())) {
                        require_planned(ctx, server, &planned, local_type, &owner.id())?;
                    }
                }
            }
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

/// The rows of `kind` that the deletion of `parent` can take something from.
/// The ones that `ensure_for` made for it go with it.
fn dependents(
    server: &MykoServerContext,
    kind: &str,
    parent: &Arc<dyn AnyItem>,
    reversed: Reversed<'_>,
) -> Vec<Arc<dyn AnyItem>> {
    let mut rows = server.admitted_rows(kind);
    if server.is_partitioned(kind) {
        rows.retain(|row| !reversed.goes_with(server, row, std::slice::from_ref(parent)));
    }
    rows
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

fn related_children(
    server: &MykoServerContext,
    parent: &Arc<dyn AnyItem>,
    relation: &Relation,
    reversed: Reversed<'_>,
) -> Vec<(&'static str, Arc<str>)> {
    match relation {
        Relation::BelongsTo {
            local_type,
            foreign_type,
            extract_fk,
            ..
        } if *foreign_type == parent.entity_type() => {
            by_foreign_key(server, local_type, *extract_fk, parent, reversed)
        }
        Relation::EnsureFor {
            local_type,
            dependencies,
            ..
        } => dependencies
            .iter()
            .filter(|dependency| dependency.foreign_type == parent.entity_type())
            .flat_map(|dependency| {
                by_foreign_key(server, local_type, dependency.extract_fk, parent, reversed)
            })
            .collect(),
        Relation::OwnsMany {
            local_type,
            foreign_type,
            extract_ids,
            ..
        } if *local_type == parent.entity_type() => extract_ids(parent.as_any())
            .unwrap_or_default()
            .into_iter()
            .filter(|id| server.has_row(foreign_type, id))
            .map(|id| (*foreign_type, id))
            .collect(),
        _ => Vec::new(),
    }
}

fn by_foreign_key(
    server: &MykoServerContext,
    kind: &'static str,
    extract: crate::relationship::FkExtractor,
    parent: &Arc<dyn AnyItem>,
    reversed: Reversed<'_>,
) -> Vec<(&'static str, Arc<str>)> {
    dependents(server, kind, parent, reversed)
        .into_iter()
        .filter(|item| extract(item.as_any()) == Some(parent.id()))
        .map(|item| (kind, item.id()))
        .collect()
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
