//! Rows whose parent is gone, and what goes with a row.
//!
//! A start removes a row that belongs to nobody. A partition that opens does
//! the same for the rows that it brings, before anybody can see them. Both ask
//! [`RelationshipManager::orphans`], so what an opening shows is what the next
//! start shows.
//!
//! Rows that no store holds, since their partition is not open, have no
//! cascade. [`RelationshipManager::gone_with`] finds what a cascade would take.
//!
//! Whoever asks for a removal here saw the row before it was held. By the time
//! of the removal a command can have given it another parent, and another
//! place. So [`Reasons`] judges the row again as it is then, in one hold with
//! its removal. This is the one place that says whether a reason still holds.

use std::collections::{HashMap, HashSet};

use super::{
    Arc, FkExtractor, MykoServerContext, OwnsManyLookup, PersistError, RelationshipManager, debug,
    info,
};
use crate::{
    core::item::AnyItem,
    graph::{EdgeRegistration, EndpointDeletePolicy},
    server::Origin,
    wire::MEventType,
};

type Item = Arc<dyn AnyItem>;
pub type RowName = (Arc<str>, Arc<str>);

/// A row, and the origin of its removal, which says why it is to go.
pub type Going = (Item, Origin);

pub fn row_name(item: &Item) -> RowName {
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

/// What the rows of one type name, so that a row goes when one of these goes.
struct Names {
    fields: Vec<(&'static str, FkExtractor)>,
    edge: Option<&'static EdgeRegistration>,
}

impl Names {
    /// Whether `is_so` holds for one of the rows that `row` names. It makes no
    /// names, since a removal asks for each of its rows.
    fn any(&self, row: &Item, mut is_so: impl FnMut(&str, &Arc<str>) -> bool) -> bool {
        self.fields
            .iter()
            .any(|(parent, extract)| extract(row.as_any()).is_some_and(|id| is_so(parent, &id)))
            || self.edge.is_some_and(|edge| {
                let ends = cascading_ends(edge, row);
                ends.iter().any(|(end, id)| is_so(end, id))
            })
    }

    fn of(&self, row: &Item) -> impl Iterator<Item = RowName> {
        let fields = self.fields.iter().filter_map(|(parent, extract)| {
            let id = extract(row.as_any())?;
            Some((Arc::from(*parent), id))
        });
        let ends = self.edge.map(|edge| cascading_ends(edge, row));
        fields.chain(ends.into_iter().flatten())
    }
}

/// The owners that have each row on their list.
type OwnersOf = HashMap<Arc<str>, Vec<RowName>>;

/// Judges whether the removals that a rule asked for still have their reason.
///
/// The reason is in what the row says and in what is there, and not in what
/// whoever asked had seen. A row goes while it names something that is nowhere.
/// One whose owner went goes too while no owner lists it.
pub struct Reasons<'a> {
    relations: &'a RelationshipManager,
    ctx: &'a MykoServerContext,
    /// By type. They are few.
    names: Vec<(&'static str, Names)>,
    /// The owners of each child, by the type of the child and the position of
    /// the relation among those of this type.
    owners: HashMap<(&'static str, usize), OwnersOf>,
    /// Rows that are there and go in the same hold.
    going: HashSet<RowName>,
    /// The last row that was looked for and is nowhere. The rows of a cascade
    /// mostly name the same one.
    nowhere: Option<RowName>,
}

impl Reasons<'_> {
    /// Count `row` as gone.
    pub(crate) fn without(mut self, row: Option<&Item>) -> Self {
        self.going.extend(row.map(row_name));
        self
    }

    /// Whether `row`, as it is now, goes for a removal of this `origin`.
    pub(crate) fn is_going(&mut self, row: &Item, origin: Origin) -> bool {
        let entity_type = row.entity_type();
        let known = self.names.iter().position(|(of, _)| *of == entity_type);
        let at = known.unwrap_or_else(|| {
            let names = self.relations.names_of(entity_type);
            self.names.push((entity_type, names));
            self.names.len().saturating_sub(1)
        });
        let Some((_, names)) = self.names.get(at) else {
            return false;
        };
        let (ctx, going, nowhere) = (self.ctx, &self.going, &mut self.nowhere);
        let is_gone = |entity_type: &str, id: &Arc<str>| {
            let is_known = nowhere
                .as_ref()
                .is_some_and(|(of, gone)| &**of == entity_type && gone == id);
            if is_known
                || !going.is_empty() && going.contains(&(Arc::from(entity_type), id.clone()))
            {
                return true;
            }
            let is_nowhere = !ctx.is_anywhere(entity_type, id);
            if is_nowhere {
                *nowhere = Some((Arc::from(entity_type), id.clone()));
            }
            is_nowhere
        };
        names.any(row, is_gone) || matches!(origin, Origin::OwnerGone) && self.is_on_no_list(row)
    }

    /// Those of `rows` that go. They are held together, so a row goes with
    /// another one of them.
    pub(crate) fn going_together(&mut self, rows: &[Going]) -> HashSet<RowName> {
        let mut found = HashSet::new();
        loop {
            let before = found.len();
            for (row, origin) in rows {
                let name = row_name(row);
                if !found.contains(&name) && self.is_going(row, *origin) {
                    self.going.insert(name.clone());
                    found.insert(name);
                }
            }
            if found.len() == before {
                return found;
            }
        }
    }

    fn is_on_no_list(&mut self, row: &Item) -> bool {
        let owners = self.relations.owns_many_by_foreign.get(row.entity_type());
        owners
            .into_iter()
            .flatten()
            .enumerate()
            .any(|(at, owner)| !self.is_listed(at, owner, row))
    }

    /// Whether an owner that is there and stays has `child` on its list.
    fn is_listed(&mut self, at: usize, owner: &OwnsManyLookup, child: &Item) -> bool {
        let owners = self
            .owners
            .entry((child.entity_type(), at))
            .or_insert_with(|| {
                let mut owners = OwnersOf::new();
                for row in self.ctx.rows_anywhere(owner.local_type) {
                    for id in (owner.extract_ids)(row.as_any()).unwrap_or_default() {
                        owners.entry(id).or_default().push(row_name(&row));
                    }
                }
                owners
            });
        owners
            .get(&child.id())
            .is_some_and(|owners| owners.iter().any(|name| !self.going.contains(name)))
    }
}

impl RelationshipManager {
    /// Whether this change is a removal that a rule asks for, and so is judged
    /// by [`Reasons`]. What a person removes by name is not.
    pub(crate) fn judges(change: MEventType, origin: Origin) -> bool {
        change == MEventType::DEL && matches!(origin, Origin::Cascade | Origin::OwnerGone)
    }

    pub(crate) fn reasons<'a>(&'a self, ctx: &'a MykoServerContext) -> Reasons<'a> {
        Reasons {
            relations: self,
            ctx,
            names: Vec::new(),
            owners: HashMap::new(),
            going: HashSet::new(),
            nowhere: None,
        }
    }

    /// What a row of `entity_type` names by `belongs_to`, by `ensure_for` and as
    /// an end whose removal removes the edge.
    fn names_of(&self, entity_type: &str) -> Names {
        let belongs = self
            .belongs_to_by_local
            .get(entity_type)
            .into_iter()
            .flatten()
            .map(|lookup| (lookup.foreign_type, lookup.extract_fk));
        let depends = self
            .ensure_for_by_dependency
            .values()
            .flatten()
            .filter(|lookup| lookup.local_type == entity_type)
            .flat_map(|lookup| &lookup.dependencies)
            .map(|dependency| (dependency.foreign_type, dependency.extract_fk));
        Names {
            fields: belongs.chain(depends).collect(),
            edge: inventory::iter::<EdgeRegistration>
                .into_iter()
                .find(|registration| registration.edge_type == entity_type),
        }
    }

    /// Those of `rows` that a start removes: a row that names a parent which is
    /// nowhere, and a row of an owned type that no owner lists. A parent that
    /// exists and is not loaded counts as there.
    pub(crate) fn orphans(&self, ctx: &MykoServerContext, rows: &[Item]) -> Vec<Going> {
        let mut reasons = self.reasons(ctx);
        let mut parents: HashMap<(&'static str, Arc<str>), bool> = HashMap::new();
        let mut owned: HashMap<&'static str, Vec<&Item>> = HashMap::new();
        let mut orphans: Vec<Going> = Vec::new();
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
                orphans.push((Arc::clone(row), Origin::Cascade));
            }
        }
        for (entity_type, children) in owned {
            for (at, lookup) in self
                .owns_many_by_foreign
                .get(entity_type)
                .into_iter()
                .flatten()
                .enumerate()
            {
                if ctx.registry.unloaded().has_any(lookup.local_type) {
                    info!(
                        "RelationshipManager: {} ->> {entity_type}: some parents are not loaded, so no child is taken for an orphan",
                        lookup.local_type
                    );
                    continue;
                }
                for child in &children {
                    if reasons.is_listed(at, lookup, child) {
                        continue;
                    }
                    debug!(
                        "RelationshipManager: ORPHAN {entity_type} {} is in the list of no {}",
                        child.id(),
                        lookup.local_type
                    );
                    orphans.push((Arc::clone(child), Origin::OwnerGone));
                }
            }
        }
        orphans
    }

    /// Those of `rows` that go with `removed`, as a cascade takes them, and
    /// those that go with these. Whoever goes with a row comes after it. A
    /// row of `removed` is among them when it is one of `rows`.
    pub(crate) fn gone_with(&self, rows: &[Item], removed: Vec<Going>) -> Vec<Going> {
        let mut by_name: HashMap<RowName, &Item> = HashMap::new();
        let mut children: HashMap<RowName, Vec<&Item>> = HashMap::new();
        let mut names: HashMap<&'static str, Names> = HashMap::new();
        for row in rows {
            let entity_type = row.entity_type();
            by_name.insert(row_name(row), row);
            let names = names
                .entry(entity_type)
                .or_insert_with(|| self.names_of(entity_type));
            for parent in names.of(row) {
                children.entry(parent).or_default().push(row);
            }
        }
        let mut found: HashSet<RowName> = HashSet::new();
        let mut gone: Vec<Going> = Vec::new();
        let mut ownerless: HashSet<RowName> = HashSet::new();
        let mut next: Vec<Going> = removed;
        while let Some((row, origin)) = next.pop() {
            let name = row_name(&row);
            // It can go for more than one reason.
            if matches!(origin, Origin::OwnerGone) {
                ownerless.insert(name.clone());
            }
            if !found.insert(name.clone()) {
                continue;
            }
            let named_by = children.get(&name).into_iter().flatten();
            next.extend(named_by.map(|child| (Arc::clone(child), Origin::Cascade)));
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
                        .map(|child| (Arc::clone(child), Origin::OwnerGone))
                }));
            }
            if by_name.contains_key(&name) {
                gone.push((row, origin));
            }
        }
        for (row, origin) in &mut gone {
            if ownerless.contains(&row_name(row)) {
                *origin = Origin::OwnerGone;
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
        orphans.iter().try_for_each(|(row, origin)| {
            Self::publish_del_cascade(ctx, row.entity_type(), &row.id(), *origin)
        })
    }

    /// The rows in the stores of `ctx` that can be orphans.
    pub(crate) fn dependents_here(&self, ctx: &MykoServerContext) -> Vec<Item> {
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
