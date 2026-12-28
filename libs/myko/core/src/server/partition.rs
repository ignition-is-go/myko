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
//! in the log. Whoever needs them gone removes them too.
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
//! There are three automatic rebuild attempts, with exponential backoff. The
//! budget resets after 30 seconds of healthy operation, not on every rebuild,
//! so a repeatedly crashing service cannot create an endless restart loop.
//! After exhaustion, inspect [`MykoServerContext::partition_recovery`] and request
//! another bounded cycle with [`MykoServerContext::retry_partition`]. Writes are
//! refused while the current generation is failed. A close cancels recovery;
//! reopening intentionally starts empty for keyed rows, as it always has.
//!
//! Retained local contexts and graph handles belong to the old generation;
//! reacquire the context with [`MykoServerContext::partition`] after recovery.
//! Use watched subscriptions and [`in_each_partition`](MykoServerContext::in_each_partition) services for automatic
//! rebinding. Refused derived writes are still reported as failures rather
//! than being silently retried as propagation crashes.
//!
//! # Re-routing
//!
//! Each routed type keeps the placement of every row it has seen. A write to
//! one of the types the resolver reads re-resolves each placed row and moves
//! the rows whose partition changed. A move and a write of the same row
//! exclude each other, so a row is in exactly one place at any instant and a
//! move carries the latest write.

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
use parking_lot::{Condvar, Mutex, MutexGuard, ReentrantMutex, ReentrantMutexGuard, RwLock};

use super::{
    MykoServerContext, OperationProvenance, context::Origin, pending_writes as pending,
    persister::PersistError, stored_answer::Operation,
};
use crate::{
    core::item::{AnyItem, Eventable},
    graph::EdgeApplyMode,
    request::RequestContext,
    store::{
        StoreRegistry,
        order::{self, Kept, Ordered, Place},
        transactions::AccessGate,
    },
    wire::MEventType,
};

mod ends;
mod held;
mod recovery;
mod reversal;
pub(crate) use held::is_taken;
pub use held::{LiveRows, Reads};
pub use recovery::PartitionRecovery;
use recovery::Recovery;
pub use reversal::{Replacement, ReversalPlan};
use waiting::Waiting;
mod transit;
mod waiting;
pub(crate) use transit::{Arrival, Leaves, Transit};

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
        }
    }

    const fn key(&self) -> Option<&PartitionKey> {
        match self {
            Self::In(key, _) | Self::Sent(key, _) => Some(key),
            Self::Held(_) => None,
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
    /// A write of a row and a move of that row hold the row's stripe. A
    /// reversal holds all of them, and writes and moves rows meanwhile.
    stripes: Vec<Ordered<ReentrantMutex<()>>>,
    /// The number of the first stripe among those of all routed types, which
    /// are taken by rising number.
    first: usize,
    hasher: ahash::RandomState,
    rows: DashMap<Arc<str>, Placement, ahash::RandomState>,
}

impl Placements {
    fn new(resolve: Resolve, dependencies: Option<Dependencies>, first: usize) -> Self {
        Self {
            first,
            resolve,
            dependencies,
            dependents: DashMap::with_hasher(ahash::RandomState::new()),
            stripes: (0..STRIPES)
                .map(|_| Ordered::new(Place::Stripes, ReentrantMutex::new(())))
                .collect(),
            hasher: ahash::RandomState::new(),
            rows: DashMap::with_hasher(ahash::RandomState::new()),
        }
    }

    /// Lock the stripes of `ids`, in one global order.
    fn lock<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a Arc<str>>,
    ) -> Vec<Kept<ReentrantMutexGuard<'_, ()>>> {
        let stripes: BTreeSet<usize> = ids
            .into_iter()
            .map(|id| usize::try_from(self.hasher.hash_one(id) % STRIPES).unwrap_or(0))
            .collect();
        stripes
            .into_iter()
            .filter_map(|nth| Some((nth, self.stripes.get(nth)?)))
            .map(|(nth, stripe)| {
                stripe.take_nth(self.first.saturating_add(nth), ReentrantMutex::lock)
            })
            .collect()
    }

    /// Lock every stripe, as [`Self::lock`] does.
    fn lock_all(&self) -> Vec<Kept<ReentrantMutexGuard<'_, ()>>> {
        let stripes = self.stripes.iter().enumerate();
        stripes
            .map(|(nth, stripe)| {
                stripe.take_nth(self.first.saturating_add(nth), ReentrantMutex::lock)
            })
            .collect()
    }

    /// [`Self::lock_all`] without waiting. `None` when one is held.
    fn try_lock_all(&self) -> Option<Vec<Kept<ReentrantMutexGuard<'_, ()>>>> {
        let stripes = self.stripes.iter();
        stripes
            .map(|stripe| stripe.try_hold(ReentrantMutex::try_lock))
            .collect()
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Applies one partition's routed writes and moves one at a time, in the
/// order they were admitted. A job is queued while its rows' stripes are
/// held, and run after they are released, so a wave a job runs can write the
/// same rows again.
struct Sequencer {
    state: Ordered<Mutex<Sequence>>,
    turn: Condvar,
}

