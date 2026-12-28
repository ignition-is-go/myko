//! Cell-based `RelationshipManager` for handling entity relationship cascades.
//!
//! This module handles cascade operations based on relationships registered via
//! `#[belongs_to]`, `#[owns_many]`, and `#[ensure_for]` attribute macros.
//!
//! Uses `MykoServerContext` for queries and event publishing, keeping this module
//! decoupled from direct store and event processor access.
//!
//! # Rows that are not loaded
//!
//! A row can exist and be in no store, because the server did not load it. It
//! is not absent: `StoreRegistry::unloaded` knows it, and nothing here is
//! removed, changed or created for want of it.
//!
//! - A child of such a parent is no orphan.
//! - What such a parent owns through `#[owns_many]` cannot be read, so while
//!   there is one, no child of that relation is taken for an orphan. The first
//!   start that loads every parent removes the orphans.
//! - An `#[ensure_for]` entity that is there and not loaded is not created
//!   again, and none is created of a type whose writes the store refuses.
//!
//! # Relationship Types
//!
//! ## `BelongsTo` (Foreign Key)
//!
//! A child entity has a foreign key pointing to a parent. When the parent is deleted,
//! all children with matching foreign keys are cascade-deleted.
//!
//! ```text
//! use myko::prelude::*;
//! use std::sync::Arc;
//!
//! #[myko_item]
//! pub struct Scene {
//!     pub name: String,
//! }
//!
//! #[myko_item]
//! pub struct Binding {
//!     #[belongs_to(Scene)]
//!     pub scope_id: Arc<str>,
//! }
//! ```
//!
//! ## `OwnsMany` (Parent has array of child IDs)
//!
//! A parent entity owns an array of child IDs. Deleting the parent deletes all children.
//! Deleting a child removes its ID from the parent's array.
//!
//! ```text
//! use myko::prelude::*;
//! use std::sync::Arc;
//!
//! #[myko_item]
//! pub struct BindingNode {
//!     pub name: String,
//! }
//!
//! #[myko_item]
//! pub struct Scene {
//!     #[owns_many(BindingNode)]
//!     pub node_ids: Vec<Arc<str>>,
//! }
//! ```
//!
//! ## `EnsureFor` (Auto-create for combinations)
//!
//! Automatically create one entity for each combination of dependency entities.
//!
//! ```text
//! use myko::prelude::*;
//! use std::sync::Arc;
//!
//! #[myko_item]
//! pub struct Session {
//!     pub name: String,
//! }
//!
//! #[myko_item]
//! pub struct Bundle {
//!     pub name: String,
//! }
//!
//! #[myko_item]
//! pub struct BundleStatus {
//!     #[ensure_for(Session)]
//!     pub session_id: Arc<str>,
//!     #[ensure_for(Bundle)]
//!     pub bundle_id: Arc<str>,
//! }
//! ```

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
};

use dashmap::DashMap;
use tracing::{debug, info, trace};

use super::{MykoServerContext, persister::PersistError};
use crate::{
    core::item::AnyItem,
    graph::EntityRef,
    relationship::{
        ArrayExtractor, ArrayGiver, ArrayRemover, EnsureForDependency, EntityFactory, FkExtractor,
        ReferenceExtractor, Relation, ensure_for_id, iter_references, iter_relations,
    },
    wire::MEventType,
};

type EnsureForReservation = (&'static str, Vec<Arc<str>>);

/// How a row names others.
#[derive(Clone, Copy)]
enum Names {
    /// One row of the link's target type: `belongs_to`, and each dependency
    /// of `ensure_for`.
    One(FkExtractor),
    /// The rows that it owns.
    Many(ArrayExtractor),
    /// Rows of any type that it refers to and does not own.
    Any(ReferenceExtractor),
}

/// What the rows of `kind` name of the rows of `target`, through one field.
#[derive(Clone)]
pub struct Link {
    id: u64,
    pub(crate) kind: &'static str,
    /// Empty when the rows name their targets with a type.
    pub(crate) target: &'static str,
    names: Names,
}

impl Link {
    /// What `row` names.
    pub(crate) fn names(&self, row: &dyn std::any::Any) -> Vec<EntityRef> {
        let of_target = |id| EntityRef::new(self.target, id);
        match self.names {
            Names::One(extract) => extract(row).map(of_target).into_iter().collect(),
            Names::Many(extract) => extract(row)
                .unwrap_or_default()
                .into_iter()
                .map(of_target)
                .collect(),
            Names::Any(extract) => extract(row),
        }
    }

    /// Whether `row` names one of `targets`.
    pub(crate) fn names_any(&self, row: &dyn AnyItem, targets: &HashSet<EntityRef>) -> bool {
        row.entity_type() == self.kind
            && self
                .names(row.as_any())
                .iter()
                .any(|named| targets.contains(named))
    }

    /// What the index knows a named row by.
    fn key(&self, named: &EntityRef) -> Arc<str> {
        self.key_of(&named.entity_type, &named.id)
    }

    fn key_of(&self, entity_type: &str, id: &Arc<str>) -> Arc<str> {
        match self.names {
            Names::One(_) | Names::Many(_) => Arc::clone(id),
            Names::Any(_) => format!("{entity_type}\0{id}").into(),
        }
    }

    fn keys(&self, row: &dyn std::any::Any) -> Vec<Arc<str>> {
        match self.names {
            Names::One(extract) => extract(row).into_iter().collect(),
            Names::Many(extract) => extract(row).unwrap_or_default(),
            Names::Any(_) => self
                .names(row)
                .iter()
                .map(|named| self.key(named))
                .collect(),
        }
    }
}

/// Where to look for the rows that go with a deleted one. A deletion looks in
/// the stores of its context, and an undo in the rows as it would leave them.
pub trait Rows {
    /// Whether rows of `kind` are kept here.
    fn keeps(&self, kind: &str) -> bool;
    /// The rows that name one of `targets` through `link`, each once.
    fn naming(&self, link: &Link, targets: &[Arc<dyn AnyItem>]) -> Vec<Arc<dyn AnyItem>>;
    /// The row `id` of `kind` that the deleted `owner` lists as its own, when
    /// it is there.
    fn owned(
        &self,
        owner: &Arc<dyn AnyItem>,
        kind: &'static str,
        id: &Arc<str>,
    ) -> Option<Arc<dyn AnyItem>>;
}

/// What `rows` are named by.
pub fn named(rows: &[Arc<dyn AnyItem>]) -> HashSet<EntityRef> {
    let named = rows.iter();
    named
        .map(|row| EntityRef::new(row.entity_type(), row.id()))
        .collect()
}

/// The rows in the stores of one context.
pub struct Stored<'a>(pub(crate) &'a MykoServerContext);

impl Rows for Stored<'_> {
    fn keeps(&self, kind: &str) -> bool {
        self.0.stores_here(kind)
    }

    fn naming(&self, link: &Link, targets: &[Arc<dyn AnyItem>]) -> Vec<Arc<dyn AnyItem>> {
        let store = self.0.registry.get_or_create(link.kind);
        let Some(index) = self
            .0
            .registry
            .owner(link.kind)
            .relation_index::<LinkIndex>()
        else {
            let targets = named(targets);
            let mut rows = store.snapshot();
            rows.retain(|(_, row)| link.names_any(row.as_ref(), &targets));
            return rows.into_iter().map(|(_, row)| row).collect();
        };
        index.load(&store, link);
        let names = targets
            .iter()
            .map(|target| link.key_of(target.entity_type(), &target.id()));
        let rows = index.naming(link, names);
        rows.iter().filter_map(|id| store.get_value(id)).collect()
    }

    fn owned(
        &self,
        _owner: &Arc<dyn AnyItem>,
        kind: &'static str,
        id: &Arc<str>,
    ) -> Option<Arc<dyn AnyItem>> {
        self.0.registry.get_or_create(kind).get_value(id)
    }
}

/// Lookup info for `OwnsMany` cascades
#[derive(Clone)]
pub(crate) struct OwnsManyLookup {
    pub(crate) local_type: &'static str,
    pub(crate) foreign_type: &'static str,
    pub(crate) extract_ids: ArrayExtractor,
    pub(crate) remove_id: ArrayRemover,
    pub(crate) give_ids: ArrayGiver,
    /// The owner names what it owns.
    pub(crate) link: Link,
}

/// Lookup info for `EnsureFor` cascades
#[derive(Clone)]
struct EnsureForLookup {
    local_type: &'static str,
    dependencies: Vec<EnsureForDependency>,
    /// How a derived row names each of `dependencies`.
    links: Vec<Link>,
    make_entity: EntityFactory,
}

/// Which rows of one registry's stores name which, for each link.
#[derive(Default)]
struct LinkIndex {
    /// link -> what is named -> the rows that name it
    rows_by_name: DashMap<u64, DashMap<Arc<str>, BTreeSet<Arc<str>>>>,
    /// link -> row -> what it names. A link is here once its index is built,
    /// or somebody builds it.
    names_by_row: DashMap<u64, DashMap<Arc<str>, Vec<Arc<str>>>>,
    /// The links whose index is built. Held while one is.
    built: Mutex<HashSet<u64>>,
}

impl LinkIndex {
    /// Whether a write must keep the index of `link` current.
    fn is_kept(&self, link: &Link) -> bool {
        self.names_by_row.contains_key(&link.id)
    }

    /// Build the index of `link` from `store` unless it is built. Rows that
    /// reached the store without a cascade (hydration, replay, a moved row)
    /// are in it either way.
    ///
    /// Others write meanwhile. They keep the index current from before the
    /// store is read, and what they put there is newer than what is read.
    fn load(&self, store: &crate::store::EntityStore, link: &Link) {
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        if built.contains(&link.id) {
            return;
        }
        drop(self.rows_by_name.entry(link.id).or_default());
        drop(self.names_by_row.entry(link.id).or_default());
        for (_, item) in store.snapshot() {
            let names = link.keys(item.as_any());
            let (Some(names_by_row), Some(rows_by_name)) = (
                self.names_by_row.get(&link.id),
                self.rows_by_name.get(&link.id),
            ) else {
                continue;
            };
            if names.is_empty() {
                continue;
            }
            if let dashmap::Entry::Vacant(vacant) = names_by_row.entry(item.id()) {
                // Held until the row is in both, so nobody moves it between.
                let _row = vacant.insert(names.clone());
                for name in names {
                    rows_by_name.entry(name).or_default().insert(item.id());
                }
            }
        }
        built.insert(link.id);
    }

