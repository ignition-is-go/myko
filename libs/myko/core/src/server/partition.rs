//! Partitioned runtimes: several independent live runtimes in one server.
//!
//! # Model
//!
//! An application declares, in a [`PartitionSchema`], which entity types are
//! partitioned and how an item of each maps to a [`PartitionKey`]. Every other
//! type is shared.
//!
//! Shared data lives in the root scheduling domain. Each open partition owns a
//! child domain, and the store of a partitioned type exists once per
//! partition, inside that partition's domain. A partition reads shared data;
//! nothing reads a partition from root or from another partition. Hyphae
//! rejects such a dependency when it is built.
//!
//! [`MykoServerContext::partition`] returns the context of one partition. It
//! resolves a partitioned type to that partition's store and a shared type to
//! the root store, builds every query, view and report inside the partition's
//! domain, and caches them in caches of its own. Two partitions therefore
//! never share a cache entry or a compute gate.
//!
//! # What a partition promises about its rows
//!
//! A row of a partitioned type is one row, named by its type and id, and it is
//! in one place. While the partition that its route names is open, the row is
//! there and in no other partition. Else it waits outside all of them, and it
//! is there again when that partition opens. Opening, closing and moving change
//! the place of a row and never the row. Once the writes that were made are
//! applied, the open partitions show what a start would show, with the rows
//! that are for memory alone besides.
//!
//! One rule keeps this. The place of a row changes only while the row is held,
//! in the hold in which the write gets its place in the store, on every path: a
//! routed write, a removal by id, a replacement, a move, and a row that a log
//! or a peer brings. The server knows the place of every row, whether its
//! partition is open or not. What another partition still shows of the row is
//! taken out right after, on the thread that wrote. Only a write made from the
//! wave of a partition or of root leaves that to another thread.
//!
//! Rows that wait are in no store, so no removal of a shared row finds them.
//! An opening makes up for that. It applies the check of a start to the rows
//! that the partition starts with, before anybody can see them there: one that
//! belongs to a row that is not there is removed, in memory and on the disk,
//! and what belongs to it too. A routed row that waits is checked in the same
//! way before it comes to an open partition. A partition that opens again before
//! it has closed can still have written meanwhile, so all its rows are checked
//! once more behind what it had left to apply. The same is done with one that is
//! built again after a crash. While a log is read nothing is checked, since a
//! parent can be further on in it. The start does that once it is through, also
//! for the rows that wait.
//!
//! A rule finds the rows that are to go before it holds them. That can be a
//! check, the cascade of a parent or an owner that went, or the removal of the
//! row that opened the partition. A command can write such a row meanwhile. So
//! the row is judged again in the hold in which it is removed, as it is then
//! and wherever it is. It goes while it names something that is nowhere. One
//! whose owner went goes also while no owner lists it. Else it stays, and so
//! does what belongs to it. The command that set the removal off succeeds all
//! the same. A row that somebody removes by name is not judged.
//!
//! The end of a partition is not the end of its rows. But the row that opened
//! it is a row like any other. When that is removed, the rows that belong to
//! it by `belongs_to`, `ensure_for` or a cascading edge are removed as well,
//! and what these own, also when their partition is closed already. What the
//! partition still writes until it has closed goes in the same way. Rows with
//! no such relation wait until the partition opens again. Such removals are
//! logged and are a part of the command that set them off. They name no user
//! and no transaction, as all that a shared write derives in a partition. No
//! saga hears of a row that was removed while no partition showed it.
//!
//! # Writes
//!
//! A write through any context is routed by its item:
//!
//! - a shared item is applied in root, as it is without partitions;
//! - an item of a type declared with [`PartitionSchema::partition_by`] goes to
//!   the partition its key names, and is rejected when that partition is not
//!   open;
//! - an item of a type declared with [`PartitionSchema::route`] goes to the
//!   partition the application's resolver names. The resolver reads shared
//!   data. A row whose resolver names no open partition is held outside every
//!   domain, and enters a partition when one opens or the resolver's answer
//!   changes.
//!
//! A partition write runs on the writing thread, on the partition's own tick.
//! It takes no root lock and waits on no other partition.
//!
//! A call that writes shared and partition items applies the shared items
//! first. Its partition items then follow the shared write across the domain
//! boundary, so the partition applies them after it has applied that shared
//! write. A later write to the same partition waits until they are applied,
//! which keeps the partition's writes in the order they were made.
//!
//! Such a write is admitted or refused when it is made: a partition that is
//! closed by then, or a validator, refuses it with an error. Once admitted
//! it is applied, even when the partition closes before it arrives, because
//! the close waits behind every write the partition admitted.
//!
//! Every admitted write is recorded in the event log when it is admitted,
//! on the writer's path, whatever its placement: applied now, in transit,
//! or held. Placement only decides which store holds the row, and moving a
//! row records nothing.
//!
//! A partition applies its routed writes and moves one at a time in the
//! order they were admitted. The rows' locks are released before a write is
//! applied, so a wave the write runs may write the same rows again.
//!
//! A routed row whose write is in transit keeps that write in its
//! placement. A move re-sends it to the row's new partition, where it is
//! applied; the copy that reaches the old partition is skipped there.
//!
//! Data flows from shared into partitions only. A write made while a
//! partition's wave runs is refused when it would land in shared data or in
//! another partition. A write made while root's wave runs, keyed or routed,
//! reaches a partition behind that wave, and so does a move root's wave
//! makes.
//!
//! # Reads
//!
//! A reactive read of a partitioned type built on the root context sees no
//! rows. [`MykoServerContext::checked`] refuses such a build, and
//! [`MykoServerContext::subscription_context`] opens a client subscription
//! in the partition the application's hook names.
//!
//! A client's query of a partitioned type is never refused for want of a
//! partition: [`MykoServerContext::query_placement`] runs one the hook places
//! nowhere in every open partition, and the client receives the union.
//!
//! # Relationships
//!
//! A relationship runs where the rows it writes live. A shared write
//! derives its relationships in root for shared rows, and once in each open
//! partition, behind root's wave, for that partition's rows. A relation
//! between two partitioned types runs inside the partition of the write
//! that triggers it. A relation whose derived writes would flow from a
//! partition into shared data or across partitions is refused when the
//! schema is built.
//!
//! A write can reach a partition after a later write of the same row. It then
//! changes nothing there, and its relationships do not run either. So when a
//! row is removed and set again at the same moment, the rows that belong to it
//! can stay, in memory and on the disk alike, although the removal comes first
//! in the log. They stay as well when the row is back before they are removed.
//! Whoever needs them gone removes them too.
//!
//! What an admitted write derives is part of it: it is applied in its own
//! partition, even once that partition stopped admitting writes, and is
//! validated and recorded when it is applied, as any derived write is. Its
//! writer was answered by then, so a refusal there fails the partition:
//! every later write to it is refused with that error, and
//! [`MykoServerContext::partition_failure`] reports it.
//!
//! # Crash recovery
//!
//! A propagation panic closes only the affected child domain. The native
//! server automatically rebuilds it in a fresh domain, restores its latest
//! admitted state (including startup-loaded rows and writes still in transit),
//! restarts registered partition services and reopens watched client
//! subscriptions. Recovery does not persist or emit the restored rows again.
//!
//! What a shared write was still to derive in the failed partition is derived
//! in the one that replaces it. Nobody runs what else was left to do there. Its
//! rows are known without it, so it is let go, and the commands that it was a
//! part of end. They end too when no partition replaces the failed one.
//!
//! There are three automatic rebuild attempts, with exponential backoff. The
//! budget resets after 30 seconds of healthy operation, not on every rebuild,
//! so a repeatedly crashing service cannot create an endless restart loop.
//! After exhaustion, inspect [`MykoServerContext::partition_recovery`] and request
//! another bounded cycle with [`MykoServerContext::retry_partition`]. Writes are
//! refused while the current generation is failed. A close cancels recovery. A
//! partition that opens again starts with all its rows and a new budget.
//!
//! A partition can open again before it has applied all that it admitted before
//! it was closed. Then it goes on as it is, and its services run on.
//!
//! Retained local contexts and graph handles belong to the old generation;
//! reacquire the context with [`MykoServerContext::partition`] after recovery.
//! Use watched subscriptions and [`in_each_partition`](MykoServerContext::in_each_partition) services for automatic
//! rebinding. Refused derived writes are still reported as failures rather
//! than being silently retried as propagation crashes.
//!
//! # Sagas
//!
//! A saga hears of each write that memory showed, once it was shown. A write
//! that a later one passed on its way to a partition is stored and never shown,
//! so no saga hears of it, and no reader, index or relationship either. The
//! last write of a row is always heard. See [`saga`](crate::saga) for what that
//! means for the order.
//!
//! # Re-routing
//!
//! Each routed type keeps the placement of every row it has seen. A write to
//! one of the types the resolver reads re-resolves each placed row and moves
//! the rows whose partition changed. A move and a write of the same row
//! exclude each other, so a move carries the latest write. A row that is made
//! at the same moment as the row that routes it is noted before its route is
//! asked, so one of the two finds the other. A write whose row was removed by
//! its id while the route was asked asks once more.

use std::{
    cell::Cell as ThreadCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    thread::ThreadId,
};

use dashmap::DashMap;
use hyphae::{Cell, CellMutable, Mutable, SubscriptionGuard, Watchable, scheduler::Domain};
use parking_lot::{Condvar, Mutex, MutexGuard, RwLock};

use super::{
    MykoServerContext, OperationProvenance, context::Origin, pending_writes as pending,
    persister::PersistError, relationship_manager::Going, stored_answer::Operation,
};
use crate::{
    core::item::{AnyItem, Eventable},
    graph::EdgeApplyMode,
    request::RequestContext,
    store::StoreRegistry,
    wire::MEventType,
};

mod recovery;
pub use recovery::PartitionRecovery;
use recovery::Recovery;
mod transit;
pub(crate) use transit::{Arrival, Leaves, Transit};
mod whereabouts;
use whereabouts::{Later, Moves, Named, Whereabouts};

type Item = Arc<dyn AnyItem>;
type KeyOf = Arc<dyn Fn(&dyn AnyItem) -> Option<PartitionKey> + Send + Sync>;
type SubscriptionPartition = Arc<
    dyn Fn(&MykoServerContext, &RequestContext, &serde_json::Value) -> Option<PartitionKey>
        + Send
        + Sync,
>;
type Resolve = Arc<dyn Fn(&MykoServerContext, &dyn AnyItem) -> Option<PartitionKey> + Send + Sync>;
/// Keys naming what one row's route reads, or what one input write changes.
type DependencyKeys = Arc<dyn Fn(&dyn AnyItem) -> Vec<Arc<str>> + Send + Sync>;

/// A shared input of a route with dependencies, and the dependency keys a
/// write of one of its rows changes.
pub struct RouteInput {
    entity_type: &'static str,
    /// `None`: a write of this input re-resolves every row.
    affects: Option<DependencyKeys>,
}

impl RouteInput {
    /// The input type `I`, whose written row changes the keys `affects`
    /// returns.
    #[must_use]
    pub fn of<I: Eventable>(affects: impl Fn(&I) -> Vec<Arc<str>> + Send + Sync + 'static) -> Self {
        Self {
            entity_type: I::ENTITY_NAME_STATIC,
            affects: Some(Arc::new(move |item| {
                item.as_any()
                    .downcast_ref::<I>()
                    .map_or_else(Vec::new, &affects)
            })),
        }
    }

    /// The input type `I`, a write of which re-resolves every row: for an
    /// input that changes rarely and whose rows can't name what they read.
    #[must_use]
    pub const fn rescanning<I: Eventable>() -> Self {
        Self {
            entity_type: I::ENTITY_NAME_STATIC,
            affects: None,
        }
    }
}

/// Names one partition.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PartitionKey(Arc<str>);

impl PartitionKey {
    #[must_use]
    pub fn new(key: impl Into<Arc<str>>) -> Self {
        Self(key.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PartitionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a read could not be built where it was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartitionError {
    /// A reactive read of a partitioned entity type was built on the root
    /// context, where the type has no rows.
    RootRead { entity_type: Arc<str> },
    /// The partition named for a read is not open.
    NotOpen(PartitionKey),
}

impl std::fmt::Display for PartitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RootRead { entity_type } => write!(
                f,
                "{entity_type} is partitioned: read it from the context of its partition, not \
                 from the root context"
            ),
            Self::NotOpen(key) => write!(f, "partition {key} is not open"),
        }
    }
}

impl std::error::Error for PartitionError {}

/// Where a client's query runs.
pub enum QueryPlacement {
    /// In one context: the partition the subscription hook names, or root
    /// for a query of shared data the hook places nowhere.
    In(Box<MykoServerContext>),
    /// In every open partition, merged for the client by row id: a query of
    /// a partitioned type the hook places nowhere. Each row lives in one
    /// partition, so the union is the query's answer.
    Across(Vec<MykoServerContext>),
}

/// Registered by `#[myko_partition_key]` on a field of an item: the entity
/// type is partitioned by that field.
pub struct PartitionKeyRegistration {
    pub entity_type: &'static str,
    pub key_of: fn(&dyn AnyItem) -> Option<PartitionKey>,
}

inventory::collect!(PartitionKeyRegistration);

/// A field type that can name a partition.
pub trait PartitionKeyField {
    fn partition_key(&self) -> Option<PartitionKey>;
}

impl PartitionKeyField for Arc<str> {
    fn partition_key(&self) -> Option<PartitionKey> {
        Some(PartitionKey(Self::clone(self)))
    }
}

impl PartitionKeyField for String {
    fn partition_key(&self) -> Option<PartitionKey> {
        Some(PartitionKey::new(self.as_str()))
    }
}

impl<T: PartitionKeyField> PartitionKeyField for Option<T> {
    fn partition_key(&self) -> Option<PartitionKey> {
        self.as_ref()?.partition_key()
    }
}

/// A view whose client subscriptions run in a set of partitions and are
/// merged for the client outside every partition.
///
/// Each partition of the set builds a part. The merge is the union of the
/// parts' rows by id; when parts disagree on a row, the part of the lowest
/// partition key is the one the client sees.
///
/// Declare it with [`merged_across_partitions!`](crate::merged_across_partitions),
/// and give it a spanning rule with [`PartitionSchema::span`]. A server
/// refuses to start with a merged view that has no spanning rule, and no
/// graph may read one: its output exists only for the client.
pub trait MergedAcrossPartitions: crate::view::ViewFactory {}

/// Registered by [`merged_across_partitions!`](crate::merged_across_partitions).
pub struct MergedViewRegistration {
    pub view_id: fn() -> Arc<str>,
}

inventory::collect!(MergedViewRegistration);

/// Whether the view `view_id` is merged across partitions.
pub(crate) fn is_merged(view_id: &str) -> bool {
    static MERGED: std::sync::OnceLock<std::collections::HashSet<Arc<str>>> =
        std::sync::OnceLock::new();
    MERGED
        .get_or_init(|| {
            inventory::iter::<MergedViewRegistration>()
                .map(|registration| (registration.view_id)())
                .collect()
        })
        .contains(view_id)
}

type SpanRule = Arc<
    dyn Fn(&MykoServerContext, &RequestContext, &serde_json::Value) -> BTreeSet<PartitionKey>
        + Send
        + Sync,
>;

/// Which partitions a merged view's subscription runs in.
struct Span {
    rule: SpanRule,
    /// Shared entity types the rule reads: a write to one of them asks it
    /// again for every live subscription of the view.
    inputs: Vec<&'static str>,
}

enum Route {
    /// The item names its partition.
    Keyed(KeyOf),
    /// The application resolves the partition from shared data.
    Resolved {
        resolve: Resolve,
        /// Shared entity types the resolver reads.
        inputs: Vec<&'static str>,
        /// What each row's resolution reads, and what each input write
        /// changes. Without them a write to an input re-resolves every row.
        dependencies: Option<Dependencies>,
    },
}

#[derive(Clone)]
struct Dependencies {
    reads: DependencyKeys,
    affects: HashMap<&'static str, DependencyKeys>,
}

/// Which entity types are partitioned, and how an item finds its partition.
pub struct PartitionSchema {
    routes: HashMap<&'static str, Route>,
    lifecycle: Option<&'static str>,
    subscriptions: Option<Subscriptions>,
    commands: Option<SubscriptionPartition>,
    spans: HashMap<Arc<str>, Span>,
}

/// Where client subscriptions open.
struct Subscriptions {
    place: SubscriptionPartition,
    /// Shared entity types the hook reads: a write to one of them places
    /// every live subscription again.
    inputs: Vec<&'static str>,
}

fn typed<T: Eventable, R>(
    read: impl Fn(&T) -> Option<R> + Send + Sync + 'static,
) -> impl Fn(&dyn AnyItem) -> Option<R> + Send + Sync + 'static {
    move |item| item.as_any().downcast_ref::<T>().and_then(&read)
}

impl Default for PartitionSchema {
    fn default() -> Self {
        Self::new()
    }
}