impl Default for Sequencer {
    fn default() -> Self {
        Self {
            state: Ordered::new(Place::Short, Mutex::default()),
            turn: Condvar::new(),
        }
    }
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
    /// Queue `job` behind every job queued before it. Returns its ticket.
    fn queue(&self, job: Job) -> u64 {
        let mut sequence = self.state.take(Mutex::lock);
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
        let mut sequence = self.state.take(Mutex::lock);
        loop {
            if sequence.applied >= ticket || sequence.runner == Some(me) {
                return;
            }
            if sequence.runner.is_some() {
                sequence.let_go(|sequence| {
                    order::wait(Place::Turn);
                    self.turn.wait(sequence);
                });
                continue;
            }
            sequence.runner = Some(me);
            while let Some(job) = sequence.queue.pop_front() {
                let ran = sequence.let_go(|sequence| {
                    MutexGuard::unlocked(sequence, || {
                        let _turn = order::take(Place::Turn);
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                    })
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

/// Work that was queued while the stripes of its rows, or the topology, were
/// held. It runs once they are released: what it delivers may write the same
/// rows again, or open a partition.
#[derive(Default)]
struct Queued {
    /// Jobs that wait for root, by the ticket of [`Partition::queue`].
    sent: Vec<(Arc<Partition>, u64)>,
    /// Jobs of a [`Sequencer`], by its ticket.
    turns: Vec<(Arc<Partition>, u64)>,
}

impl Queued {
    fn sent(partition: &Arc<Partition>, ticket: u64) -> Self {
        Self {
            sent: vec![(Arc::clone(partition), ticket)],
            turns: Vec::new(),
        }
    }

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

/// One open partition.
pub(crate) struct Partition {
    key: PartitionKey,
    domain: Domain,
    ctx: MykoServerContext,
    /// `true` while the partition takes writes. A write holds it shared; the
    /// close takes it exclusively, so it sees every admitted write.
    admitting: Ordered<RwLock<bool>>,
    /// Writes that follow a shared write, until root hands them over.
    waiting: Arc<Ordered<Mutex<VecDeque<Job>>>>,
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
    /// What each service started here returned, by service, held until the
    /// service stops or this partition is dropped.
    services: Ordered<Mutex<HashMap<u64, Box<dyn std::any::Any + Send>>>>,
    /// Set once something an admitted write derived here was refused.
    failure: std::sync::OnceLock<PersistError>,
    recovery: Arc<Recovery>,
    _relay: SubscriptionGuard,
}

impl Partition {
    fn open(partitions: &Arc<Partitions>, key: PartitionKey) -> Arc<Self> {
        Self::with_recovery(partitions, key, Arc::new(Recovery::default()))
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
        let waiting = Arc::new(Ordered::new(
            Place::Short,
            Mutex::new(VecDeque::<Job>::new()),
        ));
        let (courier, relay) = Domain::root().enter(|| {
            let courier = Cell::new(0_u64);
            let waiting = Arc::clone(&waiting);
            let domain = domain.clone();
            let relay = courier.subscribe(move |_| {
                // Handed over under the lock, so a close that takes it sees
                // each write either handed over or still waiting.
                let mut writes = waiting.take(Mutex::lock);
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
            admitting: Ordered::new(Place::Admitting, RwLock::new(true)),
            waiting,
            transit,
            courier,
            queued: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            applied: AtomicU64::new(0),
            sequencer: Sequencer::default(),
            services: Ordered::new(Place::Short, Mutex::new(HashMap::new())),
            failure: std::sync::OnceLock::new(),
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

    /// Apply a write on the calling thread, on this partition's tick.
    fn write(
        &self,
        items: Vec<Item>,
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        let entity_type = items.first().map_or("mutation", |item| item.entity_type());
        if let Some(failed) = self.failed(entity_type) {
            return Err(failed);
        }
        // A write that followed a shared write may still be on its way here.
        // This one was made later, so it waits for that one to be applied. A
        // write made from this partition's own wave is already in order. It
        // waits before it is admitted: a close waits for what is admitted, and
        // what this waits for can be a close.
        //
        // A write that holds the access gate waited before it took the gate,
        // see `Partitions::catch_up`. What was sent here since then was sent
        // beside this write, which goes ahead of it, as a write does that is
        // made between this wait and the next line. A holder that began
        // earlier goes ahead of what it sent here itself: the thread of this
        // partition can want the gate to apply that.
        if !AccessGate::held() {
            self.catch_up();
        }
        // Asked before `enter`, which makes it so. A write made on this
        // partition's own domain derives from one it admitted, and the close
        // runs behind it.
        let is_derived = Domain::current() == self.domain;
        self.domain.enter(|| {
            let items = if change == MEventType::SET && origin == Origin::Replay {
                self.standing(items)
            } else {
                items
            };
            if items.is_empty() {
                return Ok(());
            }
            self.ctx.submit_local_when(items, change, origin, mode, || {
                // Held until the write is applied: a close waits for it.
                let admitting = self.admitting.hold(RwLock::read_recursive);
                if !*admitting && !is_derived {
                    return Err(self.closed(entity_type));
                }
                Ok(admitting)
            })
        })
    }

    /// Wait until every write sent here behind a shared write is applied,
    /// unless this thread runs this partition's wave and is already behind
    /// them.
    fn catch_up(&self) {
        if self.behind() {
            // Whoever queued a job may not have got to its dispatch yet.
            let queued = self.queued.load(Ordering::Acquire);
            if self.sent.load(Ordering::Acquire) < queued {
                self.dispatch(queued);
            }
            self.settle_all();
        }
    }

    /// Wait until every write admitted here before the call is applied.
    pub(crate) fn settle_all(&self) {
        StoreRegistry::assert_none_held("wait for a partition");
        order::wait(Place::Room);
        let sent = self.sent.load(Ordering::Acquire);
        self.domain.flush();
        self.applied.fetch_max(sent, Ordering::AcqRel);
    }

    /// Queue a job in admission order. Call it with the rows' stripes held,
    /// and [`settle`](Self::settle) the ticket once they are released.
    fn sequence(&self, job: impl FnOnce() + Send + 'static) -> u64 {
        let operation = Operation::current();
        self.sequencer
            .queue(Box::new(move || Operation::within(operation, job)))
    }

    /// Run queued jobs through `ticket`: now, or, from root's wave, behind it.
    fn settle(self: &Arc<Self>, ticket: u64) {
        StoreRegistry::assert_none_held("wait for a partition");
        if AccessGate::held() {
            // The job is queued, so it has its place. Running the queue can
            // wait for this partition or for whoever runs it now, and either
            // can want the gate.
            let partition = Arc::clone(self);
            AccessGate::after(move || partition.settle(ticket));
            return;
        }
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
        let queued = self.queued.load(Ordering::Acquire);
        self.applied.load(Ordering::Acquire) < queued && Domain::current() != self.domain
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
        let ticket = self.queue_following(items, change, origin, mode, provenance)?;
        self.dispatch(ticket);
        Ok(())
    }

    /// [`Self::write_following`] up to the ticket for [`Self::dispatch`]. An
    /// undo that holds this partition finds it admitted and queued, or not
    /// begun. What the dispatch sets off runs once the gate is free.
    fn queue_following(
        self: &Arc<Self>,
        items: &[Item],
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
        provenance: Option<OperationProvenance>,
    ) -> Result<u64, PersistError> {
        self.ctx
            .registry
            .with_mutation(|| self.admit_following(items, change, origin, mode, provenance))
    }

    /// The part of it that needs the gate.
    fn admit_following(
        self: &Arc<Self>,
        items: &[Item],
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
        provenance: Option<OperationProvenance>,
    ) -> Result<u64, PersistError> {
        let admitting = self.admitting.hold(RwLock::read_recursive);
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
        let mut ticket = 0;
        self.ctx.admit(
            items,
            change,
            origin,
            mode,
            |item| self.admitted(item),
            |origin| {
                for item in items {
                    self.transit.sent(item, change);
                }
                let partition = Arc::clone(self);
                let items = items.to_vec();
                ticket = self.queue(Box::new(move || {
                    let _operation = partition.ctx.restore_operation(provenance);
                    partition.apply(items, change, origin, mode);
                }));
            },
        )?;
        // A close finds it queued.
        drop(admitting);
        Ok(ticket)
    }

    /// A row's latest admitted value here: a write still in transit, or
    /// else the stored row.
    fn admitted(&self, item: &Item) -> Option<Item> {
        self.row(item.entity_type(), &item.id())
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
        let mut waiting = self.waiting.take(Mutex::lock);
        waiting.push_back(job);
        let ticket = self.queued.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        drop(waiting);
        ticket
    }

    /// Have root hand over what waits up to `ticket`. What root delivers
    /// meanwhile runs on this thread, and can write.
    fn dispatch(&self, ticket: u64) {
        StoreRegistry::assert_none_held("run what root delivers");
        order::batch(|| self.courier.set(ticket));
        // After it was asked. Whoever reads the number and then waits for the
        // partition waits for these jobs too.
        self.sent.fetch_max(ticket, Ordering::AcqRel);
    }

    /// Apply an admitted write here, whether or not the partition still
    /// admits writes. It is in the log, so an edge that lost an end since waits
    /// and is not refused.
    fn apply(&self, items: Vec<Item>, change: MEventType, origin: Origin, mode: EdgeApplyMode) {
        let result = self.domain.enter(|| {
            let (items, mode) = match (origin, change) {
                (Origin::Admitted | Origin::Replay, MEventType::SET) => {
                    (self.standing(items), EdgeApplyMode::Replay)
                }
                _ => (items, mode),
            };
            if items.is_empty() {
                return Ok(());
            }
            // What the write derives can want the access gate, which comes
            // before the gate of this partition.
            let reaches = super::reaches_access(items.iter());
            self.ctx.registry.access_gate().hold(false, reaches, || {
                self.ctx.submit_local(items, change, origin, mode)
            })
        });
        if let Err(error) = result {
            self.fail(error);
        }
    }

    /// Run, here, the relationships a shared write applied in root derives
    /// in this partition. Root admitted the write, so what it derives here
    /// is applied as part of it.
    fn derive(&self, items: &[Item], change: MEventType, opened: bool) {
        let result = self.domain.enter(|| {
            if opened {
                self.ctx.ensure_relations()?;
            }
            self.ctx.derive_relations(items, change)
        });
        if let Err(error) = result {
            self.fail(error);
        }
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
    #[must_use]
    fn close_behind_writes(self: Arc<Self>) -> Queued {
        let partition = Arc::clone(&self);
        let ticket = self.queue(Box::new(move || {
            // Its services stop on its own worker, while its domain still
            // runs what their drops write.
            let services = std::mem::take(&mut *partition.services.take(Mutex::lock));
            drop(services);
            // Root can hand over the last writes together with this job. What
            // they changed is delivered once the job is done, and a closed
            // domain delivers nothing. So the close is a unit of its own.
            let domain = partition.domain.clone();
            domain.hand_off(move || {
                partition.domain.close();
                // Releasing a partition's graphs is not its worker's work.
                crate::core::off_wave::off_wave(move || drop(partition));
            });
        }));
        Queued::sent(&self, ticket)
    }

    fn store(&self, entity_type: &str) -> Arc<crate::store::EntityStore> {
        self.ctx.registry.get_or_create(entity_type)
    }

    /// Remove a row because it now belongs elsewhere. Not an entity deletion:
    /// nothing is persisted and no relationship runs.
    fn take(&self, entity_type: &str, id: &Arc<str>) -> Option<Item> {
        self.take_when(entity_type, id, |remove| remove())
    }

    /// [`take`](Self::take) for an undo that said so with `sent`. It takes
    /// nothing when the row was written here since.
    fn take_sent(&self, sent: &Item) {
        let id = sent.id();
        self.ctx.registry.with_mutation(|| {
            drop(self.take_when(sent.entity_type(), &id, |remove| {
                let _held = self.ctx.registry.hold_row(sent.entity_type(), &id);
                let is_late = self.transit.arrives(sent) == Arrival::Late;
                (!is_late).then(remove).flatten()
            }));
        });
    }

    /// Runs `remove` with what takes the row out of the store. It can take
    /// locks first: the step is held around the store alone.
    fn take_when(
        &self,
        entity_type: &str,
        id: &Arc<str>,
        remove: impl FnOnce(&dyn Fn() -> Option<Item>) -> Option<Item>,
    ) -> Option<Item> {
        let store = self.store(entity_type);
        // A row that leaves or comes is a step as any other write is. A row
        // of another type can sit under it.
        let row = self
            .domain
            .batch(|| remove(&|| self.ctx.registry.step([entity_type], || store.remove(id))));
        if let Some(row) = &row {
            self.ctx
                .track_relations(std::slice::from_ref(row), MEventType::DEL);
            self.ctx.search_index().remove_entity(entity_type, id);
            self.left(row);
        }
        row
    }

    /// Remove a row that moved away, behind the writes queued before.
    fn take_in_order(self: &Arc<Self>, entity_type: &'static str, id: &Arc<str>) -> u64 {
        let partition = Arc::clone(self);
        let id = Arc::clone(id);
        self.sequence(move || drop(partition.take(entity_type, &id)))
    }

    /// Insert a row that was moved here, behind the writes queued before.
    fn place_in_order(self: &Arc<Self>, entity_type: &'static str, row: Item) -> u64 {
        let partition = Arc::clone(self);
        self.sequence(move || partition.place(entity_type, row))
    }

    /// Insert a row that was moved here.
    fn place(&self, entity_type: &str, row: Item) {
        let store = self.store(entity_type);
        let rows = [row];
        self.domain.batch(|| {
            self.ctx.registry.step([entity_type], || {
                for row in &rows {
                    drop(store.insert(row.id(), Arc::clone(row)));
                }
            });
        });
        self.ctx.track_relations(&rows, MEventType::SET);
        for row in &rows {
            self.ctx.search_index().index_item(row);
        }
        self.ctx.ends_came(&rows);
        self.domain.enter(|| self.bring_back());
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
    /// Keyed rows for which something is not there yet: their partition, or an
    /// end of an edge.
    waiting: Waiting,
    /// The partitioned types that are edges or can be the end of one.
    in_graphs: HashSet<&'static str>,
    /// Every partition still alive, closing ones included, for a one-shot
    /// read on root made from inside one of their waves.
    alive: Ordered<Mutex<Vec<Weak<Partition>>>>,
    placements: HashMap<&'static str, Placements>,
    /// Serializes opening, closing and re-routing, see [`Self::rearrange`]. A
    /// reversal holds it, and can open and close partitions itself.
    topology: Ordered<ReentrantMutex<()>>,
    /// What a reversal that is being applied does in each partition, until
    /// it is queued there.
    reversing: Ordered<Mutex<BTreeMap<PartitionKey, Job>>>,
    /// These partitions, for a write that lands after the call that sent it.
    this: Weak<Self>,
    /// Live client subscriptions, while the hook reads shared data.
    watches: Ordered<Mutex<HashMap<u64, Watched>>>,
    next_watch: AtomicU64,
    /// Services started in every open partition, by id.
    services: Ordered<Mutex<BTreeMap<u64, Starter>>>,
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
            drop(partitions.watches.take(Mutex::lock).remove(&self.id));
        }
    }
}

impl Partitions {
    pub(crate) fn new(schema: PartitionSchema, root: &MykoServerContext) -> Arc<Self> {
        let resolved = |route: &Route| matches!(route, Route::Resolved { .. });
        // By name, as an undo takes them.
        let routed: BTreeSet<&'static str> = schema
            .routes
            .iter()
            .filter(|(_, route)| resolved(route))
            .map(|(kind, _)| *kind)
            .collect();
        let stripes = usize::try_from(STRIPES).unwrap_or(usize::MAX);
        let placements = schema
            .routes
            .iter()
            .filter_map(|(entity_type, route)| match route {
                Route::Resolved {
                    resolve,
                    dependencies,
                    ..
                } => {
                    let before = routed.range(..*entity_type).count();
                    let first = before.saturating_mul(stripes);
                    let placements =
                        Placements::new(Arc::clone(resolve), dependencies.clone(), first);
                    Some((*entity_type, placements))
                }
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
        let schema = Arc::new(schema);
        let kinds: Vec<_> = schema.routes.keys().copied().collect();
        let in_graphs = ends::in_graphs(&kinds);
        let declared = Arc::clone(&schema);
        root.registry
            .declare_partitioned(Arc::new(move |entity_type| {
                declared.is_partitioned(entity_type)
            }));
        let partitions = Arc::new_cyclic(|partitions: &Weak<Self>| Self {
            schema,
            root: root.as_partition_member(partitions.clone()),
            open: DashMap::with_hasher(ahash::RandomState::new()),
            waiting: Waiting::default(),
            in_graphs,
            alive: Ordered::new(Place::Short, Mutex::new(Vec::new())),
            placements,
            topology: Ordered::new(Place::Topology, ReentrantMutex::new(())),
            reversing: Ordered::new(Place::Short, Mutex::default()),
            this: partitions.clone(),
            watches: Ordered::new(Place::Watches, Mutex::new(HashMap::new())),
            next_watch: AtomicU64::new(0),
            services: Ordered::new(Place::Services, Mutex::new(BTreeMap::new())),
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
        let mut watches = self.watches.take(Mutex::lock);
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
        let mut watches = self.watches.take(Mutex::lock);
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
        let mut watches = self.watches.take(Mutex::lock);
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
        for watch in self.watches.take(Mutex::lock).values_mut() {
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
        for watch in self.watches.take(Mutex::lock).values_mut() {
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
            .take(Mutex::lock)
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
    /// nothing takes is held by its placement. The rows are in the log, so
    /// none is refused for what an edge schema says of new ones.
    pub(crate) fn load(&self, rows: Vec<Item>) -> Result<(), PersistError> {
        let (opening, partitioned): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .partition(|row| self.schema.lifecycle == Some(row.entity_type()));
        let land = |rows: Vec<Item>| {
            self.submit(
                &self.root,
                rows,
                MEventType::SET,
                Origin::Replay,
                EdgeApplyMode::Replay,
            )
        };
        for row in opening {
            land(vec![row])?;
        }
        // A store hands its rows over in an order of its own. The edges come
        // last and together, since an edge can be the end of another.
        let is_edge = |row: &Item| {
            inventory::iter::<crate::graph::EdgeRegistration>
                .into_iter()
                .any(|edge| edge.edge_type == row.entity_type())
        };
        let (edges, others): (Vec<_>, Vec<_>) = partitioned
            .into_iter()
            .filter(|row| {
                let Some(Route::Keyed(key_of)) = self.schema.routes.get(row.entity_type()) else {
                    return true;
                };
                let key = key_of(row.as_ref());
                let is_open = key.as_ref().is_some_and(|key| self.open.contains_key(key));
                if !is_open {
                    self.waiting.put(key, row, Vec::new());
                }
                is_open
            })
            .partition(is_edge);
        for row in others {
            land(vec![row])?;
        }
        land(edges)
    }

    /// Rows that no partition shows for want of something, by type.
    pub(crate) fn held_rows(&self) -> BTreeMap<Arc<str>, usize> {
        let mut held: BTreeMap<Arc<str>, usize> = BTreeMap::new();
        for row in self.waiting.all() {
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

    /// The rows of `entity_type` that no partition shows for want of
    /// something.
    pub(crate) fn held_of(&self, entity_type: &str) -> Vec<Item> {
        let mut held = self.waiting.all();
        held.retain(|row| row.entity_type() == entity_type);
        if let Some(placements) = self.placements.get(entity_type) {
            held.extend(
                placements
                    .rows
                    .iter()
                    .filter_map(|entry| match entry.value() {
                        Placement::Held(row) => Some(Arc::clone(row)),
                        _ => None,
                    }),
            );
        }
        held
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

    /// A routed row as `key` has it once every admitted write of it is
    /// applied. `None` when the type is not routed.
    pub(crate) fn placed_in(
        &self,
        entity_type: &str,
        key: &PartitionKey,
        id: &Arc<str>,
    ) -> Option<Option<Item>> {
        let placements = self.placements.get(entity_type)?;
        let placed = placements
            .rows
            .get(id)
            .filter(|placed| placed.value().key() == Some(key))
            .and_then(|placed| placed.value().row().cloned());
        Some(placed)
    }

    /// The routed rows of a type as `key` has them once every admitted write
    /// is applied. `None` when the type is not routed.
    pub(crate) fn all_placed_in(&self, entity_type: &str, key: &PartitionKey) -> Option<Vec<Item>> {
        let placements = self.placements.get(entity_type)?;
        Some(
            placements
                .rows
                .iter()
                .filter(|placed| placed.value().key() == Some(key))
                .filter_map(|placed| placed.value().row().cloned())
                .collect(),
        )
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

    pub(crate) fn open(self: &Arc<Self>, key: PartitionKey) -> Arc<Partition> {
        self.rearrange(|queued| self.open_held(key, queued))
    }

    /// Runs `work` while nobody else opens, closes or re-routes. What `work`
    /// queued runs once the next one is let in, in the order in which it was
    /// queued. What root delivers then can open a partition too, here or on a
    /// thread that this one waits for.
    fn rearrange<T>(&self, work: impl FnOnce(&mut Vec<Queued>) -> T) -> T {
        let mut queued = Vec::new();
        let topology = self.topology.take(ReentrantMutex::lock);
        let done = work(&mut queued);
        drop(topology);
        queued.into_iter().for_each(Queued::run);
        done
    }

    /// Opens or closes the partition of a lifecycle row, as root has the row
    /// now. Two writes of the row can come here in the other order than they
    /// had in memory, and whoever comes last sees what both left.
    fn follow_lifecycle(self: &Arc<Self>, row: &Item) {
        self.rearrange(|queued| {
            let (registry, id) = (&self.root.registry, row.id());
            let is_there = registry.one_row(row.entity_type(), &id).is_some();
            let key = PartitionKey(id);
            if is_there {
                drop(self.open_held(key, queued));
            } else {
                self.close_held(&key, queued);
            }
        });
    }

    /// [`Self::open`] for a caller that holds the topology.
    fn open_held(self: &Arc<Self>, key: PartitionKey, queued: &mut Vec<Queued>) -> Arc<Partition> {
        if let Some(partition) = self.get(&key) {
            return partition;
        }
        let partition = Partition::open(self, key.clone());
        {
            let mut alive = self.alive.take(Mutex::lock);
            alive.retain(|member| member.strong_count() > 0);
            alive.push(Arc::downgrade(&partition));
        }
        // The rows that waited for it are on their way before anybody can find
        // the partition and write one of them. They are older.
        let held = self.waiting.take_all(&Some(partition.key.clone()));
        let follows_shared =
            SharedWrite::active() || Domain::propagating().is_some_and(|wave| wave.is_root());
        for row in &held {
            partition.remember(row, MEventType::SET);
        }
        if !held.is_empty() {
            let change = MEventType::SET;
            let (origin, mode) = (Origin::Replay, EdgeApplyMode::Replay);
            let landed = if follows_shared {
                partition
                    .queue_following(&held, change, origin, mode, None)
                    .map(|ticket| queued.push(Queued::sent(&partition, ticket)))
            } else {
                partition.write(held, change, origin, mode)
            };
            if let Err(error) = landed {
                tracing::error!(partition = %partition.key, %error, "the rows that waited were refused");
            }
        }
        self.open.insert(key, Arc::clone(&partition));
        for (id, starter) in self.services.take(Mutex::lock).iter() {
            queued.push(self.start_service(&partition, *id, Arc::clone(starter)));
        }
        for entity_type in self.placements.keys() {
            queued.push(self.reroute_rows(entity_type, None, None));
        }
        for watch in self.watches.take(Mutex::lock).values() {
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

    /// Start `starter` in every open partition now and in each one opened
    /// later, until the returned handle drops.
    pub(crate) fn run_in_each(self: &Arc<Self>, starter: &Starter) -> PartitionServices {
        let id = self.next_service.fetch_add(1, Ordering::Relaxed);
        self.rearrange(|queued| {
            self.services
                .take(Mutex::lock)
                .insert(id, Arc::clone(starter));
            for partition in self.all() {
                queued.push(self.start_service(&partition, id, Arc::clone(starter)));
            }
        });
        PartitionServices(Services::Each {
            partitions: self.this.clone(),
            id,
        })
    }

    /// Start service `id` on `partition`'s worker, in its domain, behind
    /// every delivery root has produced so far. A service stopped before it
    /// starts there is dropped as soon as it is built.
    #[must_use]
    fn start_service(&self, partition: &Arc<Partition>, id: u64, starter: Starter) -> Queued {
        let target = Arc::downgrade(partition);
        let partitions = self.this.clone();
        let ticket = partition.queue(Box::new(move || {
            let Some(partition) = target.upgrade() else {
                return;
            };
            let service = partition.ctx.in_domain(|| starter(&partition.ctx));
            let Some(partitions) = partitions.upgrade() else {
                return;
            };
            let registered = partitions.services.take(Mutex::lock);
            if registered.contains_key(&id) {
                partition.services.take(Mutex::lock).insert(id, service);
                drop(registered);
            } else {
                drop(registered);
                drop(service);
            }
        }));
        Queued::sent(partition, ticket)
    }

    fn stop_service(&self, id: u64) {
        let mut registered = self.services.take(Mutex::lock);
        registered.remove(&id);
        let stopped: Vec<_> = self
            .all()
            .iter()
            .filter_map(|partition| partition.services.take(Mutex::lock).remove(&id))
            .collect();
        drop(registered);
        drop(stopped);
    }

    pub(crate) fn close(&self, key: &PartitionKey) {
        self.rearrange(|queued| self.close_held(key, queued));
    }

    /// [`Self::close`] for a caller that holds the topology.
    fn close_held(&self, key: &PartitionKey, queued: &mut Vec<Queued>) {
        let Some((_, partition)) = self.open.remove(key) else {
            return;
        };
        *partition.admitting.take(RwLock::write) = false;
        for entity_type in self.placements.keys() {
            queued.push(self.reroute_rows(entity_type, Some(&partition), None));
        }
        self.unplace_subscriptions(key);
        queued.push(partition.close_behind_writes());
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

    /// Waits as [`Self::submit`] would for the partitions that `items` are
    /// written to. A write that takes the access gate calls it first: under the
    /// gate nothing waits for a partition.
    pub(crate) fn catch_up(&self, items: &[Item]) {
        // Each of these is applied behind what its partition was sent, or is
        // already in order, and waits for nothing.
        if AccessGate::held()
            || SharedWrite::active()
            || pending::capturing()
            || Domain::propagating().is_some()
        {
            return;
        }
        let mut written = Vec::new();
        for item in items {
            match self.schema.routes.get(item.entity_type()) {
                // The rest of the write follows its shared part.
                None => return,
                Some(Route::Keyed(key_of)) => {
                    let partition = key_of(item.as_ref()).and_then(|key| self.get(&key));
                    written.extend(partition);
                }
                Some(Route::Resolved { .. }) => {}
            }
        }
        for partition in written {
            partition.catch_up();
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
        let mut shared = Vec::new();
        let mut keyed: BTreeMap<PartitionKey, (Arc<Partition>, Vec<Item>)> = BTreeMap::new();
        let mut resolved: BTreeMap<&'static str, Vec<Item>> = BTreeMap::new();
        let mut closing = Vec::new();
        for item in items {
            match self.schema.routes.get(item.entity_type()) {
                None => shared.push(item),
                Some(Route::Keyed(key_of)) => {
                    let key = key_of(item.as_ref())
                        .ok_or_else(|| Self::no_partition(item.entity_type(), None))?;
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

        let leaving = if change == MEventType::SET && origin.should_prepare() {
            let rows: Vec<_> = keyed
                .values()
                .flat_map(|(_, items)| items)
                .chain(resolved.values().flatten())
                .chain(&shared)
                .cloned()
                .collect();
            self.check_ends(&rows, &[], mode)?
        } else {
            Vec::new()
        };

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
            for (entity_type, items) in &resolved {
                self.refuse_resolved_outside(entity_type, items, change, wave)?;
            }
        }
        let root_wave = propagating.as_ref().is_some_and(Domain::is_root);

        // Shared data first: a partition applies the shared part of a write
        // before the partition part. A write made from root's wave reaches a
        // partition the same way, after the wave's own deliveries.
        let follows_shared = !shared.is_empty() || SharedWrite::active() || root_wave;
        if !shared.is_empty() {
            let _shared = SharedWrite::begin();
            self.root.submit_local(shared, change, origin, mode)?;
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
        self.take_out(leaving);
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
    fn refuse_resolved_outside(
        &self,
        entity_type: &'static str,
        items: &[Item],
        change: MEventType,
        wave: &Domain,
    ) -> Result<(), PersistError> {
        let Some(placements) = self.placements.get(entity_type) else {
            return Ok(());
        };
        for item in items {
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
                        continue;
                    };
                    Some(key)
                }
            };
            let partition = key.as_ref().and_then(|key| self.get(key));
            if partition.is_none_or(|partition| partition.domain != *wave) {
                return Err(backwards(entity_type, key.as_ref()));
            }
        }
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
        let result = {
            let _rows = placements.lock(&ids);
            items.into_iter().zip(ids).try_for_each(|(item, id)| {
                self.admit_routed(
                    entity_type,
                    placements,
                    (item, id),
                    write,
                    follows_shared,
                    &mut queued,
                )
            })
        };
        queued.run();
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
        let previous = placements.rows.get(&id).map(|row| row.value().clone());
        if write.change == MEventType::SET
            && let Some(dependencies) = &placements.dependencies
        {
            for key in (dependencies.reads)(item.as_ref()) {
                placements
                    .dependents
                    .entry(key)
                    .or_default()
                    .insert(id.clone());
            }
        }
        let target = match write.change {
            MEventType::SET => {
                (placements.resolve)(&self.root, item.as_ref()).and_then(|key| self.get(&key))
            }
            MEventType::DEL => previous
                .as_ref()
                .and_then(Placement::key)
                .and_then(|key| self.get(key)),
        };
        let from = previous
            .as_ref()
            .and_then(Placement::key)
            .and_then(|key| self.get(key));
        let before = previous.as_ref().and_then(Placement::row).cloned();
        // Held until the write is queued: a close that takes it exclusively
        // finds the row placed and moves it.
        let gate = target.clone();
        let admitting = gate
            .as_ref()
            .map(|target| target.admitting.hold(RwLock::read_recursive));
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
        let ctx = target.as_ref().map_or(&self.root, |target| &target.ctx);
        let write = Write {
            // The stripe keeps the writes of the row in one order.
            origin: ctx.admit(
                std::slice::from_ref(&item),
                write.change,
                write.origin,
                write.mode,
                |_| before.clone(),
                |_| (),
            )?,
            ..write.clone()
        };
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
            return Ok(());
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
            return Ok(());
        }
        match write.change {
            MEventType::SET => drop(
                placements
                    .rows
                    .insert(id, Placement::In(target.key.clone(), Arc::clone(&item))),
            ),
            MEventType::DEL => drop(placements.rows.remove(&id)),
        }
        let partition = Arc::clone(&target);
        let ticket = target.sequence(move || {
            let _operation = partition.ctx.restore_operation(write.provenance);
            partition.apply(vec![item], write.change, write.origin, write.mode);
        });
        queued.turns.push((target, ticket));
        Ok(())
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
            let Some(Placement::Sent(key, mut pending)) =
                placements.rows.get(&id).map(|row| row.value().clone())
            else {
                continue;
            };
            let Some(index) = pending
                .iter()
                .position(|(sent, _)| Arc::ptr_eq(sent, &item))
            else {
                continue;
            };
            if key != via.key {
                continue;
            }
            pending.remove(index);
            if pending.is_empty() {
                match write.change {
                    MEventType::SET => drop(
                        placements
                            .rows
                            .insert(id, Placement::In(key, Arc::clone(&item))),
                    ),
                    MEventType::DEL => drop(placements.rows.remove(&id)),
                }
            } else {
                placements.rows.insert(id, Placement::Sent(key, pending));
            }
            landing.push(item);
        }
        if landing.is_empty() {
            return;
        }
        let partition = Arc::clone(via);
        let ticket = via.sequence(move || {
            if write.place {
                for row in landing {
                    partition.place(entity_type, row);
                }
            } else {
                let _operation = partition.ctx.restore_operation(write.provenance);
                partition.apply(landing, write.change, write.origin, write.mode);
            }
        });
        drop(rows);
        via.settle(ticket);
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

    /// Re-resolve every placed row of `entity_type` and move the rows whose
    /// partition changed. `closing` is a partition that was just removed from
    /// the open set and still holds its rows.
    ///
    /// Only the rows `only` names, or every row when it is `None`. The caller
    /// runs what this queued once it has let go of the topology.
    #[must_use]
    fn reroute_rows(
        &self,
        entity_type: &'static str,
        closing: Option<&Arc<Partition>>,
        only: Option<Vec<Arc<str>>>,
    ) -> Queued {
        let Some(placements) = self.placements.get(entity_type) else {
            return Queued::default();
        };
        let holder = |key: &PartitionKey| {
            closing
                .filter(|closing| closing.key == *key)
                .cloned()
                .or_else(|| self.get(key))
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
            let Some(current) = placements.rows.get(&id).map(|row| row.value().clone()) else {
                continue;
            };
            let Some(row) = current.row().cloned() else {
                // Its delete is in transit; there is nothing to move.
                continue;
            };
            let from = current.key().and_then(holder);
            let target =
                (placements.resolve)(&self.root, row.as_ref()).and_then(|key| self.get(&key));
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
                    let ticket = target.place_in_order(entity_type, row);
                    queued.turns.push((target, ticket));
                }
                (None, _) => {
                    placements.rows.insert(id, Placement::Held(row));
                }
            }
        }
        queued
    }

    /// Apply a persisted event log, oldest first, as startup does: every
    /// shared event first, then every partitioned event in log order, each in
    /// the partition that holds its row once shared data is applied.
    ///
    /// A keyed event is dropped when its partition is not open at the end of
    /// the log or closes after it, as the partition's store was when it
    /// closed. A routed row survives a close, as it does live.
    pub(crate) fn replay(&self, events: Vec<(Item, MEventType)>) -> Result<(), PersistError> {
        let last_close: HashMap<PartitionKey, usize> = events
            .iter()
            .enumerate()
            .filter(|(_, (item, change))| {
                *change == MEventType::DEL && self.schema.lifecycle == Some(item.entity_type())
            })
            .map(|(index, (item, _))| (PartitionKey(item.id()), index))
            .collect();
        let (shared, partitioned): (Vec<_>, Vec<_>) = events
            .into_iter()
            .enumerate()
            .partition(|(_, (item, _))| !self.is_partitioned(item.entity_type()));
        let replay = |item: Item, change| {
            self.submit(
                &self.root,
                vec![item],
                change,
                Origin::Replay,
                EdgeApplyMode::Replay,
            )
        };
        for (_, (item, change)) in shared {
            replay(item, change)?;
        }
        for (index, (item, change)) in partitioned {
            if let Some(Route::Keyed(key_of)) = self.schema.routes.get(item.entity_type()) {
                let live = key_of(item.as_ref()).is_some_and(|key| {
                    self.open.contains_key(&key)
                        && last_close.get(&key).is_none_or(|closed| *closed < index)
                });
                if !live {
                    continue;
                }
            }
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
        for partition in self.all() {
            // Held while the job is queued: a close finds it queued.
            let admitting = partition.admitting.hold(RwLock::read_recursive);
            if !*admitting {
                continue;
            }
            // A reversal's rows come first, so what the shared write derives
            // here finds them.
            let reversal = self.reversing.take(Mutex::lock).remove(&partition.key);
            if let Some(reversal) = reversal {
                partition.queue(reversal);
            }
            let opened = opened.contains(&partition.key);
            let items = items.to_vec();
            let target = Arc::clone(&partition);
            let ticket = partition.queue(Box::new(move || target.derive(&items, change, opened)));
            drop(admitting);
            partition.dispatch(ticket);
        }
    }

    /// Called by the root context once a shared write is applied.
    ///
    /// `derive` is whether the write runs relationships. A shared write
    /// derives in every open partition once, there, behind root's wave: a
    /// partition opened by this write establishes its `ensure_for` rows
    /// first.
    pub(crate) fn shared_write_applied(
        self: &Arc<Self>,
        items: &[Item],
        change: MEventType,
        derive: bool,
    ) {
        let Some(entity_type) = items.first().map(|item| item.entity_type()) else {
            return;
        };
        let mut opened = BTreeSet::new();
        if self.schema.lifecycle == Some(entity_type) {
            for item in items {
                let key = PartitionKey(item.id());
                if change == MEventType::SET && self.get(&key).is_none() {
                    opened.insert(key);
                }
                self.follow_lifecycle(item);
            }
        }
        if change == MEventType::SET {
            self.shared_ends_came(items);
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
            self.rearrange(|queued| queued.push(self.reroute_rows(routed, None, affected)));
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
            let mut watches = self.watches.take(Mutex::lock);
            for watch in watches.values_mut() {
                self.place_again(watch);
            }
        }
    }
}

/// Rows that name their partition, for the tests of this crate.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Arc;

    use super::{MykoServerContext, PartitionKey, PartitionSchema};
    use crate::{
        item::AnyItem,
        server::{HandlerRegistry, MykoServerRuntime, RelationshipManager},
        store::StoreRegistry,
    };

    mod roomed {
        use std::sync::Arc;

        use crate::prelude::*;

        #[myko_item]
        pub struct Roomed {
            pub room: Arc<str>,
        }
    }
    pub use roomed::Roomed;

    pub fn roomed(id: &str, room: &str) -> Arc<dyn AnyItem> {
        Arc::new(Roomed {
            id: id.into(),
            room: room.into(),
        })
    }

    /// A server with the partitions `a` and `b`, which keep the roomed rows.
    pub fn rooms() -> MykoServerContext {
        let schema = PartitionSchema::new()
            .partition_by::<Roomed>(|row| PartitionKey::new(row.room.clone()));
        let root = MykoServerContext::new(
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
        .with_partitions(schema);
        if let Some(partitions) = root.partitions() {
            for key in ["a", "b"] {
                partitions.open(PartitionKey::new(key));
            }
        }
        root
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use crate::{
        server::{HandlerRegistry, MykoServerRuntime, RelationshipManager},
        store::StoreRegistry,
    };

    fn root() -> MykoServerContext {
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
        .with_partitions(PartitionSchema::new())
    }

    /// The thread of a partition can want the row, so whoever holds it does
    /// not wait for that thread, nor run what can.
    #[cfg(debug_assertions)]
    #[test]
    fn a_thread_that_holds_a_row_waits_for_no_partition() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let partition = partitions.open(PartitionKey::new("a"));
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

    /// The thread of a partition can want the gate, and so can whoever runs
    /// the partition's queue. A holder waits for neither: what it queued runs
    /// when it has given the gate back.
    #[test]
    fn a_thread_that_holds_the_access_gate_waits_for_no_partition() {
        use std::sync::atomic::AtomicBool;

        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let partition = partitions.open(PartitionKey::new("a"));
        let gate = root.registry.access_gate();
        let ran = Arc::new(AtomicBool::new(false));
        gate.hold(true, false, || {
            #[cfg(debug_assertions)]
            {
                let waits = || partition.settle_all();
                assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(waits)).is_err());
            }
            let job = {
                let ran = Arc::clone(&ran);
                move || ran.store(true, Ordering::Release)
            };
            let ticket = partition.sequence(job);
            // Nested, as a write is that a holder makes.
            gate.hold(false, true, || partition.settle(ticket));
            assert!(!ran.load(Ordering::Acquire));
        });
        assert!(ran.load(Ordering::Acquire));
    }

    /// What a holder of the gate queued has its event already. So it is
    /// applied when the gate is given back, also when a subscriber of root
    /// panics in the delivery of that hold.
    #[test]
    fn what_a_holder_of_the_gate_queued_runs_after_a_panic_in_its_delivery() {
        use std::sync::atomic::AtomicBool;

        use hyphae::{Mutable as _, Watchable as _};

        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let partition = partitions.open(PartitionKey::new("a"));
        let ran = Arc::new(AtomicBool::new(false));
        let cell = hyphae::Cell::new(0_u64);
        let _guard = cell.subscribe(|value| {
            if let hyphae::Signal::Value(value) = value {
                assert!(**value == 0, "a subscriber fails");
            }
        });
        let held = || {
            root.registry.coordinate_exclusive(|| {
                cell.set(1);
                let job = {
                    let ran = Arc::clone(&ran);
                    move || ran.store(true, Ordering::Release)
                };
                let ticket = partition.sequence(job);
                partition.settle(ticket);
            });
        };
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(held));
        assert!(
            ended.is_err(),
            "the panic of the subscriber reaches the caller"
        );
        assert!(
            ran.load(Ordering::Acquire),
            "what was queued ran all the same"
        );
    }

    /// A queued job runs on the thread of whoever comes next. What it writes
    /// still belongs to the operation that queued it.
    #[test]
    fn a_job_that_another_thread_runs_belongs_to_the_operation_that_queued_it() {
        let root = root();
        let partitions = root.partitions().expect("it has partitions");
        let partition = partitions.open(PartitionKey::new("a"));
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