    /// The rows that name one of `names`.
    fn naming(&self, link: &Link, names: impl Iterator<Item = Arc<str>>) -> BTreeSet<Arc<str>> {
        let mut found = BTreeSet::new();
        if let Some(rows_by_name) = self.rows_by_name.get(&link.id) {
            for name in names {
                if let Some(rows) = rows_by_name.get(&name) {
                    found.extend(rows.iter().cloned());
                }
            }
        }
        found
    }

    fn insert(&self, link: &Link, item: &Arc<dyn AnyItem>) {
        let row = item.id();
        let names = link.keys(item.as_any());
        // Payload-only SETs do not change relationship membership. Retain both
        // indexes rather than removing and rebuilding the same links.
        if !names.is_empty()
            && self.names_by_row.get(&link.id).is_some_and(|rows| {
                rows.get(&row)
                    .is_some_and(|before| *before.value() == names)
            })
        {
            return;
        }
        self.remove(link, &row);
        if names.is_empty() {
            return;
        }
        self.names_by_row
            .entry(link.id)
            .or_default()
            .insert(row.clone(), names.clone());
        let rows_by_name = self.rows_by_name.entry(link.id).or_default().downgrade();
        for name in names {
            rows_by_name.entry(name).or_default().insert(row.clone());
        }
    }

    fn remove(&self, link: &Link, row: &Arc<str>) {
        let Some(names_by_row) = self.names_by_row.get(&link.id) else {
            return;
        };
        let Some((_, names)) = names_by_row.remove(row) else {
            return;
        };
        let Some(rows_by_name) = self.rows_by_name.get(&link.id) else {
            return;
        };
        for name in names {
            let emptied = rows_by_name.get_mut(&name).is_some_and(|mut rows| {
                rows.remove(row);
                rows.is_empty()
            });
            if emptied {
                rows_by_name.remove_if(&name, |_, rows| rows.is_empty());
            }
        }
    }
}

#[derive(Default)]
struct RelationshipTables {
    belongs_to_by_foreign: HashMap<&'static str, Vec<Link>>,
    belongs_to_by_local: HashMap<&'static str, Vec<Link>>,
    owns_many_by_local: HashMap<&'static str, Vec<OwnsManyLookup>>,
    owns_many_by_foreign: HashMap<&'static str, Vec<OwnsManyLookup>>,
    ensure_for_by_dependency: HashMap<&'static str, Vec<EnsureForLookup>>,
    /// Every link from the rows of a type.
    links: HashMap<&'static str, Vec<Link>>,
    count: u64,
}

impl RelationshipTables {
    fn link(&mut self, kind: &'static str, target: &'static str, names: Names) -> Link {
        self.count = self.count.saturating_add(1);
        let link = Link {
            id: self.count,
            kind,
            target,
            names,
        };
        self.links.entry(kind).or_default().push(link.clone());
        link
    }

    fn register(&mut self, relation: &Relation) {
        match relation {
            Relation::BelongsTo {
                local_type,
                foreign_type,
                extract_fk,
                ..
            } => self.register_belongs_to(local_type, foreign_type, *extract_fk),
            Relation::OwnsMany {
                local_type,
                foreign_type,
                extract_ids,
                remove_id,
                give_ids,
                ..
            } => {
                let link = self.link(local_type, foreign_type, Names::Many(*extract_ids));
                self.register_owns_many(OwnsManyLookup {
                    local_type,
                    foreign_type,
                    extract_ids: *extract_ids,
                    remove_id: *remove_id,
                    give_ids: *give_ids,
                    link,
                });
            }
            Relation::EnsureFor {
                local_type,
                dependencies,
                make_entity,
                ..
            } => self.register_ensure_for(local_type, dependencies, *make_entity),
        }
    }

    fn ensure_for_cycle(&self) -> Option<Vec<&'static str>> {
        fn visit(
            node: &'static str,
            graph: &HashMap<&'static str, Vec<&'static str>>,
            states: &mut HashMap<&'static str, u8>,
            stack: &mut Vec<&'static str>,
        ) -> Option<Vec<&'static str>> {
            match states.get(node).copied() {
                Some(1) => {
                    let start = stack.iter().position(|entry| *entry == node).unwrap_or(0);
                    let mut cycle = stack.get(start..).unwrap_or_default().to_vec();
                    cycle.push(node);
                    return Some(cycle);
                }
                Some(2) => return None,
                _ => {}
            }
            states.insert(node, 1);
            stack.push(node);
            if let Some(next) = graph.get(node) {
                for dependent in next {
                    if let Some(cycle) = visit(dependent, graph, states, stack) {
                        return Some(cycle);
                    }
                }
            }
            stack.pop();
            states.insert(node, 2);
            None
        }

        let mut graph: HashMap<&'static str, Vec<&'static str>> = HashMap::new();
        for (dependency, lookups) in &self.ensure_for_by_dependency {
            for lookup in lookups {
                let dependents = graph.entry(*dependency).or_default();
                if !dependents.contains(&lookup.local_type) {
                    dependents.push(lookup.local_type);
                }
            }
        }
        let mut states = HashMap::new();
        for node in graph.keys() {
            if let Some(cycle) = visit(node, &graph, &mut states, &mut Vec::new()) {
                return Some(cycle);
            }
        }
        None
    }

    fn register_belongs_to(
        &mut self,
        local_type: &'static str,
        foreign_type: &'static str,
        extract_fk: FkExtractor,
    ) {
        trace!("RelationshipManager: Registered BelongsTo {local_type} -> {foreign_type}");
        let link = self.link(local_type, foreign_type, Names::One(extract_fk));
        self.belongs_to_by_foreign
            .entry(foreign_type)
            .or_default()
            .push(link.clone());
        self.belongs_to_by_local
            .entry(local_type)
            .or_default()
            .push(link);
    }

    fn register_owns_many(&mut self, lookup: OwnsManyLookup) {
        let (local_type, foreign_type) = (lookup.local_type, lookup.foreign_type);
        trace!("RelationshipManager: Registered OwnsMany {local_type} ->> {foreign_type}");
        self.owns_many_by_local
            .entry(local_type)
            .or_default()
            .push(lookup.clone());
        self.owns_many_by_foreign
            .entry(foreign_type)
            .or_default()
            .push(lookup);
    }

    fn register_ensure_for(
        &mut self,
        local_type: &'static str,
        dependencies: &'static [EnsureForDependency],
        make_entity: EntityFactory,
    ) {
        trace!(
            "RelationshipManager: Registered EnsureFor {} for {:?}",
            local_type,
            dependencies
                .iter()
                .map(|dep| dep.foreign_type)
                .collect::<Vec<_>>()
        );
        let lookup = EnsureForLookup {
            local_type,
            dependencies: dependencies.to_vec(),
            links: dependencies
                .iter()
                .map(|dep| self.link(local_type, dep.foreign_type, Names::One(dep.extract_fk)))
                .collect(),
            make_entity,
        };
        let mut indexed_types = HashSet::new();
        for dependency in dependencies {
            if indexed_types.insert(dependency.foreign_type) {
                self.ensure_for_by_dependency
                    .entry(dependency.foreign_type)
                    .or_default()
                    .push(lookup.clone());
            }
        }
    }
}

/// Cell-based `RelationshipManager` for handling entity relationship cascades.
///
/// This manager discovers relationships via [`inventory`] at initialization,
/// builds lookup indexes for efficient cascade processing, and provides
/// methods for processing events and establishing relations on startup.
///
/// Unlike the actor-based version, this implementation uses `MykoServerContext`
/// for queries and event publishing, keeping it decoupled from direct
/// store and event processor access.
pub struct RelationshipManager {
    /// `BelongsTo` relations indexed by `foreign_type` (the parent type)
    /// When a parent is deleted, look up children to cascade delete
    belongs_to_by_foreign: HashMap<&'static str, Vec<Link>>,

    /// `BelongsTo` relations indexed by `local_type` (the child type)
    /// Used for orphan cleanup on startup
    belongs_to_by_local: HashMap<&'static str, Vec<Link>>,

    /// `OwnsMany` relations indexed by `local_type` (the parent type)
    /// When a parent is deleted, delete all owned children
    owns_many_by_local: HashMap<&'static str, Vec<OwnsManyLookup>>,

    /// `OwnsMany` relations indexed by `foreign_type` (the child type)
    /// When a child is deleted, update parent arrays
    owns_many_by_foreign: HashMap<&'static str, Vec<OwnsManyLookup>>,

    /// `EnsureFor` relations indexed by their dependency types
    /// When a dependency entity is created, ensure derived entities exist
    ensure_for_by_dependency: HashMap<&'static str, Vec<EnsureForLookup>>,

    /// How a row refers to rows that it does not own. A deletion does not
    /// follow these. An undo does not break them.
    references: Vec<Link>,

    /// Every link from the rows of a type.
    links: HashMap<&'static str, Vec<Link>>,

    /// Combination reservations make ensure-for check-and-create atomic without
    /// holding a lock across recursive cascade publication.
    ensure_for_in_flight: Mutex<HashSet<EnsureForReservation>>,
}

impl RelationshipManager {
    /// Create a new `RelationshipManager` with lookup tables built from inventory.
    pub fn new() -> Self {
        trace!("RelationshipManager: Initializing from inventory");
        let mut tables = RelationshipTables::default();
        for registration in iter_relations() {
            tables.register(&registration.relation);
        }
        let mut references = Vec::new();
        for registration in iter_references() {
            references.push(tables.link(
                registration.local_type,
                "",
                Names::Any(registration.extract_refs),
            ));
        }
        if let Some(cycle) = tables.ensure_for_cycle() {
            // A recursive creation cycle cannot reach a fixed point because
            // ensured entities receive fresh IDs. Reject the schema up front.
            #[allow(clippy::panic)]
            std::panic::panic_any(format!(
                "cyclic ensure_for relationship graph: {}",
                cycle.join(" -> ")
            ));
        }

        let relation_count = tables
            .belongs_to_by_foreign
            .len()
            .saturating_add(tables.owns_many_by_local.len())
            .saturating_add(tables.ensure_for_by_dependency.len());
        trace!(
            "RelationshipManager: {} relation types indexed",
            relation_count
        );

        Self {
            belongs_to_by_foreign: tables.belongs_to_by_foreign,
            belongs_to_by_local: tables.belongs_to_by_local,
            owns_many_by_local: tables.owns_many_by_local,
            owns_many_by_foreign: tables.owns_many_by_foreign,
            ensure_for_by_dependency: tables.ensure_for_by_dependency,
            references,
            links: tables.links,
            ensure_for_in_flight: Mutex::new(HashSet::new()),
        }
    }