impl PartitionSchema {
    /// A schema that partitions every entity type with a
    /// `#[myko_partition_key]` field by that field.
    #[must_use]
    pub fn new() -> Self {
        let routes = inventory::iter::<PartitionKeyRegistration>()
            .map(|registration| {
                let key_of = registration.key_of;
                let route = Route::Keyed(Arc::new(move |item: &dyn AnyItem| key_of(item)));
                (registration.entity_type, route)
            })
            .collect();
        Self {
            routes,
            lifecycle: None,
            subscriptions: None,
            commands: None,
            spans: HashMap::new(),
        }
    }

    /// Partition `T` by a key each item carries.
    #[must_use]
    pub fn partition_by<T: Eventable>(
        mut self,
        key: impl Fn(&T) -> PartitionKey + Send + Sync + 'static,
    ) -> Self {
        let key_of = typed::<T, _>(move |item| Some(key(item)));
        self.routes
            .insert(T::ENTITY_NAME_STATIC, Route::Keyed(Arc::new(key_of)));
        self
    }

    /// Partition `T` by a resolver, for a type keyed by something other than
    /// its partition.
    ///
    /// `resolve` receives the root context and reads shared data from it with
    /// one-shot reads. It runs from inside partitions' waves too, where a
    /// one-shot read on root reads through that partition. `inputs` names the shared entity types it reads: a
    /// write to one of them re-routes the rows of `T`.
    #[must_use]
    pub fn route<T: Eventable>(
        mut self,
        inputs: &[&'static str],
        resolve: impl Fn(&MykoServerContext, &T) -> Option<PartitionKey> + Send + Sync + 'static,
    ) -> Self {
        let resolve: Resolve = Arc::new(move |root, item| {
            item.as_any()
                .downcast_ref::<T>()
                .and_then(|item| resolve(root, item))
        });
        self.routes.insert(
            T::ENTITY_NAME_STATIC,
            Route::Resolved {
                resolve,
                inputs: inputs.to_vec(),
                dependencies: None,
            },
        );
        self
    }

    /// [`route`](Self::route) `T`, naming what each row's resolution reads.
    ///
    /// `reads` returns the dependency keys a row of `T` resolves through;
    /// each [`RouteInput`] says which keys a write of one of its rows
    /// changes. A write to an input then re-resolves only the rows that read
    /// a key it changes, instead of every row of `T`. A key a resolution reads
    /// must be one some input write names whenever that write could change
    /// the resolution.
    #[must_use]
    pub fn route_with_dependencies<T: Eventable>(
        mut self,
        inputs: Vec<RouteInput>,
        reads: impl Fn(&T) -> Vec<Arc<str>> + Send + Sync + 'static,
        resolve: impl Fn(&MykoServerContext, &T) -> Option<PartitionKey> + Send + Sync + 'static,
    ) -> Self {
        let resolve: Resolve = Arc::new(move |root, item| {
            item.as_any()
                .downcast_ref::<T>()
                .and_then(|item| resolve(root, item))
        });
        let reads: DependencyKeys = Arc::new(move |item| {
            item.as_any()
                .downcast_ref::<T>()
                .map_or_else(Vec::new, &reads)
        });
        let names = inputs.iter().map(|input| input.entity_type).collect();
        let affects = inputs
            .into_iter()
            .filter_map(|input| Some((input.entity_type, input.affects?)))
            .collect();
        self.routes.insert(
            T::ENTITY_NAME_STATIC,
            Route::Resolved {
                resolve,
                inputs: names,
                dependencies: Some(Dependencies { reads, affects }),
            },
        );
        self
    }

    /// Tie partitions to the shared entity type `T`: setting an item opens the
    /// partition named by its id, and deleting it closes that partition.
    #[must_use]
    pub const fn lifecycle<T: Eventable>(mut self) -> Self {
        self.lifecycle = Some(T::ENTITY_NAME_STATIC);
        self
    }

    /// Name the partition a client's subscription opens in, whatever it
    /// reads, from the request and the subscription's payload. A
    /// subscription for which it names none opens in root, where a read of a
    /// partitioned type is refused, except a query, which then runs in every
    /// open partition (see [`MykoServerContext::query_placement`]).
    ///
    /// `place` receives the root context and reads shared data from it with
    /// one-shot reads. `inputs` names the entity types it reads: a write to a
    /// shared one asks it again for every live subscription, and a
    /// subscription whose answer changed moves (see
    /// [`MykoServerContext::watch_subscription`]). A write to a partitioned
    /// one, in any partition, asks it again for every subscription it placed
    /// nowhere, so one naming a row that does not exist yet opens once it
    /// does.
    #[must_use]
    pub fn subscribe_in(
        mut self,
        inputs: &[&'static str],
        place: impl Fn(&MykoServerContext, &RequestContext, &serde_json::Value) -> Option<PartitionKey>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.subscriptions = Some(Subscriptions {
            place: Arc::new(place),
            inputs: inputs.to_vec(),
        });
        self
    }

    /// Name the partitions a client's subscription of the merged view `V`
    /// runs in, from the root context, the request and the view's payload.
    /// `V` is built in each of them that is open, and the client receives
    /// the merge. A partition outside the set builds nothing for it.
    ///
    /// `rule` reads shared data from the root context with one-shot reads.
    /// `inputs` names the shared entity types it reads: a write to one of
    /// them asks it again for every live subscription of `V`, and one whose
    /// set changed opens again over the new set. A partition of the set
    /// opening or closing opens it again too.
    #[must_use]
    pub fn span<V: MergedAcrossPartitions>(
        mut self,
        inputs: &[&'static str],
        rule: impl Fn(&MykoServerContext, &RequestContext, &serde_json::Value) -> BTreeSet<PartitionKey>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.spans.insert(
            V::view_id_static(),
            Span {
                rule: Arc::new(rule),
                inputs: inputs.to_vec(),
            },
        );
        self
    }

    /// Every merged view must have a spanning rule.
    fn check_spans(&self) -> Result<(), String> {
        inventory::iter::<MergedViewRegistration>()
            .map(|registration| (registration.view_id)())
            .find(|view_id| !self.spans.contains_key(view_id))
            .map_or(Ok(()), |view_id| {
                Err(format!(
                    "view {view_id} is merged across partitions but the schema gives it no \
                     spanning rule: declare one with PartitionSchema::span"
                ))
            })
    }

    /// Name the partition a client's command runs in, from the root
    /// context, the request and the command's payload. A command for which
    /// it names none runs on the root context, where a one-shot read of a
    /// partitioned type is refused. A command reaches another partition
    /// through [`CommandContext::in_partition`](crate::command::CommandContext::in_partition).
    #[must_use]
    pub fn command_in(
        mut self,
        place: impl Fn(&MykoServerContext, &RequestContext, &serde_json::Value) -> Option<PartitionKey>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.commands = Some(Arc::new(place));
        self
    }

    pub(crate) fn is_partitioned(&self, entity_type: &str) -> bool {
        self.routes.contains_key(entity_type)
    }

    /// Refuse every declared relationship whose derived writes would carry
    /// data from a partition back into shared data or across partitions.
    ///
    /// - `belongs_to`: a shared parent may have partitioned children; the
    ///   cascade runs in each partition. A partitioned parent's children
    ///   must be partitioned: deleting it would delete shared rows.
    /// - `owns_many`: parent and children are both shared or both
    ///   partitioned. Deleting a child rewrites its parent, and deleting a
    ///   parent deletes its children, so the relation flows both ways.
    /// - `ensure_for`: an ensured type depending on a partitioned type is
    ///   partitioned. It may depend on shared types too.
    ///
    /// A relation between two partitioned types runs inside one partition.
    fn check_relations(&self) -> Result<(), String> {
        let side = |entity_type: &str| {
            if self.is_partitioned(entity_type) {
                "partitioned"
            } else {
                "shared"
            }
        };
        let refused: Vec<String> = crate::relationship::iter_relations()
            .filter_map(|registration| match &registration.relation {
                crate::relationship::Relation::BelongsTo {
                    local_type,
                    foreign_type,
                    ..
                } => (self.is_partitioned(foreign_type) && !self.is_partitioned(local_type)).then(
                    || {
                        format!(
                            "{local_type} belongs to {foreign_type}: deleting a partitioned \
                             parent would delete shared children"
                        )
                    },
                ),
                crate::relationship::Relation::OwnsMany {
                    local_type,
                    foreign_type,
                    ..
                } => (self.is_partitioned(local_type) != self.is_partitioned(foreign_type)).then(
                    || {
                        format!(
                            "{local_type} ({}) owns many {foreign_type} ({}): owning parent and \
                             children must be on one side, as each writes the other",
                            side(local_type),
                            side(foreign_type)
                        )
                    },
                ),
                crate::relationship::Relation::EnsureFor {
                    local_type,
                    dependencies,
                    ..
                } => dependencies
                    .iter()
                    .find(|dependency| {
                        self.is_partitioned(dependency.foreign_type)
                            && !self.is_partitioned(local_type)
                    })
                    .map(|dependency| {
                        format!(
                            "{local_type} is ensured for partitioned {}: a shared type cannot \
                             be created from partition data",
                            dependency.foreign_type
                        )
                    }),
            })
            .chain(self.refused_edges())
            .collect();
        if refused.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "partition schema refused: data flows from shared data into partitions, never \
                 back or across:\n{}",
                refused.join("\n")
            ))
        }
    }
}

impl PartitionSchema {
    /// Graph edges whose endpoint deletes would carry data backwards.
    ///
    /// - A shared edge type cannot name a partitioned endpoint type: root
    ///   never sees the endpoint, and the endpoint's delete would write
    ///   shared data.
    /// - A partitioned edge type cannot restrict the delete of a shared
    ///   endpoint: root would have to read every partition's edges. Its
    ///   cascade runs in each partition, behind root's wave.
    fn refused_edges(&self) -> Vec<String> {
        use crate::graph::{EdgeRegistration, EndpointDeletePolicy, requirement_names};
        let mut refused = Vec::new();
        for registration in inventory::iter::<EdgeRegistration> {
            let edge_type = registration.edge_type;
            let partitioned = self.is_partitioned(edge_type);
            for (endpoint, policy) in [
                (&registration.endpoints[0], registration.a_delete),
                (&registration.endpoints[1], registration.b_delete),
            ] {
                let names = requirement_names(&(endpoint.requirement)());
                if partitioned {
                    let may_be_shared = names
                        .as_ref()
                        .is_none_or(|names| names.iter().any(|name| !self.is_partitioned(name)));
                    if policy == EndpointDeletePolicy::RestrictEndpointDelete && may_be_shared {
                        refused.push(format!(
                            "partitioned edge {edge_type} restricts deleting a shared endpoint: \
                             root cannot see a partition's edges"
                        ));
                    }
                } else if let Some(name) = names
                    .iter()
                    .flatten()
                    .find(|name| self.is_partitioned(name))
                {
                    refused.push(format!(
                        "shared edge {edge_type} names partitioned endpoint {name}"
                    ));
                }
            }
        }
        refused
    }
}

/// Where a routed row currently is.
#[derive(Clone)]
enum Placement {
    /// A write of a row that was nowhere asks where it goes. Whoever changes
    /// the answer meanwhile finds the row here, waits for its stripe, and asks
    /// again. Only the holder of the stripe sees this.
    New,
    /// No open partition takes the row. It is kept here, outside every domain.
    Held(Item),
    /// In this partition, or queued there behind earlier writes. The row is
    /// its latest admitted value.
    In(PartitionKey, Item),
    /// Writes of the row are on their way to this partition behind a shared
    /// write, oldest first, and are not in its store yet. A move re-sends
    /// them to the row's new partition.
    Sent(PartitionKey, Vec<(Item, Write)>),
}

impl Placement {
    /// The row's latest admitted value.
    fn row(&self) -> Option<&Item> {
        match self {
            Self::Held(row) | Self::In(_, row) => Some(row),
            Self::Sent(_, pending) => Self::sent_row(pending),
            Self::New => None,
        }
    }

    const fn key(&self) -> Option<&PartitionKey> {
        match self {
            Self::In(key, _) | Self::Sent(key, _) => Some(key),
            Self::Held(_) | Self::New => None,
        }
    }

    /// The row a write in transit leaves, or `None` when it deletes it.
    fn sent_row(pending: &[(Item, Write)]) -> Option<&Item> {
        let (item, write) = pending.last()?;
        (write.change == MEventType::SET).then_some(item)
    }
}

const STRIPES: u64 = 64;

/// Placement of every row of one routed type.
struct Placements {
    resolve: Resolve,
    dependencies: Option<Dependencies>,
    /// Rows by the dependency keys their resolution read. An entry may
    /// outlive its row or what it reads; it only costs a re-resolve.
    dependents: DashMap<Arc<str>, HashSet<Arc<str>>, ahash::RandomState>,
    /// A write of a row and a move of that row hold the row's stripe.
    stripes: Vec<Mutex<()>>,
    hasher: ahash::RandomState,
    rows: DashMap<Arc<str>, Placement, ahash::RandomState>,
    /// How many rows were removed by a write that takes no stripe. Changed
    /// while the row is held, after the row went from `rows`.
    removed: AtomicU64,
}

impl Placements {
    fn new(resolve: Resolve, dependencies: Option<Dependencies>) -> Self {
        Self {
            resolve,
            dependencies,
            dependents: DashMap::with_hasher(ahash::RandomState::new()),
            stripes: (0..STRIPES).map(|_| Mutex::new(())).collect(),
            hasher: ahash::RandomState::new(),
            rows: DashMap::with_hasher(ahash::RandomState::new()),
            removed: AtomicU64::new(0),
        }
    }

    /// Whether `item`, which was sent to `via`, is still to land there. It
    /// then is in the partition. The row and its stripe are held.
    fn lands(&self, via: &PartitionKey, id: &Arc<str>, item: &Item, change: MEventType) -> bool {
        let Some(Placement::Sent(key, mut pending)) =
            self.rows.get(id).map(|row| row.value().clone())
        else {
            return false;
        };
        let Some(index) = pending.iter().position(|(sent, _)| Arc::ptr_eq(sent, item)) else {
            return false;
        };
        if key != *via {
            return false;
        }
        pending.remove(index);
        let id = Arc::clone(id);
        if !pending.is_empty() {
            self.rows.insert(id, Placement::Sent(key, pending));
        } else if change == MEventType::SET {
            self.rows.insert(id, Placement::In(key, Arc::clone(item)));
        } else {
            self.rows.remove(&id);
        }
        true
    }

    /// Put [`Placement::New`] where the row is nowhere. The stripe is held.
    fn mark_new(&self, id: &Arc<str>) -> bool {
        if self.rows.contains_key(id) {
            return false;
        }
        let mut is_new = false;
        self.rows.entry(Arc::clone(id)).or_insert_with(|| {
            is_new = true;
            Placement::New
        });
        is_new
    }

    fn unmark_new(&self, id: &Arc<str>) {
        self.rows
            .remove_if(id, |_, placed| matches!(placed, Placement::New));
    }

    /// Note what the route of `item` reads, before it reads it.
    fn note_reads(&self, item: &Item) {
        if let Some(dependencies) = &self.dependencies {
            for key in (dependencies.reads)(item.as_ref()) {
                self.dependents.entry(key).or_default().insert(item.id());
            }
        }
    }

    /// Lock the stripes of `ids`, in one global order.
    fn lock<'a>(&self, ids: impl IntoIterator<Item = &'a Arc<str>>) -> Vec<MutexGuard<'_, ()>> {
        let stripes: BTreeSet<usize> = ids
            .into_iter()
            .map(|id| usize::try_from(self.hasher.hash_one(id) % STRIPES).unwrap_or(0))
            .collect();
        stripes
            .into_iter()
            .filter_map(|stripe| self.stripes.get(stripe))
            .map(Mutex::lock)
            .collect()
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Applies one partition's routed writes and moves one at a time, in the
/// order they were admitted. A job is queued while its rows' stripes are
/// held, and run after they are released, so a wave a job runs can write the
/// same rows again.
#[derive(Default)]
struct Sequencer {
    state: Mutex<Sequence>,
    turn: Condvar,
}

#[derive(Default)]
struct Sequence {
    queue: VecDeque<Job>,
    queued: u64,
    applied: u64,
    /// The thread running the queue, while one is.
    runner: Option<ThreadId>,
}

impl Sequencer {
    /// Give out the jobs that nobody will run. Whoever waits for one of them
    /// goes on.
    fn give_up(&self) -> VecDeque<Job> {
        let mut sequence = self.state.lock();
        let unrun = std::mem::take(&mut sequence.queue);
        let count = u64::try_from(unrun.len()).unwrap_or(u64::MAX);
        sequence.applied = sequence.applied.wrapping_add(count);
        self.turn.notify_all();
        drop(sequence);
        unrun
    }

    /// Queue `job` behind every job queued before it. Returns its ticket.
    fn queue(&self, job: Job) -> u64 {
        let mut sequence = self.state.lock();
        sequence.queue.push_back(job);
        sequence.queued = sequence.queued.wrapping_add(1);
        sequence.queued
    }

