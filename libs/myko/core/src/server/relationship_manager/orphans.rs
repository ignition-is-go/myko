//! Rows whose parent is gone, and what goes with a row.
//!
//! A start removes a row that belongs to nobody. A partition that opens does
//! the same for the rows that it brings, before anybody can see them. Both ask
//! [`RelationshipManager::orphans`], so what an opening shows is what the next
//! start shows.
//!
//! Rows that no store holds, since their partition is not open, have no
//! cascade. [`RelationshipManager::gone_with`] finds what a cascade would take.

use std::collections::{HashMap, HashSet};

use super::{Arc, MykoServerContext, PersistError, RelationshipManager, debug, info};
use crate::{
    core::item::AnyItem,
    graph::{EdgeRegistration, EndpointDeletePolicy},
};

type Item = Arc<dyn AnyItem>;
type RowName = (Arc<str>, Arc<str>);

fn name_of(item: &Item) -> RowName {
    (Arc::from(item.entity_type()), item.id())
}

/// The ends of `edge` whose removal removes it.
fn cascading_ends(registration: &EdgeRegistration, edge: &Item) -> Vec<RowName> {
    let Ok(ends) = (registration.extract)(edge.as_ref()) else {
        return Vec::new();
    };
    [
        (ends.a.entity, registration.a_delete),
        (ends.b.entity, registration.b_delete),
    ]
    .into_iter()
    .filter(|(_, policy)| *policy == EndpointDeletePolicy::CascadeEdge)
    .map(|(end, _)| (end.entity_type, end.id))
    .collect()
}