    /// Whether this item type can synchronously derive relationship work.
    pub(crate) fn coordinates(&self, entity_type: &str, change: MEventType) -> bool {
        match change {
            MEventType::SET => {
                self.belongs_to_by_local.contains_key(entity_type)
                    || self.ensure_for_by_dependency.contains_key(entity_type)
            }
            MEventType::DEL => {
                self.belongs_to_by_foreign.contains_key(entity_type)
                    || self.belongs_to_by_local.contains_key(entity_type)
                    || self.owns_many_by_local.contains_key(entity_type)
                    || self.owns_many_by_foreign.contains_key(entity_type)
                    || self.ensure_for_by_dependency.contains_key(entity_type)
            }
        }
    }

    /// Whether a write of `entity_type` derives a write of a type for which
    /// `to` holds.
    pub(crate) fn derives_into(
        &self,
        entity_type: &str,
        change: MEventType,
        to: &dyn Fn(&str) -> bool,
    ) -> bool {
        let ensures = self
            .ensure_for_by_dependency
            .get(entity_type)
            .is_some_and(|lookups| lookups.iter().any(|lookup| to(lookup.local_type)));
        match change {
            MEventType::SET => ensures,
            MEventType::DEL => {
                ensures
                    || self
                        .belongs_to_by_foreign
                        .get(entity_type)
                        .is_some_and(|links| links.iter().any(|link| to(link.kind)))
                    || self
                        .owns_many_by_local
                        .get(entity_type)
                        .is_some_and(|lookups| lookups.iter().any(|lookup| to(lookup.foreign_type)))
            }
        }
    }

    /// Whether `ensure_for` creates a type for which `to` holds.
    pub(crate) fn ensures_into(&self, to: &dyn Fn(&str) -> bool) -> bool {
        self.ensure_for_by_dependency
            .values()
            .flatten()
            .any(|lookup| to(lookup.local_type))
    }

    /// Release an ensure-for reservation when its derived entity reaches the
    /// store. Derived writes may be queued on the active causal transaction,
    /// so releasing the reservation when the write is enqueued is too early.
    pub(crate) fn release_ensure_reservation_for_item(&self, item: &dyn AnyItem) {
        let reservations: Vec<EnsureForReservation> = self
            .ensure_for_by_dependency
            .values()
            .flatten()
            .filter(|lookup| lookup.local_type == item.entity_type())
            .filter_map(|lookup| {
                let combo = lookup
                    .dependencies
                    .iter()
                    .map(|dependency| (dependency.extract_fk)(item.as_any()))
                    .collect::<Option<Vec<_>>>()?;
                Some((lookup.local_type, combo))
            })
            .collect();

        let mut in_flight = self
            .ensure_for_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for reservation in reservations {
            in_flight.remove(&reservation);
        }
    }