    /// Return once the job of `ticket` has run, running the queue on this
    /// thread when no other thread is. A job queued by the job this thread is
    /// running runs right after it, on this thread.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "the lock is released while each job runs and held between them"
    )]
    fn run_until(&self, ticket: u64) {
        let me = std::thread::current().id();
        let mut sequence = self.state.lock();
        loop {
            if sequence.applied >= ticket || sequence.runner == Some(me) {
                return;
            }
            if sequence.runner.is_some() {
                self.turn.wait(&mut sequence);
                continue;
            }
            sequence.runner = Some(me);
            while let Some(job) = sequence.queue.pop_front() {
                let ran = MutexGuard::unlocked(&mut sequence, || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                });
                sequence.applied = sequence.applied.wrapping_add(1);
                self.turn.notify_all();
                if let Err(panic) = ran {
                    sequence.runner = None;
                    drop(sequence);
                    std::panic::resume_unwind(panic);
                }
            }
            sequence.runner = None;
            self.turn.notify_all();
        }
    }
}

/// Work that was queued while the stripes of its rows were held. It runs once
/// they are released: what it delivers may write the same rows again.
#[derive(Default)]
struct Queued {
    /// Jobs that wait for root, by the ticket of [`Partition::queue`].
    sent: Vec<(Arc<Partition>, u64)>,
    /// Jobs of a [`Sequencer`], by its ticket.
    turns: Vec<(Arc<Partition>, u64)>,
}

impl Queued {
    fn run(self) {
        for (partition, ticket) in self.sent {
            partition.dispatch(ticket);
        }
        for (partition, ticket) in self.turns {
            partition.settle(ticket);
        }
    }
}

/// How a write is applied, carried with it across a domain boundary.
#[derive(Clone)]
struct Write {
    change: MEventType,
    origin: Origin,
    mode: EdgeApplyMode,
    provenance: Option<OperationProvenance>,
    /// A row moved by root's wave: inserted where it lands, not written.
    place: bool,
}

/// What a shared write derives in a partition. The partition keeps it until it
/// is done, so that a rebuilt one does what its predecessor did not.
struct Derivation {
    items: Vec<Item>,
    change: MEventType,
    /// The write opened the partition, which needs its ensured rows first.
    is_opening: bool,
    /// The operation that it is a part of.
    operation: Option<Operation>,
}

impl Derivation {
    /// Makes the ensured rows that a partition lacks.
    fn opening() -> Self {
        Self {
            items: Vec::new(),
            change: MEventType::SET,
            is_opening: true,
            operation: Operation::current(),
        }
    }
}

thread_local! {
    /// How many partitions this thread keeps from closing.
    static ADMISSIONS: ThreadCell<usize> = const { ThreadCell::new(0) };
}

/// Keeps a partition from closing, and says whether it takes writes. A close
/// holds the topology while it waits for all of these, so nobody waits for the
/// topology while it has one. See [`Partitions::lock_topology`].
struct Admission<'a> {
    takes_writes: parking_lot::RwLockReadGuard<'a, bool>,
}

impl std::ops::Deref for Admission<'_> {
    type Target = bool;

    fn deref(&self) -> &bool {
        &self.takes_writes
    }
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        ADMISSIONS.with(|count| count.set(count.get().saturating_sub(1)));
    }
}

/// One open partition.
pub(crate) struct Partition {
    key: PartitionKey,
    domain: Domain,
    ctx: MykoServerContext,
    /// `true` while the partition takes writes. A write holds it shared; the
    /// close takes it exclusively, so it sees every admitted write.
    admitting: RwLock<bool>,
    /// Writes that follow a shared write, until root hands them over.
    waiting: Arc<Mutex<VecDeque<Job>>>,
    /// Rows such a write admitted and this partition has not applied yet.
    /// Its context has them too.
    transit: Arc<Transit>,
    /// A root cell. Writing it makes root hand the waiting writes to this
    /// partition after every delivery root produced before the write.
    courier: Cell<u64, CellMutable>,
    /// How many writes waited for root in all.
    queued: AtomicU64,
    /// How many of them root was asked to hand over, and how many of those
    /// this partition is known to have applied.
    sent: AtomicU64,
    applied: AtomicU64,
    sequencer: Sequencer,
    /// What shared writes are still to derive here, in their order.
    derivations: Mutex<BTreeMap<u64, Derivation>>,
    next_derivation: AtomicU64,
    /// What each service started here returned, by service, held until the
    /// service stops or this partition is dropped.
    services: Mutex<HashMap<u64, Box<dyn std::any::Any + Send>>>,
    /// Set once something an admitted write derived here was refused.
    failure: std::sync::OnceLock<PersistError>,
    /// Counts the closes and the openings after them, so that a close that
    /// waits behind admitted writes finds out that the partition opened again.
    turns: AtomicU64,
    recovery: Arc<Recovery>,
    _relay: SubscriptionGuard,
}

impl Partition {
    fn open(partitions: &Arc<Partitions>, key: PartitionKey) -> Arc<Self> {
        Self::with_recovery(partitions, key, Arc::new(Recovery::new()))
    }

    fn with_recovery(
        partitions: &Arc<Partitions>,
        key: PartitionKey,
        recovery: Arc<Recovery>,
    ) -> Arc<Self> {
        let domain = Domain::child();
        let schema = Arc::clone(&partitions.schema);
        let is_partitioned: crate::store::IsPartitioned =
            Arc::new(move |entity_type| schema.is_partitioned(entity_type));
        let registry = Arc::new(StoreRegistry::for_partition(
            Arc::clone(&partitions.root.registry),
            domain.clone(),
            Arc::clone(&is_partitioned),
        ));
        let search = Arc::new(crate::search::SearchIndex::for_partition(
            Arc::clone(partitions.root.search_index()),
            Arc::clone(&is_partitioned),
        ));
        let transit: Arc<Transit> = Arc::default();
        let ctx = partitions.root.for_partition(
            registry,
            search,
            super::context::PartitionHome {
                key: key.clone(),
                domain: domain.clone(),
                transit: Arc::clone(&transit),
            },
            is_partitioned.as_ref(),
        );
        let waiting: Arc<Mutex<VecDeque<Job>>> = Arc::default();
        let (courier, relay) = Domain::root().enter(|| {
            let courier = Cell::new(0_u64);
            let waiting = Arc::clone(&waiting);
            let domain = domain.clone();
            let relay = courier.subscribe(move |_| {
                // Handed over under the lock, so a close that takes it sees
                // each write either handed over or still waiting.
                let mut writes = waiting.lock();
                for write in writes.drain(..) {
                    domain.hand_off(write);
                }
            });
            (courier, relay)
        });
        Arc::new(Self {
            key,
            domain,
            ctx,
            admitting: RwLock::new(true),
            waiting,
            transit,
            courier,
            queued: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            applied: AtomicU64::new(0),
            sequencer: Sequencer::default(),
            derivations: Mutex::default(),
            next_derivation: AtomicU64::new(0),
            services: Mutex::new(HashMap::new()),
            failure: std::sync::OnceLock::new(),
            turns: AtomicU64::new(0),
            recovery,
            _relay: relay,
        })
    }

    pub(crate) const fn ctx(&self) -> &MykoServerContext {
        &self.ctx
    }

    fn closed(&self, entity_type: &str) -> PersistError {
        PersistError {
            entity_type: Arc::from(entity_type),
            message: format!("partition {} is closed", self.key),
        }
    }

    /// Keep this partition from closing. The guard says whether it takes
    /// writes.
    fn admission(&self) -> Admission<'_> {
        let takes_writes = self.admitting.read_recursive();
        ADMISSIONS.with(|count| count.set(count.get().saturating_add(1)));
        Admission { takes_writes }
    }

    /// Whether nothing runs in the domain any more.
    fn is_over(&self) -> bool {
        self.domain.is_closed() || self.domain.failure().is_some()
    }

    /// Drop the jobs that nobody will run, since [the domain is
    /// over](Self::is_over). A job is a part of the operation that queued it,
    /// and holds this partition, so a job that stays here keeps both for ever.
    ///
    /// Nothing is lost with a job. The rows of a write are known without it,
    /// and a derivation is kept apart.
    fn let_go(&self) {
        let waiting = std::mem::take(&mut *self.waiting.lock());
        let turns = self.sequencer.give_up();
        if !waiting.is_empty() || !turns.is_empty() {
            // The last part of an operation tells its stores.
            crate::core::off_wave::off_wave(move || drop((waiting, turns)));
        }
    }

    /// The partition is over and nothing comes after it.
    fn end(self: Arc<Self>) {
        self.let_go();
        // Releasing a partition's graphs is not its worker's work.
        crate::core::off_wave::off_wave(move || {
            drop(self.take_derivations());
            drop(self);
        });
    }

    /// Apply a write on the calling thread, on this partition's tick.
    fn write(
        &self,
        items: Vec<Item>,
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        let entity_type = items.first().map_or("mutation", |item| item.entity_type());
        self.admit_here(entity_type, |ctx| {
            ctx.submit_local(items, change, origin, mode)
        })
    }

    /// Run `write` here now, when this partition takes writes.
    fn admit_here<T>(
        &self,
        entity_type: &str,
        write: impl FnOnce(&MykoServerContext) -> Result<T, PersistError>,
    ) -> Result<T, PersistError> {
        let _moves = Moves::begin();
        // Held until the write is applied: a close waits for it. A write made
        // on this partition's own domain derives from one it admitted, and
        // the close runs behind it.
        let admitting = self.admission();
        if !*admitting && Domain::current() != self.domain {
            drop(admitting);
            return Err(self.closed(entity_type));
        }
        if let Some(failed) = self.failed(entity_type) {
            return Err(failed);
        }
        // A write that followed a shared write may still be on its way here.
        // This one was made later, so it waits for that one to be applied. A
        // write made from this partition's own wave is already in order.
        self.catch_up();
        let result = self.domain.enter(|| write(&self.ctx));
        drop(admitting);
        result
    }

    /// Wait until every write sent here behind a shared write is applied,
    /// unless this thread runs this partition's wave and is already behind
    /// them.
    fn catch_up(&self) {
        let sent = self.sent.load(Ordering::Acquire);
        if self.applied.load(Ordering::Acquire) < sent && Domain::current() != self.domain {
            self.settle_all();
        }
    }

    /// Wait until every write admitted here before the call is applied.
    pub(crate) fn settle_all(&self) {
        StoreRegistry::assert_none_held("wait for a partition");
        let sent = self.sent.load(Ordering::Acquire);
        self.domain.flush();
        self.applied.fetch_max(sent, Ordering::AcqRel);
    }

    /// Queue a job in admission order. Call it with the rows' stripes held,
    /// and [`settle`](Self::settle) the ticket once they are released.
    fn sequence(&self, job: impl FnOnce() + Send + 'static) -> u64 {
        let operation = Operation::current();
        let ticket = self
            .sequencer
            .queue(Box::new(move || Operation::within(operation, job)));
        if self.is_over() {
            self.let_go();
        }
        ticket
    }

    /// Run queued jobs through `ticket`: now, or, from root's wave, behind it.
    fn settle(self: &Arc<Self>, ticket: u64) {
        StoreRegistry::assert_none_held("wait for a partition");
        match Domain::propagating() {
            Some(wave) if wave != self.domain => {
                let partition = Arc::clone(self);
                self.domain
                    .hand_off(move || partition.sequencer.run_until(ticket));
            }
            Some(_) => self.sequencer.run_until(ticket),
            // NOTE(ts): Writes this thread's open root batch sent here reach
            // the domain only when that batch closes, so waiting for them
            // here never returns. Queue the run behind them instead.
            None if Domain::root().holds_open_batch() => {
                let partition = Arc::clone(self);
                self.follow(Box::new(move || partition.sequencer.run_until(ticket)));
            }
            // A writer that asked not to wait for the writes ahead of this
            // one: run it behind them on the worker and hand the writer a
            // token that is released once it ran. With none ahead it runs
            // here. It never flushes the partition, so a write sent here by
            // another thread after the check cannot make it wait.
            None if pending::capturing() => {
                if self.behind() {
                    let partition = Arc::clone(self);
                    self.follow(Box::new(move || partition.sequencer.run_until(ticket)));
                } else {
                    self.sequencer.run_until(ticket);
                }
            }
            None => {
                self.catch_up();
                self.sequencer.run_until(ticket);
            }
        }
    }

    /// Whether a write made now on this thread would wait for writes sent
    /// here before it.
    fn behind(&self) -> bool {
        let sent = self.sent.load(Ordering::Acquire);
        self.applied.load(Ordering::Acquire) < sent && Domain::current() != self.domain
    }

    /// Apply a write after the shared write the calling thread just made, on
    /// this partition's worker. A closed partition refuses it here. Once
    /// admitted it is applied: a close applies every admitted write first.
    ///
    /// Everything that can refuse it runs here, on the writer's path, and
    /// its events are recorded here.
    fn write_following(
        self: &Arc<Self>,
        items: &[Item],
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
        provenance: Option<OperationProvenance>,
    ) -> Result<(), PersistError> {
        let _moves = Moves::begin();
        let admitting = self.admission();
        let entity_type = items.first().map_or("mutation", |item| item.entity_type());
        if !*admitting {
            drop(admitting);
            return Err(self.closed(entity_type));
        }
        if let Some(failed) = self.failed(entity_type) {
            return Err(failed);
        }
        // Queued while its rows are held, so that the writes of a row reach
        // memory in the order in which they have their places in the store.
        let mut ticket = None;
        self.ctx.admit(
            items,
            change,
            origin,
            mode,
            |item| self.admitted(item),
            |items, origin| {
                for item in &items {
                    self.transit.sent(item, change);
                }
                let partition = Arc::clone(self);
                ticket = Some(self.queue(Box::new(move || {
                    let _operation = partition.ctx.restore_operation(provenance);
                    partition.apply(items, change, origin, mode);
                })));
            },
        )?;
        drop(admitting);
        if let Some(ticket) = ticket {
            self.dispatch(ticket);
        }
        Ok(())
    }

    /// A row's latest admitted value here: a write still in transit, or
    /// else the stored row.
    fn admitted(&self, item: &Item) -> Option<Item> {
        self.transit
            .leaves(item.entity_type(), &item.id())
            .map_or_else(
                || self.store(item.entity_type()).get_value(&item.id()),
                Leaves::into_row,
            )
    }

    /// Queue `job` to run on this partition's worker after every delivery
    /// root has produced so far. It is a part of the operation that sends it,
    /// so what it writes is stored before the caller gets the answer.
    ///
    /// The caller has admitted the job: it holds `admitting` open, or the
    /// topology lock a close takes. A close therefore finds the job queued
    /// and runs its own job behind it.
    ///
    /// A writer capturing its [`PendingWrites`](super::PendingWrites) gets a
    /// token for the job.
    fn follow(&self, job: Job) {
        let ticket = self.queue(job);
        self.dispatch(ticket);
    }

    /// The first half of [`follow`](Self::follow). It calls nothing, so the
    /// caller can hold rows. Once it has let go of them it hands the ticket to
    /// [`dispatch`](Self::dispatch).
    fn queue(&self, job: Job) -> u64 {
        let applied = pending::record();
        let operation = Operation::current();
        let job = Box::new(move || {
            Operation::within(operation, job);
            drop(applied);
        });
        let mut waiting = self.waiting.lock();
        waiting.push_back(job);
        let ticket = self.queued.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        drop(waiting);
        if self.is_over() {
            self.let_go();
        }
        ticket
    }

    /// Have root hand over what waits up to `ticket`. What root delivers
    /// meanwhile runs on this thread, and can write.
    fn dispatch(&self, ticket: u64) {
        StoreRegistry::assert_none_held("run what root delivers");
        hyphae::batch(|| self.courier.set(ticket));
        // After it was asked. Whoever reads the number and then waits for the
        // partition waits for these jobs too.
        self.sent.fetch_max(ticket, Ordering::AcqRel);
    }

    /// Apply an admitted write here, whether or not the partition still
    /// admits writes.
    fn apply(&self, items: Vec<Item>, change: MEventType, origin: Origin, mode: EdgeApplyMode) {
        let _moves = Moves::begin();
        let result = self
            .domain
            .enter(|| self.ctx.submit_local(items, change, origin, mode));
        if let Err(error) = result {
            self.fail(error);
        }
    }

    /// Run, here, the relationships a shared write applied in root derives
    /// in this partition. Root admitted the write, so what it derives here
    /// is applied as part of it.
    fn derive(&self, id: u64) {
        let (items, change, is_opening) = {
            let derivations = self.derivations.lock();
            let kept = derivations.get(&id).map(|derivation| {
                let items = derivation.items.clone();
                (items, derivation.change, derivation.is_opening)
            });
            drop(derivations);
            let Some(kept) = kept else {
                return;
            };
            kept
        };
        let result = self.domain.enter(|| {
            if is_opening {
                self.ctx.ensure_relations()?;
            }
            self.ctx.derive_relations(&items, change)
        });
        // Not when it panics: then the partition is rebuilt, and does it.
        let done = self.derivations.lock().remove(&id);
        drop(done);
        if let Err(error) = result {
            self.fail(error);
        }
    }

    /// The first half of [`derive_later`](Self::derive_later), see
    /// [`queue`](Self::queue).
    fn queue_derivation(self: &Arc<Self>, derivation: Derivation) -> u64 {
        let id = self.next_derivation.fetch_add(1, Ordering::Relaxed);
        let operation = derivation.operation.clone();
        self.derivations.lock().insert(id, derivation);
        let partition = Arc::clone(self);
        Operation::within(operation, || {
            self.queue(Box::new(move || partition.derive(id)))
        })
    }

    /// Derive here, behind every delivery root has produced so far.
    fn derive_later(self: &Arc<Self>, derivation: Derivation) {
        let ticket = self.queue_derivation(derivation);
        self.dispatch(ticket);
    }

    /// What was not derived here, for the partition that comes after this one.
    fn take_derivations(&self) -> Vec<Derivation> {
        std::mem::take(&mut *self.derivations.lock())
            .into_values()
            .collect()
    }

    /// Nobody rebuilds this partition for now. What is still to be derived is
    /// no longer a part of the operations that wait for it.
    fn answer_derivations(&self) {
        let mut answered = Vec::new();
        self.derivations.lock().retain(|_, derivation| {
            answered.extend(derivation.operation.take());
            // A rebuilt partition makes its ensured rows anyway.
            derivation.change == MEventType::DEL
        });
        drop(answered);
    }

    /// What an admitted write derives is validated, persisted and budgeted
    /// like any derived write, but after its writer was answered. When that
    /// is refused, this partition's state no longer follows what was
    /// admitted, so it fails: every later write to it is refused with this
    /// error. The first failure is kept.
    fn fail(&self, error: PersistError) {
        tracing::error!(partition = %self.key, %error, "a write derived from an admitted write failed");
        drop(self.failure.set(error));
    }

    /// Why this partition stopped: a refused derived write, or a panic in
    /// its domain's propagation, which leaves its state no longer following
    /// the writes it admitted. The first failure is kept.
    pub(crate) fn failure(&self) -> Option<PersistError> {
        if let Some(cause) = self.failure.get() {
            return Some(cause.clone());
        }
        let panicked = self.domain.failure()?;
        let cause = PersistError {
            entity_type: Arc::from("partition"),
            message: format!("its propagation panicked: {panicked}"),
        };
        if self.failure.set(cause.clone()).is_ok() {
            tracing::error!(partition = %self.key, %cause, "partition failed");
        }
        Some(self.failure.get().cloned().unwrap_or(cause))
    }

    /// The failure that stopped this partition, as a refusal of a write of
    /// `entity_type`.
    fn failed(&self, entity_type: &str) -> Option<PersistError> {
        self.failure().map(|cause| PersistError {
            entity_type: Arc::from(entity_type),
            message: format!("partition {} failed: {cause}", self.key),
        })
    }

    /// Close the domain once every admitted write has been applied. The
    /// partition admits no more by now, so the close is queued behind the
    /// last of them, and runs on the partition's worker. A close made from
    /// root's wave cannot wait for them, and one made anywhere else need not.
    ///
    /// It can open again before that. Then it goes on as it is, with what it
    /// still has to apply, and this close does nothing.
    ///
    /// `removed` is the row that opened it, when its removal closes it. What
    /// the last writes here made that belongs to this row goes with it too.
    fn close_behind_writes(self: Arc<Self>, partitions: Weak<Partitions>, removed: Option<Item>) {
        let turn = self.turns.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let partition = Arc::clone(&self);
        self.follow(Box::new(move || {
            if partition.turns.load(Ordering::Acquire) != turn {
                return;
            }
            // Its services stop on its own worker, while its domain still
            // runs what their drops write.
            let services = std::mem::take(&mut *partition.services.lock());
            drop(services);
            // Root can hand over the last writes together with this job. What
            // they changed is delivered once the job is done, and a closed
            // domain delivers nothing. So the close is a unit of its own.
            let domain = partition.domain.clone();
            let operation = Operation::current();
            domain.hand_off(move || {
                let partitions = partitions.upgrade();
                if let Some(partitions) = &partitions
                    && !partitions.has_closed(&partition, turn)
                {
                    return;
                }
                partition.domain.close();
                partition.end();
                if let (Some(partitions), Some(removed)) = (partitions, removed) {
                    crate::core::off_wave::off_wave(move || {
                        Operation::within(operation, || partitions.remove_rest_of(&removed));
                    });
                }
            });
        }));
    }

    fn store(&self, entity_type: &str) -> Arc<crate::store::EntityStore> {
        self.ctx.registry.get_or_create(entity_type)
    }

    /// Remove a row because it now belongs elsewhere. Not an entity deletion:
    /// nothing is persisted and no relationship runs. A row that has come back
    /// by now stays.
    fn take(&self, entity_type: &str, id: &Arc<str>) {
        let Some(partitions) = self.ctx.partitions() else {
            return;
        };
        self.ctx.replace_unwritten(entity_type, id, None, || {
            !partitions.is_at(&self.key, entity_type, id)
        });
    }

    /// Remove a row that moved away, behind the writes queued before.
    fn take_in_order(self: &Arc<Self>, entity_type: &'static str, id: &Arc<str>) -> u64 {
        let partition = Arc::clone(self);
        let id = Arc::clone(id);
        self.sequence(move || partition.take(entity_type, &id))
    }

    /// Insert a row that was moved here, behind the writes queued before.
    fn place_in_order(self: &Arc<Self>, entity_type: &'static str, row: Item) -> u64 {
        let partition = Arc::clone(self);
        self.sequence(move || partition.place(entity_type, &row))
    }

    /// Insert a row that was moved here, unless a later write of it was
    /// faster.
    fn place(&self, entity_type: &str, row: &Item) {
        self.ctx
            .replace_unwritten(entity_type, &row.id(), Some(row), || {
                self.transit.arrives(row) != Arrival::Late
            });
    }

    /// Bring rows here that nobody writes: they were admitted before, and this
    /// partition starts with them. Nobody can find it yet, so no write of them
    /// is on its way here. Those that leave meanwhile are
    /// [taken out](Partitions::take_out_departed) once it can be found.
    fn restore(self: &Arc<Self>, rows: Vec<Item>, follows_shared: bool) {
        if rows.is_empty() {
            return;
        }
        for row in &rows {
            self.transit.sent(row, MEventType::SET);
        }
        if follows_shared {
            let partition = Arc::clone(self);
            self.follow(Box::new(move || partition.restore_now(rows)));
        } else {
            self.restore_now(rows);
        }
    }

    fn restore_now(&self, rows: Vec<Item>) {
        let restore = |rows| {
            self.domain.enter(|| {
                self.ctx.submit_local(
                    rows,
                    MEventType::SET,
                    Origin::Replay,
                    EdgeApplyMode::Authoritative,
                )
            })
        };
        let Err(error) = restore(rows.clone()) else {
            return;
        };
        // One of them was refused. The others are here all the same.
        tracing::warn!(partition = %self.key, %error, "rows are restored one by one");
        for row in rows {
            if let Err(error) = restore(vec![row]) {
                tracing::error!(partition = %self.key, %error, "a row was not restored");
            }
        }
    }
}