impl RelationshipManager {
    /// Those of `rows` that a start removes: a row that names a parent which is
    /// nowhere, and a row of an owned type that no owner lists. A parent that
    /// exists and is not loaded counts as there.
    pub(crate) fn orphans(&self, ctx: &MykoServerContext, rows: &[Item]) -> Vec<Item> {
        let mut parents: HashMap<(&'static str, Arc<str>), bool> = HashMap::new();
        let mut owned: HashMap<&'static str, Vec<&Item>> = HashMap::new();
        let mut orphans: Vec<Item> = Vec::new();
        for row in rows {
            let entity_type = row.entity_type();
            if self.owns_many_by_foreign.contains_key(entity_type) {
                owned.entry(entity_type).or_default().push(row);
            }
            let lookups = self.belongs_to_by_local.get(entity_type);
            let missing = lookups.into_iter().flatten().find_map(|lookup| {
                let parent = (lookup.extract_fk)(row.as_any())?;
                let is_there = *parents
                    .entry((lookup.foreign_type, parent.clone()))
                    .or_insert_with(|| ctx.is_anywhere(lookup.foreign_type, &parent));
                (!is_there).then_some((lookup.foreign_type, parent))
            });
            if let Some((parent_type, parent)) = missing {
                debug!(
                    "RelationshipManager: ORPHAN {entity_type} {} belongs to {parent_type} {parent}, which is not there",
                    row.id()
                );
                orphans.push(Arc::clone(row));
            }
        }
        for (entity_type, children) in owned {
            for lookup in self
                .owns_many_by_foreign
                .get(entity_type)
                .into_iter()
                .flatten()
            {
                if ctx.registry.unloaded().has_any(lookup.local_type) {
                    info!(
                        "RelationshipManager: {} ->> {entity_type}: some parents are not loaded, so no child is taken for an orphan",
                        lookup.local_type
                    );
                    continue;
                }
                let listed: HashSet<Arc<str>> = ctx
                    .rows_anywhere(lookup.local_type)
                    .iter()
                    .filter_map(|parent| (lookup.extract_ids)(parent.as_any()))
                    .flatten()
                    .collect();
                for child in children
                    .iter()
                    .filter(|child| !listed.contains(&child.id()))
                {
                    debug!(
                        "RelationshipManager: ORPHAN {entity_type} {} is in the list of no {}",
                        child.id(),
                        lookup.local_type
                    );
                    orphans.push(Arc::clone(child));
                }
            }
        }
        orphans
    }

    /// Those of `rows` that go with `removed`, as a cascade takes them, and
    /// those that go with these. Whoever goes with a row comes after it. A
    /// row of `removed` is among them when it is one of `rows`.
    pub(crate) fn gone_with(&self, rows: &[Item], removed: &[Item]) -> Vec<Item> {
        let mut by_name: HashMap<RowName, &Item> = HashMap::new();
        let mut children: HashMap<RowName, Vec<&Item>> = HashMap::new();
        let edges: HashMap<&str, &EdgeRegistration> = inventory::iter::<EdgeRegistration>
            .into_iter()
            .map(|registration| (registration.edge_type, registration))
            .collect();
        let ensured: Vec<_> = self.ensure_for_by_dependency.values().flatten().collect();
        for row in rows {
            let entity_type = row.entity_type();
            by_name.insert(name_of(row), row);
            let belongs = self
                .belongs_to_by_local
                .get(entity_type)
                .into_iter()
                .flatten()
                .map(|lookup| (lookup.foreign_type, lookup.extract_fk));
            let depends = ensured
                .iter()
                .filter(|lookup| lookup.local_type == entity_type)
                .flat_map(|lookup| &lookup.dependencies)
                .map(|dependency| (dependency.foreign_type, dependency.extract_fk));
            let named = belongs
                .chain(depends)
                .filter_map(|(parent, extract)| Some((parent.into(), extract(row.as_any())?)));
            let ends = edges
                .get(entity_type)
                .map_or_else(Vec::new, |registration| cascading_ends(registration, row));
            for parent in named.chain(ends) {
                children.entry(parent).or_default().push(row);
            }
        }
        let mut found: HashSet<RowName> = HashSet::new();
        let mut gone: Vec<Item> = Vec::new();
        let mut next: Vec<Item> = removed.to_vec();
        while let Some(row) = next.pop() {
            let name = name_of(&row);
            if !found.insert(name.clone()) {
                continue;
            }
            next.extend(children.get(&name).into_iter().flatten().copied().cloned());
            for lookup in self
                .owns_many_by_local
                .get(row.entity_type())
                .into_iter()
                .flatten()
            {
                let owned = (lookup.extract_ids)(row.as_any()).unwrap_or_default();
                next.extend(owned.into_iter().filter_map(|id| {
                    by_name
                        .get(&(Arc::from(lookup.foreign_type), id))
                        .map(|child| Arc::clone(child))
                }));
            }
            if by_name.contains_key(&name) {
                gone.push(row);
            }
        }
        gone
    }

    /// Remove those of `rows`, which are in the stores of `ctx`, that belong to
    /// nobody, with a cascade.
    ///
    /// A backstop. A removal takes what belongs to the row with it. This is for
    /// a child that was written with a parent that never was, and for one whose
    /// parent went while no store held the child. A child is not refused when
    /// it is written, since it can come before its parent.
    pub(crate) fn remove_orphans(
        &self,
        ctx: &MykoServerContext,
        rows: &[Item],
    ) -> Result<(), PersistError> {
        let orphans = self.orphans(ctx, rows);
        if !orphans.is_empty() {
            info!("RelationshipManager: {} orphans removed", orphans.len());
        }
        orphans
            .iter()
            .try_for_each(|row| Self::publish_del_cascade(ctx, row.entity_type(), &row.id()))
    }

    /// The rows in the stores of `ctx` that can be orphans.
    pub(super) fn dependents_here(&self, ctx: &MykoServerContext) -> Vec<Item> {
        let types: HashSet<&'static str> = self
            .belongs_to_by_local
            .keys()
            .chain(self.owns_many_by_foreign.keys())
            .copied()
            .filter(|entity_type| ctx.stores_here(entity_type))
            .collect();
        types
            .into_iter()
            .flat_map(|entity_type| Self::get_all_items(ctx, entity_type))
            .collect()
    }

    /// Whether rows of a type for which `is_so` says yes can be orphans.
    pub(crate) fn can_be_orphans(&self, is_so: &dyn Fn(&str) -> bool) -> bool {
        self.belongs_to_by_local
            .keys()
            .chain(self.owns_many_by_foreign.keys())
            .any(|entity_type| is_so(entity_type))
    }
}