    /// Forward a SET event for relationship processing.
    ///
    /// Handles `EnsureFor`: when a dependency entity is created, ensures
    /// all derived entities exist for all combinations.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn forward_set(
        &self,
        item: Arc<dyn AnyItem>,
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let result = self.forward_set_batch(std::slice::from_ref(&item), ctx);
        drop(item);
        result
    }

    /// Forward a same-type batch of SET events for relationship processing.
    ///
    /// `ensure_for` operates on the fully-settled dependency stores, so running
    /// it once per item repeats the same Cartesian-product reconciliation for
    /// every member of a large import. Reconcile once for the affected type.
    ///
    /// # Errors
    ///
    /// Returns an error when an ensured relationship mutation cannot be persisted.
    pub fn forward_set_batch(
        &self,
        items: &[Arc<dyn AnyItem>],
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let Some(first) = items.first() else {
            return Ok(());
        };
        let item_type = first.entity_type();

        if self.ensure_for_by_dependency.contains_key(item_type) {
            self.handle_ensure_for_type(item_type, items, ctx)?;
        }

        Ok(())
    }

    /// Forward a DEL event for relationship processing.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn forward_del(
        &self,
        item: Arc<dyn AnyItem>,
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        self.forward_del_batch(&[item], ctx)
    }

    /// Forward a batch of DEL events for relationship processing.
    ///
    /// It deletes what [`taken_with`](Self::taken_with) says goes with the
    /// items, and takes each item out of the list of a row that owns it.
    ///
    /// Items should all be the same entity type. This keeps cascade deletes grouped
    /// so downstream stores and views can process one wider delete wave instead of
    /// thousands of tiny per-parent cascades.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn forward_del_batch(
        &self,
        items: &[Arc<dyn AnyItem>],
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        for taken in self.taken_with(items, &Stored(ctx)) {
            trace!(
                "RelationshipManager: Cascade delete batch count={} ({} deleted)",
                taken.len(),
                items.len()
            );
            Self::publish_del_cascade_batch(ctx, &taken)?;
        }
        for item in items {
            self.handle_owns_many_child_delete(item, ctx)?;
        }
        Ok(())
    }

    /// Establish relations on startup (called after durable backend catchup).
    ///
    /// This performs:
    /// 1. `BelongsTo` orphan cleanup: Delete children pointing to non-existent parents
    /// 2. `OwnsMany` orphan cleanup: Delete children not referenced by any parent
    /// 3. `EnsureFor` initialization: Create missing entities for all dependency combinations
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn establish_relations(&self, ctx: &MykoServerContext) -> Result<(), PersistError> {
        info!("RelationshipManager: Establishing relations on startup");
        trace!(
            "RelationshipManager: BelongsTo relations by local: {:?}",
            self.belongs_to_by_local.keys().collect::<Vec<_>>()
        );
        debug!(
            "RelationshipManager: OwnsMany relations by local: {:?}",
            self.owns_many_by_local.keys().collect::<Vec<_>>()
        );

        // 0. What belongs to a row that an interrupted command removed
        let is_root = ctx.partition_key().is_none();
        if is_root {
            ctx.resume_interrupted_deletes()?;
        }

        // 1. Orphan cleanup for BelongsTo relationships
        self.cleanup_belongs_to_orphans(ctx)?;

        // 2. Orphan cleanup for OwnsMany relationships
        self.cleanup_owns_many_orphans(ctx)?;

        // 3. EnsureFor initialization
        self.initialize_ensure_for(ctx)?;

        // Each partition establishes the relations of the rows it holds.
        if is_root {
            for key in ctx.partition_keys() {
                if let Some(partition) = ctx.partition(&key) {
                    self.establish_relations(&partition)?;
                }
            }
            ctx.end_interrupted()?;
        }

        info!("RelationshipManager: Relations established");
        Ok(())
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // What goes with a deleted row, and what stays and names it
    // ─────────────────────────────────────────────────────────────────────────────

    /// How a row says that it goes with a row of `kind`: it belongs to it, or
    /// `ensure_for` made it for it.
    pub(crate) fn going_with<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Link> + 'a {
        let belonging = self.belongs_to_by_foreign.get(kind).into_iter().flatten();
        // A relation can have several fields of the same type. A row goes
        // when the deleted one is named by any of them.
        let ensured = self
            .ensure_for_by_dependency
            .get(kind)
            .into_iter()
            .flatten();
        let ensured = ensured.flat_map(|lookup| &lookup.links);
        belonging.chain(ensured.filter(move |link| link.target == kind))
    }

    /// The rows that go with `items`, rows of one type, when they are deleted:
    /// what belongs to them, what `ensure_for` made for them and what they
    /// own, one lot for each link. `rows` says where to look.
    ///
    /// A lot is found when it is asked for. So a deletion removes each one
    /// before the next is looked for, and an undo, which only asks what would
    /// go, reads all of them from the same rows.
    pub(crate) fn taken_with<'a>(
        &'a self,
        items: &'a [Arc<dyn AnyItem>],
        rows: &'a impl Rows,
    ) -> impl Iterator<Item = Vec<Arc<dyn AnyItem>>> + 'a {
        let kind = items.first().map_or("", |item| item.entity_type());
        let naming = self
            .going_with(kind)
            .filter(move |link| rows.keeps(link.kind))
            .map(move |link| {
                let found = rows.naming(link, items).into_iter();
                found.map(|row| (row.id(), row)).collect::<BTreeMap<_, _>>()
            });
        let owned = self
            .owns_many_by_local
            .get(kind)
            .into_iter()
            .flatten()
            .filter(move |lookup| rows.keeps(lookup.foreign_type))
            .map(move |lookup| {
                let mut found = BTreeMap::new();
                for owner in items {
                    for id in (lookup.extract_ids)(owner.as_any()).unwrap_or_default() {
                        if let Some(row) = rows.owned(owner, lookup.foreign_type, &id) {
                            found.entry(id).or_insert(row);
                        }
                    }
                }
                found
            });
        naming
            .chain(owned)
            .filter(|taken| !taken.is_empty())
            .map(|taken| taken.into_values().collect())
    }

    /// The lists of owned rows that a row of `kind` has.
    pub(crate) fn lists_of(&self, kind: &str) -> impl Iterator<Item = &OwnsManyLookup> {
        self.owns_many_by_local.get(kind).into_iter().flatten()
    }

    /// The lists that a row of `kind` can be owned by.
    pub(crate) fn lists_with(&self, kind: &str) -> impl Iterator<Item = &OwnsManyLookup> {
        self.owns_many_by_foreign.get(kind).into_iter().flatten()
    }

    /// The rows that list one of `items`, which are of one type, as owned,
    /// with the relation of each lot.
    fn owners<'a>(
        &'a self,
        items: &'a [Arc<dyn AnyItem>],
        rows: &'a impl Rows,
    ) -> impl Iterator<Item = (&'a OwnsManyLookup, Vec<Arc<dyn AnyItem>>)> + 'a {
        let kind = items.first().map_or("", |item| item.entity_type());
        self.owns_many_by_foreign
            .get(kind)
            .into_iter()
            .flatten()
            .filter(move |lookup| rows.keeps(lookup.local_type))
            .map(move |lookup| (lookup, rows.naming(&lookup.link, items)))
    }

    /// The rows that name one of `items`, which are of one type, by any
    /// relation. Of these a deletion takes the ones that go with it, where it
    /// looks. It writes the list of an owner again, and it leaves alone a row
    /// that refers.
    pub(crate) fn leaning_on(
        &self,
        items: &[Arc<dyn AnyItem>],
        rows: &impl Rows,
    ) -> Vec<Arc<dyn AnyItem>> {
        let kind = items.first().map_or("", |item| item.entity_type());
        let links = self.going_with(kind).chain(&self.references);
        let naming = links
            .filter(|link| rows.keeps(link.kind))
            .flat_map(|link| rows.naming(link, items));
        let owners = self.owners(items, rows).flat_map(|(_, owners)| owners);
        owners.chain(naming).collect()
    }

    /// The rows that `row` names, each with whether it only refers to it:
    /// what it belongs to, what it is ensured for, what it owns and what it
    /// refers to.
    pub(crate) fn stands_on(&self, row: &dyn AnyItem) -> Vec<(EntityRef, bool)> {
        self.links(row.entity_type())
            .flat_map(|link| {
                let only_refers = matches!(link.names, Names::Any(_));
                let named = link.names(row.as_any()).into_iter();
                named.map(move |named| (named, only_refers))
            })
            .collect()
    }

    /// The rows that `row` belongs to.
    pub(crate) fn belongs_to(&self, row: &dyn AnyItem) -> Vec<EntityRef> {
        let links = self.belongs_to_by_local.get(row.entity_type());
        let links = links.into_iter().flatten();
        links.flat_map(|link| link.names(row.as_any())).collect()
    }

    /// What `ensure_for` made `row` for, when it has the id that it gives.
    pub(crate) fn ensured_for(&self, row: &dyn AnyItem) -> Option<Vec<EntityRef>> {
        let lookups = self.ensure_for_by_dependency.values().flatten();
        lookups
            .filter(|lookup| lookup.local_type == row.entity_type())
            .find_map(|lookup| {
                let ids: Vec<_> = lookup
                    .dependencies
                    .iter()
                    .map(|dependency| (dependency.extract_fk)(row.as_any()))
                    .collect::<Option<_>>()?;
                (ensure_for_id(row.entity_type(), &ids) == row.id()).then(|| {
                    let kinds = lookup.dependencies.iter().map(|dep| dep.foreign_type);
                    kinds
                        .zip(ids)
                        .map(|(kind, id)| EntityRef::new(kind, id))
                        .collect()
                })
            })
    }

    /// Every link from the rows of `kind`.
    fn links(&self, kind: &str) -> impl Iterator<Item = &Link> {
        self.links.get(kind).into_iter().flatten()
    }

    /// Keep the indexes current for rows that reached `ctx`'s stores,
    /// whatever their origin. An index not built yet is built from the store
    /// when it is first read, so it is left alone here.
    pub(crate) fn track(
        &self,
        items: &[Arc<dyn AnyItem>],
        change: MEventType,
        ctx: &MykoServerContext,
    ) {
        let Some(first) = items.first() else {
            return;
        };
        let registry = ctx.registry.owner(first.entity_type());
        let mut index = None;
        for link in self.links(first.entity_type()) {
            let Some(index) = index
                .get_or_insert_with(|| registry.relation_index::<LinkIndex>())
                .as_ref()
            else {
                return;
            };
            if !index.is_kept(link) {
                continue;
            }
            for item in items {
                match change {
                    MEventType::SET => index.insert(link, item),
                    MEventType::DEL => index.remove(link, &item.id()),
                }
            }
        }
    }

    /// Handle `OwnsMany` child delete: remove child ID from parent arrays
    fn handle_owns_many_child_delete(
        &self,
        item: &Arc<dyn AnyItem>,
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let child_id = item.id();
        for (lookup, owners) in self.owners(std::slice::from_ref(item), &Stored(ctx)) {
            let updates: Vec<_> = owners
                .iter()
                .filter_map(|owner| (lookup.remove_id)(owner.as_any(), &child_id))
                .collect();
            if !updates.is_empty() {
                trace!(
                    "RelationshipManager: Updating {} {} to remove child {}",
                    updates.len(),
                    lookup.local_type,
                    child_id
                );
                Self::publish_relationship_fixup_batch(ctx, &updates)?;
            }
        }
        Ok(())
    }

    /// Handle `EnsureFor` once after a write to a dependency type has settled.
    ///
    /// Only combinations that contain a written id can be new, so only those
    /// are built and looked for. Every other combination was ensured when its
    /// own members were written, or by the startup pass.
    fn handle_ensure_for_type(
        &self,
        item_type: &str,
        written: &[Arc<dyn AnyItem>],
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let Some(lookups) = self.ensure_for_by_dependency.get(item_type) else {
            return Ok(());
        };
        let written_ids: HashSet<Arc<str>> = written.iter().map(|item| item.id()).collect();

        for lookup in lookups
            .iter()
            .filter(|lookup| ctx.stores_here(lookup.local_type))
        {
            for combo in Self::missing_combinations(ctx, lookup, item_type, &written_ids) {
                self.ensure_combination(lookup, &combo, ctx)?;
            }
        }

        Ok(())
    }

    /// Whether a write of a row that is here already makes an ensured row. One
    /// that a peer wrote came without them. For a type whose rows are in
    /// partitions this says yes, since they are not looked through here.
    pub(crate) fn lacks_ensured(&self, item: &dyn AnyItem, ctx: &MykoServerContext) -> bool {
        let written = HashSet::from([item.id()]);
        self.ensure_for_by_dependency
            .get(item.entity_type())
            .is_some_and(|lookups| {
                lookups.iter().any(|lookup| {
                    !ctx.stores_here(lookup.local_type)
                        || !Self::missing_combinations(ctx, lookup, item.entity_type(), &written)
                            .is_empty()
                })
            })
    }

    /// The combinations with one of `written_ids`, rows of `item_type`, for
    /// which `lookup` has no row. Each is there once.
    fn missing_combinations(
        ctx: &MykoServerContext,
        lookup: &EnsureForLookup,
        item_type: &str,
        written_ids: &HashSet<Arc<str>>,
    ) -> Vec<Vec<Arc<str>>> {
        let written_set: Vec<Arc<str>> = written_ids.iter().cloned().collect();
        let mut missing = Vec::new();
        let positions: Vec<usize> = lookup
            .dependencies
            .iter()
            .enumerate()
            .filter(|(_, dependency)| dependency.foreign_type == item_type)
            .map(|(position, _)| position)
            .collect();
        let dependency_ids: Vec<Vec<Arc<str>>> = lookup
            .dependencies
            .iter()
            .map(|dependency| Self::get_all_ids(ctx, dependency.foreign_type))
            .collect();
        let mut known =
            Self::existing_ensure_for_combinations_with(ctx, lookup, &positions, written_ids);

        for position in positions {
            let mut sets = dependency_ids.clone();
            if let Some(set) = sets.get_mut(position) {
                set.clone_from(&written_set);
            }
            for combo in Self::cartesian_product(&sets) {
                if known.insert(combo.clone()) {
                    missing.push(combo);
                }
            }
        }
        missing
    }

    /// Atomically reserve and create one missing dependency combination.
    /// Publication is synchronous, but the reservation lock is released first
    /// so relationships on the created entity can propagate recursively.
    fn ensure_combination(
        &self,
        lookup: &EnsureForLookup,
        combo: &[Arc<str>],
        ctx: &MykoServerContext,
    ) -> Result<bool, PersistError> {
        // In a partition, only what lands in this partition is created
        // here; a combination whose entity lands elsewhere is that
        // partition's, or root's.
        let entity = (lookup.make_entity)(combo);
        if !ctx.holds(entity.as_ref()) {
            return Ok(false);
        }
        // Its id is a function of the combination, so a SET would replace the
        // row that was not loaded.
        let unloaded = ctx.registry.unloaded();
        if unloaded.is_held(lookup.local_type) || unloaded.has(lookup.local_type, &entity.id()) {
            return Ok(false);
        }
        let reservation = (lookup.local_type, combo.to_vec());
        {
            let mut in_flight = self
                .ensure_for_in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !in_flight.insert(reservation.clone()) {
                return Ok(false);
            }
        }

        // Recheck after reserving: another publisher may have completed between
        // the caller's snapshot and this reservation. The row can also have
        // been written by somebody, who must not lose it to this one.
        let store = ctx.registry.get_or_create(lookup.local_type);
        let is_it = |item: &Arc<dyn AnyItem>| {
            lookup
                .dependencies
                .iter()
                .zip(combo)
                .all(|(dependency, expected)| {
                    (dependency.extract_fk)(item.as_any()).is_some_and(|fk| fk == *expected)
                })
        };
        let result = ctx.in_one_step(&Arc::clone(&entity), || {
            let mut exists = ctx.is_on_its_way(lookup.local_type, is_it);
            store.for_each(|_, item| exists = exists || is_it(item));
            if exists {
                return Ok(false);
            }
            trace!(
                "RelationshipManager: Creating ensured {} for {:?}",
                lookup.local_type, combo
            );
            Self::publish_set_cascade(ctx, lookup.local_type, entity).map(|()| true)
        });
        if !matches!(result, Ok(true)) {
            self.ensure_for_in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&reservation);
        }
        result
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // Orphan cleanup
    // ─────────────────────────────────────────────────────────────────────────────

    /// Cleanup orphaned children for `BelongsTo` relationships
    /// Boot-time **backstop** sweep for `belongs_to` orphans (children whose FK
    /// points at a parent that no longer exists).
    ///
    /// Runtime orphaning is handled by the transitive DEL cascade
    /// (`Origin::Cascade` + DEL descends — see `MykoServerContext::apply_effects`),
    /// so deleting a parent removes its whole subtree without a restart. This
    /// sweep remains only for the "child written with an FK to a never-existent
    /// parent" case. We deliberately do **not** delete such orphans eagerly on
    /// the child's SET: under out-of-order / eventually-consistent ingestion a
    /// child can legitimately arrive before its parent, so eager deletion would
    /// be data loss. The sweep runs at boot, once ordering has settled.
    fn cleanup_belongs_to_orphans(&self, ctx: &MykoServerContext) -> Result<(), PersistError> {
        trace!(
            "RelationshipManager: cleanup_belongs_to_orphans - checking {} child types",
            self.belongs_to_by_local.len()
        );

        for (child_type, lookups) in &self.belongs_to_by_local {
            trace!(
                "RelationshipManager: Checking BelongsTo orphans for child type '{}' ({} lookups)",
                child_type,
                lookups.len()
            );

            for lookup in lookups.iter().filter(|lookup| ctx.stores_here(lookup.kind)) {
                // Get all parent IDs that exist. A child names a parent in
                // another partition only by mistake; it is left alone rather
                // than taken for an orphan.
                let parents = Self::get_all_parents(ctx, lookup.target);
                let parent_ids: HashSet<Arc<str>> = parents.iter().map(|p| p.id()).collect();

                trace!(
                    "RelationshipManager: {} -> {}: Found {} parents in store",
                    child_type,
                    lookup.target,
                    parents.len()
                );

                // Get all children and find orphans using typed extractor
                let children = Self::get_all_items(ctx, child_type);
                trace!(
                    "RelationshipManager: {} -> {}: Found {} children in store",
                    child_type,
                    lookup.target,
                    children.len()
                );

                let mut orphan_count = 0_u64;
                let mut valid_count = 0_u64;
                let mut no_fk_count = 0_u64;

                for child in &children {
                    // Use the typed extractor to get the FK value
                    if let Some(fk_value) = lookup.keys(child.as_any()).pop() {
                        if parent_ids.contains(&fk_value)
                            || ctx.exists_unloaded(lookup.target, &fk_value)
                        {
                            valid_count = valid_count.saturating_add(1);
                        } else {
                            debug!(
                                "RelationshipManager: ORPHAN {} {} has FK '{}' but parent {} not found (have {} parent IDs)",
                                child_type,
                                child.id(),
                                fk_value,
                                lookup.target,
                                parent_ids.len()
                            );
                            Self::publish_del_cascade(ctx, child_type, &child.id())?;
                            orphan_count = orphan_count.saturating_add(1);
                        }
                    } else {
                        trace!(
                            "RelationshipManager: {} {} - extract_fk returned None",
                            child_type,
                            child.id()
                        );
                        no_fk_count = no_fk_count.saturating_add(1);
                    }
                }

                trace!(
                    "RelationshipManager: {} -> {}: {} orphans deleted, {} valid, {} no FK",
                    child_type, lookup.target, orphan_count, valid_count, no_fk_count
                );
            }
        }

        Ok(())
    }

    /// Cleanup orphaned children for `OwnsMany` relationships
    fn cleanup_owns_many_orphans(&self, ctx: &MykoServerContext) -> Result<(), PersistError> {
        trace!(
            "RelationshipManager: cleanup_owns_many_orphans - checking {} parent types",
            self.owns_many_by_local.len()
        );

        for (parent_type, lookups) in &self.owns_many_by_local {
            trace!(
                "RelationshipManager: Checking OwnsMany orphans for parent type '{}' ({} lookups)",
                parent_type,
                lookups.len()
            );

            for lookup in lookups
                .iter()
                .filter(|lookup| ctx.stores_here(lookup.foreign_type))
            {
                if ctx.registry.unloaded().has_any(parent_type) {
                    info!(
                        "RelationshipManager: {} ->> {}: some parents are not loaded, so no child is taken for an orphan",
                        parent_type, lookup.foreign_type
                    );
                    continue;
                }

                // Get all child IDs referenced by parents using typed extractors
                let mut parents = Self::get_all_items(ctx, parent_type);
                parents.extend(Self::held_outside(ctx, parent_type));
                let mut referenced_ids: HashSet<Arc<str>> = HashSet::new();

                trace!(
                    "RelationshipManager: {} ->> {}: Found {} parents in store",
                    parent_type,
                    lookup.foreign_type,
                    parents.len()
                );

                let mut parents_with_ids = 0_u64;
                let mut parents_no_ids = 0_u64;
                for parent in &parents {
                    if let Some(ids) = (lookup.extract_ids)(parent.as_any()) {
                        if !ids.is_empty() {
                            parents_with_ids = parents_with_ids.saturating_add(1);
                        }
                        referenced_ids.extend(ids);
                    } else {
                        parents_no_ids = parents_no_ids.saturating_add(1);
                    }
                }

                trace!(
                    "RelationshipManager: {} ->> {}: {} parents have child IDs, {} have no IDs, {} total referenced child IDs",
                    parent_type,
                    lookup.foreign_type,
                    parents_with_ids,
                    parents_no_ids,
                    referenced_ids.len()
                );

                // Get all children and find orphans
                let children = Self::get_all_items(ctx, lookup.foreign_type);
                trace!(
                    "RelationshipManager: {} ->> {}: Found {} children in store",
                    parent_type,
                    lookup.foreign_type,
                    children.len()
                );

                let mut orphan_count = 0_u64;
                let mut valid_count = 0_u64;

                for child in children {
                    let child_id = child.id();
                    if referenced_ids.contains(&child_id) {
                        valid_count = valid_count.saturating_add(1);
                    } else {
                        debug!(
                            "RelationshipManager: ORPHAN {} {} not referenced by any {} (have {} referenced IDs)",
                            lookup.foreign_type,
                            child_id,
                            parent_type,
                            referenced_ids.len()
                        );
                        Self::publish_del_cascade(ctx, lookup.foreign_type, &child_id)?;
                        orphan_count = orphan_count.saturating_add(1);
                    }
                }

                if orphan_count > 0 {
                    info!(
                        "RelationshipManager: {} ->> {}: {} orphans deleted, {} valid",
                        parent_type, lookup.foreign_type, orphan_count, valid_count
                    );
                } else {
                    trace!(
                        "RelationshipManager: {} ->> {}: {} orphans deleted, {} valid",
                        parent_type, lookup.foreign_type, orphan_count, valid_count
                    );
                }
            }
        }

        Ok(())
    }

    /// Initialize `EnsureFor` relationships (create missing derived entities)
    pub(crate) fn initialize_ensure_for(
        &self,
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        // Track which local_types we've processed to avoid duplicates
        let mut processed: HashSet<&'static str> = HashSet::new();

        for lookups in self.ensure_for_by_dependency.values() {
            for lookup in lookups
                .iter()
                .filter(|lookup| ctx.stores_here(lookup.local_type))
            {
                if processed.contains(lookup.local_type) {
                    continue;
                }
                processed.insert(lookup.local_type);

                // Get all combinations of dependency entities
                let combinations = Self::get_dependency_combinations(ctx, &lookup.dependencies);

                let mut existing_combinations = Self::existing_ensure_for_combinations(ctx, lookup);
                let mut created_count = 0_u64;

                for combo in combinations {
                    if !existing_combinations.contains(&combo)
                        && self.ensure_combination(lookup, &combo, ctx)?
                    {
                        existing_combinations.insert(combo);
                        created_count = created_count.saturating_add(1);
                    }
                }

                if created_count > 0 {
                    info!(
                        "RelationshipManager: Created {} {} entities via EnsureFor",
                        created_count, lookup.local_type
                    );
                }
            }
        }

        Ok(())
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // Query helpers (using MykoServerContext)
    // ─────────────────────────────────────────────────────────────────────────────

    /// Every loaded row of a parent type, read now: for a partitioned type, in
    /// every partition and outside them.
    fn get_all_parents(ctx: &MykoServerContext, entity_type: &str) -> Vec<Arc<dyn AnyItem>> {
        let mut parents = Self::get_all_items(ctx, entity_type);
        if ctx.partition_key().is_some() {
            parents.extend(
                ctx.partitioned_snapshot(entity_type)
                    .into_iter()
                    .flat_map(|(_, rows)| rows),
            );
        }
        parents.extend(Self::held_outside(ctx, entity_type));
        parents
    }

    /// The rows of a type that wait outside every partition.
    fn held_outside(ctx: &MykoServerContext, entity_type: &str) -> Vec<Arc<dyn AnyItem>> {
        ctx.partitions()
            .map(|partitions| partitions.held_of(entity_type))
            .unwrap_or_default()
    }

    /// Get all entities of a type
    fn get_all_items(ctx: &MykoServerContext, entity_type: &str) -> Vec<Arc<dyn AnyItem>> {
        let store = ctx.registry.get_or_create(entity_type);
        store.snapshot().into_iter().map(|(_, item)| item).collect()
    }

    /// Get the ids of every entity of a type, without copying the rows.
    fn get_all_ids(ctx: &MykoServerContext, entity_type: &str) -> Vec<Arc<str>> {
        let mut ids = Vec::new();
        ctx.registry
            .get_or_create(entity_type)
            .for_each(|id, _| ids.push(id.clone()));
        ids
    }

    /// Get all combinations of dependency entity IDs for `EnsureFor`
    fn get_dependency_combinations(
        ctx: &MykoServerContext,
        dependencies: &[EnsureForDependency],
    ) -> Vec<Vec<Arc<str>>> {
        if dependencies.is_empty() {
            return vec![];
        }

        // Get IDs for each dependency type
        let mut dep_ids: Vec<Vec<Arc<str>>> = Vec::new();

        for dep in dependencies {
            let items = Self::get_all_items(ctx, dep.foreign_type);
            let ids: Vec<Arc<str>> = items.iter().map(|item| item.id()).collect();
            dep_ids.push(ids);
        }

        // Compute Cartesian product
        Self::cartesian_product(&dep_ids)
    }

    /// Compute Cartesian product of multiple ID sets
    fn cartesian_product(sets: &[Vec<Arc<str>>]) -> Vec<Vec<Arc<str>>> {
        if sets.is_empty() {
            return vec![];
        }

        let mut result = vec![vec![]];

        for set in sets {
            let mut new_result = Vec::new();
            for existing in &result {
                for item in set {
                    let mut new_combo = existing.clone();
                    new_combo.push(item.clone());
                    new_result.push(new_combo);
                }
            }
            result = new_result;
        }

        result
    }

    /// Snapshot dependency tuples once so checking C combinations does not scan N rows C times.
    fn existing_ensure_for_combinations(
        ctx: &MykoServerContext,
        lookup: &EnsureForLookup,
    ) -> HashSet<Vec<Arc<str>>> {
        let store = ctx.registry.get_or_create(lookup.local_type);
        store
            .snapshot()
            .iter()
            .filter_map(|(_, item)| {
                lookup
                    .dependencies
                    .iter()
                    .map(|dependency| (dependency.extract_fk)(item.as_any()))
                    .collect()
            })
            .collect()
    }

    /// The dependency tuples of the derived rows that reference a written id
    /// at one of `positions`. Rows that do not are skipped without an
    /// allocation, so the pass costs one foreign-key read per row.
    fn existing_ensure_for_combinations_with(
        ctx: &MykoServerContext,
        lookup: &EnsureForLookup,
        positions: &[usize],
        written_ids: &HashSet<Arc<str>>,
    ) -> HashSet<Vec<Arc<str>>> {
        let mut existing = HashSet::new();
        ctx.registry
            .get_or_create(lookup.local_type)
            .for_each(|_, item| {
                let references_a_written_id = positions.iter().any(|position| {
                    lookup
                        .dependencies
                        .get(*position)
                        .and_then(|dependency| (dependency.extract_fk)(item.as_any()))
                        .is_some_and(|fk| written_ids.contains(&fk))
                });
                if references_a_written_id
                    && let Some(tuple) = lookup
                        .dependencies
                        .iter()
                        .map(|dependency| (dependency.extract_fk)(item.as_any()))
                        .collect::<Option<Vec<_>>>()
                {
                    existing.insert(tuple);
                }
            });
        existing
    }

    /// Find an `EnsureFor` entity matching the given dependency IDs
    /// from a pre-computed snapshot of existing items.
    #[cfg(test)]
    fn find_ensure_for_entity_in(
        items: &[(Arc<str>, Arc<dyn AnyItem>)],
        dependencies: &[EnsureForDependency],
        combo: &[Arc<str>],
    ) -> Option<Arc<dyn AnyItem>> {
        if dependencies.is_empty() || combo.is_empty() {
            return None;
        }

        items.iter().find_map(|(_, item)| {
            // Check if all dependency FKs match the combo values
            let all_match = dependencies
                .iter()
                .zip(combo.iter())
                .all(|(dep, expected_id)| {
                    (dep.extract_fk)(item.as_any()).is_some_and(|fk| fk == *expected_id)
                });

            if all_match { Some(item.clone()) } else { None }
        })
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // Publishing helpers (using MykoServerContext)
    // ─────────────────────────────────────────────────────────────────────────────

    /// Publish a structural SET and continue enforcing relationships on the
    /// created entity. This is required for transitive `ensure_for` chains.
    fn publish_set_cascade(
        ctx: &MykoServerContext,
        _entity_type: &str,
        item: Arc<dyn AnyItem>,
    ) -> Result<(), PersistError> {
        // If the item has an empty #[server_owned] field, bake in the current server's ID
        let item = if item.server_owner().is_none() {
            item.bake_server_owner(&ctx.host_id.to_string())
                .unwrap_or(item)
        } else {
            item
        };

        ctx.set_dyn_with_origin(&super::context::CASCADE, item, super::Origin::Cascade)
    }

    fn publish_relationship_fixup_batch(
        ctx: &MykoServerContext,
        items: &[Arc<dyn AnyItem>],
    ) -> Result<(), PersistError> {
        ctx.batch_set_dyn_with_origin(
            &super::context::CASCADE,
            items,
            super::Origin::RelationshipFixup,
        )
    }

    /// Publish a structural DEL and continue enforcing delete cascades.
    fn publish_del_cascade(
        ctx: &MykoServerContext,
        entity_type: &str,
        id: &str,
    ) -> Result<(), PersistError> {
        // Get the entity from the store
        let id_arc: Arc<str> = id.into();
        if let Some(item) = ctx.registry.get_or_create(entity_type).get_value(&id_arc) {
            debug!(
                "RelationshipManager: publish_del_cascade {} {} - entity found, deleting",
                entity_type, id
            );
            ctx.del_dyn_with_origin(&super::context::CASCADE, item, super::Origin::Cascade)?;
        } else {
            trace!(
                "RelationshipManager: publish_del_cascade {} {} - entity NOT found in store",
                entity_type, id
            );
        }

        Ok(())
    }

    fn publish_del_cascade_batch(
        ctx: &MykoServerContext,
        items: &[Arc<dyn AnyItem>],
    ) -> Result<(), PersistError> {
        if items.is_empty() {
            return Ok(());
        }

        ctx.batch_del_dyn_with_origin(&super::context::CASCADE, items, super::Origin::Cascade)
    }
}

impl Default for RelationshipManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unused_entity_factory(_: &[Arc<str>]) -> Arc<dyn AnyItem> {
        std::process::abort()
    }

    #[test]
    fn cyclic_ensure_for_graph_is_rejected() {
        let mut tables = RelationshipTables::default();
        tables
            .ensure_for_by_dependency
            .entry("CycleA")
            .or_default()
            .push(EnsureForLookup {
                local_type: "CycleB",
                dependencies: Vec::new(),
                links: Vec::new(),
                make_entity: unused_entity_factory,
            });
        tables
            .ensure_for_by_dependency
            .entry("CycleB")
            .or_default()
            .push(EnsureForLookup {
                local_type: "CycleA",
                dependencies: Vec::new(),
                links: Vec::new(),
                make_entity: unused_entity_factory,
            });

        let cycle = tables.ensure_for_cycle().unwrap_or_default();
        assert_eq!(cycle.first(), cycle.last());
        assert!(cycle.contains(&"CycleA"));
        assert!(cycle.contains(&"CycleB"));
    }

    #[test]
    fn test_relationship_manager_creation() {
        let manager = RelationshipManager::new();

        // Should have built lookup tables from inventory
        // (actual counts depend on entities linked in test binary)
        // Just verify the manager initializes without panic
        let _ = manager.belongs_to_by_foreign.len();
        let _ = manager.owns_many_by_local.len();
    }

    #[test]
    fn test_cartesian_product() {
        let sets = vec![
            vec![Arc::from("a"), Arc::from("b")],
            vec![Arc::from("1"), Arc::from("2")],
        ];

        let product = RelationshipManager::cartesian_product(&sets);

        assert_eq!(product.len(), 4);
        assert!(product.contains(&vec![Arc::from("a"), Arc::from("1")]));
        assert!(product.contains(&vec![Arc::from("a"), Arc::from("2")]));
        assert!(product.contains(&vec![Arc::from("b"), Arc::from("1")]));
        assert!(product.contains(&vec![Arc::from("b"), Arc::from("2")]));
    }

    #[test]
    fn test_cartesian_product_empty() {
        let sets: Vec<Vec<Arc<str>>> = vec![];
        let product = RelationshipManager::cartesian_product(&sets);
        assert!(product.is_empty());
    }
}

#[cfg(test)]
mod cascade_tests {
    //! Transitive relationship cascade (Event Bus Unification, Fix #1).
    //!
    //! Deleting a parent must remove its children, grandchildren, … at runtime
    //! (previously grandchildren survived until the boot-time orphan sweep
    //! because the cascade product's `prevent_relationship_updates` flag was
    //! read as "do not cascade at all"). A cyclic schema must converge, not loop.

    use std::sync::Arc;

    use uuid::Uuid;

    use self::node::CascadeNode;
    use crate::{
        hyphae::{Gettable, Materialize},
        search::SearchIndex,
        server::{
            CausalLimits, HandlerRegistry, MykoServerContext, RelationshipManager,
            persister::PersisterRouter,
        },
        store::StoreRegistry,
        test_util::scheduler_test_serial,
    };

    // `#[myko_item]` re-imports hyphae traits at module scope, so the entity
    // lives in its own module (mirrors `bench_entities::tree`).
    mod node {
        use crate::prelude::*;

        /// Self-referential entity: a node `belongs_to` another node of the same
        /// type, so one type expresses both a multi-level chain and a cycle.
        #[myko_item]
        pub struct CascadeNode {
            #[belongs_to(CascadeNode)]
            pub parent_id: CascadeNodeId,
            pub name: String,
        }
    }

    mod multi_parent {
        mod session {
            use crate::prelude::*;
            #[myko_item]
            pub struct CascadeSession {
                pub name: String,
            }
        }
        pub use session::*;
        mod engine {
            use crate::prelude::*;
            #[myko_item]
            pub struct CascadeEngine {
                pub name: String,
            }
        }
        pub use engine::*;
        mod state {
            use super::{CascadeEngine, CascadeEngineId, CascadeSession, CascadeSessionId};
            use crate::prelude::*;
            #[myko_item]
            pub struct CascadeState {
                #[belongs_to(CascadeEngine)]
                pub engine_id: CascadeEngineId,
                #[belongs_to(CascadeSession)]
                pub session_id: CascadeSessionId,
            }
        }
        pub use state::*;
    }

    fn make_ctx() -> (MykoServerContext, Arc<StoreRegistry>) {
        let registry = Arc::new(StoreRegistry::new());
        let ctx = MykoServerContext::new(
            Uuid::new_v4(),
            registry.clone(),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(PersisterRouter::default()),
            Arc::new(SearchIndex::new()),
            crate::server::MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        );
        (ctx, registry)
    }

    fn make_node(id: &str, parent_id: &str) -> CascadeNode {
        CascadeNode {
            id: id.into(),
            parent_id: parent_id.into(),
            name: format!("node-{id}"),
        }
    }

    #[test]
    #[allow(
        clippy::panic_in_result_fn,
        reason = "assertions report regression failures in this test"
    )]
    fn unchanged_parent_preserves_index_entry_then_reparent_and_detach_update_both_sides()
    -> Result<(), Box<dyn std::error::Error>> {
        fn parent(item: &dyn std::any::Any) -> Option<Arc<str>> {
            let node = item.downcast_ref::<CascadeNode>()?;
            (!node.parent_id.0.is_empty()).then(|| node.parent_id.0.clone())
        }
        let manager = super::LinkIndex::default();
        let lookup = super::Link {
            id: u64::MAX,
            kind: "CascadeNode",
            target: "CascadeNode",
            names: super::Names::One(parent),
        };
        let child: Arc<str> = "index-child".into();
        let index = |node: CascadeNode| {
            let item: Arc<dyn crate::item::AnyItem> = Arc::new(node);
            manager.insert(&lookup, &item);
        };
        let indexed_parent = || {
            manager.names_by_row.get(&lookup.id).and_then(|rows| {
                rows.get(&child)
                    .and_then(|entry| entry.value().first().cloned())
            })
        };
        let children = |parent: &str| manager.naming(&lookup, std::iter::once(Arc::from(parent)));
        index(make_node("index-child", "old-parent"));
        let original = indexed_parent().ok_or("missing initial parent index")?;
        for change in 0..128 {
            let mut node = make_node("index-child", "old-parent");
            node.name = format!("changed-{change}");
            index(node);
        }
        let after = indexed_parent().ok_or("missing unchanged parent index")?;
        assert!(
            Arc::ptr_eq(&original, &after),
            "payload updates must retain the existing FK entry"
        );
        assert!(children("old-parent").contains(&child));
        index(make_node("index-child", "new-parent"));
        assert_eq!(indexed_parent().as_deref(), Some("new-parent"));
        assert!(children("old-parent").is_empty());
        assert!(children("new-parent").contains(&child));
        index(make_node("index-child", ""));
        assert!(indexed_parent().is_none());
        assert!(children("new-parent").is_empty());
        Ok(())
    }

    fn exists(registry: &StoreRegistry, id: &str) -> bool {
        registry
            .get("CascadeNode")
            .and_then(|store| store.get(&Arc::<str>::from(id)).materialize().get())
            .is_some()
    }

    /// A 3-level `belongs_to` chain: deleting the root removes the child *and*
    /// the grandchild at runtime. The grandchild regressed before Fix #1.
    #[test]
    fn del_cascade_descends_to_grandchildren() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();

        // root <- branch <- leaf
        assert!(ctx.set(&make_node("root", "")).is_ok());
        assert!(ctx.set(&make_node("branch", "root")).is_ok());
        assert!(ctx.set(&make_node("leaf", "branch")).is_ok());

        assert!(exists(&registry, "root"));
        assert!(exists(&registry, "branch"));
        assert!(exists(&registry, "leaf"));

        assert!(ctx.del(&make_node("root", "")).is_ok());

        assert!(!exists(&registry, "root"), "root deleted");
        assert!(!exists(&registry, "branch"), "direct child deleted");
        assert!(
            !exists(&registry, "leaf"),
            "grandchild deleted at runtime (Fix #1)"
        );
    }

    #[test]
    fn del_cascade_deletes_hydrated_children_after_first_live_write() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();
        let root = make_node("hydrated-root", "hydrated-root");
        let child = make_node("hydrated-child", "hydrated-root");
        // NOTE(ts): Snapshot hydration fills stores without replaying live
        // relationship effects. The first live write must not mark a partial
        // reverse index as complete and hide the hydrated children.
        let store = registry.get_or_create("CascadeNode");
        store.insert(root.id.0.clone(), Arc::new(root.clone()));
        store.insert(child.id.0.clone(), Arc::new(child));
        assert!(ctx.set(&make_node("unrelated", "unrelated")).is_ok());
        assert!(ctx.del(&root).is_ok());
        assert!(!exists(&registry, "hydrated-root"));
        assert!(
            !exists(&registry, "hydrated-child"),
            "hydrated child must cascade after an unrelated live write"
        );
        assert!(exists(&registry, "unrelated"));
    }

    #[test]
    fn hydrated_multi_parent_state_cascades_when_session_is_deleted() {
        use self::multi_parent::{CascadeEngine, CascadeSession, CascadeState};
        use crate::item::Eventable;

        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();
        let session = CascadeSession {
            id: "session".into(),
            name: "Session".into(),
        };
        let engine = CascadeEngine {
            id: "engine".into(),
            name: "Engine".into(),
        };
        let state = CascadeState {
            id: "state".into(),
            engine_id: engine.id.clone(),
            session_id: session.id.clone(),
        };
        registry
            .get_or_create(CascadeSession::ENTITY_NAME_STATIC)
            .insert(session.id.0.clone(), Arc::new(session.clone()));
        registry
            .get_or_create(CascadeEngine::ENTITY_NAME_STATIC)
            .insert(engine.id.0.clone(), Arc::new(engine.clone()));
        registry
            .get_or_create(CascadeState::ENTITY_NAME_STATIC)
            .insert(state.id.0.clone(), Arc::new(state.clone()));
        let other_session = CascadeSession {
            id: "other-session".into(),
            name: "Other".into(),
        };
        assert!(ctx.set(&other_session).is_ok());
        let other_state = CascadeState {
            id: "other-state".into(),
            engine_id: engine.id.clone(),
            session_id: other_session.id,
        };
        assert!(ctx.set(&other_state).is_ok());
        assert!(ctx.del(&session).is_ok());
        let states = registry.get_or_create(CascadeState::ENTITY_NAME_STATIC);
        assert!(states.get_value(&state.id.0).is_none());
        assert!(states.get_value(&other_state.id.0).is_some());
        assert!(
            registry
                .get_or_create(CascadeEngine::ENTITY_NAME_STATIC)
                .get_value(&engine.id.0)
                .is_some()
        );
    }

    /// Regression test: causal cascade work is queued rather than recursively
    /// joining the root's still-open Hyphae batch. Every level must retain its
    /// own observable diff on the same store.
    #[test]
    fn del_cascade_recursion_does_not_drop_earlier_diffs_in_same_store() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();

        assert!(ctx.set(&make_node("root", "")).is_ok());
        assert!(ctx.set(&make_node("branch", "root")).is_ok());
        assert!(ctx.set(&make_node("leaf", "branch")).is_ok());
        assert!(ctx.set(&make_node("island", "")).is_ok());

        let store = registry.get_or_create("CascadeNode");
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_for_closure = seen.clone();
        let _guard = store.subscribe_diffs(move |diff| {
            seen_for_closure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("{diff:?}"));
        });
        // subscribe_diffs replays the current snapshot synchronously on
        // subscribe -- drop that so only diffs from the batch below count.
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        // One wire batch: an unrelated standalone delete (island) alongside
        // root's delete, which cascades to branch then leaf -- three
        // distinct mutations to the *same* CascadeNode store triggered by
        // one top-level call.
        let root_item: Arc<dyn crate::core::item::AnyItem> = Arc::new(make_node("root", ""));
        let island_item: Arc<dyn crate::core::item::AnyItem> = Arc::new(make_node("island", ""));
        assert!(ctx.batch_del_dyn(&[root_item, island_item]).is_ok());

        assert!(!exists(&registry, "root"));
        assert!(!exists(&registry, "branch"), "direct child deleted");
        assert!(!exists(&registry, "leaf"), "grandchild deleted");
        assert!(!exists(&registry, "island"));

        let causal = ctx.causal_diagnostics();
        assert!(causal.derived_mutations >= 2);
        assert!(causal.max_observed_depth >= 2);

        let seen = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            seen.len(),
            3,
            "expected 3 separate diffs (root+island reduce, branch cascade, leaf cascade), not coalesced: {:?}",
            *seen
        );
        drop(seen);
    }

    /// A 2-cycle (a.parent = b, b.parent = a): the cascade must converge. The
    /// store-as-visited-set guarantees it — the second visit finds nothing.
    #[test]
    fn del_cascade_terminates_on_cycle() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();

        assert!(ctx.set(&make_node("a", "b")).is_ok());
        assert!(ctx.set(&make_node("b", "a")).is_ok());

        assert!(ctx.del(&make_node("a", "b")).is_ok());

        assert!(!exists(&registry, "a"), "a deleted");
        assert!(
            !exists(&registry, "b"),
            "b deleted via the cycle, then terminated"
        );
        let causal = ctx.causal_diagnostics();
        assert!(causal.derived_mutations >= 1);
        assert_eq!(causal.budget_exhaustions, 0);
    }

    #[test]
    fn causal_depth_budget_stops_a_partial_cascade_without_rollback() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();
        assert!(ctx.set(&make_node("root", "")).is_ok());
        assert!(ctx.set(&make_node("branch", "root")).is_ok());
        assert!(ctx.set(&make_node("leaf", "branch")).is_ok());
        ctx.set_causal_limits(CausalLimits {
            max_depth: 1,
            max_derived_mutations: 100,
        });

        let result = ctx.del(&make_node("root", ""));
        assert!(result.is_err(), "depth-two leaf cascade must be bounded");
        let Err(error) = result else { return };
        assert!(error.message.contains("exceeded max depth 1"));
        assert!(!exists(&registry, "root"), "accepted root DEL is retained");
        assert!(
            !exists(&registry, "branch"),
            "accepted depth-one DEL is retained"
        );
        assert!(
            exists(&registry, "leaf"),
            "unscheduled depth-two DEL remains"
        );
        assert_eq!(ctx.causal_diagnostics().budget_exhaustions, 1);
    }
}