thread_local! {
    /// Depth of the shared writes the thread is inside.
    static SHARED_WRITES: ThreadCell<usize> = const { ThreadCell::new(0) };
}

struct SharedWrite;

impl SharedWrite {
    fn begin() -> Self {
        SHARED_WRITES.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }

    fn active() -> bool {
        SHARED_WRITES.with(|depth| depth.get() > 0)
    }
}

impl Drop for SharedWrite {
    fn drop(&mut self) {
        SHARED_WRITES.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// A write from a partition's wave to data outside that partition: shared
/// data when `to` is `None`, another partition's otherwise.
pub(crate) fn backwards(entity_type: &str, to: Option<&PartitionKey>) -> PersistError {
    let target = to.map_or_else(
        || "shared data".to_owned(),
        |key| format!("partition {key}"),
    );
    PersistError {
        entity_type: Arc::from(entity_type),
        message: format!(
            "a partition's wave cannot write {target}: data flows from shared data into \
             partitions, never back or across"
        ),
    }
}

/// The partitions of one server.
pub(crate) struct Partitions {
    schema: Arc<PartitionSchema>,
    /// The root context. It names these partitions weakly.
    root: MykoServerContext,
    open: DashMap<PartitionKey, Arc<Partition>, ahash::RandomState>,
    /// Partitions that still apply what they admitted before they were closed.
    closing: Mutex<HashMap<PartitionKey, Arc<Partition>>>,
    /// Where each keyed row is, also while its partition is not open.
    whereabouts: Whereabouts,
    /// Every partition still alive, closing ones included, for a one-shot
    /// read on root made from inside one of their waves.
    alive: Mutex<Vec<Weak<Partition>>>,
    placements: HashMap<&'static str, Placements>,
    /// Serializes opening, closing and re-routing. Taken with
    /// [`lock_topology`](Self::lock_topology).
    topology: Mutex<()>,
    /// How many shared rows were removed. Counted once root has the removal and
    /// before the open partitions are told.
    removals: AtomicU64,
    /// Whether a row of a partitioned type can be an orphan at all.
    has_orphans: bool,
    /// These partitions, for a write that lands after the call that sent it.
    this: Weak<Self>,
    /// Live client subscriptions, while the hook reads shared data.
    watches: Mutex<HashMap<u64, Watched>>,
    next_watch: AtomicU64,
    /// Services started in every open partition, by id.
    services: Mutex<BTreeMap<u64, Starter>>,
    next_service: AtomicU64,
}

pub(crate) type Starter =
    Arc<dyn Fn(&MykoServerContext) -> Box<dyn std::any::Any + Send> + Send + Sync>;

/// A service running in every open partition. Dropping it stops the
/// service everywhere. See [`MykoServerContext::in_each_partition`].
#[must_use = "the service stops when this is dropped"]
pub struct PartitionServices(Services);

enum Services {
    /// Started once, on a context with no partitions or on one partition.
    Once(#[allow(dead_code, reason = "held for its drop")] Box<dyn std::any::Any + Send>),
    Each {
        partitions: Weak<Partitions>,
        id: u64,
    },
}

impl PartitionServices {
    pub(crate) fn once(service: Box<dyn std::any::Any + Send>) -> Self {
        Self(Services::Once(service))
    }
}

impl Drop for PartitionServices {
    fn drop(&mut self) {
        if let Services::Each { partitions, id } = &self.0
            && let Some(partitions) = partitions.upgrade()
        {
            partitions.stop_service(*id);
        }
    }
}

pub(crate) type SubscriptionMoved = Box<dyn Fn() + Send + Sync>;

/// One live subscription the hook places.
struct Watched {
    request: Arc<RequestContext>,
    payload: serde_json::Value,
    opened: Opened,
    moved: SubscriptionMoved,
}

/// Where a watched subscription is open now.
enum Opened {
    /// In the partition the hook named, or in root when it named none.
    At(Option<PartitionKey>),
    /// In every open partition: a query of a partitioned type the hook
    /// named no partition for.
    Everywhere,
    /// A merged view's subscription: the view, and the partitions its rule
    /// named when it opened.
    Span(Arc<str>, BTreeSet<PartitionKey>),
}

/// Follows a live client subscription's placement until dropped. See
/// [`MykoServerContext::watch_subscription`].
pub struct SubscriptionWatch {
    partitions: Weak<Partitions>,
    id: u64,
}

impl Drop for SubscriptionWatch {
    fn drop(&mut self) {
        if let Some(partitions) = self.partitions.upgrade() {
            drop(partitions.watches.lock().remove(&self.id));
        }
    }
}

impl Partitions {
    pub(crate) fn new(schema: PartitionSchema, root: &MykoServerContext) -> Arc<Self> {
        let placements = schema
            .routes
            .iter()
            .filter_map(|(entity_type, route)| match route {
                Route::Resolved {
                    resolve,
                    dependencies,
                    ..
                } => Some((
                    *entity_type,
                    Placements::new(Arc::clone(resolve), dependencies.clone()),
                )),
                Route::Keyed(_) => None,
            })
            .collect();
        if let Err(refused) = schema.check_relations().and_then(|()| schema.check_spans()) {
            #[allow(
                clippy::panic,
                reason = "a schema whose data flows backwards is a program error"
            )]
            std::panic::panic_any(refused);
        }
        let whereabouts = Whereabouts::new(
            schema
                .routes
                .iter()
                .filter(|(_, route)| matches!(route, Route::Keyed(_)))
                .map(|(entity_type, _)| *entity_type),
        );
        let has_orphans = root
            .relations()
            .can_be_orphans(&|entity_type| schema.is_partitioned(entity_type));
        let schema = Arc::new(schema);
        let declared = Arc::clone(&schema);
        root.registry
            .declare_partitioned(Arc::new(move |entity_type| {
                declared.is_partitioned(entity_type)
            }));
        let partitions = Arc::new_cyclic(|partitions: &Weak<Self>| Self {
            schema,
            root: root.as_partition_member(partitions.clone()),
            open: DashMap::with_hasher(ahash::RandomState::new()),
            closing: Mutex::default(),
            whereabouts,
            alive: Mutex::new(Vec::new()),
            placements,
            topology: Mutex::new(()),
            removals: AtomicU64::new(0),
            has_orphans,
            this: partitions.clone(),
            watches: Mutex::new(HashMap::new()),
            next_watch: AtomicU64::new(0),
            services: Mutex::new(BTreeMap::new()),
            next_service: AtomicU64::new(0),
        });
        Self::supervise(&partitions);
        partitions
    }

    pub(crate) const fn root(&self) -> &MykoServerContext {
        &self.root
    }

    pub(crate) fn is_partitioned(&self, entity_type: &str) -> bool {
        self.schema.is_partitioned(entity_type)
    }

    pub(crate) fn subscription_partition(
        &self,
        request: &RequestContext,
        payload: &serde_json::Value,
    ) -> Option<PartitionKey> {
        self.schema
            .subscriptions
            .as_ref()
            .and_then(|subscriptions| (subscriptions.place)(&self.root, request, payload))
    }

    /// The partitions the spanning rule of view `view_id` names, or `None`
    /// when the view has none.
    pub(crate) fn span_keys(
        &self,
        view_id: &str,
        request: &RequestContext,
        payload: &serde_json::Value,
    ) -> Option<BTreeSet<PartitionKey>> {
        let span = self.schema.spans.get(view_id)?;
        Some((span.rule)(&self.root, request, payload))
    }

    /// Follow a merged view's subscription opened over `keys`.
    pub(crate) fn watch_span(
        &self,
        view_id: Arc<str>,
        (request, payload): (Arc<RequestContext>, serde_json::Value),
        (keys, built): (BTreeSet<PartitionKey>, &BTreeSet<PartitionKey>),
        moved: SubscriptionMoved,
    ) -> SubscriptionWatch {
        let id = self.next_watch.fetch_add(1, Ordering::Relaxed);
        let mut watch = Watched {
            request,
            payload,
            opened: Opened::Span(view_id, keys),
            moved,
        };
        let mut watches = self.watches.lock();
        // Asked again under the lock: a write, open or close since it was
        // built either shows here or reaches it after this.
        self.place_again(&mut watch);
        if let Opened::Span(_, keys) = &watch.opened
            && keys
                .iter()
                .filter(|key| self.open.contains_key(*key))
                .ne(built.iter())
        {
            (watch.moved)();
        }
        watches.insert(id, watch);
        drop(watches);
        SubscriptionWatch {
            partitions: self.this.clone(),
            id,
        }
    }

    pub(crate) fn command_partition(
        &self,
        request: &RequestContext,
        payload: &serde_json::Value,
    ) -> Option<PartitionKey> {
        self.schema
            .commands
            .as_ref()
            .and_then(|place| place(&self.root, request, payload))
    }

    /// Follow where a live subscription belongs. `None` when the hook reads
    /// no shared data, so its answer never changes.
    pub(crate) fn watch_subscription(
        &self,
        request: Arc<RequestContext>,
        payload: serde_json::Value,
        opened_in: Option<PartitionKey>,
        moved: SubscriptionMoved,
    ) -> Option<SubscriptionWatch> {
        let subscriptions = self.schema.subscriptions.as_ref()?;
        // One opened in a partition is followed even when its hook reads no
        // shared data: the partition can close under it.
        if subscriptions.inputs.is_empty() && opened_in.is_none() {
            return None;
        }
        let id = self.next_watch.fetch_add(1, Ordering::Relaxed);
        let mut watch = Watched {
            request,
            payload,
            opened: Opened::At(opened_in),
            moved,
        };
        // Asked again under the lock: a write since the subscription opened
        // either shows here or places it again after this.
        let mut watches = self.watches.lock();
        self.place_again(&mut watch);
        // A close that removed its partition before this lock was taken has
        // already moved the subscriptions it saw; one after it sees this one.
        if let Opened::At(current @ Some(_)) = &mut watch.opened
            && current
                .as_ref()
                .is_some_and(|key| !self.open.contains_key(key))
        {
            *current = None;
            (watch.moved)();
        }
        watches.insert(id, watch);
        drop(watches);
        Some(SubscriptionWatch {
            partitions: self.this.clone(),
            id,
        })
    }

    /// Follow a query's subscription opened in every open partition, which
    /// were `built` then: `moved` is called when a partition opens or
    /// closes, and when the hook names a partition for it.
    pub(crate) fn watch_everywhere(
        &self,
        request: Arc<RequestContext>,
        payload: serde_json::Value,
        built: &BTreeSet<PartitionKey>,
        moved: SubscriptionMoved,
    ) -> SubscriptionWatch {
        let id = self.next_watch.fetch_add(1, Ordering::Relaxed);
        let mut watch = Watched {
            request,
            payload,
            opened: Opened::Everywhere,
            moved,
        };
        let mut watches = self.watches.lock();
        // Asked again under the lock: a write, open or close since it was
        // built either shows here or reaches it after this.
        self.place_again(&mut watch);
        if matches!(watch.opened, Opened::Everywhere)
            && self
                .open
                .iter()
                .map(|entry| entry.key().clone())
                .collect::<BTreeSet<_>>()
                != *built
        {
            (watch.moved)();
        }
        watches.insert(id, watch);
        drop(watches);
        SubscriptionWatch {
            partitions: self.this.clone(),
            id,
        }
    }

    /// Move every subscription open in the closing partition `key`: it is
    /// opened again where its hook now places it, or refused there.
    fn unplace_subscriptions(&self, key: &PartitionKey) {
        for watch in self.watches.lock().values_mut() {
            match &mut watch.opened {
                Opened::At(current) if current.as_ref() == Some(key) => {
                    *current = None;
                    (watch.moved)();
                }
                Opened::Span(_, keys) if keys.contains(key) => (watch.moved)(),
                Opened::Everywhere => (watch.moved)(),
                Opened::At(_) | Opened::Span(..) => {}
            }
        }
    }

    /// Whether a write of `entity_type` can change where the subscription
    /// hook places a subscription.
    pub(crate) fn places_by(&self, entity_type: &str) -> bool {
        self.schema
            .subscriptions
            .as_ref()
            .is_some_and(|subscriptions| subscriptions.inputs.contains(&entity_type))
    }

    /// Ask the hook again for every subscription it placed nowhere. A
    /// partitioned row the hook reads, written in a partition, can place
    /// one that named a row not there yet.
    pub(crate) fn place_unplaced(&self) {
        for watch in self.watches.lock().values_mut() {
            if matches!(watch.opened, Opened::At(None) | Opened::Everywhere) {
                self.place_again(watch);
            }
        }
    }

    fn place_again(&self, watch: &mut Watched) {
        if let Opened::Span(view_id, keys) = &mut watch.opened {
            let answer = self.span_keys(view_id, &watch.request, &watch.payload);
            if answer.as_ref() != Some(keys) {
                *keys = answer.unwrap_or_default();
                (watch.moved)();
            }
            return;
        }
        let answer = self.subscription_partition(&watch.request, &watch.payload);
        let unchanged = match &watch.opened {
            Opened::At(current) => *current == answer,
            // It stays in every partition until the hook names one.
            Opened::Everywhere | Opened::Span(..) => answer.is_none(),
        };
        if !unchanged {
            watch.opened = Opened::At(answer);
            (watch.moved)();
        }
    }

    /// Every open partition, now.
    pub(crate) fn all(&self) -> Vec<Arc<Partition>> {
        self.open
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect()
    }

    /// The context of the partition whose propagation the calling thread is
    /// running, closing or not. `None` outside any partition's propagation.
    pub(crate) fn propagating(&self) -> Option<MykoServerContext> {
        let wave = Domain::propagating().filter(|domain| !domain.is_root())?;
        self.alive
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|partition| partition.domain == wave)
            .map(|partition| partition.ctx.clone())
    }

