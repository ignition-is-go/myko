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
    collections::{BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
};

use dashmap::DashMap;
use hyphae::{Gettable, Materialize};
use tracing::{debug, info, trace};

use super::{MykoServerContext, persister::PersistError};
use crate::{
    core::item::AnyItem,
    relationship::{
        ArrayExtractor, ArrayRemover, EnsureForDependency, EntityFactory, FkExtractor, Relation,
        iter_relations,
    },
    wire::MEventType,
};

type EnsureForReservation = (&'static str, Vec<Arc<str>>);

/// Lookup info for `BelongsTo` cascades
#[derive(Clone)]
struct BelongsToLookup {
    id: u64,
    local_type: &'static str,
    foreign_type: &'static str,
    extract_fk: FkExtractor,
}

/// Lookup info for `OwnsMany` cascades
#[derive(Clone)]
struct OwnsManyLookup {
    local_type: &'static str,
    foreign_type: &'static str,
    extract_ids: ArrayExtractor,
    remove_id: ArrayRemover,
}

/// Lookup info for `EnsureFor` cascades
#[derive(Clone)]
struct EnsureForLookup {
    local_type: &'static str,
    dependencies: Vec<EnsureForDependency>,
    make_entity: EntityFactory,
}

/// Reverse `belongs_to` indexes over one registry's stores, per lookup.
#[derive(Default)]
struct BelongsToIndex {
    /// `lookup_id` -> `parent_id` -> `child_ids`
    children_by_parent: DashMap<u64, DashMap<Arc<str>, BTreeSet<Arc<str>>>>,
    /// `lookup_id` -> `child_id` -> `parent_id`. A lookup is here once its
    /// index is built, or somebody builds it.
    parent_by_child: DashMap<u64, DashMap<Arc<str>, Arc<str>>>,
    /// The lookups whose index is built. Held while one is.
    built: Mutex<HashSet<u64>>,
}

impl BelongsToIndex {
    /// Whether a write must keep the index of `lookup` current.
    fn is_kept(&self, lookup: &BelongsToLookup) -> bool {
        self.parent_by_child.contains_key(&lookup.id)
    }

    /// Build the index of `lookup` from `store` unless it is built. Rows
    /// that reached the store without a cascade (hydration, replay, a moved
    /// row) are in it either way.
    ///
    /// Others write meanwhile. They keep the index current from before the
    /// store is read, and what they put there is newer than what is read.
    fn load(&self, store: &crate::store::EntityStore, lookup: &BelongsToLookup) {
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        if built.contains(&lookup.id) {
            return;
        }
        drop(self.children_by_parent.entry(lookup.id).or_default());
        drop(self.parent_by_child.entry(lookup.id).or_default());
        for (_, item) in store.snapshot() {
            let Some(parent_id) = (lookup.extract_fk)(item.as_any()) else {
                continue;
            };
            let child_id = item.id();
            let (Some(parent_by_child), Some(children_by_parent)) = (
                self.parent_by_child.get(&lookup.id),
                self.children_by_parent.get(&lookup.id),
            ) else {
                continue;
            };
            if let dashmap::Entry::Vacant(vacant) = parent_by_child.entry(child_id.clone()) {
                // Held until the child is in both, so nobody moves it between.
                let _child = vacant.insert(parent_id.clone());
                children_by_parent
                    .entry(parent_id)
                    .or_default()
                    .insert(child_id);
            }
        }
        built.insert(lookup.id);
    }

    fn children_of(&self, lookup: &BelongsToLookup, parent_id: &str) -> BTreeSet<Arc<str>> {
        self.children_by_parent
            .get(&lookup.id)
            .and_then(|parents| parents.get(parent_id).map(|children| children.clone()))
            .unwrap_or_default()
    }

    fn insert(&self, lookup: &BelongsToLookup, item: &Arc<dyn AnyItem>) {
        let child_id = item.id();
        let parent_id = (lookup.extract_fk)(item.as_any());
        // Payload-only SETs do not change relationship membership. Retain both
        // indexes rather than removing and rebuilding the same parent link.
        if let Some(parent_id) = &parent_id
            && self.parent_by_child.get(&lookup.id).is_some_and(|parents| {
                parents
                    .get(&child_id)
                    .is_some_and(|previous| previous.value() == parent_id)
            })
        {
            return;
        }
        self.remove(lookup, &child_id);
        let Some(parent_id) = parent_id else {
            return;
        };
        self.parent_by_child
            .entry(lookup.id)
            .or_default()
            .insert(child_id.clone(), parent_id.clone());
        self.children_by_parent
            .entry(lookup.id)
            .or_default()
            .entry(parent_id)
            .or_default()
            .insert(child_id);
    }

    fn remove(&self, lookup: &BelongsToLookup, child_id: &Arc<str>) {
        let Some(parent_map) = self.parent_by_child.get(&lookup.id) else {
            return;
        };
        let Some((_, parent_id)) = parent_map.remove(child_id) else {
            return;
        };
        let Some(children_by_parent) = self.children_by_parent.get(&lookup.id) else {
            return;
        };
        let emptied =
            children_by_parent
                .get_mut(parent_id.as_ref())
                .is_some_and(|mut child_ids| {
                    child_ids.remove(child_id);
                    child_ids.is_empty()
                });
        if emptied {
            children_by_parent.remove(parent_id.as_ref());
        }
    }
}

#[derive(Default)]
struct RelationshipTables {
    belongs_to_by_foreign: HashMap<&'static str, Vec<BelongsToLookup>>,
    belongs_to_by_local: HashMap<&'static str, Vec<BelongsToLookup>>,
    owns_many_by_local: HashMap<&'static str, Vec<OwnsManyLookup>>,
    owns_many_by_foreign: HashMap<&'static str, Vec<OwnsManyLookup>>,
    ensure_for_by_dependency: HashMap<&'static str, Vec<EnsureForLookup>>,
    next_belongs_to_id: u64,
}

impl RelationshipTables {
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
                ..
            } => self.register_owns_many(local_type, foreign_type, *extract_ids, *remove_id),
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
        self.next_belongs_to_id = self.next_belongs_to_id.saturating_add(1);
        let lookup = BelongsToLookup {
            id: self.next_belongs_to_id,
            local_type,
            foreign_type,
            extract_fk,
        };
        self.belongs_to_by_foreign
            .entry(foreign_type)
            .or_default()
            .push(lookup.clone());
        self.belongs_to_by_local
            .entry(local_type)
            .or_default()
            .push(lookup);
    }

    fn register_owns_many(
        &mut self,
        local_type: &'static str,
        foreign_type: &'static str,
        extract_ids: ArrayExtractor,
        remove_id: ArrayRemover,
    ) {
        trace!("RelationshipManager: Registered OwnsMany {local_type} ->> {foreign_type}");
        let lookup = OwnsManyLookup {
            local_type,
            foreign_type,
            extract_ids,
            remove_id,
        };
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
        let dependencies = dependencies.to_vec();
        let mut indexed_types = HashSet::new();
        for dependency in &dependencies {
            if !indexed_types.insert(dependency.foreign_type) {
                continue;
            }
            self.ensure_for_by_dependency
                .entry(dependency.foreign_type)
                .or_default()
                .push(EnsureForLookup {
                    local_type,
                    dependencies: dependencies.clone(),
                    make_entity,
                });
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
    belongs_to_by_foreign: HashMap<&'static str, Vec<BelongsToLookup>>,

    /// `BelongsTo` relations indexed by `local_type` (the child type)
    /// Used for orphan cleanup on startup
    belongs_to_by_local: HashMap<&'static str, Vec<BelongsToLookup>>,

    /// `OwnsMany` relations indexed by `local_type` (the parent type)
    /// When a parent is deleted, delete all owned children
    owns_many_by_local: HashMap<&'static str, Vec<OwnsManyLookup>>,

    /// `OwnsMany` relations indexed by `foreign_type` (the child type)
    /// When a child is deleted, update parent arrays
    owns_many_by_foreign: HashMap<&'static str, Vec<OwnsManyLookup>>,

    /// `EnsureFor` relations indexed by their dependency types
    /// When a dependency entity is created, ensure derived entities exist
    ensure_for_by_dependency: HashMap<&'static str, Vec<EnsureForLookup>>,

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
                        .is_some_and(|lookups| lookups.iter().any(|lookup| to(lookup.local_type)))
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
    /// Handles:
    /// - `BelongsTo` cascade deletes (parent deleted → delete children)
    /// - `OwnsMany` parent deletes (parent deleted → delete owned children)
    /// - `OwnsMany` child deletes (child deleted → update parent arrays)
    /// - `EnsureFor` cascade deletes (dependency deleted → delete derived entities)
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn forward_del(
        &self,
        item: Arc<dyn AnyItem>,
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        // Handle BelongsTo cascades (parent deleted → delete children)
        self.handle_belongs_to_cascade(&item, ctx)?;

        // Handle OwnsMany parent deleted → delete owned children
        self.handle_owns_many_parent_delete(&item, ctx)?;

        // Handle OwnsMany child deleted → update parent arrays
        self.handle_owns_many_child_delete(&item, ctx)?;

        // Handle EnsureFor dependency deleted → delete derived entities
        self.handle_ensure_for_delete(&item, ctx)?;

        drop(item);
        Ok(())
    }

    /// Forward a batch of DEL events for relationship processing.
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
        if items.is_empty() {
            return Ok(());
        }

        self.handle_belongs_to_cascade_batch(items, ctx)?;
        self.handle_owns_many_parent_delete_batch(items, ctx)?;
        self.handle_ensure_for_delete_batch(items, ctx)?;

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
    // Cascade handlers
    // ─────────────────────────────────────────────────────────────────────────────

    /// Handle `BelongsTo` cascades: when a parent is deleted, delete all children
    fn handle_belongs_to_cascade(
        &self,
        item: &Arc<dyn AnyItem>,
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let item_type = item.entity_type();
        let Some(lookups) = self.belongs_to_by_foreign.get(item_type) else {
            return Ok(());
        };

        let parent_id = item.id();

        for lookup in lookups
            .iter()
            .filter(|lookup| ctx.stores_here(lookup.local_type))
        {
            // Find children whose FK matches the deleted parent ID using extractor
            let mut children = Self::find_children_by_fk(ctx, lookup, &parent_id);
            let with = Some((item_type, &*parent_id));
            children.retain(|child| ctx.goes_along(with, (lookup.local_type, &child.id())));
            if children.is_empty() {
                continue;
            }

            trace!(
                "RelationshipManager: Cascade delete batch {} count={} (parent {} deleted)",
                lookup.local_type,
                children.len(),
                parent_id
            );
            Self::publish_del_cascade_batch(ctx, &children)?;
        }

        Ok(())
    }

    fn handle_belongs_to_cascade_batch(
        &self,
        items: &[Arc<dyn AnyItem>],
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let Some(first) = items.first() else {
            return Ok(());
        };
        let item_type = first.entity_type();
        let Some(lookups) = self.belongs_to_by_foreign.get(item_type) else {
            return Ok(());
        };

        let parent_ids: Vec<Arc<str>> = items.iter().map(|item| item.id()).collect();

        for lookup in lookups
            .iter()
            .filter(|lookup| ctx.stores_here(lookup.local_type))
        {
            let mut children_by_id: HashMap<Arc<str>, Arc<dyn AnyItem>> = HashMap::new();
            for parent_id in &parent_ids {
                let with = Some((item_type, &**parent_id));
                for child in Self::find_children_by_fk(ctx, lookup, parent_id) {
                    if !ctx.goes_along(with, (lookup.local_type, &child.id())) {
                        continue;
                    }
                    children_by_id.entry(child.id()).or_insert(child);
                }
            }

            if children_by_id.is_empty() {
                continue;
            }

            let children: Vec<_> = children_by_id.into_values().collect();
            trace!(
                "RelationshipManager: Cascade delete batch {} count={} ({} parents deleted)",
                lookup.local_type,
                children.len(),
                parent_ids.len()
            );
            Self::publish_del_cascade_batch(ctx, &children)?;
        }

        Ok(())
    }

    /// Find children whose FK matches a given parent ID
    fn find_children_by_fk(
        ctx: &MykoServerContext,
        lookup: &BelongsToLookup,
        parent_id: &str,
    ) -> Vec<Arc<dyn AnyItem>> {
        let store = ctx.registry.get_or_create(lookup.local_type);
        if let Some(index) = Self::belongs_to_index(ctx, lookup) {
            index.load(&store, lookup);
            return index
                .children_of(lookup, parent_id)
                .iter()
                .filter_map(|child_id| store.get_value(child_id))
                .collect();
        }
        store
            .entries()
            .materialize()
            .get()
            .into_iter()
            .filter(|(_, item)| {
                (lookup.extract_fk)(item.as_any()).is_some_and(|fk| fk.as_ref() == parent_id)
            })
            .map(|(_, item)| item)
            .collect()
    }

    /// The reverse index of `lookup`, kept by the registry that owns the
    /// child type's store: one per partition for a partitioned child.
    fn belongs_to_index(
        ctx: &MykoServerContext,
        lookup: &BelongsToLookup,
    ) -> Option<Arc<BelongsToIndex>> {
        ctx.registry.owner(lookup.local_type).relation_index()
    }

    /// Keep the reverse indexes current for rows that reached `ctx`'s stores,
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
        let Some(lookups) = self.belongs_to_by_local.get(first.entity_type()) else {
            return;
        };
        for lookup in lookups {
            let Some(index) = Self::belongs_to_index(ctx, lookup) else {
                continue;
            };
            if !index.is_kept(lookup) {
                continue;
            }
            for item in items {
                match change {
                    MEventType::SET => index.insert(lookup, item),
                    MEventType::DEL => index.remove(lookup, &item.id()),
                }
            }
        }
    }

    /// Handle `OwnsMany` parent delete: delete all owned children
    fn handle_owns_many_parent_delete(
        &self,
        item: &Arc<dyn AnyItem>,
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let item_type = item.entity_type();
        let Some(lookups) = self.owns_many_by_local.get(item_type) else {
            return Ok(());
        };

        for lookup in lookups
            .iter()
            .filter(|lookup| ctx.stores_here(lookup.foreign_type))
        {
            // Extract child IDs using the typed extractor
            let Some(child_ids) = (lookup.extract_ids)(item.as_any()) else {
                continue;
            };

            if child_ids.is_empty() {
                continue;
            }

            let mut children = Vec::new();
            let parent_id = item.id();
            for child_id in &child_ids {
                if ctx.goes_along(
                    Some((item_type, &parent_id)),
                    (lookup.foreign_type, child_id),
                ) && let Some(child) = Self::get_by_id(ctx, lookup.foreign_type, child_id)
                {
                    children.push(child);
                }
            }

            if children.is_empty() {
                continue;
            }

            trace!(
                "RelationshipManager: Cascade delete owned batch {} count={}",
                lookup.foreign_type,
                children.len()
            );
            Self::publish_del_cascade_batch(ctx, &children)?;
        }

        Ok(())
    }

    fn handle_owns_many_parent_delete_batch(
        &self,
        items: &[Arc<dyn AnyItem>],
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let Some(first) = items.first() else {
            return Ok(());
        };
        let item_type = first.entity_type();
        let Some(lookups) = self.owns_many_by_local.get(item_type) else {
            return Ok(());
        };

        for lookup in lookups
            .iter()
            .filter(|lookup| ctx.stores_here(lookup.foreign_type))
        {
            let mut child_ids = BTreeSet::new();
            for item in items {
                if let Some(ids) = (lookup.extract_ids)(item.as_any()) {
                    let parent_id = item.id();
                    let with = Some((item_type, &*parent_id));
                    let ids = ids.into_iter();
                    child_ids
                        .extend(ids.filter(|id| ctx.goes_along(with, (lookup.foreign_type, id))));
                }
            }

            if child_ids.is_empty() {
                continue;
            }

            let mut children = Vec::new();
            for child_id in &child_ids {
                if let Some(child) = Self::get_by_id(ctx, lookup.foreign_type, child_id) {
                    children.push(child);
                }
            }

            if children.is_empty() {
                continue;
            }

            trace!(
                "RelationshipManager: Cascade delete owned batch {} count={} ({} parents deleted)",
                lookup.foreign_type,
                children.len(),
                items.len()
            );
            Self::publish_del_cascade_batch(ctx, &children)?;
        }

        Ok(())
    }

    /// Handle `OwnsMany` child delete: remove child ID from parent arrays
    fn handle_owns_many_child_delete(
        &self,
        item: &Arc<dyn AnyItem>,
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let item_type = item.entity_type();
        let Some(lookups) = self.owns_many_by_foreign.get(item_type) else {
            return Ok(());
        };

        let child_id = item.id();

        for lookup in lookups
            .iter()
            .filter(|lookup| ctx.stores_here(lookup.local_type))
        {
            // Find parents that contain this child ID using extract_ids
            let parents = Self::find_parents_containing(ctx, lookup, &child_id);
            let mut updates = Vec::new();

            for parent_item in parents {
                let parent = (lookup.local_type, &*parent_item.id());
                if !ctx.goes_along(Some((item_type, &child_id)), parent) {
                    continue;
                }
                // Use the remove_id extractor to get updated parent as Value
                if let Some(updated_parent) = (lookup.remove_id)(parent_item.as_any(), &child_id) {
                    trace!(
                        "RelationshipManager: Updating {} {} to remove child {}",
                        lookup.local_type,
                        parent_item.id(),
                        child_id
                    );
                    updates.push(updated_parent);
                }
            }

            if !updates.is_empty() {
                Self::publish_relationship_fixup_batch(ctx, &updates)?;
            }
        }

        Ok(())
    }

    /// Find parents whose owned array contains a given child ID
    fn find_parents_containing(
        ctx: &MykoServerContext,
        lookup: &OwnsManyLookup,
        child_id: &str,
    ) -> Vec<Arc<dyn AnyItem>> {
        let store = ctx.registry.get_or_create(lookup.local_type);
        store
            .entries()
            .materialize()
            .get()
            .into_iter()
            .filter(|(_, item)| {
                (lookup.extract_ids)(item.as_any())
                    .is_some_and(|ids| ids.iter().any(|id| id.as_ref() == child_id))
            })
            .map(|(_, item)| item)
            .collect()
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
                        || Self::missing_combinations(ctx, lookup, item.entity_type(), &written)
                            .iter()
                            .any(|combo| ctx.takes_ensured((lookup.make_entity)(combo).as_ref()))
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
        // A shared row goes with those that it names, and has to be under their
        // root. The store says whether it can be.
        if !ctx.takes_ensured(entity.as_ref()) {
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
        // the caller's snapshot and this reservation.
        let store = ctx.registry.get_or_create(lookup.local_type);
        let mut exists = false;
        store.for_each(|_, item| {
            exists = exists
                || lookup
                    .dependencies
                    .iter()
                    .zip(combo)
                    .all(|(dependency, expected)| {
                        (dependency.extract_fk)(item.as_any()).is_some_and(|fk| fk == *expected)
                    });
        });
        if exists {
            self.ensure_for_in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&reservation);
            Ok(false)
        } else {
            trace!(
                "RelationshipManager: Creating ensured {} for {:?}",
                lookup.local_type, combo
            );
            let result = Self::publish_set_cascade(ctx, lookup.local_type, entity);
            if result.is_err() {
                self.ensure_for_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&reservation);
            }
            result.map(|()| true)
        }
    }

    /// Handle `EnsureFor`: when a dependency entity is deleted, delete the
    /// entities that were auto-created for it — symmetric with
    /// `handle_ensure_for`'s create-if-missing on the SET side. Without
    /// this, `#[ensure_for(X)]`-created entities are orphaned forever once
    /// `X` is deleted (they're never revisited by any other cascade path).
    fn handle_ensure_for_delete(
        &self,
        item: &Arc<dyn AnyItem>,
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        self.handle_ensure_for_delete_batch(std::slice::from_ref(item), ctx)
    }

    fn handle_ensure_for_delete_batch(
        &self,
        items: &[Arc<dyn AnyItem>],
        ctx: &MykoServerContext,
    ) -> Result<(), PersistError> {
        let Some(first) = items.first() else {
            return Ok(());
        };
        let item_type = first.entity_type();
        let Some(lookups) = self.ensure_for_by_dependency.get(item_type) else {
            return Ok(());
        };

        let dep_ids: HashSet<Arc<str>> = items.iter().map(|item| item.id()).collect();

        for lookup in lookups
            .iter()
            .filter(|lookup| ctx.stores_here(lookup.local_type))
        {
            // A lookup can contain several fields targeting the same entity
            // type. Every matching extractor participates: deleting a dependency
            // must remove a Cartesian product when that ID appears on any axis.
            let dependencies: Vec<_> = lookup
                .dependencies
                .iter()
                .filter(|dep| dep.foreign_type == item_type)
                .collect();
            if dependencies.is_empty() {
                continue;
            }

            let orphaned = Self::find_ensure_for_children_by_dependencies(
                ctx,
                lookup,
                &dependencies,
                &dep_ids,
            );
            if orphaned.is_empty() {
                continue;
            }

            trace!(
                "RelationshipManager: EnsureFor cascade delete {} count={} ({} {} dependencies deleted)",
                lookup.local_type,
                orphaned.len(),
                dep_ids.len(),
                item_type
            );
            Self::publish_del_cascade_batch(ctx, &orphaned)?;
        }

        Ok(())
    }

    /// Scan `lookup.local_type`'s store for ensure_for-derived entities
    /// whose `dep`-extracted FK is one of `dep_ids`. Unlike `belongs_to`,
    /// there is no lazily-built reverse index for `ensure_for` — the
    /// created entity's id is a random UUID (`make_entity` in
    /// `handle_ensure_for`), not derivable from the dependency id, so a
    /// full-store scan is the only option here (same as `belongs_to`'s own
    /// fallback path when its index isn't loaded yet).
    fn find_ensure_for_children_by_dependencies(
        ctx: &MykoServerContext,
        lookup: &EnsureForLookup,
        dependencies: &[&EnsureForDependency],
        dep_ids: &HashSet<Arc<str>>,
    ) -> Vec<Arc<dyn AnyItem>> {
        let store = ctx.registry.get_or_create(lookup.local_type);
        store
            .entries()
            .materialize()
            .get()
            .into_iter()
            .filter(|(_, item)| {
                dependencies.iter().any(|dep| {
                    (dep.extract_fk)(item.as_any()).is_some_and(|fk| {
                        dep_ids.contains(&fk)
                            && ctx.goes_along(
                                Some((dep.foreign_type, &fk)),
                                (lookup.local_type, &item.id()),
                            )
                    })
                })
            })
            .map(|(_, item)| item)
            .collect()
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
    /// parent" case. A store that gets rows from other servers keeps such a
    /// child until it holds the removal of the parent
    /// ([`Persister::is_gone`](super::Persister::is_gone)): there the parent
    /// can come after the child. We deliberately do **not** delete such orphans eagerly on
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

            for lookup in lookups
                .iter()
                .filter(|lookup| ctx.stores_here(lookup.local_type))
            {
                // Get all parent IDs that exist. A child names a parent in
                // another partition only by mistake; it is left alone rather
                // than taken for an orphan.
                let parents = Self::get_all_parents(ctx, lookup.foreign_type);
                let parent_ids: HashSet<Arc<str>> = parents.iter().map(|p| p.id()).collect();

                trace!(
                    "RelationshipManager: {} -> {}: Found {} parents in store",
                    child_type,
                    lookup.foreign_type,
                    parents.len()
                );

                // Get all children and find orphans using typed extractor
                let children = Self::get_all_items(ctx, child_type);
                trace!(
                    "RelationshipManager: {} -> {}: Found {} children in store",
                    child_type,
                    lookup.foreign_type,
                    children.len()
                );

                let mut orphan_count = 0_u64;
                let mut valid_count = 0_u64;
                let mut no_fk_count = 0_u64;

                for child in &children {
                    // Use the typed extractor to get the FK value
                    if let Some(fk_value) = (lookup.extract_fk)(child.as_any()) {
                        if parent_ids.contains(&fk_value)
                            || ctx.exists_unloaded(lookup.foreign_type, &fk_value)
                        {
                            valid_count = valid_count.saturating_add(1);
                        } else if ctx.is_gone((lookup.foreign_type, &fk_value))
                            && ctx.goes_along(None, (child_type, &child.id()))
                        {
                            debug!(
                                "RelationshipManager: ORPHAN {} {} has FK '{}' but parent {} not found (have {} parent IDs)",
                                child_type,
                                child.id(),
                                fk_value,
                                lookup.foreign_type,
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
                    child_type, lookup.foreign_type, orphan_count, valid_count, no_fk_count
                );
            }
        }

        Ok(())
    }

    /// Cleanup orphaned children for `OwnsMany` relationships: children that
    /// no parent here names.
    ///
    /// A store that gets rows from other servers can lack the parent that
    /// names a child ([`Persister::can_come`](super::Persister::can_come)).
    /// Nothing says which parent named a child once the parent is not here, so
    /// no child of such a parent type is taken for an orphan at a start. A
    /// child whose parent was removed while this server did not see it stays.
    /// A removal that runs here takes its children as before.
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
                if ctx.can_come(parent_type) {
                    debug!(
                        "RelationshipManager: {} ->> {}: a parent can still come from another server, so no child is taken for an orphan",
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
                    if referenced_ids.contains(&child_id)
                        || !ctx.goes_along(None, (lookup.foreign_type, &child_id))
                    {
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

    /// Get an entity by ID
    fn get_by_id(ctx: &MykoServerContext, entity_type: &str, id: &str) -> Option<Arc<dyn AnyItem>> {
        let store = ctx.registry.get_or_create(entity_type);
        store.get_value(&id.into())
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
                make_entity: unused_entity_factory,
            });
        tables
            .ensure_for_by_dependency
            .entry("CycleB")
            .or_default()
            .push(EnsureForLookup {
                local_type: "CycleA",
                dependencies: Vec::new(),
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
        let manager = super::BelongsToIndex::default();
        let lookup = super::BelongsToLookup {
            id: u64::MAX,
            local_type: "CascadeNode",
            foreign_type: "CascadeNode",
            extract_fk: parent,
        };
        let child: Arc<str> = "index-child".into();
        let index = |node: CascadeNode| {
            let item: Arc<dyn crate::item::AnyItem> = Arc::new(node);
            manager.insert(&lookup, &item);
        };
        let indexed_parent = || {
            manager
                .parent_by_child
                .get(&lookup.id)
                .and_then(|parents| parents.get(&child).map(|entry| entry.value().clone()))
        };
        let children = |parent: &str| {
            manager
                .children_by_parent
                .get(&lookup.id)
                .and_then(|parents| parents.get(parent).map(|entry| entry.value().clone()))
                .unwrap_or_default()
        };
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