#[cfg(test)]
mod ensure_for_cascade_tests {
    //! `#[ensure_for(X)]` delete-side cleanup. Regression coverage for the
    //! orphan-accumulation bug reported against 4.24.2 (rship bead
    //! rship-e3f): `RelationshipManager::forward_del` handled `belongs_to`
    //! cascades and `owns_many` cleanup, but nothing ever revisited
    //! `ensure_for`-created entities when their dependency was deleted —
    //! `DeleteBindingNode` cascaded the node's `belongs_to` value correctly
    //! but left its `#[ensure_for(BindingNode)]` position behind forever
    //! (4,762 orphaned `BindingNodePosition`s accumulated on the rack, 516
    //! on sandbox, before this fix).

    use std::sync::{Arc, Barrier};

    use uuid::Uuid;

    use self::fixtures::{EnsuredDetail, EnsuredStatus, Node, NodePair, Parent};
    use crate::{
        core::item::AnyItem,
        search::SearchIndex,
        server::{
            HandlerRegistry, MykoServerContext, RelationshipManager, persister::PersisterRouter,
        },
        store::StoreRegistry,
        test_util::scheduler_test_serial,
    };

    // `#[myko_item]` re-imports hyphae traits at module scope, and two
    // invocations in the same module collide — each entity gets its own
    // submodule (mirrors `bench_entities::tree`/`compound_a`/`compound_b`).
    mod fixtures {
        pub use parent::{Parent, ParentId};
        mod parent {
            use crate::prelude::*;