    /// Whether loading a row of `entity_type` from a log goes through the
    /// schema: it opens partitions or lives in one.
    pub(crate) fn places(&self, entity_type: &str) -> bool {
        self.schema.lifecycle == Some(entity_type) || self.is_partitioned(entity_type)
    }

    /// Land rows a loaded log holds that the schema places, once every other
    /// shared row is in root's stores: the rows that open partitions first,
    /// then each partitioned row in the partition that takes it. A keyed row
    /// whose partition is not open is held until it opens; a routed row
    /// nothing takes is held by its placement.
    pub(crate) fn load(&self, rows: Vec<Item>) -> Result<(), PersistError> {
        let (opening, partitioned): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .partition(|row| self.schema.lifecycle == Some(row.entity_type()));
        let land = |row: Item| {
            self.submit(
                &self.root,
                vec![row],
                MEventType::SET,
                Origin::Replay,
                EdgeApplyMode::Authoritative,
            )
        };
        for row in opening {
            land(row)?;
        }
        for row in partitioned {
            land(row)?;
        }
        Ok(())
    }

    /// Rows held outside every partition, by type.
    pub(crate) fn held_rows(&self) -> BTreeMap<Arc<str>, usize> {
        let mut held: BTreeMap<Arc<str>, usize> = BTreeMap::new();
        for row in &self.whereabouts.waiting(|key| self.open.contains_key(key)) {
            let count = held.entry(Arc::from(row.entity_type())).or_default();
            *count = count.saturating_add(1);
        }
        for (entity_type, placements) in &self.placements {
            let count = placements
                .rows
                .iter()
                .filter(|entry| matches!(entry.value(), Placement::Held(_)))
                .count();
            if count > 0 {
                let total = held.entry(Arc::from(*entity_type)).or_default();
                *total = total.saturating_add(count);
            }
        }
        held
    }

    /// The rows of `entity_type` in every partition and outside them.
    pub(crate) fn rows_of(&self, entity_type: &str) -> Vec<Item> {
        if let Some(placements) = self.placements.get(entity_type) {
            let rows = placements.rows.iter();
            return rows.filter_map(|row| row.row().cloned()).collect();
        }
        self.whereabouts.of_type(entity_type)
    }

    /// The row of a partitioned type as its newest write left it.
    pub(crate) fn newest(&self, entity_type: &'static str, id: &Arc<str>) -> Option<Item> {
        self.placements.get(entity_type).map_or_else(
            || self.whereabouts.newest(entity_type, id),
            |placements| placements.rows.get(id)?.value().row().cloned(),
        )
    }

    /// [`newest`](Self::newest) of each of `rows`, which are of partitioned
    /// types.
    pub(crate) fn newest_of(&self, rows: &[Item]) -> Vec<Option<Item>> {
        let is_routed = |row: &Item| self.placements.contains_key(row.entity_type());
        if rows.iter().any(is_routed) {
            let newest = |row: &Item| self.newest(row.entity_type(), &row.id());
            rows.iter().map(newest).collect()
        } else {
            self.whereabouts.newest_of(rows)
        }
    }

    /// The routed rows that are in partition `key` or on their way there.
    fn routed_to(&self, key: &PartitionKey) -> Vec<Item> {
        self.placements
            .values()
            .flat_map(|placements| &placements.rows)
            .filter(|placed| placed.value().key() == Some(key))
            .filter_map(|placed| placed.value().row().cloned())
            .collect()
    }