            #[myko_item]
            pub struct Parent {
                pub name: String,
            }
        }

        pub use ensured_status::{EnsuredStatus, EnsuredStatusId};
        mod ensured_status {
            use super::{Parent, ParentId};
            use crate::prelude::*;

            #[myko_item]
            pub struct EnsuredStatus {
                #[ensure_for(Parent)]
                pub parent_id: ParentId,
            }
        }

        pub use ensured_detail::EnsuredDetail;
        mod ensured_detail {
            use super::{EnsuredStatus, EnsuredStatusId};
            use crate::prelude::*;

            #[myko_item]
            pub struct EnsuredDetail {
                #[ensure_for(EnsuredStatus)]
                pub status_id: EnsuredStatusId,
            }
        }

        pub use node::{Node, NodeId};
        mod node {
            use crate::prelude::*;

            #[myko_item]
            pub struct Node {
                pub name: String,
            }
        }

        pub use node_pair::NodePair;
        mod node_pair {
            use super::{Node, NodeId};
            use crate::prelude::*;

            #[myko_item]
            pub struct NodePair {
                #[ensure_for(Node)]
                pub left_id: NodeId,
                #[ensure_for(Node)]
                pub right_id: NodeId,
            }
        }
    }

    fn make_ctx() -> (MykoServerContext, Arc<StoreRegistry>) {
        let registry = Arc::new(StoreRegistry::new());
        let ctx = MykoServerContext::new(
            Uuid::new_v4(),
            registry.clone(),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(PersisterRouter::default()),
            Arc::new(SearchIndex::new()),
            crate::server::MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        );
        (ctx, registry)
    }

    fn make_parent(id: &str) -> Parent {
        Parent {
            id: id.into(),
            name: format!("parent-{id}"),
        }
    }

    /// Every `EnsuredStatus` row currently in the store whose
    /// `#[ensure_for(Parent)]` field points at `parent_id`. Scans rather than
    /// deriving the id: rows ensured before ids were derived keep random ids,
    /// and `RelationshipManager`'s own delete-side handler scans for that.
    fn ensured_statuses_for(registry: &StoreRegistry, parent_id: &str) -> Vec<Arc<str>> {
        let Some(store) = registry.get("EnsuredStatus") else {
            return Vec::new();
        };
        store
            .snapshot()
            .into_iter()
            .filter(|(_, item)| {
                item.as_any()
                    .downcast_ref::<EnsuredStatus>()
                    .is_some_and(|status| status.parent_id.as_ref() == parent_id)
            })
            .map(|(id, _)| id)
            .collect()
    }

    fn ensured_details_for(registry: &StoreRegistry, status_id: &str) -> Vec<Arc<str>> {
        let Some(store) = registry.get("EnsuredDetail") else {
            return Vec::new();
        };
        store
            .snapshot()
            .into_iter()
            .filter(|(_, item)| {
                item.as_any()
                    .downcast_ref::<EnsuredDetail>()
                    .is_some_and(|detail| detail.status_id.as_ref() == status_id)
            })
            .map(|(id, _)| id)
            .collect()
    }