    /// Serialize with every opening, closing and re-routing.
    ///
    /// A close waits, while it has this, until nobody keeps the partition from
    /// closing. So a thread that does must not come here, or the two wait for
    /// each other. A debug build stops there.
    fn lock_topology(&self) -> MutexGuard<'_, ()> {
        debug_assert!(
            ADMISSIONS.with(ThreadCell::get) == 0,
            "a thread that keeps a partition from closing must not wait for the topology"
        );
        self.topology.lock()
    }

    pub(crate) fn get(&self, key: &PartitionKey) -> Option<Arc<Partition>> {
        self.open.get(key).map(|partition| Arc::clone(&partition))
    }

    pub(crate) fn keys(&self) -> Vec<PartitionKey> {
        self.open.iter().map(|entry| entry.key().clone()).collect()
    }

    /// The partition `item` belongs in by its route, now.
    pub(crate) fn home_of(&self, item: &dyn AnyItem) -> Option<PartitionKey> {
        match self.schema.routes.get(item.entity_type())? {
            Route::Keyed(key_of) => key_of(item),
            Route::Resolved { resolve, .. } => resolve(&self.root, item),
        }
    }

    /// The partition a routed row is in, if it is in one.
    pub(crate) fn placement(&self, entity_type: &str, id: &Arc<str>) -> Option<PartitionKey> {
        self.placements
            .get(entity_type)?
            .rows
            .get(id)?
            .value()
            .key()
            .cloned()
    }

    /// Whether the row is in partition `key`, or on its way there.
    pub(crate) fn is_at(&self, key: &PartitionKey, entity_type: &str, id: &Arc<str>) -> bool {
        self.placements.get(entity_type).map_or_else(
            || {
                self.whereabouts
                    .place_of(entity_type, id)
                    .is_some_and(|named| named.as_ref() == Some(key))
            },
            |placements| {
                placements
                    .rows
                    .get(id)
                    .is_some_and(|placed| placed.value().key() == Some(key))
            },
        )
    }

    /// Whether there is such a row of a partitioned type, in a partition or
    /// outside all of them.
    pub(crate) fn has_row(&self, entity_type: &str, id: &Arc<str>) -> bool {
        self.whereabouts.place_of(entity_type, id).is_some()
            || self
                .placements
                .get(entity_type)
                .and_then(|placements| placements.rows.get(id))
                .is_some_and(|placed| placed.value().row().is_some())
    }

    /// The partition `key`, also while it still applies what it admitted
    /// before it was closed.
    fn find(&self, key: &PartitionKey) -> Option<Arc<Partition>> {
        // A partition is in both while it closes or opens again, so one that
        // changes between the first two looks is found by the third.
        self.get(key)
            .or_else(|| self.closing.lock().get(key).cloned())
            .or_else(|| self.get(key))
    }

    /// A write of `item` in the partition `named` has its place in the store.
    /// The row is held. `is_routed` says that the caller places a routed row
    /// itself.
    pub(crate) fn wrote(&self, named: &Named, item: &Item, change: MEventType, is_routed: bool) {
        let (entity_type, id) = (item.entity_type(), item.id());
        let before = if let Some(placements) = self.placements.get(entity_type) {
            let Some(key) = named.as_ref().filter(|_| !is_routed) else {
                return;
            };
            let before = match change {
                MEventType::SET => {
                    let here = Placement::In(key.clone(), Arc::clone(item));
                    placements.rows.insert(Arc::clone(&id), here)
                }
                MEventType::DEL => {
                    let before = placements.rows.remove(&id).map(|(_, before)| before);
                    placements.removed.fetch_add(1, Ordering::AcqRel);
                    before
                }
            };
            before
                .as_ref()
                .and_then(Placement::key)
                .filter(|before| *before != key)
                .cloned()
        } else {
            self.whereabouts.wrote(named, item, change)
        };
        let Some(before) = before else {
            return;
        };
        // What is on its way there is older than this write.
        if let Some(partition) = self.find(&before) {
            partition.transit.overtaken(entity_type, &id);
        }
        let from = before;
        let take_out = Later::TakeOut {
            from,
            entity_type,
            id,
        };
        whereabouts::later(self.this.clone(), take_out);
    }

    /// Take the copy of a row that has another place now out of `from`. The
    /// caller holds nothing.
    fn take_out(&self, from: &PartitionKey, entity_type: &'static str, id: &Arc<str>) {
        let Some(partition) = self.find(from) else {
            self.whereabouts.forget_empty(&Some(from.clone()));
            return;
        };
        let (row, target) = (Arc::clone(id), Arc::clone(&partition));
        let take = move || target.take(entity_type, &row);
        match Domain::propagating() {
            None => take(),
            Some(wave) if wave == partition.domain => take(),
            Some(wave) if wave.is_root() => partition.follow(Box::new(take)),
            // A wave of one partition cannot reach another.
            Some(_) => crate::core::off_wave::off_wave(take),
        }
    }

    /// Run a write that names no route in the partition of `from`: a removal by
    /// id, or a replacement of several rows as one. `from` can be of before the
    /// partition was closed and opened, or was rebuilt. The write goes to the
    /// partition as it is now.
    pub(crate) fn write_unrouted<T>(
        &self,
        from: &MykoServerContext,
        entity_type: &str,
        write: impl FnOnce(&MykoServerContext) -> Result<T, PersistError>,
    ) -> Result<T, PersistError> {
        let Some(key) = from.partition_key() else {
            return write(from);
        };
        let partition = self
            .find(key)
            .filter(|partition| partition.domain == from.domain())
            .or_else(|| self.get(key))
            .ok_or_else(|| Self::no_partition(entity_type, Some(key)))?;
        match Domain::propagating() {
            Some(wave) if wave.is_root() => Err(PersistError {
                entity_type: Arc::from(entity_type),
                message: format!(
                    "a wave of shared data cannot write partition {key} by id or as one \
                     replacement; set or delete the rows, which then follow the wave"
                ),
            }),
            Some(wave) if wave != partition.domain => Err(backwards(entity_type, Some(key))),
            _ => partition.admit_here(entity_type, write),
        }
    }

    /// Check, before a replacement in partition `key`, that its rows go there,
    /// and note what their routes read.
    pub(crate) fn before_replacement(
        &self,
        key: &PartitionKey,
        upserts: &[Item],
    ) -> Result<(), PersistError> {
        for item in upserts {
            match self.schema.routes.get(item.entity_type()) {
                Some(Route::Keyed(key_of)) => {
                    let named = key_of(item.as_ref());
                    if named.as_ref() != Some(key) {
                        return Err(PersistError {
                            entity_type: Arc::from(item.entity_type()),
                            message: format!(
                                "a replacement in partition {key} cannot write {}, which names \
                                 another partition",
                                item.id()
                            ),
                        });
                    }
                }
                Some(Route::Resolved { .. }) => {
                    if let Some(placements) = self.placements.get(item.entity_type()) {
                        placements.note_reads(item);
                    }
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Ask the routes of `upserts` once they are placed in partition `key`. A
    /// route that changed meanwhile did not find them.
    pub(crate) fn after_replacement(&self, key: &PartitionKey, upserts: &[Item]) {
        let mut astray: BTreeMap<&'static str, Vec<Arc<str>>> = BTreeMap::new();
        for item in upserts {
            if let Some(placements) = self.placements.get(item.entity_type())
                && (placements.resolve)(&self.root, item.as_ref()).as_ref() != Some(key)
            {
                astray
                    .entry(item.entity_type())
                    .or_default()
                    .push(item.id());
            }
        }
        if !astray.is_empty() {
            let _moves = Moves::begin();
            whereabouts::later(self.this.clone(), Later::AskAgain(astray));
        }
    }

    /// Ask the routes of placed rows again, and move those that go elsewhere.
    /// The caller holds nothing.
    fn ask_again(&self, astray: BTreeMap<&'static str, Vec<Arc<str>>>) {
        let this = self.this.clone();
        let route = move || {
            if let Some(partitions) = this.upgrade() {
                let _topology = partitions.lock_topology();
                for (entity_type, ids) in astray {
                    partitions.reroute_checked(entity_type, Some(ids));
                }
            }
        };
        if Domain::propagating().is_some() {
            crate::core::off_wave::off_wave(route);
        } else {
            route();
        }
    }

    /// Keep a row whose partition is not open, as a log or a peer has it.
    /// Returns the row when the partition is open after all.
    fn keep(&self, named: Option<&PartitionKey>, item: Item, change: MEventType) -> Option<Item> {
        let _moves = Moves::begin();
        let _topology = self.lock_topology();
        if named.is_some_and(|key| self.get(key).is_some()) {
            return Some(item);
        }
        let closing = named.and_then(|key| self.find(key));
        let mut ticket = None;
        {
            let _held = self.root.registry.hold_row(item.entity_type(), &item.id());
            self.wrote(&named.cloned(), &item, change, false);
            // It can open again as it is.
            if let Some(partition) = &closing {
                partition.transit.sent(&item, change);
                let target = Arc::clone(partition);
                ticket = Some(partition.queue(Box::new(move || {
                    let mode = EdgeApplyMode::Authoritative;
                    target.apply(vec![item], change, Origin::Replay, mode);
                })));
            }
        }
        if let (Some(partition), Some(ticket)) = (closing, ticket) {
            partition.dispatch(ticket);
        }
        if change == MEventType::DEL {
            self.whereabouts.forget_empty(&named.cloned());
        }
        None
    }

    /// The rows of a partitioned type in every open partition, read now.
    pub(crate) fn snapshot(&self, entity_type: &str) -> Vec<(PartitionKey, Vec<Item>)> {
        self.all()
            .into_iter()
            .map(|partition| {
                let rows = partition
                    .store(entity_type)
                    .snapshot()
                    .into_iter()
                    .map(|(_, row)| row)
                    .collect();
                (partition.key.clone(), rows)
            })
            .collect()
    }

    pub(crate) fn open(self: &Arc<Self>, key: &PartitionKey) -> Arc<Partition> {
        let _topology = self.lock_topology();
        self.open_held(key, false)
    }

    /// Opens or closes the partition of a lifecycle row, as root has the row
    /// now. Two writes of the row can come here in the other order than they
    /// had in memory, and whoever comes last sees what both left.
    ///
    /// `takes_along` says that the row is removed with all that belongs to it.
    /// `is_past` is that of [`shared_write_applied`](Self::shared_write_applied).
    fn follow_lifecycle(self: &Arc<Self>, row: &Item, takes_along: bool, is_past: bool) {
        let _topology = self.lock_topology();
        let (registry, id) = (&self.root.registry, row.id());
        let is_there = registry.one_row(row.entity_type(), &id).is_some();
        let key = PartitionKey(id);
        if is_there {
            drop(self.open_held(&key, is_past));
        } else if takes_along {
            self.close_held(&key, Some(row));
            self.remove_waiting_with(row);
        } else {
            self.close_held(&key, None);
        }
    }

    /// [`Self::open`] for a caller that holds the topology. `is_past` says that
    /// a log is read, and whoever reads it checks the rows once it is through.
    fn open_held(self: &Arc<Self>, key: &PartitionKey, is_past: bool) -> Arc<Partition> {
        if let Some(partition) = self.get(key) {
            return partition;
        }
        // Checked before anybody can see the partition, and once it is seen
        // again for what went meanwhile.
        let checks = !is_past && self.has_orphans;
        let mut removals = self.removals.load(Ordering::Acquire);
        let still_writes = self.closing.lock().contains_key(key);
        let mut brought = if checks {
            self.check_brought(key)
        } else {
            Vec::new()
        };
        let revived = self.open_again(key);
        let is_revived = revived.is_some();
        if checks && still_writes && !is_revived {
            // It has closed meanwhile, and wrote its last rows after the check.
            removals = self.removals.load(Ordering::Acquire);
            brought = self.check_brought(key);
        }
        let partition = revived.unwrap_or_else(|| self.open_new(key));
        for (id, starter) in self.services.lock().iter() {
            self.start_service(&partition, *id, Arc::clone(starter));
        }
        for entity_type in self.placements.keys() {
            self.reroute(entity_type, None);
        }
        if is_revived && checks {
            // It still wrote while no removal could find it.
            Self::check_behind(&partition, None);
        } else {
            self.check_landed(&partition, brought, removals);
        }
        for watch in self.watches.lock().values() {
            let covers = match &watch.opened {
                Opened::Span(_, keys) => keys.contains(&partition.key),
                Opened::Everywhere => true,
                Opened::At(_) => false,
            };
            if covers {
                (watch.moved)();
            }
        }
        partition
    }

    /// [`check`](Self::check) the rows that wait for the partition `key`, and
    /// return them.
    fn check_brought(&self, key: &PartitionKey) -> Vec<Item> {
        let mut brought = self.whereabouts.rows(&Some(key.clone())).0;
        for entity_type in self.placements.keys() {
            brought.extend(self.landing(entity_type, None, |to| to == key));
        }
        self.check(&brought);
        brought
    }

    /// Open a partition that has not finished to close. It is as it was, and
    /// still applies what it admitted.
    fn open_again(&self, key: &PartitionKey) -> Option<Arc<Partition>> {
        let partition = {
            let mut closing = self.closing.lock();
            let partition = Arc::clone(closing.get(key)?);
            if partition.failure().is_some() || partition.domain.is_closed() {
                closing.remove(key);
                drop(closing);
                // Nobody else finds it from here on.
                partition.end();
                return None;
            }
            // From here on its close does nothing.
            partition.turns.fetch_add(1, Ordering::AcqRel);
            drop(closing);
            partition
        };
        *partition.admitting.write() = true;
        self.open.insert(key.clone(), Arc::clone(&partition));
        self.closing.lock().remove(key);
        Some(partition)
    }

    /// Whether `partition`, which has applied all that it admitted, closes for
    /// good: nobody opened it since `turn`.
    fn has_closed(&self, partition: &Arc<Partition>, turn: u64) -> bool {
        let mut closing = self.closing.lock();
        if partition.turns.load(Ordering::Acquire) != turn {
            return false;
        }
        if closing
            .get(&partition.key)
            .is_some_and(|closing| Arc::ptr_eq(closing, partition))
        {
            closing.remove(&partition.key);
        }
        drop(closing);
        self.whereabouts.forget_empty(&Some(partition.key.clone()));
        true
    }

    fn open_new(self: &Arc<Self>, key: &PartitionKey) -> Arc<Partition> {
        let partition = Partition::open(self, key.clone());
        {
            let mut alive = self.alive.lock();
            alive.retain(|member| member.strong_count() > 0);
            alive.push(Arc::downgrade(&partition));
        }
        // The rows that waited for it are on their way before anybody can find
        // the partition and write one of them. They are older.
        let follows_shared =
            SharedWrite::active() || Domain::propagating().is_some_and(|wave| wave.is_root());
        let (rows, version) = self.whereabouts.rows(&Some(key.clone()));
        partition.restore(rows.clone(), follows_shared);
        self.open.insert(key.clone(), Arc::clone(&partition));
        self.take_out_departed(&partition, &rows, version);
        partition
    }

    /// The rows of `entity_type` that wait and whose route now names a
    /// partition for which `takes` says yes. `only` names some rows to look at.
    fn landing(
        &self,
        entity_type: &'static str,
        only: Option<&[Arc<str>]>,
        takes: impl Fn(&PartitionKey) -> bool,
    ) -> Vec<Item> {
        let Some(placements) = self.placements.get(entity_type) else {
            return Vec::new();
        };
        let held = |placed: &Placement| match placed {
            Placement::Held(row) => Some(Arc::clone(row)),
            Placement::New | Placement::In(..) | Placement::Sent(..) => None,
        };
        let mut rows: Vec<Item> = only.map_or_else(
            || {
                let placed = placements.rows.iter();
                placed.filter_map(|placed| held(placed.value())).collect()
            },
            |ids| {
                ids.iter()
                    .filter_map(|id| held(placements.rows.get(id)?.value()))
                    .collect()
            },
        );
        rows.retain(|row| {
            (placements.resolve)(&self.root, row.as_ref()).is_some_and(|to| takes(&to))
        });
        rows
    }

    /// Remove those of `rows` that a start would remove, and what goes with
    /// them. No partition shows them. The caller holds the topology.
    fn check(&self, rows: &[Item]) {
        let relations = self.root.relations();
        let orphans = relations.orphans(&self.root, rows);
        if !orphans.is_empty() {
            self.remove_waiting(relations.gone_with(rows, orphans));
        }
    }

    /// [`check`](Self::check) every row that waits, as a start does.
    pub(crate) fn check_waiting(&self) {
        let _topology = self.lock_topology();
        let mut rows = self.whereabouts.waiting(|key| self.open.contains_key(key));
        rows.extend(self.held());
        self.check(&rows);
    }

    /// The routed rows that wait.
    fn held(&self) -> impl Iterator<Item = Item> {
        self.placements
            .values()
            .flat_map(|placements| &placements.rows)
            .filter_map(|placed| match placed.value() {
                Placement::Held(row) => Some(Arc::clone(row)),
                Placement::New | Placement::In(..) | Placement::Sent(..) => None,
            })
    }

    /// A parent of `rows` can have gone after they were checked and before
    /// `partition` could be told. `removals` is the count from before the check.
    fn check_landed(&self, partition: &Arc<Partition>, rows: Vec<Item>, removals: u64) {
        if rows.is_empty() || self.removals.load(Ordering::Acquire) == removals {
            return;
        }
        Self::check_behind(partition, Some(rows));
    }

    /// Check `rows` in `partition`, or all that it has, once it has applied
    /// what was admitted before. A parent that goes after that finds the
    /// partition open and is derived there.
    fn check_behind(partition: &Arc<Partition>, rows: Option<Vec<Item>>) {
        let target = Arc::clone(partition);
        partition.follow(Box::new(move || {
            let relations = target.ctx.relations();
            let checked = target.domain.enter(|| {
                let rows: Vec<Item> = rows.map_or_else(
                    || relations.dependents_here(&target.ctx),
                    |rows| {
                        // As they are by now.
                        rows.iter()
                            .filter_map(|row| target.store(row.entity_type()).get_value(&row.id()))
                            .collect()
                    },
                );
                relations.remove_orphans(&target.ctx, &rows)
            });
            if let Err(error) = checked {
                target.fail(error);
            }
        }));
    }

    /// The row `opener` is removed, and with it the partition that it opened.
    /// Remove what waits for this partition and belongs to the row, as an
    /// ordinary removal does with what a store holds. Rows with no such
    /// relation wait on. The caller holds the topology.
    fn remove_waiting_with(&self, opener: &Item) {
        let is_partitioned = |entity_type: &str| self.is_partitioned(entity_type);
        if !self
            .root
            .derives_into(opener.entity_type(), MEventType::DEL, &is_partitioned)
        {
            return;
        }
        let mut rows = self.whereabouts.rows(&Some(PartitionKey(opener.id()))).0;
        rows.extend(self.held());
        let removed = vec![(Arc::clone(opener), Origin::Cascade)];
        let gone = self.root.relations().gone_with(&rows, removed);
        self.remove_waiting(gone);
    }

    /// A crash interrupted the removal of `row`. It would have removed these.
    pub(crate) fn remove_what_waited_for(&self, row: &Item) {
        if self.schema.lifecycle == Some(row.entity_type()) {
            let _topology = self.lock_topology();
            self.remove_waiting_with(row);
        }
    }

    /// The partition that `opener` opened has closed for good. What it still
    /// wrote after the row was removed can belong to the row as well.
    fn remove_rest_of(&self, opener: &Item) {
        let _topology = self.lock_topology();
        let id = opener.id();
        if self
            .root
            .registry
            .one_row(opener.entity_type(), &id)
            .is_none()
            && self.get(&PartitionKey(id)).is_none()
        {
            self.remove_waiting_with(opener);
        }
    }

    /// Remove `gone`, rows that no partition shows, in memory and from the
    /// store. No command made these writes, as with all that a shared write
    /// derives in a partition.
    ///
    /// The rows that name one partition are removed as one, so a validator that
    /// refuses one of them keeps them all. A row that is judged while the row
    /// that it goes with is still there stays. When that one goes after it, it
    /// is asked for again.
    fn remove_waiting(&self, gone: Vec<Going>) {
        let Some((first, _)) = gone.first() else {
            return;
        };
        let name = super::context::name_of(std::slice::from_ref(first), MEventType::DEL);
        let _scope = self.root.restore_operation(None);
        self.root.as_command(&super::context::CASCADE, name, || {
            let mut asked = gone;
            loop {
                let count = asked.len();
                asked = self.remove_those_that_go(asked);
                if asked.is_empty() || asked.len() == count {
                    return;
                }
            }
        });
    }

    /// Removes those of `asked` that go now. Returns those that still wait and
    /// were not refused.
    fn remove_those_that_go(&self, asked: Vec<Going>) -> Vec<Going> {
        let mut keyed: BTreeMap<Named, Vec<Going>> = BTreeMap::new();
        let mut routed = Vec::new();
        for going in asked {
            let entity_type = going.0.entity_type();
            if let Some(placements) = self.placements.get(entity_type) {
                routed.push((placements, going));
            } else if let Some(named) = self.whereabouts.place_of(entity_type, &going.0.id()) {
                keyed.entry(named).or_default().push(going);
            }
        }
        let mut left = Vec::new();
        for (named, rows) in keyed {
            if self.remove_keyed(&named, &rows) {
                left.extend(rows);
            }
        }
        for (placements, going) in routed {
            if Self::is_done(self.remove_routed(placements, &going)) {
                left.push(going);
            }
        }
        left.retain(|(row, _)| {
            self.newest(row.entity_type(), &row.id())
                .is_some_and(|newest| Arc::ptr_eq(&newest, row))
        });
        left
    }

    /// Whether nobody refused it. Warns of a refusal.
    fn is_done(removed: Result<(), PersistError>) -> bool {
        removed
            .inspect_err(|error| {
                tracing::error!(%error, "a row that waits for a partition could not be removed");
            })
            .is_ok()
    }

    /// Remove rows that name a partition which is not open. One that has not
    /// finished to close can open again as it is, so it hears of it. Returns
    /// whether nobody refused it.
    fn remove_keyed(&self, named: &Named, rows: &[Going]) -> bool {
        let closing = named
            .as_ref()
            .and_then(|key| self.closing.lock().get(key).cloned());
        let mut ticket = None;
        let removed = self.root.admit_removal(
            rows,
            |row| self.whereabouts.is_newest(named, row),
            |rows, origin| {
                for row in &rows {
                    self.wrote(named, row, MEventType::DEL, false);
                }
                let Some(partition) = &closing else {
                    return;
                };
                for row in &rows {
                    partition.transit.sent(row, MEventType::DEL);
                }
                let target = Arc::clone(partition);
                ticket = Some(partition.queue(Box::new(move || {
                    let mode = EdgeApplyMode::Authoritative;
                    target.apply(rows, MEventType::DEL, origin, mode);
                })));
            },
        );
        let is_done = Self::is_done(removed);
        if let (Some(partition), Some(ticket)) = (&closing, ticket) {
            partition.dispatch(ticket);
        }
        self.whereabouts.forget_empty(named);
        is_done
    }

    /// Remove a routed row that waits.
    fn remove_routed(&self, placements: &Placements, row: &Going) -> Result<(), PersistError> {
        let id = row.0.id();
        let _stripe = placements.lock([&id]);
        self.root.admit_removal(
            std::slice::from_ref(row),
            |row| {
                placements.rows.get(&id).is_some_and(|placed| {
                    matches!(placed.value(), Placement::Held(now) if Arc::ptr_eq(now, row))
                })
            },
            |_, _| drop(placements.rows.remove(&id)),
        )
    }

    /// Take out those of `rows`, which `partition` started with, that somebody
    /// moved elsewhere before it could be found. Nobody removes one then: what
    /// removes a row that waits holds the topology. `version` is that of its list
    /// from when they were read.
    fn take_out_departed(&self, partition: &Partition, rows: &[Item], version: u64) {
        if self.whereabouts.version(&Some(partition.key.clone())) == version {
            return;
        }
        for row in rows {
            let (entity_type, id) = (row.entity_type(), row.id());
            let held = self.root.registry.hold_row(entity_type, &id);
            let is_here = self.is_at(&partition.key, entity_type, &id);
            if !is_here {
                partition.transit.overtaken(entity_type, &id);
            }
            drop(held);
            if !is_here {
                self.take_out(&partition.key, entity_type, &id);
            }
        }
    }

    /// Start `starter` in every open partition now and in each one opened
    /// later, until the returned handle drops.
    pub(crate) fn run_in_each(self: &Arc<Self>, starter: &Starter) -> PartitionServices {
        let _topology = self.lock_topology();
        let id = self.next_service.fetch_add(1, Ordering::Relaxed);
        self.services.lock().insert(id, Arc::clone(starter));
        for partition in self.all() {
            self.start_service(&partition, id, Arc::clone(starter));
        }
        PartitionServices(Services::Each {
            partitions: self.this.clone(),
            id,
        })
    }

    /// Start service `id` on `partition`'s worker, in its domain, behind
    /// every delivery root has produced so far. A service stopped before it
    /// starts there is dropped as soon as it is built.
    fn start_service(&self, partition: &Arc<Partition>, id: u64, starter: Starter) {
        let target = Arc::downgrade(partition);
        let partitions = self.this.clone();
        partition.follow(Box::new(move || {
            let Some(partition) = target.upgrade() else {
                return;
            };
            // It runs on in a partition that opened again before it closed.
            if partition.services.lock().contains_key(&id) {
                return;
            }
            let service = partition.ctx.in_domain(|| starter(&partition.ctx));
            let Some(partitions) = partitions.upgrade() else {
                return;
            };
            let registered = partitions.services.lock();
            if registered.contains_key(&id) {
                partition.services.lock().insert(id, service);
                drop(registered);
            } else {
                drop(registered);
                drop(service);
            }
        }));
    }

    fn stop_service(&self, id: u64) {
        let mut registered = self.services.lock();
        registered.remove(&id);
        let closing: Vec<_> = self.closing.lock().values().cloned().collect();
        let stopped: Vec<_> = self
            .all()
            .iter()
            .chain(&closing)
            .filter_map(|partition| partition.services.lock().remove(&id))
            .collect();
        drop(registered);
        drop(stopped);
    }

    pub(crate) fn close(&self, key: &PartitionKey) {
        let _topology = self.lock_topology();
        self.close_held(key, None);
    }

    /// [`Self::close`] for a caller that holds the topology. `removed` is that
    /// of [`Partition::close_behind_writes`].
    fn close_held(&self, key: &PartitionKey, removed: Option<&Item>) {
        let Some(partition) = self.get(key) else {
            return;
        };
        self.closing
            .lock()
            .insert(key.clone(), Arc::clone(&partition));
        self.open.remove(key);
        *partition.admitting.write() = false;
        for entity_type in self.placements.keys() {
            self.reroute(entity_type, Some(&partition));
        }
        self.unplace_subscriptions(key);
        partition.close_behind_writes(self.this.clone(), removed.cloned());
    }

    fn no_partition(entity_type: &str, key: Option<&PartitionKey>) -> PersistError {
        PersistError {
            entity_type: Arc::from(entity_type),
            message: key.map_or_else(
                || "the item names no partition".to_owned(),
                |key| format!("partition {key} is not open"),
            ),
        }
    }

    /// Route one write.
    pub(crate) fn submit(
        &self,
        from: &MykoServerContext,
        items: Vec<Item>,
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        let _moves = Moves::begin();
        // A log or a peer says what is so already, whatever is open here.
        let is_past = matches!(origin, Origin::Replay | Origin::Peer);
        let mut shared = Vec::new();
        let mut keyed: BTreeMap<PartitionKey, (Arc<Partition>, Vec<Item>)> = BTreeMap::new();
        let mut resolved: BTreeMap<&'static str, Vec<Item>> = BTreeMap::new();
        let mut closing = Vec::new();
        let is_in_partition = Domain::propagating().is_some_and(|wave| !wave.is_root());
        for mut item in items {
            match self.schema.routes.get(item.entity_type()) {
                None => shared.push(item),
                Some(Route::Keyed(key_of)) => {
                    // A removal goes where the row is. A row that waits has no
                    // such place, and goes from there wherever it is removed.
                    let place = (change == MEventType::DEL && !is_in_partition)
                        .then(|| self.whereabouts.place_of(item.entity_type(), &item.id()))
                        .flatten()
                        .filter(|place| {
                            is_past || place.as_ref().is_some_and(|key| self.get(key).is_some())
                        });
                    let named = place.unwrap_or_else(|| key_of(item.as_ref()));
                    if is_past && named.as_ref().is_none_or(|key| self.get(key).is_none()) {
                        match self.keep(named.as_ref(), item, change) {
                            None => continue,
                            Some(open) => item = open,
                        }
                    }
                    let key = named.ok_or_else(|| Self::no_partition(item.entity_type(), None))?;
                    if let Some((_, items)) = keyed.get_mut(&key) {
                        items.push(item);
                    } else if let Some(partition) = self.get(&key) {
                        keyed.insert(key, (partition, vec![item]));
                    } else if from.partition_key() == Some(&key)
                        && Domain::current() == from.domain()
                    {
                        // Derived on a closing partition's own domain from a
                        // write it admitted: its close runs behind this.
                        closing.push(item);
                    } else {
                        return Err(Self::no_partition(item.entity_type(), Some(&key)));
                    }
                }
                Some(Route::Resolved { .. }) => {
                    resolved.entry(item.entity_type()).or_default().push(item);
                }
            }
        }

        // Data flows from shared into partitions, never back. A partition's
        // wave writes only its own partition.
        let propagating = Domain::propagating();
        if let Some(wave) = propagating.as_ref().filter(|domain| !domain.is_root()) {
            if let Some(item) = shared.first() {
                return Err(backwards(item.entity_type(), None));
            }
            if let Some((_, (partition, items))) = keyed
                .iter()
                .find(|(_, (partition, _))| partition.domain != *wave)
            {
                let entity_type = items.first().map_or("mutation", |item| item.entity_type());
                return Err(backwards(entity_type, Some(&partition.key)));
            }
            for (entity_type, items) in &mut resolved {
                let stays = |item: &Item| {
                    let asked = std::slice::from_ref(item);
                    !from.lost_their_reason(asked, change, origin).is_empty()
                };
                self.refuse_resolved_outside(entity_type, items, change, wave, stays)?;
            }
        }
        let root_wave = propagating.as_ref().is_some_and(Domain::is_root);

        // Shared data first: a partition applies the shared part of a write
        // before the partition part. A write made from root's wave reaches a
        // partition the same way, after the wave's own deliveries.
        let follows_shared = !shared.is_empty() || SharedWrite::active() || root_wave;
        if !shared.is_empty() {
            let _shared = SharedWrite::begin();
            // The caller can be in the domain of a partition. Then what root
            // delivers would run at once, while the rows are held.
            Domain::root().enter(|| self.root.submit_local(shared, change, origin, mode))?;
        }
        if !closing.is_empty() {
            from.submit_local(closing, change, origin, mode)?;
        }
        for (_, (partition, items)) in keyed {
            // A writer capturing its pending writes never waits for the
            // writes ahead of its own: it is applied behind them.
            let behind = pending::capturing() && partition.behind();
            if (follows_shared || behind) && Domain::current() != partition.domain {
                partition.write_following(
                    &items,
                    change,
                    origin,
                    mode,
                    from.current_provenance(),
                )?;
            } else {
                partition.write(items, change, origin, mode)?;
            }
        }
        for (entity_type, items) in resolved {
            let write = Write {
                change,
                origin,
                mode,
                provenance: from.current_provenance(),
                place: false,
            };
            self.submit_resolved(entity_type, items, &write, follows_shared)?;
        }
        Ok(())
    }

    /// Refuse routed rows that a partition's wave writes into another
    /// partition, or that no open partition takes.
    ///
    /// A delete goes where the row is, as [`Self::admit_routed`] places it:
    /// its route may no longer resolve. A row deleted because its parent
    /// was, such as a client's rows when the client disconnects, has lost
    /// what its route reads, and re-resolving it would call a delete of this
    /// partition's own row a write to shared data and fail the partition.
    ///
    /// The row can have left since this partition found it. It is left out of
    /// `items` when `stays` says that its removal has lost its reason.
    fn refuse_resolved_outside(
        &self,
        entity_type: &'static str,
        items: &mut Vec<Item>,
        change: MEventType,
        wave: &Domain,
        stays: impl Fn(&Item) -> bool,
    ) -> Result<(), PersistError> {
        let Some(placements) = self.placements.get(entity_type) else {
            return Ok(());
        };
        let mut here = Vec::with_capacity(items.len());
        for item in std::mem::take(items) {
            let key = match change {
                MEventType::SET => (placements.resolve)(&self.root, item.as_ref()),
                MEventType::DEL => {
                    // Held or never placed: no partition holds it, so
                    // this wave writes nothing outside itself.
                    let Some(key) = placements
                        .rows
                        .get(&item.id())
                        .and_then(|placed| placed.value().key().cloned())
                    else {
                        here.push(item);
                        continue;
                    };
                    Some(key)
                }
            };
            let partition = key.as_ref().and_then(|key| self.get(key));
            if partition.is_none_or(|partition| partition.domain != *wave) {
                if stays(&item) {
                    continue;
                }
                return Err(backwards(entity_type, key.as_ref()));
            }
            here.push(item);
        }
        *items = here;
        Ok(())
    }

    fn submit_resolved(
        &self,
        entity_type: &'static str,
        items: Vec<Item>,
        write: &Write,
        follows_shared: bool,
    ) -> Result<(), PersistError> {
        let Some(placements) = self.placements.get(entity_type) else {
            return Ok(());
        };
        let ids: Vec<Arc<str>> = items.iter().map(|item| item.id()).collect();
        let mut queued = Queued::default();
        // Before a row is looked for. One that is there needs no mark, but a
        // removal that takes no stripe can take it away while its route is
        // asked. Whoever changes the answer then finds no row to move.
        let removed = placements.removed.load(Ordering::Acquire);
        let result = {
            let _rows = placements.lock(&ids);
            items.into_iter().zip(&ids).try_for_each(|(item, id)| {
                // Before the route is asked. See `Placement::New`.
                let is_new = write.change == MEventType::SET && placements.mark_new(id);
                let admitted = self.admit_routed(
                    entity_type,
                    placements,
                    (item, Arc::clone(id)),
                    write,
                    follows_shared,
                    &mut queued,
                );
                if is_new && admitted.is_err() {
                    placements.unmark_new(id);
                }
                admitted
            })
        };
        queued.run();
        if write.change == MEventType::SET && placements.removed.load(Ordering::Acquire) != removed
        {
            // The caller can keep a partition from closing, when a relation
            // there sets a routed row.
            let astray = BTreeMap::from([(entity_type, ids)]);
            whereabouts::later(self.this.clone(), Later::AskAgain(astray));
        }
        result
    }

    /// Admit one routed write and decide where its row goes. Called with the
    /// row's stripe held. The write's event is recorded here, whatever its
    /// placement; placement only decides which store holds the row.
    fn admit_routed(
        &self,
        entity_type: &'static str,
        placements: &Placements,
        (item, id): (Item, Arc<str>),
        write: &Write,
        follows_shared: bool,
        queued: &mut Queued,
    ) -> Result<(), PersistError> {
        let previous = |id: &Arc<str>| placements.rows.get(id).map(|row| row.value().clone());
        if write.change == MEventType::SET {
            placements.note_reads(&item);
        }
        let target = match write.change {
            MEventType::SET => (placements.resolve)(&self.root, item.as_ref()),
            MEventType::DEL => previous(&id).as_ref().and_then(Placement::key).cloned(),
        }
        .and_then(|key| self.get(&key));
        // Held until the write is queued: a close that takes it exclusively
        // finds the row placed and moves it.
        let gate = target.clone();
        let admitting = gate.as_ref().map(|target| target.admission());
        if let (Some(target), Some(admitting)) = (&target, &admitting)
            && !**admitting
        {
            return Err(target.closed(entity_type));
        }
        if let Some(failed) = target
            .as_ref()
            .and_then(|target| target.failed(entity_type))
        {
            return Err(failed);
        }
        let ctx = gate.as_ref().map_or(&self.root, |target| &target.ctx);
        ctx.admit(
            std::slice::from_ref(&item),
            write.change,
            write.origin,
            write.mode,
            // A write that names no route takes no stripe, so what the row is
            // now is asked while the row is held.
            |_| previous(&id).as_ref().and_then(Placement::row).cloned(),
            |_, origin| {
                let write = Write {
                    origin,
                    ..write.clone()
                };
                let row = (Arc::clone(&item), Arc::clone(&id));
                self.place_admitted(
                    entity_type,
                    placements,
                    row,
                    write,
                    target,
                    follows_shared,
                    queued,
                );
            },
        )?;
        Ok(())
    }

    /// Put an admitted routed write where its row goes. The row and its stripe
    /// are held.
    #[allow(
        clippy::too_many_arguments,
        reason = "one step of admit_routed, with what that has found out"
    )]
    fn place_admitted(
        &self,
        entity_type: &'static str,
        placements: &Placements,
        (item, id): (Item, Arc<str>),
        write: Write,
        target: Option<Arc<Partition>>,
        follows_shared: bool,
        queued: &mut Queued,
    ) {
        let previous = placements.rows.get(&id).map(|row| row.value().clone());
        // Also one that closes and has not let go of the row yet. It can open
        // again as it is.
        let from = previous
            .as_ref()
            .and_then(Placement::key)
            .and_then(|key| self.find(key));
        let mut pending = match previous {
            Some(Placement::Sent(_, pending)) => pending,
            _ => Vec::new(),
        };
        let moved = from
            .as_ref()
            .is_some_and(|from| target.as_ref().is_none_or(|target| from.key != target.key));
        if moved && let Some(from) = &from {
            let ticket = from.take_in_order(entity_type, &id);
            queued.turns.push((Arc::clone(from), ticket));
        }
        let Some(target) = target else {
            match write.change {
                MEventType::SET => drop(placements.rows.insert(id, Placement::Held(item))),
                MEventType::DEL => drop(placements.rows.remove(&id)),
            }
            return;
        };
        let follows = !pending.is_empty() || follows_shared && Domain::current() != target.domain;
        if follows {
            // Writes of this row still in transit go first, where this one
            // goes.
            let resent = if moved { pending.clone() } else { Vec::new() };
            pending.push((Arc::clone(&item), write.clone()));
            placements
                .rows
                .insert(id, Placement::Sent(target.key.clone(), pending));
            for (resend, resend_write) in resent {
                self.send(entity_type, &target, vec![resend], resend_write, queued);
            }
            self.send(entity_type, &target, vec![item], write, queued);
            return;
        }
        match write.change {
            MEventType::SET => drop(
                placements
                    .rows
                    .insert(id, Placement::In(target.key.clone(), Arc::clone(&item))),
            ),
            MEventType::DEL => drop(placements.rows.remove(&id)),
        }
        target.transit.sent(&item, write.change);
        let partition = Arc::clone(&target);
        let ticket = target.sequence(move || {
            let _operation = partition.ctx.restore_operation(write.provenance);
            partition.apply(vec![item], write.change, write.origin, write.mode);
        });
        queued.turns.push((target, ticket));
    }

    /// Send routed rows to `to` behind root's deliveries, once `queued` runs.
    fn send(
        &self,
        entity_type: &'static str,
        to: &Arc<Partition>,
        items: Vec<Item>,
        write: Write,
        queued: &mut Queued,
    ) {
        let Some(partitions) = self.this.upgrade() else {
            return;
        };
        for item in &items {
            to.transit.sent(item, write.change);
        }
        let via = Arc::clone(to);
        let ticket = to.queue(Box::new(move || {
            partitions.land(entity_type, &via, items, write);
        }));
        queued.sent.push((Arc::clone(to), ticket));
    }

    /// Apply routed writes that arrived at `via`, on its worker. A write is
    /// applied only while its row's placement still sends it here: a move
    /// re-sent it to the row's new partition, and a row since held outside
    /// every partition keeps its latest write.
    fn land(
        &self,
        entity_type: &'static str,
        via: &Arc<Partition>,
        items: Vec<Item>,
        write: Write,
    ) {
        let Some(placements) = self.placements.get(entity_type) else {
            return;
        };
        let ids: Vec<Arc<str>> = items.iter().map(|item| item.id()).collect();
        let rows = placements.lock(&ids);
        let mut landing = Vec::with_capacity(items.len());
        for (item, id) in items.into_iter().zip(ids) {
            let _held = self.root.registry.hold_row(entity_type, &id);
            if placements.lands(&via.key, &id, &item, write.change) {
                landing.push(item);
            } else {
                // It does not come here any more, so nothing waits for it.
                via.transit.arrives(&item);
            }
        }
        if landing.is_empty() {
            return;
        }
        let partition = Arc::clone(via);
        let ticket = via.sequence(move || {
            if write.place {
                for row in landing {
                    partition.place(entity_type, &row);
                }
            } else {
                let _operation = partition.ctx.restore_operation(write.provenance);
                partition.apply(landing, write.change, write.origin, write.mode);
            }
        });
        drop(rows);
        via.settle(ticket);
    }

    /// Re-resolve every placed row of `entity_type` and move the rows whose
    /// partition changed. `closing` is a partition that was just removed from
    /// the open set and still holds its rows.
    fn reroute(&self, entity_type: &'static str, closing: Option<&Arc<Partition>>) {
        self.reroute_rows(entity_type, closing, None);
    }

    /// The rows of `entity_type` whose resolution read one of `keys`, or
    /// `None` when its route names no dependencies.
    fn dependents_of(
        &self,
        entity_type: &'static str,
        keys: impl Iterator<Item = Arc<str>>,
    ) -> Option<Vec<Arc<str>>> {
        let placements = self.placements.get(entity_type)?;
        placements.dependencies.as_ref()?;
        let mut rows = BTreeSet::new();
        for key in keys {
            if let Some(ids) = placements.dependents.get(&key) {
                rows.extend(ids.iter().cloned());
            }
        }
        Some(rows.into_iter().collect())
    }

    /// [`reroute_rows`](Self::reroute_rows) that checks those that waited and
    /// now come to an open partition, as an opening does.
    fn reroute_checked(&self, entity_type: &'static str, only: Option<Vec<Arc<str>>>) {
        let removals = self.removals.load(Ordering::Acquire);
        let landing = self.landing(entity_type, only.as_deref(), |to| self.get(to).is_some());
        self.check(&landing);
        self.reroute_rows(entity_type, None, only);
        for row in landing {
            if let Some(partition) = self
                .placement(entity_type, &row.id())
                .and_then(|key| self.get(&key))
            {
                self.check_landed(&partition, vec![row], removals);
            }
        }
    }

    /// [`reroute`](Self::reroute) only the rows `only` names, or every row
    /// when it is `None`.
    fn reroute_rows(
        &self,
        entity_type: &'static str,
        closing: Option<&Arc<Partition>>,
        only: Option<Vec<Arc<str>>>,
    ) {
        let Some(placements) = self.placements.get(entity_type) else {
            return;
        };
        let holder = |key: &PartitionKey| {
            closing
                .filter(|closing| closing.key == *key)
                .cloned()
                .or_else(|| self.find(key))
        };
        let ids: Vec<Arc<str>> = only.unwrap_or_else(|| {
            placements
                .rows
                .iter()
                .map(|row| row.key().clone())
                .collect()
        });
        let mut queued = Queued::default();
        for id in ids {
            let _row = placements.lock([&id]);
            let current = || placements.rows.get(&id).map(|row| row.value().clone());
            // The route is asked before the row is held. A write that names no
            // route takes no stripe, so the row can be another one by then.
            let found = loop {
                let Some(row) = current().as_ref().and_then(Placement::row).cloned() else {
                    // Its delete is in transit; there is nothing to move.
                    break None;
                };
                let target =
                    (placements.resolve)(&self.root, row.as_ref()).and_then(|key| self.get(&key));
                let held = self.root.registry.hold_row(entity_type, &id);
                if let Some(current) = current()
                    && current.row().is_some_and(|now| Arc::ptr_eq(now, &row))
                {
                    break Some((held, current, row, target));
                }
            };
            let Some((_held, current, row, target)) = found else {
                continue;
            };
            let from = current.key().and_then(holder);
            if let (Some(from), Some(target)) = (&from, &target)
                && from.key == target.key
            {
                continue;
            }
            if let Some(from) = &from {
                let ticket = from.take_in_order(entity_type, &id);
                queued.turns.push((Arc::clone(from), ticket));
            }
            // Root's wave cannot write a partition's store; the row follows
            // it there like a write.
            let behind = Domain::propagating().is_some();
            match (target, current) {
                // The writes in transit are re-sent, in order, to land there.
                (Some(target), Placement::Sent(_, pending)) => {
                    placements
                        .rows
                        .insert(id, Placement::Sent(target.key.clone(), pending.clone()));
                    for (item, write) in pending {
                        self.send(entity_type, &target, vec![item], write, &mut queued);
                    }
                }
                (Some(target), _) if behind => {
                    let write = Write {
                        change: MEventType::SET,
                        origin: Origin::Local,
                        mode: EdgeApplyMode::Authoritative,
                        provenance: None,
                        place: true,
                    };
                    placements.rows.insert(
                        id,
                        Placement::Sent(
                            target.key.clone(),
                            vec![(Arc::clone(&row), write.clone())],
                        ),
                    );
                    self.send(entity_type, &target, vec![row], write, &mut queued);
                }
                (Some(target), _) => {
                    placements
                        .rows
                        .insert(id, Placement::In(target.key.clone(), Arc::clone(&row)));
                    target.transit.sent(&row, MEventType::SET);
                    let ticket = target.place_in_order(entity_type, row);
                    queued.turns.push((target, ticket));
                }
                (None, _) => {
                    placements.rows.insert(id, Placement::Held(row));
                }
            }
        }
        queued.run();
    }

    /// Apply a persisted event log, oldest first, as startup does: every
    /// shared event first, then every partitioned event in log order, each in
    /// the partition that holds its row once shared data is applied.
    ///
    /// A row whose partition is not open at the end of the log waits outside
    /// all of them, as it does live.
    pub(crate) fn replay(&self, events: Vec<(Item, MEventType)>) -> Result<(), PersistError> {
        let (shared, partitioned): (Vec<_>, Vec<_>) = events
            .into_iter()
            .partition(|(item, _)| !self.is_partitioned(item.entity_type()));
        let replay = |item: Item, change| {
            self.submit(
                &self.root,
                vec![item],
                change,
                Origin::Replay,
                EdgeApplyMode::Authoritative,
            )
        };
        for (item, change) in shared.into_iter().chain(partitioned) {
            replay(item, change)?;
        }
        Ok(())
    }

    /// Queue, in every open partition, the relationships `items` derive
    /// there.
    fn derive_in_partitions(
        &self,
        items: &[Item],
        change: MEventType,
        opened: &BTreeSet<PartitionKey>,
    ) {
        for mut partition in self.all() {
            // Held while it is queued: a close finds it queued.
            let ticket = loop {
                let admitting = partition.admission();
                if *admitting {
                    break partition.queue_derivation(Derivation {
                        items: items.to_vec(),
                        change,
                        is_opening: opened.contains(&partition.key),
                        operation: Operation::current(),
                    });
                }
                drop(admitting);
                // It closes, and an opening looks at what went meanwhile. Or it
                // was rebuilt, and the new one is told.
                match self.get(&partition.key) {
                    Some(now) if !Arc::ptr_eq(&now, &partition) => partition = now,
                    _ => break 0,
                }
            };
            if ticket > 0 {
                partition.dispatch(ticket);
            }
        }
    }

    /// Called by the root context once a shared write is applied.
    ///
    /// `derive` is whether the write runs relationships. A shared write
    /// derives in every open partition once, there, behind root's wave: a
    /// partition opened by this write establishes its `ensure_for` rows
    /// first.
    ///
    /// `is_past` is whether a log is read. Then no row is checked that comes to
    /// a partition: its parent can be further on in the log, and a start checks
    /// all rows once it is through.
    pub(crate) fn shared_write_applied(
        self: &Arc<Self>,
        items: &[Item],
        change: MEventType,
        derive: bool,
        is_past: bool,
    ) {
        let Some(entity_type) = items.first().map(|item| item.entity_type()) else {
            return;
        };
        if derive && change == MEventType::DEL {
            self.removals.fetch_add(1, Ordering::AcqRel);
        }
        let mut opened = BTreeSet::new();
        if self.schema.lifecycle == Some(entity_type) {
            for item in items {
                let key = PartitionKey(item.id());
                if change == MEventType::SET && self.get(&key).is_none() {
                    opened.insert(key);
                }
                let takes_along = derive && change == MEventType::DEL;
                self.follow_lifecycle(item, takes_along, is_past);
            }
        }
        let partitioned = |entity_type: &str| self.is_partitioned(entity_type);
        if !self.root.ensures_into(&partitioned) {
            opened.clear();
        }
        if derive
            && (!opened.is_empty() || self.root.derives_into(entity_type, change, &partitioned))
        {
            self.derive_in_partitions(items, change, &opened);
        }
        for (routed, route) in &self.schema.routes {
            let Route::Resolved {
                inputs,
                dependencies,
                ..
            } = route
            else {
                continue;
            };
            if !inputs.contains(&entity_type) {
                continue;
            }
            let affected = dependencies.as_ref().and_then(|dependencies| {
                let affects = dependencies.affects.get(entity_type)?;
                self.dependents_of(routed, items.iter().flat_map(|item| affects(item.as_ref())))
            });
            if affected.as_ref().is_some_and(Vec::is_empty) {
                continue;
            }
            let _topology = self.lock_topology();
            if is_past || !self.has_orphans {
                self.reroute_rows(routed, None, affected);
            } else {
                self.reroute_checked(routed, affected);
            }
        }
        if self
            .schema
            .subscriptions
            .as_ref()
            .is_some_and(|subscriptions| subscriptions.inputs.contains(&entity_type))
            || self
                .schema
                .spans
                .values()
                .any(|span| span.inputs.contains(&entity_type))
        {
            let mut watches = self.watches.lock();
            for watch in watches.values_mut() {
                self.place_again(watch);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::{
        entities::{client::Client, server::Server},
        server::{HandlerRegistry, MykoServerRuntime, RelationshipManager},
        store::StoreRegistry,
    };

    fn root() -> MykoServerContext {
        root_with(PartitionSchema::new())
    }

    fn root_with(schema: PartitionSchema) -> MykoServerContext {
        MykoServerContext::new(
            uuid::Uuid::new_v4(),
            Arc::new(StoreRegistry::new()),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::default(),
            Arc::new(crate::search::SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        )
        .with_partitions(schema)
    }

    /// The thread of a partition can want the row, so whoever holds it does
    /// not wait for that thread, nor run what can.
    #[cfg(debug_assertions)]
    #[test]
    fn a_thread_that_holds_a_row_waits_for_no_partition() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let partition = partitions.open(&PartitionKey::new("a"));
        let stops = |what: &dyn Fn()| {
            let _held = partition.ctx.registry.hold_row("Row", &"a".into());
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(what)).is_err()
        };
        assert!(stops(&|| partition.settle_all()));
        assert!(stops(&|| partition.settle(0)));
        assert!(stops(&|| partition.follow(Box::new(|| ()))));
        assert!(stops(&|| drop(root.registry.hold_row("Row", &"b".into()))));
        // A job can be queued meanwhile.
        assert!(!stops(&|| {
            partition.queue(Box::new(|| ()));
        }));
        partition.settle_all();
    }

    /// A close holds the topology while it waits for the writes in a partition.
    /// So a write that has to ask a route again does it once it is over.
    #[cfg(debug_assertions)]
    #[test]
    fn a_write_waits_for_the_topology_only_once_it_is_over() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let partition = partitions.open(&PartitionKey::new("a"));
        let write = |what: &dyn Fn()| {
            let write = || {
                partition.admit_here("Row", |_| {
                    what();
                    Ok(())
                })
            };
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(write)).is_ok_and(|it| it.is_ok())
        };
        let asks_again = || {
            let astray = BTreeMap::from([("Row", vec!["a".into()])]);
            whereabouts::later(partitions.this.clone(), Later::AskAgain(astray));
        };
        assert!(write(&asks_again));
        assert!(!write(&|| drop(partitions.lock_topology())));
        assert!(!write(&|| partitions.ask_again(BTreeMap::new())));
    }

    /// Whoever tells the partitions of a shared write has a list of them. One
    /// that is replaced just then is told in its new form.
    #[test]
    fn a_partition_that_is_replaced_is_told_of_a_shared_write() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let key = PartitionKey::new("a");
        let old = partitions.open(&key);
        let fresh = Partition::with_recovery(&partitions, key.clone(), Arc::clone(&old.recovery));
        let mut admitting = old.admitting.write();
        let telling = &partitions;
        std::thread::scope(|scope| {
            let (starts, started) = std::sync::mpsc::channel();
            scope.spawn(move || {
                assert!(starts.send(()).is_ok());
                telling.derive_in_partitions(&[], MEventType::DEL, &BTreeSet::new());
            });
            assert!(started.recv().is_ok());
            // It waits for the old one by now.
            std::thread::sleep(std::time::Duration::from_millis(50));
            partitions.open.insert(key, Arc::clone(&fresh));
            *admitting = false;
            drop(admitting);
        });
        assert_eq!(old.queued.load(Ordering::Acquire), 0);
        assert_eq!(fresh.queued.load(Ordering::Acquire), 1);
    }

    /// Runs `queues` on a partition whose worker is busy, closes it, makes it
    /// fail and opens it again. Returns the one that failed and the new one.
    fn fails_as_it_closes(
        partitions: &Arc<Partitions>,
        queues: impl FnOnce(&Arc<Partition>),
    ) -> (Arc<Partition>, Arc<Partition>) {
        let key = PartitionKey::new("a");
        let old = partitions.open(&key);
        let (fails, fail) = std::sync::mpsc::channel::<()>();
        old.domain.hand_off(move || {
            assert!(fail.recv().is_err(), "it fails when nobody holds the end");
            std::panic::resume_unwind(Box::new("a crash"));
        });
        queues(&old);
        partitions.close(&key);
        drop(fails);
        while old.domain.failure().is_none() {
            std::thread::yield_now();
        }
        let fresh = partitions.open(&key);
        (old, fresh)
    }

    /// Somebody lets go of the job that has the other end.
    fn is_let_go(operation: &Arc<()>) {
        let started = std::time::Instant::now();
        while Arc::strong_count(operation) > 1 {
            assert!(
                started.elapsed().as_secs() < 10,
                "nobody lets go of the job"
            );
            std::thread::yield_now();
        }
    }

    /// A partition fails while it closes, and opens again before anybody saw
    /// that. The jobs that wait in the old one are parts of operations. The new
    /// one takes writes at once.
    #[test]
    fn a_partition_that_failed_as_it_closed_lets_go_when_another_opens() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let operation = Arc::new(());
        let (_old, fresh) = fails_as_it_closes(&partitions, |old| {
            let part = (Arc::clone(old), Arc::clone(&operation));
            old.sequence(move || drop(part));
        });
        assert!(fresh.failure().is_none());
        is_let_go(&operation);
    }

    /// Whoever found a partition before it was over can still queue a job
    /// there, and nobody looks at that partition again.
    #[test]
    fn a_job_that_comes_to_a_partition_that_is_over_is_let_go() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let (old, _fresh) = fails_as_it_closes(&partitions, |_| ());
        let operation = Arc::new(());
        let part = (Arc::clone(&old), Arc::clone(&operation));
        old.queue(Box::new(move || drop(part)));
        is_let_go(&operation);
        let part = (Arc::clone(&old), Arc::clone(&operation));
        old.sequence(move || drop(part));
        is_let_go(&operation);
    }

    /// The operation ends although somebody still holds the partition that was
    /// to derive for it.
    #[test]
    fn an_operation_does_not_wait_for_a_partition_that_is_over() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let (ends, ended) = std::sync::mpsc::channel();
        // Else nobody waits for what an operation still does elsewhere.
        Operation::expect_stores();
        let (_old, _fresh) = fails_as_it_closes(&partitions, |_| {
            let derives = || {
                partitions.derive_in_partitions(&[], MEventType::DEL, &BTreeSet::new());
            };
            let ((), unstored) = Operation::run(derives);
            unstored.when_stored(move |_| assert!(ends.send(()).is_ok()));
        });
        let limit = std::time::Duration::from_secs(10);
        assert!(ended.recv_timeout(limit).is_ok(), "it never ends");
    }

    /// One that failed while it closed is dropped with what it had to derive.
    /// One that opened again is rebuilt, and the new one derives that.
    #[test]
    fn a_partition_that_opened_again_is_no_longer_one_that_closes() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let key = PartitionKey::new("a");
        let partition = partitions.open(&key);
        let (goes_on, waits) = std::sync::mpsc::channel::<()>();
        partition
            .domain
            .hand_off(move || assert!(waits.recv().is_err()));
        partitions.close(&key);
        assert!(partitions.closing.lock().contains_key(&key));
        assert!(Arc::ptr_eq(&partitions.open(&key), &partition));
        assert!(!partitions.closing.lock().contains_key(&key));
        drop(goes_on);
        partition.settle_all();
        assert!(!partition.domain.is_closed());
    }

    /// A partition finds a routed row, and the row leaves before the partition
    /// asks for its removal. It cannot write the row where it is now. When the
    /// row is to stay there, it need not, and does not fail for it.
    #[test]
    fn a_partition_leaves_a_routed_row_alone_that_left_and_is_to_stay() {
        let route = |_: &MykoServerContext, client: &Client| {
            client.address.as_deref().map(PartitionKey::new)
        };
        let root = root_with(PartitionSchema::new().route(&[], route));
        let partitions = root.partitions().expect("it has partitions");
        let partition = partitions.open(&PartitionKey::new("a"));
        partitions.open(&PartitionKey::new("b"));
        let server = Server {
            id: "there".into(),
            version: String::new(),
            address: String::new(),
            port: 0,
            started_at: String::new(),
        };
        root.set(&server).expect("a server is stored");
        let leaves = |server: &str| {
            let client = Client {
                id: server.into(),
                server_id: server.into(),
                address: Some("b".into()),
                windback: None,
            };
            root.set(&client).expect("a client is stored");
            let (tells, told) = std::sync::mpsc::channel();
            let (partitions, from) = (Arc::clone(&partitions), partition.ctx.clone());
            partition.domain.hand_off(move || {
                let removed = partitions.submit(
                    &from,
                    vec![Arc::new(client)],
                    MEventType::DEL,
                    Origin::Cascade,
                    EdgeApplyMode::Authoritative,
                );
                assert!(tells.send(removed).is_ok());
            });
            told.recv().expect("the partition asks")
        };
        assert_eq!(leaves("there").map_err(|error| error.message), Ok(()));
        assert!(leaves("nowhere").is_err());
        let there: Arc<str> = "there".into();
        assert!(partitions.is_at(&PartitionKey::new("b"), Client::ENTITY_NAME_STATIC, &there));
    }

    /// A queued job runs on the thread of whoever comes next. What it writes
    /// still belongs to the operation that queued it.
    #[test]
    fn a_job_that_another_thread_runs_belongs_to_the_operation_that_queued_it() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let partition = partitions.open(&PartitionKey::new("a"));
        let (ran, runs) = std::sync::mpsc::channel();
        let ((queued_by, ticket), _unstored) = Operation::run(|| {
            let job = move || {
                let operation = Operation::current().map(|operation| operation.id());
                assert!(ran.send(operation).is_ok());
            };
            let queued_by = Operation::current().map(|operation| operation.id());
            (queued_by, partition.sequence(job))
        });
        assert!(queued_by.is_some());
        let ((), _other) = Operation::run(|| partition.sequencer.run_until(ticket));
        assert_eq!(runs.recv(), Ok(queued_by));
    }
}