    fn node_pairs(registry: &StoreRegistry) -> Vec<Arc<NodePair>> {
        registry
            .get("NodePair")
            .map(|store| {
                store
                    .snapshot()
                    .into_iter()
                    .filter_map(|(_, item)| item.as_any().downcast_ref::<NodePair>().cloned())
                    .map(Arc::new)
                    .collect()
            })
            .unwrap_or_default()
    }

    mod startup_tests;

    /// A context on its own store, host and saga sink, as one service on a
    /// shared log sees it; `persisted` counts what it writes to the log.
    fn service() -> (
        MykoServerContext,
        Arc<StoreRegistry>,
        flume::Receiver<crate::server::SagaEvent>,
        Arc<CountingPersister>,
    ) {
        let registry = Arc::new(StoreRegistry::new());
        let (sink, sagas) = flume::unbounded();
        let persisted = Arc::new(CountingPersister::default());
        let mut persisters = PersisterRouter::default();
        persisters.set_default(Some(persisted.clone()));
        let ctx = MykoServerContext::new(
            Uuid::new_v4(),
            registry.clone(),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(persisters),
            Arc::new(SearchIndex::new()),
            crate::server::MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: Some(sink),
                history_replay: None,
            },
        );
        (ctx, registry, sagas, persisted)
    }

    #[derive(Default)]
    struct CountingPersister {
        events: std::sync::Mutex<Vec<crate::wire::MEvent>>,
    }

    impl CountingPersister {
        fn of_type(&self, entity_type: &str) -> usize {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|event| event.item_type.as_ref() == entity_type)
                .count()
        }
    }

    impl crate::server::Persister for CountingPersister {
        fn persist(&self, event: crate::wire::MEvent) -> Result<(), crate::server::PersistError> {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
            Ok(())
        }
    }

    fn logged_by(item: &Parent, host: &MykoServerContext) -> crate::wire::MEvent {
        let mut event = crate::wire::MEvent::from_item(
            item,
            crate::wire::MEventType::SET,
            &host.host_id.to_string(),
        );
        event.source_id = Some(host.host_id.to_string().into());
        event
    }

    #[test]
    fn services_on_a_shared_log_ensure_the_same_row() {
        let _serial = scheduler_test_serial();
        let (writer, writer_rows, _, _) = service();
        let (reader, reader_rows, _, _) = service();
        let parent = make_parent("p1");

        assert!(writer.set(&parent).is_ok());
        reader.apply_logged(&logged_by(&parent, &writer));

        let written = ensured_statuses_for(&writer_rows, "p1");
        assert_eq!(written.len(), 1);
        assert_eq!(ensured_statuses_for(&reader_rows, "p1"), written);
    }

    #[test]
    fn a_logged_event_reaches_sagas_and_is_not_written_back() {
        let _serial = scheduler_test_serial();
        let (writer, _, _, _) = service();
        let (reader, reader_rows, sagas, persisted) = service();
        let parent = make_parent("p1");

        let logged = logged_by(&parent, &writer);
        reader.apply_logged(&logged);

        assert!(
            reader_rows
                .get("Parent")
                .is_some_and(|store| store.get_value(&"p1".into()).is_some())
        );
        let delivered: Vec<_> = sagas
            .try_iter()
            .filter(|event| event.item_type.as_ref() == "Parent")
            .collect();
        assert_eq!(delivered.len(), 1);
        // Sagas see the event as its writer wrote it, not as this host's own.
        assert!(
            delivered
                .iter()
                .all(|event| event.source_id == logged.source_id && event.tx == logged.tx)
        );
        assert_eq!(persisted.of_type("Parent"), 0);
        // The cascade it ran is this service's own write.
        assert_eq!(persisted.of_type("EnsuredStatus"), 1);
    }

    #[test]
    fn a_service_skips_its_own_logged_events() {
        let _serial = scheduler_test_serial();
        let (ctx, _, sagas, persisted) = service();
        let parent = make_parent("p1");

        ctx.apply_logged(&logged_by(&parent, &ctx));

        assert_eq!(sagas.try_iter().count(), 0);
        assert_eq!(persisted.of_type("EnsuredStatus"), 0);
    }

    #[test]
    fn startup_initialization_enforces_recursive_ensure_chain() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();
        let parent: Arc<dyn AnyItem> = Arc::new(make_parent("p1"));
        registry.get_or_create("Parent").insert("p1".into(), parent);

        assert!(RelationshipManager::new().establish_relations(&ctx).is_ok());
        let statuses = ensured_statuses_for(&registry, "p1");
        assert_eq!(statuses.len(), 1);
        let status_id = statuses.first().cloned().unwrap_or_default();
        assert_eq!(ensured_details_for(&registry, &status_id).len(), 1);
    }

    #[test]
    fn concurrent_dependency_sets_create_one_recursive_ensure_chain() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();
        let barrier = Arc::new(Barrier::new(8));

        std::thread::scope(|scope| {
            for _ in 0..8 {
                let barrier = barrier.clone();
                let ctx = &ctx;
                scope.spawn(move || {
                    barrier.wait();
                    assert!(ctx.set(&make_parent("p1")).is_ok());
                });
            }
        });

        let statuses = ensured_statuses_for(&registry, "p1");
        assert_eq!(statuses.len(), 1);
        let status_id = statuses.first().cloned().unwrap_or_default();
        assert_eq!(ensured_details_for(&registry, &status_id).len(), 1);
    }

    #[test]
    fn repeated_dependency_type_enforces_every_cartesian_axis() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();
        let node = |id: &str| Node {
            id: id.into(),
            name: id.to_owned(),
        };

        assert!(ctx.set(&node("n1")).is_ok());
        assert!(ctx.set(&node("n2")).is_ok());
        assert_eq!(node_pairs(&registry).len(), 4);

        assert!(ctx.del(&node("n2")).is_ok());
        let remaining = node_pairs(&registry);
        assert_eq!(remaining.len(), 1);
        assert!(
            remaining
                .iter()
                .all(|pair| { pair.left_id.as_ref() == "n1" && pair.right_id.as_ref() == "n1" })
        );
    }

    #[test]
    fn ensure_for_relationships_are_enforced_transitively() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();

        assert!(ctx.set(&make_parent("p1")).is_ok());
        let statuses = ensured_statuses_for(&registry, "p1");
        assert_eq!(statuses.len(), 1, "first ensure_for level must exist");
        let status_id = statuses.first().cloned().unwrap_or_default();
        assert_eq!(
            ensured_details_for(&registry, &status_id).len(),
            1,
            "an ensured entity must trigger ensure_for relationships that depend on it"
        );

        assert!(ctx.del(&make_parent("p1")).is_ok());
        assert!(ensured_statuses_for(&registry, "p1").is_empty());
        assert!(
            ensured_details_for(&registry, &status_id).is_empty(),
            "recursive enforcement must also remove entities ensured for a cascade-deleted dependency"
        );
    }

    #[test]
    fn del_of_dependency_deletes_its_ensured_entity() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();

        assert!(ctx.set(&make_parent("p1")).is_ok());
        assert_eq!(
            ensured_statuses_for(&registry, "p1").len(),
            1,
            "ensure_for auto-created exactly one EnsuredStatus for p1"
        );

        assert!(ctx.del(&make_parent("p1")).is_ok());

        assert!(
            ensured_statuses_for(&registry, "p1").is_empty(),
            "EnsuredStatus for a deleted dependency must not be orphaned"
        );
    }

    #[test]
    fn batch_del_of_dependencies_deletes_their_ensured_entities() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();

        assert!(ctx.set(&make_parent("p1")).is_ok());
        assert!(ctx.set(&make_parent("p2")).is_ok());
        assert_eq!(ensured_statuses_for(&registry, "p1").len(), 1);
        assert_eq!(ensured_statuses_for(&registry, "p2").len(), 1);

        let p1: Arc<dyn AnyItem> = Arc::new(make_parent("p1"));
        let p2: Arc<dyn AnyItem> = Arc::new(make_parent("p2"));
        assert!(ctx.batch_del_dyn(&[p1, p2]).is_ok());

        assert!(ensured_statuses_for(&registry, "p1").is_empty());
        assert!(ensured_statuses_for(&registry, "p2").is_empty());
    }

    /// A dependency unrelated to `parent_id` must not lose its own
    /// `EnsuredStatus` — the delete-side cleanup must match by FK, not
    /// wipe every `EnsuredStatus` whenever any `Parent` is deleted.
    #[test]
    fn del_of_one_dependency_does_not_orphan_unrelated_ensured_entities() {
        let _serial = scheduler_test_serial();
        let (ctx, registry) = make_ctx();

        assert!(ctx.set(&make_parent("p1")).is_ok());
        assert!(ctx.set(&make_parent("p2")).is_ok());
        assert_eq!(ensured_statuses_for(&registry, "p1").len(), 1);
        assert_eq!(ensured_statuses_for(&registry, "p2").len(), 1);

        assert!(ctx.del(&make_parent("p1")).is_ok());

        assert!(ensured_statuses_for(&registry, "p1").is_empty());
        assert_eq!(
            ensured_statuses_for(&registry, "p2").len(),
            1,
            "p2's EnsuredStatus must survive p1's deletion"
        );
    }
}
