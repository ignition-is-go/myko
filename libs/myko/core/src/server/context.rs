//! Server context for the cell-based server.
//!
//! Provides modules (like `PeerRegistry`) with the ability to:
//! - Run reactive queries (like `GetPeerServers`)
//! - Publish entities (Reduce → Relationships → Persist)
//! - Access server identity (`host_id`)

use std::{
    any::Any,
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use dashmap::DashMap;
use hyphae::{
    Cell, CellImmutable, CellMap, CellMutable, Gettable, MapDiff, Materialize, Mutable, Watchable,
    WeakCellMap, scheduler::Domain,
};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::{
    HandlerRegistry, RelationshipManager, WriteAuthority, WriterScope,
    partition::{
        Arrival, Leaves, PartitionError, PartitionKey, PartitionSchema, Partitions, QueryPlacement,
        SubscriptionWatch,
    },
    persister::{CheckedPersistError, PersistError, PersistHealth, PersisterRouter, RevisionGuard},
};

/// The writer of the server context's own public write methods: whoever
/// holds the context is the server.
const SERVER: WriteAuthority = WriteAuthority::System {
    reason: "server context",
};

/// Writes a relationship or graph edge makes as a consequence of another.
pub const CASCADE: WriteAuthority = WriteAuthority::System {
    reason: "relationship cascade",
};
use crate::{
    cache::CacheKey,
    client::MykoClient,
    common::{
        to_value::ToValue,
        with_id::{WithId, WithTypedId},
    },
    core::item::{
        AnyItem, Eventable, IngestBufferPolicy, downcast_any_item_arc, typed_map_arc_from_any_item,
        typed_map_from_any_item_with_typed_id,
    },
    graph::{Beside, EdgeApplyMode, GraphIndex},
    query::{
        FilteredCellMap, LiveFilterQuery, QueryContext, QueryFactory, QueryHandler, QueryParams,
        QueryRequest, QueryTestContext,
    },
    report::{ReportContext, ReportHandler, ReportId},
    request::{RequestCacheScope, RequestContext},
    search::SearchIndex,
    store::{StoreRegistry, transactions::Noted, watch_root_reads},
    view::{FilteredViewCellMap, TypedViewCellMap, ViewFactory},
    wire::{MEvent, MEventType, intern_entity_type},
};

type AnyItemArc = Arc<dyn AnyItem>;
/// A wire event's change and its parsed item.
type IngestEvent = (MEventType, AnyItemArc);

/// Where a mutation came from. This is the single policy point for the apply
/// pipeline's loop-safety: it determines whether a mutation should run
/// relationship cascades and durability.
///
/// It replaces the scattered per-call loop-guard flag checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// A command handler / server module emitting a new mutation here (also a
    /// client event ingested over the WebSocket). Cascades and produces.
    Local,
    /// A structural relationship product — a consequence of another mutation
    /// that must itself enforce relationships transitively.
    Cascade,
    /// An in-place relationship bookkeeping update, such as removing a deleted
    /// child ID from an `owns_many` parent. It must not start another structural
    /// cascade, or the fixup can feed back into the relation that produced it.
    /// It is stored like any write: a start reads the row as it was left.
    RelationshipFixup,
    /// A live-only mutation such as an in-progress editor gesture. It updates
    /// local reactive state and relationships without durable persistence.
    Transient,
    /// A write already admitted, validated and recorded on its writer's path,
    /// applied later where its rows live. It cascades like `Local`, and is
    /// neither validated nor persisted again.
    Admitted,
    /// An event read back from the persisted log at startup. Its effects are
    /// in the log too, so it neither cascades nor produces.
    Replay,
    /// An event another host wrote to a shared log, applied as this host tails
    /// it. The writer validated and recorded it, so it is neither prepared nor
    /// persisted again, and it does not produce: `apply_logged` hands sagas
    /// the event as written, keeping its writer's `source_id` and `tx`. It
    /// cascades into the relations this host declares and reaches this host's
    /// sagas: reactions belong to the host that declares them, not the host
    /// that wrote the event. Cascade products are this
    /// host's own writes and persist as usual; cascades are idempotent because
    /// derived IDs are deterministic.
    Logged,
    /// A row another node wrote, judged and stored by the node here before it
    /// comes to memory. It changes what is shown and sets off nothing that
    /// writes; see [`peer_rows`](super::peer_rows) for what that means at each
    /// place.
    Peer,
}

/// What a change that comes from no command is called when it is listed.
fn name_of(items: &[Arc<dyn AnyItem>], change: MEventType) -> Arc<str> {
    let ty = items.first().map_or("nothing", |item| item.entity_type());
    match change {
        MEventType::SET => format!("SET {ty}"),
        MEventType::DEL => format!("DEL {ty}"),
    }
    .into()
}

impl Origin {
    /// Whether this origin's mutations should run relationship cascades.
    ///
    /// - `Local` mutations always cascade.
    /// - Structural `Cascade` products keep cascading for both SET and DEL, so
    ///   `ensure_for` creation and deletion are enforced transitively.
    /// - `RelationshipFixup` is only an in-place bookkeeping SET and does not
    ///   descend structurally.
    ///
    /// Transitive DEL cascade terminates without a depth counter or visited set:
    /// reduce runs before cascade, so each node is removed from the store before
    /// its own cascade runs. The store is therefore a monotonically shrinking
    /// visited-set — a cyclic schema (A→B→A) finds nothing the second time, and
    /// a cascade-deleted child cannot resurrect its already-removed parent.
    const fn should_cascade(self, _change: MEventType) -> bool {
        match self {
            Self::Local | Self::Cascade | Self::Admitted | Self::Logged => true,
            Self::RelationshipFixup | Self::Transient | Self::Replay | Self::Peer => false,
        }
    }

    /// Whether this origin's mutations are written to the durable persister
    /// when applied. An admitted write was written when it was admitted.
    const fn should_persist(self) -> bool {
        self.should_produce() && !matches!(self, Self::Admitted)
    }

    /// Whether a rewrite or validation still has to run when the mutation is
    /// applied.
    pub(super) const fn should_prepare(self) -> bool {
        !matches!(
            self,
            Self::Admitted | Self::Replay | Self::Logged | Self::Peer
        )
    }

    /// Whether this origin's mutations should be produced to persisters/sink.
    ///
    /// Both origins produce; per-type durability is the persister router's job
    /// (`BlackholePersister`), not a per-event flag.
    const fn should_produce(self) -> bool {
        !matches!(
            self,
            Self::Transient | Self::Replay | Self::Logged | Self::Peer
        )
    }
}

/// Per-root bounds for synchronously derived relationship/graph work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CausalLimits {
    pub max_depth: usize,
    pub max_derived_mutations: usize,
}

impl Default for CausalLimits {
    fn default() -> Self {
        Self {
            max_depth: 64,
            max_derived_mutations: 100_000,
        }
    }
}

/// Lifetime counters for mutation-loop protection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CausalDiagnostics {
    pub roots: u64,
    pub derived_mutations: u64,
    pub duplicate_transitions_suppressed: u64,
    pub budget_exhaustions: u64,
    pub max_observed_depth: u64,
}

#[derive(Default)]
struct CausalCounters {
    roots: AtomicU64,
    derived_mutations: AtomicU64,
    duplicate_transitions_suppressed: AtomicU64,
    budget_exhaustions: AtomicU64,
    max_observed_depth: AtomicU64,
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
struct TransitionIdentity {
    entity_type: &'static str,
    id: Arc<str>,
    operation: u8,
}

// Entity snapshots are immutable. Retain the first occurrence cheaply; only a
// repeated identity needs the existing serialized-content comparison. Release
// that snapshot once its fingerprint is cached so old payloads do not accumulate.
enum SeenContent {
    First(Arc<dyn AnyItem>),
    Fingerprints(HashSet<u64>),
}

#[derive(Default)]
struct SeenTransitions(HashMap<TransitionIdentity, SeenContent>);

impl SeenTransitions {
    fn insert(&mut self, item: &Arc<dyn AnyItem>, change: MEventType) -> bool {
        let identity = TransitionIdentity {
            entity_type: item.entity_type(),
            id: item.id(),
            operation: match change {
                MEventType::SET => 1,
                MEventType::DEL => 2,
            },
        };
        match self.0.entry(identity) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(SeenContent::First(item.clone()));
                true
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => match entry.get_mut() {
                SeenContent::First(first) if Arc::ptr_eq(first, item) => false,
                SeenContent::First(first) => {
                    let mut fingerprints = HashSet::from([Self::fingerprint(first.as_ref())]);
                    let inserted = fingerprints.insert(Self::fingerprint(item.as_ref()));
                    *entry.get_mut() = SeenContent::Fingerprints(fingerprints);
                    inserted
                }
                SeenContent::Fingerprints(fingerprints) => {
                    fingerprints.insert(Self::fingerprint(item.as_ref()))
                }
            },
        }
    }

    fn fingerprint(item: &dyn AnyItem) -> u64 {
        let mut hasher = DefaultHasher::new();
        match serde_json::to_vec(item) {
            Ok(bytes) => bytes.hash(&mut hasher),
            Err(_) => item.id().hash(&mut hasher),
        }
        hasher.finish()
    }
}

enum PendingMutationKind {
    Uniform {
        items: Vec<Arc<dyn AnyItem>>,
        change: MEventType,
    },
    Replace {
        upserts: Vec<Arc<dyn AnyItem>>,
        deletes: Vec<Arc<dyn AnyItem>>,
        expected_graph_generation: Option<u64>,
    },
}

struct PendingMutation {
    provenance: Option<super::OperationProvenance>,
    kind: PendingMutationKind,
    origin: Origin,
    mode: EdgeApplyMode,
    depth: usize,
    chain: Vec<String>,
}

struct CausalState {
    // Cloned contexts share counters; distinct servers must never share a queue.
    owner: Arc<CausalCounters>,
    root_tx: Uuid,
    queue: VecDeque<PendingMutation>,
    seen: SeenTransitions,
    derived_count: usize,
    current_depth: Option<usize>,
    current_mode: Option<EdgeApplyMode>,
    current_chain: Vec<String>,
}

thread_local! {
    static CAUSAL_STATES: RefCell<Vec<CausalState>> = const { RefCell::new(Vec::new()) };
    /// The guard of the checked write this thread is running, and, after it,
    /// the log revision that refused it.
    static CHECKED_WRITE: RefCell<CheckedWrite> = const { RefCell::new(CheckedWrite::Idle) };
}

enum CheckedWrite {
    Idle,
    Armed(Arc<CausalCounters>, RevisionGuard),
    Refused(Option<u64>),
}

/// Rows this host wrote that its tail has not yet read back, per item.
///
/// `crossed` is set when another host's row for the item was applied while
/// some of these were unread: the log puts that row before this host's, so
/// this host's must be applied again at its log position.
#[derive(Default)]
struct UnseenOwn {
    count: u32,
    crossed: bool,
}

type UnseenOwnRows = Mutex<HashMap<(Arc<str>, Arc<str>), UnseenOwn>>;

/// Weak-ref report cache entry. The cell stays alive as long as someone is
/// subscribed to it. When all subscribers drop, the weak ref fails to upgrade
/// and the next request recomputes.
trait ReportCacheEntryDyn: Any + Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn is_alive(&self) -> bool;
}

struct ReportCacheEntry<T> {
    weak: hyphae::WeakCell<T, CellImmutable>,
}

impl<T> ReportCacheEntry<T>
where
    T: Clone + Send + Sync + 'static,
{
    fn new(cell: &Cell<T, CellImmutable>) -> Self {
        Self {
            weak: cell.downgrade(),
        }
    }

    fn get(&self) -> Option<Cell<T, CellImmutable>> {
        self.weak.upgrade()
    }
}

impl<T> ReportCacheEntryDyn for ReportCacheEntry<T>
where
    T: Clone + Send + Sync + 'static,
{
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn is_alive(&self) -> bool {
        self.weak.upgrade().is_some()
    }
}

struct MapCacheEntry {
    weak: WeakCellMap<Arc<str>, AnyItemArc>,
    /// Lazily-created typed projections keyed by `TypeId` of the output
    /// `CellMap<K, V>`. Each value is a type-erased weak cell map that can be
    /// downcast back to the concrete `WeakCellMap<K, V>`.
    typed: Mutex<HashMap<std::any::TypeId, Box<dyn Any + Send + Sync>>>,
}

#[derive(Default)]
struct BufferedIngestState {
    /// Each event beside its writer, so validation at flush still knows it.
    events: Vec<(WriteAuthority, IngestEvent)>,
    flush_scheduled: bool,
}

struct BufferedIngestType {
    state: Mutex<BufferedIngestState>,
}

impl BufferedIngestType {
    fn new() -> Self {
        Self {
            state: Mutex::new(BufferedIngestState::default()),
        }
    }
}

impl MapCacheEntry {
    fn new(map: &FilteredCellMap) -> Self {
        Self {
            weak: map.downgrade(),
            typed: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self) -> Option<FilteredCellMap> {
        self.weak.upgrade().map(hyphae::CellMap::lock)
    }

    /// Get or create a typed projection of this untyped map.
    ///
    /// `F` is called at most once per projection type to create the typed map
    /// from the untyped source. Subsequent calls return the cached projection.
    fn get_or_create_typed<K, V, F>(&self, create: F) -> Option<CellMap<K, V, CellImmutable>>
    where
        K: std::hash::Hash + Eq + hyphae::CellValue + 'static,
        V: hyphae::CellValue + 'static,
        F: FnOnce(FilteredCellMap) -> CellMap<K, V, CellImmutable>,
    {
        let type_key = std::any::TypeId::of::<WeakCellMap<K, V>>();
        let source = self.weak.upgrade()?.lock();
        let mut typed = self
            .typed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Try to upgrade an existing weak ref
        if let Some(entry) = typed.get(&type_key) {
            if let Some(weak) = entry.downcast_ref::<WeakCellMap<K, V>>()
                && let Some(strong) = weak.upgrade()
            {
                return Some(strong.lock());
            }
            // Dead — remove stale entry
            typed.remove(&type_key);
        }

        // Create from the untyped source
        let built = create(source);
        typed.insert(type_key, Box::new(built.downgrade()));
        drop(typed);
        Some(built)
    }
}

/// Context providing capabilities to server modules.
///
/// This is the cell-based equivalent of `MykoServerContext`, providing:
/// - Entity store access (read-only, via queries)
/// - Event publishing (Reduce → Relationships → Persist)
/// - Server identity
#[derive(Clone)]
pub struct MykoServerContext {
    /// Unique identifier for this server instance
    pub host_id: Uuid,
    /// `host_id` pre-rendered once — the durable-backend producers stamp it
    /// on every event, and `Uuid::to_string` per event is pure churn.
    host_id_str: Arc<str>,
    /// Store registry for entity access
    pub registry: Arc<StoreRegistry>,
    /// Handler registry for item parsers
    pub handler_registry: Arc<HandlerRegistry>,
    /// Relationship manager - handles cascades
    relationship_manager: Arc<RelationshipManager>,
    /// Persister routing (default + per-entity overrides)
    persisters: Arc<PersisterRouter>,
    /// Full-text search index
    search_index: Arc<SearchIndex>,
    /// Live peer clients by peer server id (populated by peer registry).
    peer_clients: Arc<DashMap<Arc<str>, Arc<MykoClient>>>,
    /// Monotonic tick bumped on peer client register/unregister.
    peer_clients_tick: Cell<u64, CellMutable>,
    /// Optional event sink used to fan out applied events to saga runtimes.
    event_sink: Option<flume::Sender<super::SagaEvent>>,
    event_sink_filter: Option<Arc<EventSinkFilter>>,
    // AHash on the cache + dispatch maps below: every subscriber and every
    // applied event goes through one or more of these. Bench: ~1.6× faster
    // DashMap lookups vs default SipHash.
    /// Top-level cache for reactive query maps.
    query_cache: Arc<DashMap<String, MapCacheEntry, ahash::RandomState>>,
    /// Top-level cache for reactive view maps.
    view_cache: Arc<DashMap<String, MapCacheEntry, ahash::RandomState>>,
    /// Top-level cache for reactive report cells with short-lived strong retention.
    report_cache: Arc<DashMap<String, Arc<dyn ReportCacheEntryDyn>, ahash::RandomState>>,
    /// Per-key coordination for concurrent report/query/view computation.
    /// Prevents duplicate computation when multiple threads request the same key.
    compute_gates: super::compute_gate::ComputeGates,
    /// Cache keys of root builds that read a partitioned entity type, with
    /// that type. A cache hit on one is refused as its build was.
    refused_builds: Arc<DashMap<String, Arc<str>, ahash::RandomState>>,
    /// Optional ingest buffers keyed by entity type for opt-in burst smoothing.
    ingest_buffers: Arc<DashMap<Arc<str>, Arc<BufferedIngestType>, ahash::RandomState>>,
    /// Optional history replay provider for point-in-time snapshots.
    history_replay: Option<Arc<dyn crate::server::HistoryReplayProvider>>,
    /// Present only when graph metadata was registered by the application.
    graph_index: Option<Arc<GraphIndex>>,
    causal_limits: Arc<RwLock<CausalLimits>>,
    causal_counters: Arc<CausalCounters>,
    /// Identity under which operation provenance is recorded. A partition's
    /// context shares its root context's, so a command's provenance follows
    /// its writes into the partition.
    operation_identity: Arc<CausalCounters>,
    /// The server's partitions, when the application declared any.
    partitions: Option<PartitionsHandle>,
    /// Set on the context of one partition.
    home: Option<Arc<PartitionHome>>,
    /// Own rows written to a log this host tails and not yet read back.
    unseen_own: Arc<UnseenOwnRows>,
    /// The web pages this server answers besides its own.
    allowed_origins: crate::server::AllowedOrigins,
}

/// How a context names the server's partitions. The root context the
/// application holds owns them. The contexts the partitions hold name them
/// weakly, so dropping the application's context releases every partition.
#[derive(Clone)]
enum PartitionsHandle {
    Owner(Arc<Partitions>),
    Member(std::sync::Weak<Partitions>),
}

enum OneShot {
    Here,
    In(Box<MykoServerContext>),
    NoRows,
}

/// The partition that a context is of.
pub struct PartitionHome {
    pub key: PartitionKey,
    pub domain: Domain,
    /// The writes that are on their way to it.
    pub transit: Arc<super::partition::Transit>,
}

/// A write for a store that gets it before anybody sees it. It has no place
/// yet.
struct Made {
    item: Arc<dyn AnyItem>,
    change: MEventType,
    backend: Arc<dyn crate::server::Persister>,
    record: super::EventRecord,
}

/// What a write holds, see [`MykoServerContext::hold_replacement`].
struct Held<'a> {
    _rows: Option<crate::store::RowsHeld<'a>>,
    _arrival: Option<crate::store::order::Kept<parking_lot::RwLockReadGuard<'a, ()>>>,
}

/// Whether a peer's row is shown, asked with its change and the row that
/// memory holds.
pub(super) type ShowsPeerRow<'a> =
    dyn FnMut(&Arc<dyn AnyItem>, MEventType, Option<Arc<dyn AnyItem>>) -> bool + 'a;

type EventSinkFilter = dyn Fn(&str, MEventType) -> bool + Send + Sync;

pub struct MykoServerRuntime {
    pub peer_clients: Arc<DashMap<Arc<str>, Arc<MykoClient>>>,
    pub event_sink: Option<flume::Sender<super::SagaEvent>>,
    pub history_replay: Option<Arc<dyn crate::server::HistoryReplayProvider>>,
}

impl MykoServerContext {
    /// Create a new server context.
    #[must_use]
    pub fn new(
        host_id: Uuid,
        registry: Arc<StoreRegistry>,
        handler_registry: Arc<HandlerRegistry>,
        relationship_manager: Arc<RelationshipManager>,
        persisters: Arc<PersisterRouter>,
        search_index: Arc<SearchIndex>,
        runtime: MykoServerRuntime,
    ) -> Self {
        let MykoServerRuntime {
            peer_clients,
            event_sink,
            history_replay,
        } = runtime;
        let graph_index = GraphIndex::from_inventory(registry.clone()).map(Arc::new);
        if let Some(graph) = &graph_index
            && let Err(error) = graph.rebuild()
        {
            tracing::error!(%error, "initial graph projection rebuild failed");
        }
        if history_replay.is_some() {
            registry.transactions.enable_history();
        }
        let causal_counters = Arc::new(CausalCounters::default());
        Self {
            host_id,
            host_id_str: Arc::from(host_id.to_string()),
            registry,
            handler_registry,
            relationship_manager,
            persisters,
            search_index,
            peer_clients,
            peer_clients_tick: Cell::new(0),
            event_sink,
            event_sink_filter: None,
            query_cache: Arc::new(DashMap::with_hasher(ahash::RandomState::new())),
            view_cache: Arc::new(DashMap::with_hasher(ahash::RandomState::new())),
            report_cache: Arc::new(DashMap::with_hasher(ahash::RandomState::new())),
            compute_gates: super::compute_gate::ComputeGates::default(),
            refused_builds: Arc::new(DashMap::with_hasher(ahash::RandomState::new())),
            ingest_buffers: Arc::new(DashMap::with_hasher(ahash::RandomState::new())),
            history_replay,
            graph_index,
            causal_limits: Arc::new(RwLock::new(CausalLimits::default())),
            operation_identity: causal_counters.clone(),
            causal_counters,
            partitions: None,
            home: None,
            unseen_own: Arc::default(),
            allowed_origins: crate::server::AllowedOrigins::default(),
        }
    }

    /// Answer the pages of these origins besides the server's own.
    #[must_use]
    pub fn with_allowed_origins(mut self, origins: crate::server::AllowedOrigins) -> Self {
        self.allowed_origins = origins;
        self
    }

    /// The web pages this server answers besides its own.
    #[must_use]
    pub const fn allowed_origins(&self) -> &crate::server::AllowedOrigins {
        &self.allowed_origins
    }

    /// Partition this server's runtime as `schema` declares.
    ///
    /// Call it on the root context before sharing it. Without it, every
    /// entity type is shared and the server runs in one scheduling domain.
    #[must_use]
    pub fn with_partitions(mut self, schema: PartitionSchema) -> Self {
        // Root projects the shared edge types; each partition its own. The
        // projection is in place before the partitions take their copy of
        // this context, so root's writes and reads share one graph.
        self.graph_index = Self::project_graph(&self.registry, &|edge_type| {
            !schema.is_partitioned(edge_type)
        });
        let partitions = Partitions::new(schema, &self);
        self.partitions = Some(PartitionsHandle::Owner(partitions));
        self
    }

    /// The graph projection over `registry` of the edge types for which
    /// `keep` holds, built in the registry's domain.
    fn project_graph(
        registry: &Arc<StoreRegistry>,
        keep: &dyn Fn(&str) -> bool,
    ) -> Option<Arc<GraphIndex>> {
        let graph = registry
            .born_here(|| GraphIndex::from_inventory_where(registry.clone(), keep))
            .map(Arc::new)?;
        if let Err(error) = graph.rebuild() {
            tracing::error!(%error, "graph projection rebuild failed");
        }
        Some(graph)
    }

    /// This context, naming `partitions` without owning them.
    pub(crate) fn as_partition_member(&self, partitions: std::sync::Weak<Partitions>) -> Self {
        let mut member = self.clone();
        member.partitions = Some(PartitionsHandle::Member(partitions));
        member
    }

    /// The context of one partition of this root context: its own stores for
    /// partitioned types, its own caches and compute gates, its own domain.
    pub(crate) fn for_partition(
        &self,
        registry: Arc<StoreRegistry>,
        search_index: Arc<SearchIndex>,
        home: PartitionHome,
        is_partitioned: &dyn Fn(&str) -> bool,
    ) -> Self {
        let mut partition = self.clone();
        partition.graph_index = Self::project_graph(&registry, is_partitioned);
        partition.registry = registry;
        partition.search_index = search_index;
        partition.query_cache = Arc::new(DashMap::with_hasher(ahash::RandomState::new()));
        partition.view_cache = Arc::new(DashMap::with_hasher(ahash::RandomState::new()));
        partition.report_cache = Arc::new(DashMap::with_hasher(ahash::RandomState::new()));
        partition.compute_gates = self.compute_gates.of_partition(home.key.as_str());
        partition.refused_builds = Arc::new(DashMap::with_hasher(ahash::RandomState::new()));
        partition.ingest_buffers = Arc::new(DashMap::with_hasher(ahash::RandomState::new()));
        partition.causal_counters = Arc::new(CausalCounters::default());
        partition.home = Some(Arc::new(home));
        partition
    }

    pub(crate) fn partitions(&self) -> Option<Arc<Partitions>> {
        match self.partitions.as_ref()? {
            PartitionsHandle::Owner(partitions) => Some(partitions.clone()),
            PartitionsHandle::Member(partitions) => partitions.upgrade(),
        }
    }

    /// Open the partition `key` and return its context. Returns the existing
    /// one if it is already open, and `None` when this server declared no
    /// partitions.
    #[must_use]
    pub fn open_partition(&self, key: PartitionKey) -> Option<Self> {
        Some(self.partitions()?.open(key).ctx().clone())
    }

    /// Close the partition `key`: it takes no further writes, its domain
    /// stops, and its graphs are released off the calling thread. Rows of a
    /// routed type it held stay placed and wait for a partition to take them.
    pub fn close_partition(&self, key: &PartitionKey) {
        if let Some(partitions) = self.partitions() {
            partitions.close(key);
        }
    }

    /// The context of the open partition `key`.
    #[must_use]
    pub fn partition(&self, key: &PartitionKey) -> Option<Self> {
        Some(self.partitions()?.get(key)?.ctx().clone())
    }

    /// The root context: this one, or the one this partition belongs to.
    pub(crate) fn root(self: &Arc<Self>) -> Arc<Self> {
        self.home
            .as_ref()
            .and_then(|_| self.partitions())
            .map_or_else(
                || Arc::clone(self),
                |partitions| Arc::new(partitions.root().clone()),
            )
    }

    /// Run a service in each open partition: `start` builds it on that
    /// partition's context, in its domain, on its worker, and what `start`
    /// returns is held until that partition closes or the returned handle
    /// drops. A partition opened later starts it too.
    ///
    /// `start` runs inside the partition's propagation, so it must not
    /// block on another domain (no [`settle`](Self::settle)), and a write
    /// it makes to shared data is refused like any partition write to it.
    ///
    /// On a context without partitions, or on one partition's context,
    /// `start` runs once, here, on this context.
    pub fn in_each_partition<S: Send + 'static>(
        &self,
        start: impl Fn(&Self) -> S + Send + Sync + 'static,
    ) -> super::partition::PartitionServices {
        let boxed = move |ctx: &Self| -> Box<dyn std::any::Any + Send> { Box::new(start(ctx)) };
        match (self.home.is_some(), self.partitions()) {
            (false, Some(partitions)) => {
                let starter: super::partition::Starter = Arc::new(boxed);
                partitions.run_in_each(&starter)
            }
            _ => super::partition::PartitionServices::once(self.in_domain(|| boxed(self))),
        }
    }

    /// Why the open partition `key` stopped admitting writes: propagation
    /// panicked, or something an admitted write derived there was refused.
    /// A recovered generation has no failure; inspect
    /// [`partition_recovery`](Self::partition_recovery) for the retry budget.
    /// Refused derived writes are not retried as crashes.
    #[must_use]
    pub fn partition_failure(&self, key: &PartitionKey) -> Option<PersistError> {
        self.partitions()?.get(key)?.failure()
    }

    /// Automatic crash-recovery attempts for an open partition. A successful
    /// rebuild keeps its retry budget until it has stayed healthy for 30 seconds.
    #[must_use]
    pub fn partition_recovery(&self, key: &PartitionKey) -> Option<super::PartitionRecovery> {
        Some(self.partitions()?.get(key)?.recovery_status())
    }

    /// Request another automatic recovery cycle after a crashed partition has
    /// exhausted its retries. Returns `true` when a new cycle was scheduled;
    /// `false` for a healthy, closed, or already-retrying partition.
    /// Existing contexts/graphs belong to the old generation: obtain a fresh
    /// context with [`partition`](Self::partition) after recovery.
    /// Watched client subscriptions and services registered with [`in_each_partition`](Self::in_each_partition) restart automatically.
    #[must_use]
    pub fn retry_partition(&self, key: &PartitionKey) -> bool {
        self.partitions()
            .and_then(|partitions| partitions.get(key))
            .is_some_and(|partition| partition.retry_recovery())
    }

    /// A write of the row changes memory. What was held back of it is older.
    fn row_written(&self, entity_type: &'static str, id: &Arc<str>) {
        self.registry.unloaded().written(entity_type, id);
        if self.home.is_some()
            && let Some(partitions) = self.partitions()
        {
            partitions.row_written(entity_type, id);
        }
    }

    /// Rows came to this partition, or to root. Edges can have waited for them.
    pub(crate) fn ends_came(&self, rows: &[Arc<dyn AnyItem>]) {
        if let (Some(home), Some(partitions)) = (&self.home, self.partitions()) {
            partitions.ends_came(&home.key, rows);
        }
    }

    /// Bring back the edges whose ends came to this partition.
    fn bring_back_edges(&self) {
        if let (Some(home), Some(partitions)) = (&self.home, self.partitions())
            && let Some(partition) = partitions.get(&home.key)
        {
            partition.bring_back();
        }
    }

    fn remember_partition_row(&self, item: &Arc<dyn AnyItem>, change: MEventType) {
        if let (Some(home), Some(partitions)) = (&self.home, self.partitions())
            && let Some(partition) = partitions.get(&home.key)
            && partition.ctx().domain() == self.domain()
        {
            partition.remember(item, change);
        }
    }

    /// Keys of the open partitions.
    #[must_use]
    pub fn partition_keys(&self) -> Vec<PartitionKey> {
        self.partitions()
            .map_or_else(Vec::new, |partitions| partitions.keys())
    }

    /// Whether the row exists and this server did not load it: its package is
    /// held, its type is not registered here, or it does not decode. Such a
    /// row is in no store and is not absent, so nothing may be removed,
    /// changed or refused for want of it.
    #[must_use]
    pub fn exists_unloaded(&self, entity_type: &str, id: &str) -> bool {
        self.registry.unloaded().has(entity_type, id)
    }

    /// How many rows exist that this server did not load, by type and by
    /// cause. Rows of a type that is not registered here are held for others
    /// and count under [`NotLoaded::Unregistered`](super::NotLoaded).
    #[must_use]
    pub fn not_loaded(
        &self,
    ) -> std::collections::BTreeMap<Arc<str>, std::collections::BTreeMap<super::NotLoaded, usize>>
    {
        self.registry.unloaded().by_cause()
    }

    /// The partition this context belongs to. `None` for the root context.
    #[must_use]
    pub fn partition_key(&self) -> Option<&PartitionKey> {
        self.home.as_ref().map(|home| &home.key)
    }

    /// Keep relationship indexes current for rows placed in or taken from
    /// this context's stores without a write.
    pub(crate) fn track_relations(&self, items: &[Arc<dyn AnyItem>], change: MEventType) {
        self.relationship_manager.track(items, change, self);
        let Some(graph) = &self.graph_index else {
            return;
        };
        let _authority = graph.lock_authority();
        for item in items {
            if graph.registration(item.entity_type()).is_none() {
                continue;
            }
            let item = Some(item.as_ref());
            let (old, new) = match change {
                MEventType::SET => (None, item),
                MEventType::DEL => (item, None),
            };
            if let Err(error) = graph.apply(old, new) {
                tracing::error!(%error, "a placed edge did not project");
            }
        }
    }

    /// Run, in this partition, the relationships a shared write applied in
    /// root derives here.
    pub(crate) fn derive_relations(
        &self,
        items: &[Arc<dyn AnyItem>],
        change: MEventType,
    ) -> Result<(), PersistError> {
        match change {
            MEventType::SET => self.relationship_manager.forward_set_batch(items, self),
            MEventType::DEL => {
                self.relationship_manager.forward_del_batch(items, self)?;
                self.cascade_edges_of(items)
            }
        }
    }

    /// Delete this partition's edges whose policy cascades from deleting
    /// the shared endpoints `items`.
    fn cascade_edges_of(&self, items: &[Arc<dyn AnyItem>]) -> Result<(), PersistError> {
        let Some(graph) = &self.graph_index else {
            return Ok(());
        };
        let mut cascades = Vec::new();
        for item in items {
            cascades.extend(
                graph
                    .endpoint_delete_plan(&crate::graph::EntityRef::new(
                        item.entity_type(),
                        item.id(),
                    ))
                    .map_err(|error| Self::graph_error(item.as_ref(), error))?
                    .cascade_edges,
            );
        }
        self.submit_mutation(&CASCADE, cascades, MEventType::DEL, Origin::Cascade)
    }

    /// Whether a write of `entity_type` runs a relationship that writes a
    /// type for which `to` holds.
    pub(crate) fn derives_into(
        &self,
        entity_type: &str,
        change: MEventType,
        to: &dyn Fn(&str) -> bool,
    ) -> bool {
        self.relationship_manager
            .derives_into(entity_type, change, to)
            || (change == MEventType::DEL && crate::graph::cascades_into(entity_type, to))
    }

    /// Whether `ensure_for` creates a type for which `to` holds.
    pub(crate) fn ensures_into(&self, to: &dyn Fn(&str) -> bool) -> bool {
        self.relationship_manager.ensures_into(to)
    }

    /// Create what `ensure_for` requires in this partition, as startup does.
    pub(crate) fn ensure_relations(&self) -> Result<(), PersistError> {
        self.relationship_manager.initialize_ensure_for(self)
    }

    /// Whether this context holds the rows of `entity_type`: a partition's
    /// context holds the partitioned types, the root context every other.
    pub(crate) fn stores_here(&self, entity_type: &str) -> bool {
        self.partitions()
            .is_none_or(|partitions| partitions.is_partitioned(entity_type) == self.home.is_some())
    }

    /// Whether `item` belongs in this context's stores: a shared item in
    /// root, a partitioned item in the partition its route names.
    pub(crate) fn holds(&self, item: &dyn AnyItem) -> bool {
        let Some(partitions) = self.partitions() else {
            return true;
        };
        if !partitions.is_partitioned(item.entity_type()) {
            return self.home.is_none();
        }
        self.partition_key()
            .is_some_and(|key| partitions.home_of(item).as_ref() == Some(key))
    }

    /// The context whose stores hold `event`'s row: root's for a shared type,
    /// its partition's for a partitioned one.
    ///
    /// # Errors
    /// [`PartitionError::NotOpen`] when that partition is not open, and
    /// [`PartitionError::RootRead`] when the row names no partition, so
    /// only root, which holds no such rows, could be read.
    pub(crate) fn event_context(
        &self,
        event: &crate::wire::MEvent,
    ) -> Result<Self, PartitionError> {
        let Some(partitions) = self.partitions() else {
            return Ok(self.clone());
        };
        let root = partitions.root();
        let entity_type = event.item_type.as_ref();
        if !partitions.is_partitioned(entity_type) {
            return Ok(root.clone());
        }
        let unplaced = || PartitionError::RootRead {
            entity_type: Arc::clone(&event.item_type),
        };
        let item = self
            .parse_item(entity_type, event.item.clone())
            .ok_or_else(unplaced)?;
        let key = partitions
            .placement(entity_type, &item.id())
            .or_else(|| partitions.home_of(item.as_ref()))
            .ok_or_else(unplaced)?;
        partitions
            .get(&key)
            .map(|partition| partition.ctx().clone())
            .ok_or(PartitionError::NotOpen(key))
    }

    /// The partition that holds the row `id` of a routed entity type, read
    /// from the root-side placement index. No domain is involved.
    #[must_use]
    pub fn partition_of(&self, entity_type: &str, id: &Arc<str>) -> Option<PartitionKey> {
        self.partitions()?.placement(entity_type, id)
    }

    /// Whether `entity_type`'s rows live in partitions rather than at the
    /// root. Reading such a type from the root context panics; read it with
    /// [`Self::partitioned_snapshot`] or on a partition's context instead.
    #[must_use]
    pub fn is_partitioned(&self, entity_type: &str) -> bool {
        self.partitions()
            .is_some_and(|partitions| partitions.is_partitioned(entity_type))
    }

    /// The rows of a partitioned entity type in every open partition, read
    /// now. This is the only way to read a partitioned type across
    /// partitions: the result is a plain value and follows nothing.
    #[must_use]
    pub fn partitioned_snapshot(&self, entity_type: &str) -> Vec<(PartitionKey, Vec<AnyItemArc>)> {
        self.partitions()
            .map_or_else(Vec::new, |partitions| partitions.snapshot(entity_type))
    }

    /// Run `construct`, a construction of reactive reads on this context, in
    /// this context's domain, and refuse it when it read a partitioned entity type from the root
    /// context. Such a read sees no rows, because the type's rows live only
    /// in its partitions; it must be built on the partition's context.
    ///
    /// The check covers what `construct` builds on the calling thread. An
    /// inner graph a wave builds later, such as a `switch_map` branch, is
    /// not covered; its root read is only logged.
    ///
    /// # Errors
    /// [`PartitionError::RootRead`] naming the first such entity type. What
    /// `construct` returned is dropped.
    pub fn checked<R>(&self, construct: impl FnOnce() -> R) -> Result<R, PartitionError> {
        let (built, refused) = watch_root_reads(|| self.in_domain(construct));
        match refused {
            None => Ok(built),
            Some(entity_type) => {
                drop(built);
                Err(PartitionError::RootRead { entity_type })
            }
        }
    }

    /// The context a client subscription opens in.
    ///
    /// It opens in the partition the schema's
    /// [`PartitionSchema::subscribe_in`] hook names for the request, whatever
    /// it reads. When the hook names none it opens in root, unless `reads`,
    /// the entity type a query or view reads, is partitioned.
    ///
    /// # Errors
    /// [`PartitionError::RootRead`] when `reads` is partitioned and the hook
    /// names no partition, and [`PartitionError::NotOpen`] when the named
    /// partition is not open.
    pub fn subscription_context(
        &self,
        request: &RequestContext,
        payload: &serde_json::Value,
        reads: Option<&str>,
    ) -> Result<Self, PartitionError> {
        let Some(partitions) = self.partitions() else {
            return Ok(self.clone());
        };
        if self.home.is_some() {
            return Ok(self.clone());
        }
        let Some(key) = partitions.subscription_partition(request, payload) else {
            return reads
                .filter(|entity_type| partitions.is_partitioned(entity_type))
                .map_or_else(
                    || Ok(self.clone()),
                    |entity_type| {
                        Err(PartitionError::RootRead {
                            entity_type: Arc::from(entity_type),
                        })
                    },
                );
        };
        partitions
            .get(&key)
            .map(|partition| partition.ctx().clone())
            .ok_or(PartitionError::NotOpen(key))
    }

    /// Where a client's query of the entity type `reads` runs: where
    /// [`subscription_context`](Self::subscription_context) opens it, or in
    /// every open partition when `reads` is partitioned and the hook names
    /// none. A query is therefore never refused for naming no partition.
    ///
    /// # Errors
    /// [`PartitionError::NotOpen`] when the partition the hook names is not
    /// open.
    pub fn query_placement(
        &self,
        request: &RequestContext,
        payload: &serde_json::Value,
        reads: &str,
    ) -> Result<QueryPlacement, PartitionError> {
        match self.subscription_context(request, payload, Some(reads)) {
            Ok(opened) => Ok(QueryPlacement::In(Box::new(opened))),
            Err(PartitionError::RootRead { .. }) => {
                let mut parts: Vec<Self> = self.partitions().map_or_else(Vec::new, |partitions| {
                    partitions
                        .all()
                        .iter()
                        .map(|partition| partition.ctx().clone())
                        .collect()
                });
                // By key, so parts that disagree on a row while it moves
                // between them resolve the same way every time.
                parts.sort_by(|a, b| a.partition_key().cmp(&b.partition_key()));
                Ok(QueryPlacement::Across(parts))
            }
            Err(error) => Err(error),
        }
    }

    /// Follow a client's query subscription built over `parts`, the
    /// contexts of [`QueryPlacement::Across`], until the returned watch is
    /// dropped. `moved` is called, as for
    /// [`watch_subscription`](Self::watch_subscription), when a partition
    /// opens or closes and when the hook names a partition for it: it must
    /// be opened again where [`query_placement`](Self::query_placement) now
    /// puts it.
    #[must_use]
    pub fn watch_query_across(
        &self,
        request: Arc<RequestContext>,
        payload: serde_json::Value,
        parts: &[Self],
        moved: impl Fn() + Send + Sync + 'static,
    ) -> Option<SubscriptionWatch> {
        let built = parts
            .iter()
            .filter_map(|ctx| ctx.partition_key().cloned())
            .collect();
        Some(
            self.partitions()?
                .watch_everywhere(request, payload, &built, Box::new(moved)),
        )
    }

    /// The context a client's command runs in: the partition the schema's
    /// [`PartitionSchema::command_in`] hook names, or this context when it
    /// names none or this is a partition's context.
    ///
    /// # Errors
    /// [`PartitionError::NotOpen`] when the named partition is not open.
    pub fn command_context(
        &self,
        request: &RequestContext,
        payload: &serde_json::Value,
    ) -> Result<Self, PartitionError> {
        let Some(partitions) = self.partitions() else {
            return Ok(self.clone());
        };
        if self.home.is_some() {
            return Ok(self.clone());
        }
        partitions.command_partition(request, payload).map_or_else(
            || Ok(self.clone()),
            |key| {
                partitions
                    .get(&key)
                    .map(|partition| partition.ctx().clone())
                    .ok_or(PartitionError::NotOpen(key))
            },
        )
    }

    /// Follow where a live client subscription belongs, until the returned
    /// watch is dropped. `opened_in` is the partition it opened in, as
    /// [`subscription_context`](Self::subscription_context) chose it.
    ///
    /// When a write to one of the shared types the
    /// [`PartitionSchema::subscribe_in`] hook reads changes the hook's answer
    /// for it, `moved` is called, once per change, on the writer's thread:
    /// the subscription belongs elsewhere now and must be opened again.
    /// `moved` must only hand the move off; it must not block or write.
    ///
    /// When the partition it is open in closes, `moved` is called too, so it
    /// is opened again where the hook places it or refused there.
    ///
    /// `None` when this server has no partitions, or the subscription opened
    /// in root and the hook reads no shared data, so it can never move.
    #[must_use]
    pub fn watch_subscription(
        &self,
        request: Arc<RequestContext>,
        payload: serde_json::Value,
        opened_in: Option<PartitionKey>,
        moved: impl Fn() + Send + Sync + 'static,
    ) -> Option<SubscriptionWatch> {
        self.partitions()?
            .watch_subscription(request, payload, opened_in, Box::new(moved))
    }

    /// Where a client subscription of the merged view `view_id` runs: the
    /// partitions its spanning rule names, and the context of each of them
    /// that is open, by key. `None` when the view is not merged across this
    /// server's partitions.
    #[must_use]
    pub fn span_contexts(
        &self,
        view_id: &str,
        request: &RequestContext,
        payload: &serde_json::Value,
    ) -> Option<(std::collections::BTreeSet<PartitionKey>, Vec<Self>)> {
        let partitions = self.partitions()?;
        let keys = partitions.span_keys(view_id, request, payload)?;
        let contexts = keys
            .iter()
            .filter_map(|key| partitions.get(key))
            .map(|partition| partition.ctx().clone())
            .collect();
        Some((keys, contexts))
    }

    /// Follow a merged view's subscription built over `contexts` from what
    /// [`span_contexts`](Self::span_contexts) returned, until the returned
    /// watch is dropped. `moved` is called, as for
    /// [`watch_subscription`](Self::watch_subscription), when the rule
    /// names another set or a partition of the set opens or closes.
    #[must_use]
    pub fn watch_span(
        &self,
        view_id: Arc<str>,
        (request, payload): (Arc<RequestContext>, serde_json::Value),
        (keys, contexts): (std::collections::BTreeSet<PartitionKey>, &[Self]),
        moved: impl Fn() + Send + Sync + 'static,
    ) -> Option<SubscriptionWatch> {
        let built = contexts
            .iter()
            .filter_map(|ctx| ctx.partition_key().cloned())
            .collect();
        Some(self.partitions()?.watch_span(
            view_id,
            (request, payload),
            (keys, &built),
            Box::new(moved),
        ))
    }

    /// Block until every write admitted before the call has been applied
    /// and delivered: in every open partition from the root context, in this
    /// partition from a partition's context. Rows a root write hands to a
    /// partition arrive asynchronously; this is the deterministic wait for
    /// them, for tests and startup. Without partitions it returns at once.
    ///
    /// It is a barrier, not part of a write: never call it on a path that
    /// serves writes or deliveries.
    ///
    /// # Panics
    /// When called from inside a propagation, which would wait for itself.
    pub fn settle(&self) {
        let Some(partitions) = self.partitions() else {
            return;
        };
        let settling = self.partition_key().map_or_else(
            || partitions.all(),
            |key| partitions.get(key).into_iter().collect(),
        );
        for partition in settling {
            partition.settle_all();
        }
    }

    /// The scheduling domain this context builds and writes in.
    #[must_use]
    pub fn domain(&self) -> Domain {
        self.home
            .as_ref()
            .map_or_else(Domain::root, |home| home.domain.clone())
    }

    /// Run `build` with this context's domain as the calling thread's
    /// ambient domain. Everything that derives a cell from a query, view or
    /// report of this context must be built inside it.
    pub fn in_domain<R>(&self, build: impl FnOnce() -> R) -> R {
        match (&self.home, &self.partitions) {
            (Some(home), _) => home.domain.enter(build),
            (None, Some(_)) => Domain::root().enter(build),
            (None, None) => build(),
        }
    }

    fn cache_key<T: CacheKey>(
        kind: &str,
        id: &str,
        params: &T,
        request: &RequestContext,
    ) -> String {
        Self::cache_key_with_scope(kind, id, params, request, RequestCacheScope::Shared)
    }

    fn cache_key_with_scope<T: CacheKey>(
        kind: &str,
        id: &str,
        params: &T,
        request: &RequestContext,
        scope: RequestCacheScope,
    ) -> String {
        let payload_hash = params.cache_key_hash();
        // Callers whose row access differs must not share a graph over
        // protected rows; callers with identical access do.
        let partition = request
            .read_access()
            .partition()
            .map_or_else(String::new, |partition| format!(":rp:{partition}"));
        // NOTE(ts): Authorization is decided before a graph is built, so a
        // `Shared` graph is the same for every caller and is shared by them.
        // Splitting it per authenticated identity gave every executor its own
        // copy of every view it read, which multiplied memory and build time
        // by the number of connected clients. A graph whose output depends
        // on its caller declares `PerClient`, which also keys by the
        // identity, so a client that signs in again never reuses another's.
        match scope {
            RequestCacheScope::Shared => {
                format!(
                    "{}:{kind}:{id}:{payload_hash:016x}{partition}",
                    request.host_id
                )
            }
            RequestCacheScope::PerClient => {
                let identity = request
                    .auth
                    .as_ref()
                    .map_or_else(String::new, |auth| format!(":auth:{}", auth.id()));
                request.client_id.as_deref().map_or_else(
                    || {
                        format!(
                            "{}:{kind}:{id}:{payload_hash:016x}:request-server{identity}{partition}",
                            request.host_id
                        )
                    },
                    |client_id| {
                        format!(
                            "{}:{kind}:{id}:{payload_hash:016x}:request-client:{client_id}{identity}{partition}",
                            request.host_id
                        )
                    },
                )
            }
        }
    }

    /// Get the search index.
    #[must_use]
    pub const fn search_index(&self) -> &Arc<SearchIndex> {
        &self.search_index
    }

    /// Get the history replay provider, if configured.
    #[must_use]
    pub fn history_replay(&self) -> Option<&Arc<dyn crate::server::HistoryReplayProvider>> {
        self.history_replay.as_ref()
    }

    /// Register or replace a live peer client for a server id.
    pub fn register_peer_client<S: AsRef<str>>(&self, peer_id: S, client: Arc<MykoClient>) {
        self.peer_clients
            .insert(Arc::<str>::from(peer_id.as_ref()), client);
        let next = self.peer_clients_tick.get().saturating_add(1);
        self.peer_clients_tick.set(next);
    }

    /// Remove a live peer client for a server id.
    pub fn unregister_peer_client(&self, peer_id: &str) {
        if self.peer_clients.remove(peer_id).is_some() {
            let next = self.peer_clients_tick.get().saturating_add(1);
            self.peer_clients_tick.set(next);
        }
    }

    /// Get a live peer client by server id, if present.
    #[must_use]
    pub fn peer_client(&self, peer_id: &str) -> Option<Arc<MykoClient>> {
        self.peer_clients
            .get(peer_id)
            .map(|entry| entry.value().clone())
    }

    /// Reactive tick that updates whenever peer client membership changes.
    #[must_use]
    pub fn peer_clients_tick(&self) -> Cell<u64, CellImmutable> {
        self.peer_clients_tick.clone().lock()
    }

    /// Number of currently tracked peer clients.
    ///
    /// NOTE(ts): restored after f8c71afd removed it as zero-caller — rship's
    /// sync heartbeat gates its anchor re-emit on this (skip the re-emit when
    /// no peers are connected, since nobody would catch up from it).
    #[must_use]
    pub fn peer_client_count(&self) -> usize {
        self.peer_clients.len()
    }

    /// Whether `entity_type` resolves to a persister that survives a restart.
    /// A type with no persister at all is not durable.
    #[must_use]
    pub fn persists_durably(&self, entity_type: &str) -> bool {
        self.persisters
            .resolve(entity_type)
            .is_some_and(|persister| persister.durable())
    }

    /// Get the live persist health counters from the default persister.
    #[must_use]
    pub fn persist_health(&self) -> Arc<PersistHealth> {
        self.persisters.default_health()
    }

    /// Get a one-shot typed entity snapshot by id: a point lookup with no
    /// reactive subscription. Like [`query_snapshot`](Self::query_snapshot),
    /// it may be taken from inside a partition's wave on the root context.
    pub fn entity_snapshot<T>(&self, id: &<T as WithTypedId>::Id) -> Option<Arc<T>>
    where
        T: Eventable + WithTypedId + Send + Sync + 'static,
        <T as WithTypedId>::Id: hyphae::IdFor<T, MapKey = Arc<str>>,
    {
        let store = match self.one_shot_reader(T::entity_name_static()) {
            OneShot::Here => self.registry.get_or_create(T::entity_name_static()),
            OneShot::In(partition) => partition.registry.get_or_create(T::entity_name_static()),
            OneShot::NoRows => return None,
        };
        let map_key = <<T as WithTypedId>::Id as hyphae::IdFor<T>>::map_key(id);
        let item = store.get_value(&map_key)?;
        downcast_any_item_arc::<T>(&item, "MykoServerContext::entity_snapshot")
    }

    /// Number of entries in the query cache (includes dead weak refs).
    #[must_use]
    pub fn query_cache_len(&self) -> usize {
        self.query_cache.len()
    }

    /// Number of entries in the report cache (includes dead weak refs).
    #[must_use]
    pub fn report_cache_len(&self) -> usize {
        self.report_cache.len()
    }

    /// Count live (upgradeable) entries in the report cache.
    #[must_use]
    pub fn report_cache_live_count(&self) -> usize {
        self.report_cache
            .iter()
            .filter(|entry| entry.value().is_alive())
            .count()
    }

    /// Count live (upgradeable) entries in the query cache.
    #[must_use]
    pub fn query_cache_live_count(&self) -> usize {
        self.query_cache
            .iter()
            .filter(|entry| entry.value().weak.upgrade().is_some())
            .count()
    }

    // NOTE(ts): the view_cache_* pair was dropped by f8c71afd as zero-caller,
    // but it completes the query/view/report cache-diagnostics triple that
    // rship_server's periodic health log reports — restored for symmetry.

    /// Number of entries in the view cache (includes dead weak refs).
    #[must_use]
    pub fn view_cache_len(&self) -> usize {
        self.view_cache.len()
    }

    /// Count live (upgradeable) entries in the view cache.
    #[must_use]
    pub fn view_cache_live_count(&self) -> usize {
        self.view_cache
            .iter()
            .filter(|entry| entry.value().weak.upgrade().is_some())
            .count()
    }

    /// Remove dead weak-ref entries from all caches, including the buckets
    /// of the belongs-to source indexes this context's registry holds. On
    /// the root context it sweeps every open partition too. Bucket entries
    /// are also reaped lazily on next access regardless — this is a backstop
    /// for foreign ids that go dead and are never looked up again.
    pub fn sweep_dead_cache_entries(&self) {
        self.query_cache
            .retain(|_, entry| entry.weak.upgrade().is_some());
        self.view_cache
            .retain(|_, entry| entry.weak.upgrade().is_some());
        self.report_cache.retain(|_, entry| entry.is_alive());
        crate::query::sweep_belongs_to_source_indexes(&self.registry);
        if self.home.is_none() {
            for key in self.partition_keys() {
                if let Some(partition) = self.partition(&key) {
                    partition.sweep_dead_cache_entries();
                }
            }
        }
    }

    /// Parse JSON to a typed entity using the registered item parser.
    ///
    /// Takes the `Value` by ownership so we don't pay a deep-clone of the
    /// nested-enum tree on every applied event. Bench `from_value_with_clone`
    /// shows the clone is ~136 ns/event on a typical entity payload — small
    /// per event, but multiplied by the `apply_event_batch` hot path it's the
    /// cheapest non-breaking win on the ingest path.
    ///
    /// Returns None if the entity type is not registered or parsing fails.
    #[must_use]
    pub fn parse_item(
        &self,
        entity_type: &str,
        json: serde_json::Value,
    ) -> Option<Arc<dyn AnyItem>> {
        let parse = self.handler_registry.item_parser(entity_type)?;
        parse(json).ok()
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Typed entity publishing (for server modules)
    // ─────────────────────────────────────────────────────────────────────────

    /// Publish an entity (SET) with default options.
    ///
    /// Default behavior: Reduce + Relationships + Persist
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn set<T>(&self, entity: &T) -> Result<(), PersistError>
    where
        T: Eventable + 'static,
    {
        self.set_with_origin(&SERVER, entity, Origin::Local)
    }

    /// Publish a live-only SET for an in-progress interaction. The item is
    /// reduced and reactive subscribers observe it, but no durable event or
    /// saga notification is produced. Emit the final value with [`Self::set`].
    ///
    /// # Errors
    ///
    /// Returns an error when the entity cannot be serialized or applied.
    pub fn set_transient<T>(&self, entity: &T) -> Result<(), PersistError>
    where
        T: Eventable + 'static,
    {
        self.set_with_origin(&SERVER, entity, Origin::Transient)
    }

    /// Internal SET: typed reduce (direct `Arc` store insert) followed by the
    /// shared `apply_effects_here` tail, gated by `origin`.
    pub(crate) fn set_with_origin<T>(
        &self,
        writer: &WriteAuthority,
        entity: &T,
        origin: Origin,
    ) -> Result<(), PersistError>
    where
        T: Eventable + 'static,
    {
        let item: Arc<dyn AnyItem> = Arc::new(entity.clone());
        self.submit_mutation(writer, vec![item], MEventType::SET, origin)
    }

    /// Delete an entity (DEL) with default options.
    ///
    /// Default behavior: Reduce + Relationships + Persist
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn del<T>(&self, entity: &T) -> Result<(), PersistError>
    where
        T: Eventable + Clone + 'static,
    {
        self.del_with_origin(&SERVER, entity, Origin::Local)
    }

    pub(crate) fn del_with_origin<T>(
        &self,
        writer: &WriteAuthority,
        entity: &T,
        origin: Origin,
    ) -> Result<(), PersistError>
    where
        T: Eventable + Clone + 'static,
    {
        let item: Arc<dyn AnyItem> = Arc::new(entity.clone());
        self.submit_mutation(writer, vec![item], MEventType::DEL, origin)
    }

    /// Publish a batch of entities (SET) with default options.
    ///
    /// Default behavior: Reduce + Relationships + Persist
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn batch_set<T>(&self, entities: &[T]) -> Result<(), PersistError>
    where
        T: Eventable + Clone + 'static,
    {
        self.batch_set_with_origin(&SERVER, entities, Origin::Local)
    }

    /// Publish a batch of entities (SET) with one grouped store insert.
    pub(crate) fn batch_set_with_origin<T>(
        &self,
        writer: &WriteAuthority,
        entities: &[T],
        origin: Origin,
    ) -> Result<(), PersistError>
    where
        T: Eventable + Clone + 'static,
    {
        if entities.is_empty() {
            return Ok(());
        }
        let items: Vec<Arc<dyn AnyItem>> = entities
            .iter()
            .map(|entity| -> Arc<dyn AnyItem> { Arc::new(entity.clone()) })
            .collect();
        self.submit_mutation(writer, items, MEventType::SET, origin)
    }

    /// Delete a batch of entities (DEL) with default options.
    ///
    /// Default behavior: Reduce + Relationships + Persist
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn batch_del<T>(&self, entities: &[T]) -> Result<(), PersistError>
    where
        T: Eventable + Clone + 'static,
    {
        self.batch_del_with_origin(&SERVER, entities, Origin::Local)
    }

    /// Delete a batch of entities (DEL) with one grouped store remove.
    pub(crate) fn batch_del_with_origin<T>(
        &self,
        writer: &WriteAuthority,
        entities: &[T],
        origin: Origin,
    ) -> Result<(), PersistError>
    where
        T: Eventable + Clone + 'static,
    {
        if entities.is_empty() {
            return Ok(());
        }
        let items: Vec<Arc<dyn AnyItem>> = entities
            .iter()
            .map(|entity| -> Arc<dyn AnyItem> { Arc::new(entity.clone()) })
            .collect();
        self.submit_mutation(writer, items, MEventType::DEL, origin)
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Dynamic item publishing (for parsed JSON)
    // ─────────────────────────────────────────────────────────────────────────

    /// Publish a dynamic item (SET) with default options.
    ///
    /// Default behavior: Reduce + Relationships + Persist
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn set_dyn(&self, item: Arc<dyn AnyItem>) -> Result<(), PersistError> {
        self.set_dyn_with_origin(&SERVER, item, Origin::Local)
    }

    pub(crate) fn set_dyn_with_origin(
        &self,
        writer: &WriteAuthority,
        item: Arc<dyn AnyItem>,
        origin: Origin,
    ) -> Result<(), PersistError> {
        self.submit_mutation(writer, vec![item], MEventType::SET, origin)
    }

    /// Publish a batch of dynamic items (SET).
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn batch_set_dyn(&self, items: &[Arc<dyn AnyItem>]) -> Result<(), PersistError> {
        self.batch_set_dyn_with_origin(&SERVER, items, Origin::Local)
    }

    pub(crate) fn batch_set_dyn_with_origin(
        &self,
        writer: &WriteAuthority,
        items: &[Arc<dyn AnyItem>],
        origin: Origin,
    ) -> Result<(), PersistError> {
        self.submit_mutation(writer, items.to_vec(), MEventType::SET, origin)
    }

    /// Delete a dynamic item (DEL) with default options.
    ///
    /// Default behavior: Reduce + Relationships + Persist
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn del_dyn(&self, item: Arc<dyn AnyItem>) -> Result<(), PersistError> {
        self.del_dyn_with_origin(&SERVER, item, Origin::Local)
    }

    pub(crate) fn del_dyn_with_origin(
        &self,
        writer: &WriteAuthority,
        item: Arc<dyn AnyItem>,
        origin: Origin,
    ) -> Result<(), PersistError> {
        self.submit_mutation(writer, vec![item], MEventType::DEL, origin)
    }

    /// Publish a batch of dynamic items (DEL).
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn batch_del_dyn(&self, items: &[Arc<dyn AnyItem>]) -> Result<(), PersistError> {
        self.batch_del_dyn_with_origin(&SERVER, items, Origin::Local)
    }

    pub(crate) fn batch_del_dyn_with_origin(
        &self,
        writer: &WriteAuthority,
        items: &[Arc<dyn AnyItem>],
        origin: Origin,
    ) -> Result<(), PersistError> {
        self.submit_mutation(writer, items.to_vec(), MEventType::DEL, origin)
    }

    /// Delete an entity by type/id and publish DEL even if the item is not present locally.
    ///
    /// This is useful for explicit tombstoning of entities (e.g. disconnected peers)
    /// where we must ensure a DEL event is produced to durable backend.
    ///
    /// Note: relationship cascades require the full item and are therefore skipped here.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn del_by_id(&self, entity_type: &str, id: &str) -> Result<(), PersistError> {
        self.del_by_id_with_origin(entity_type, id, Origin::Local)
    }

    pub(crate) fn del_by_id_with_origin(
        &self,
        entity_type: &str,
        id: &str,
        origin: Origin,
    ) -> Result<(), PersistError> {
        if let Some(root) = self.unrouted_owner(std::iter::once(entity_type))? {
            return root.del_by_id_with_origin(entity_type, id, origin);
        }
        self.registry
            .with_mutation(|| self.del_by_id_coordinated(entity_type, id, origin))
    }

    /// The context that owns a write which bypasses routing: `None` for this
    /// one, or root for a partition context's write of shared data, so that
    /// write is coordinated and applied as root's own.
    ///
    /// # Errors
    /// On the root context, a partitioned type, which has no store there. On
    /// a partition context, shared data written from the partition's wave,
    /// which would flow backwards, and a call that mixes shared and
    /// partitioned types, which no single domain can apply at once.
    fn unrouted_owner<'a>(
        &self,
        entity_types: impl Iterator<Item = &'a str>,
    ) -> Result<Option<Self>, PersistError> {
        let Some(partitions) = self.partitions() else {
            return Ok(None);
        };
        let types: Vec<&str> = entity_types.collect();
        if self.home.is_none() {
            return types
                .into_iter()
                .find(|entity_type| partitions.is_partitioned(entity_type))
                .map_or(Ok(None), |entity_type| {
                    Err(PersistError {
                        entity_type: Arc::from(entity_type),
                        message: "this write of a partitioned type is only available on the \
                                  context of its partition"
                            .into(),
                    })
                });
        }
        let Some(shared) = types
            .iter()
            .find(|entity_type| !partitions.is_partitioned(entity_type))
        else {
            return Ok(None);
        };
        if Domain::propagating().is_some_and(|domain| !domain.is_root()) {
            return Err(super::partition::backwards(shared, None));
        }
        if types
            .iter()
            .any(|entity_type| partitions.is_partitioned(entity_type))
        {
            return Err(PersistError {
                entity_type: Arc::from(*shared),
                message: "this write mixes shared and partitioned types; write each part on \
                          its own context"
                    .into(),
            });
        }
        Ok(Some(partitions.root().clone()))
    }

    fn del_by_id_coordinated(
        &self,
        entity_type: &str,
        id: &str,
        origin: Origin,
    ) -> Result<(), PersistError> {
        let id_arc: Arc<str> = id.into();

        // Observers run when the batch closes, so none of them runs, and
        // writes, while the row is held.
        let existing = crate::store::order::batch(|| {
            let hands_over_first = self.hands_over_first(entity_type);
            let held = (hands_over_first || self.registry.shares_with_peers())
                .then(|| self.registry.hold_row(entity_type, &id_arc));
            let existing = self.registry.one_row(entity_type, &id_arc);
            // A write of the row can be on its way.
            let persists = origin.should_persist();
            let existing = match &existing {
                None if persists => self
                    .leaves_in_transit(entity_type, &id_arc)
                    .and_then(Leaves::into_row)
                    .or_else(|| self.waiting_row(entity_type, &id_arc)),
                _ => existing,
            };
            let first = existing.as_ref().filter(|_| persists && hands_over_first);
            if let Some(item) = first {
                let handed = self.make_first(std::iter::once((item, MEventType::DEL)));
                self.hand_over_first(handed, |item| self.row_before(item, existing.as_ref()))?;
            }
            if persists && let Some(item) = &existing {
                self.overtake(std::iter::once(item));
                // The write on its way was to say so, and changes nothing now.
                self.row_written(item.entity_type(), &id_arc);
            }

            crate::server::entity_set_stats::record_del(entity_type);

            // Reduce: remove from store
            let store = self.registry.get_or_create(entity_type);
            self.registry.step([entity_type], || {
                store.remove(&id_arc);
            });
            drop(held);

            // Search: remove from index
            self.search_index.remove_entity(entity_type, id);

            // Persist: produce unless this origin must not (e.g. a peer tombstone).
            if origin.should_produce() {
                if let Some(item) = first {
                    self.send_del_to_sink(item);
                } else if let Some(item) = &existing {
                    self.produce_del_dyn(item)?;
                } else {
                    tracing::warn!(
                        "del_by_id could not persist DEL without full entity: {}:{}",
                        entity_type,
                        id
                    );
                }
            }
            Ok::<_, PersistError>(existing)
        })?;

        if let Some(item) = existing
            && self.home.is_none()
            && let Some(partitions) = self.partitions()
        {
            partitions.shared_write_applied(&[item], MEventType::DEL, false);
        }

        tracing::trace!("Published DEL {}:{}", entity_type, id);
        Ok(())
    }

    /// Apply a single wire event (parse -> reduce -> relationships -> persist).
    ///
    /// Returns `true` when the event was parsed and applied, `false` otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn apply_event(&self, event: MEvent) -> Result<bool, PersistError> {
        Ok(self.apply_event_batch(vec![event])? == 1)
    }

    /// Apply a batch of wire events with a single parse pass and grouped store updates.
    ///
    /// This reduces overhead versus calling `set_dyn`/`del_dyn` for each event individually.
    /// Returns the number of successfully parsed/applied events.
    /// Emit a batch of typed SET events, applied immediately.
    ///
    /// Reduces + runs the cascade/produce tail via the shared typed path
    /// ([`emit_grouped`](Self::emit_grouped)). Unlike
    /// [`apply_event_batch`](Self::apply_event_batch), this never routes through
    /// the WS-ingest time-window buffer — that buffer is for wire ingest only.
    /// Command emit batches land here so everything a command emits is a typed,
    /// immediately-applied event.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn set_batch_any(
        &self,
        items: impl IntoIterator<Item = Arc<dyn AnyItem>>,
    ) -> Result<(), PersistError> {
        let items: Vec<Arc<dyn AnyItem>> = items.into_iter().collect();
        self.submit_mutation(&SERVER, items, MEventType::SET, Origin::Local)
    }

    /// Emit a batch of typed DEL events, applied immediately. DEL counterpart of
    /// [`set_batch_any`](Self::set_batch_any).
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn del_batch_any(
        &self,
        items: impl IntoIterator<Item = Arc<dyn AnyItem>>,
    ) -> Result<(), PersistError> {
        let items: Vec<Arc<dyn AnyItem>> = items.into_iter().collect();
        self.submit_mutation(&SERVER, items, MEventType::DEL, Origin::Local)
    }

    /// Atomically apply disjoint typed upserts and deletions as one final-state
    /// reactive diff while retaining authoritative validation, causal loop
    /// protection, and reduce-before-persist ordering.
    ///
    /// # Errors
    ///
    /// Returns an error when validation, reduction, or persistence fails.
    pub fn replace_batch_any(
        &self,
        upserts: impl IntoIterator<Item = Arc<dyn AnyItem>>,
        deletes: impl IntoIterator<Item = Arc<dyn AnyItem>>,
    ) -> Result<(), PersistError> {
        self.submit_replace_mutation(
            &SERVER,
            upserts.into_iter().collect(),
            deletes.into_iter().collect(),
            Origin::Local,
        )
    }

    /// [`replace_batch_any`](Self::replace_batch_any), written to the shared
    /// log first and only if `guard` still holds there, atomically, and
    /// applied here only after the rows are committed. When another host's
    /// newer row for the guarded item is in the log, nothing is written or
    /// applied.
    ///
    /// # Errors
    ///
    /// Returns [`CheckedPersistError::Conflict`] when the guard does not
    /// hold, and `Failed` when validation, reduction or persistence fails.
    pub fn replace_batch_any_checked(
        &self,
        upserts: impl IntoIterator<Item = Arc<dyn AnyItem>>,
        deletes: impl IntoIterator<Item = Arc<dyn AnyItem>>,
        guard: &RevisionGuard,
    ) -> Result<(), CheckedPersistError> {
        let failed = |message: &str| {
            CheckedPersistError::Failed(PersistError {
                entity_type: guard.entity_type.clone(),
                message: message.to_owned(),
            })
        };
        // A write queued behind the mutation already running here would
        // apply later, after this call had returned without its guard.
        if CAUSAL_STATES.with(|slot| {
            slot.borrow()
                .iter()
                .any(|state| Arc::ptr_eq(&state.owner, &self.causal_counters))
        }) {
            return Err(failed("a checked write cannot run inside another mutation"));
        }
        CHECKED_WRITE.with(|slot| {
            *slot.borrow_mut() =
                CheckedWrite::Armed(self.operation_identity.clone(), guard.clone());
        });
        let result = self.replace_batch_any(upserts, deletes);
        let outcome = CHECKED_WRITE
            .with(|slot| std::mem::replace(&mut *slot.borrow_mut(), CheckedWrite::Idle));
        match (result, outcome) {
            (_, CheckedWrite::Refused(actual)) => Err(CheckedPersistError::Conflict { actual }),
            (Err(error), _) => Err(CheckedPersistError::Failed(error)),
            (Ok(()), CheckedWrite::Armed(..))
                if self.persisters.resolve(&guard.entity_type).is_some() =>
            {
                Err(failed("the checked write was not applied under its guard"))
            }
            (Ok(()), _) => Ok(()),
        }
    }

    /// Apply one mixed replacement only when the graph has not changed since
    /// the caller planned it. A `false` result is a retry signal; no canonical
    /// or projected state was changed.
    pub(crate) fn replace_batch_any_if_graph_generation(
        &self,
        writer: &WriteAuthority,
        upserts: impl IntoIterator<Item = Arc<dyn AnyItem>>,
        deletes: impl IntoIterator<Item = Arc<dyn AnyItem>>,
        expected_graph_generation: u64,
    ) -> Result<bool, PersistError> {
        self.submit_replace_mutation_inner(
            writer,
            upserts.into_iter().collect(),
            deletes.into_iter().collect(),
            Origin::Local,
            Some(expected_graph_generation),
        )
    }

    /// Apply pre-built raw events immediately (type-erased import path),
    /// bypassing the WS-ingest time-window buffer: each event is parsed to its
    /// typed item, then reduced + cascaded. Returns the number applied.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn apply_events_immediate(&self, events: Vec<MEvent>) -> Result<usize, PersistError> {
        self.apply_events_immediate_as(&SERVER, events)
    }

    pub(crate) fn apply_events_immediate_as(
        &self,
        writer: &WriteAuthority,
        events: Vec<MEvent>,
    ) -> Result<usize, PersistError> {
        self.apply_items_together(writer, self.parse_events(events))
    }

    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn apply_event_batch(&self, events: Vec<MEvent>) -> Result<usize, PersistError> {
        self.apply_item_event_batch(self.parse_events(events))
    }

    /// [`apply_event_batch`](Self::apply_event_batch) for events whose items
    /// are already parsed, so a transport that decodes them straight from
    /// its frame skips the `serde_json::Value` form.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn apply_item_event_batch(&self, events: Vec<IngestEvent>) -> Result<usize, PersistError> {
        self.apply_item_event_batch_as(&SERVER, events)
    }

    /// [`apply_item_event_batch`](Self::apply_item_event_batch) on behalf
    /// of `writer`, whose row access is checked when each event commits.
    /// Transports applying a client's events use this, never the system
    /// form above.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed,
    /// or when the row policy refuses a write.
    pub fn apply_item_event_batch_as(
        &self,
        writer: &WriteAuthority,
        events: Vec<IngestEvent>,
    ) -> Result<usize, PersistError> {
        if events.is_empty() {
            return Ok(0);
        }

        let mut accepted = 0usize;
        let mut immediate_events = Vec::new();
        let mut buffered_by_type: HashMap<&'static str, (u64, Vec<IngestEvent>)> = HashMap::new();

        for event in events {
            let entity_type = event.1.entity_type();
            match self.handler_registry.item_buffer_policy(entity_type) {
                IngestBufferPolicy::None => immediate_events.push(event),
                IngestBufferPolicy::TimeWindow { window_ms } => {
                    buffered_by_type
                        .entry(entity_type)
                        .or_insert_with(|| (window_ms, Vec::new()))
                        .1
                        .push(event);
                }
            }
        }

        if !immediate_events.is_empty() {
            accepted =
                accepted.saturating_add(self.apply_items_together(writer, immediate_events)?);
        }

        for (entity_type, (window_ms, buffered_events)) in buffered_by_type {
            accepted = accepted.saturating_add(buffered_events.len());
            self.enqueue_buffered_events(
                writer,
                intern_entity_type(entity_type),
                window_ms,
                buffered_events,
            );
        }

        Ok(accepted)
    }

    /// Typed items of `events`, skipping (with a warning) any whose type is
    /// unknown or whose item does not parse.
    #[must_use]
    pub fn parse_events(&self, events: Vec<MEvent>) -> Vec<IngestEvent> {
        events
            .into_iter()
            .filter_map(|event| {
                let item_type = event.item_type;
                let item = self.parse_item(&item_type, event.item);
                if item.is_none() {
                    tracing::warn!("Unknown entity type or parse error for ingest: {item_type}");
                }
                Some((event.change_type, item?))
            })
            .collect()
    }

    /// [`Self::apply_items_immediate`] for events that somebody handed over
    /// together. With a removal among them they are one command.
    // NOTE(ts): without one each event stands for itself. They can be live
    // values, and a store that is behind keeps only the last value of a row
    // that no command wrote.
    fn apply_items_together(
        &self,
        writer: &WriteAuthority,
        events: Vec<IngestEvent>,
    ) -> Result<usize, PersistError> {
        let mut each = events.iter();
        if events.len() > 1
            && let Some((_, item)) = each.find(|(change, _)| *change == MEventType::DEL)
        {
            let name = name_of(std::slice::from_ref(item), MEventType::DEL);
            return self.as_command(writer, name, || self.apply_items_immediate(writer, events));
        }
        self.apply_items_immediate(writer, events)
    }

    fn apply_items_immediate(
        &self,
        writer: &WriteAuthority,
        events: Vec<IngestEvent>,
    ) -> Result<usize, PersistError> {
        if events.is_empty() {
            return Ok(0);
        }
        let input_len = events.len();

        // One grouped store write carries one change per key, so two events
        // for one key in it reach subscribers as the later event alone, and a
        // SET then DEL then SET of one key ends deleted. The batch is cut
        // wherever a key repeats and the runs are applied in arrival order.
        let mut runs: Vec<[Vec<Arc<dyn AnyItem>>; 2]> = Vec::new();
        let mut run: [Vec<Arc<dyn AnyItem>>; 2] = Default::default();
        let mut keys_in_run: HashSet<(&'static str, Arc<str>), ahash::RandomState> =
            HashSet::with_hasher(ahash::RandomState::new());
        // The value each key touched so far in this batch ends at: the last
        // accepted SET, or `None` after a DEL.
        let mut pending: HashMap<_, Option<Arc<dyn AnyItem>>, _> =
            HashMap::with_hasher(ahash::RandomState::new());
        let mut applied = 0usize;

        for (change, item) in events {
            // NOTE(ts): A client re-sending a row unchanged writes nothing: it
            // is not persisted and runs no relationships or re-routes. An
            // executor repeating its instance row several times a second
            // otherwise costs a full write each time.
            //
            // "Unchanged" is judged against what the row will hold once the
            // events ahead of this one in the batch have applied, not against
            // the store alone: `SET b` after `SET a` is a change even when the
            // store still holds `b`, and dropping it would leave the row at `a`.
            let key = (item.entity_type(), item.id());
            let unchanged = change == MEventType::SET
                && match pending.get(&key) {
                    Some(Some(ahead)) => ahead.equals(item.as_ref()),
                    Some(None) => false,
                    None => self.stores_equal(&item),
                };
            if unchanged {
                continue;
            }
            pending.insert(
                key.clone(),
                (change == MEventType::SET).then(|| item.clone()),
            );
            if !keys_in_run.insert(key.clone()) {
                keys_in_run.clear();
                runs.push(std::mem::take(&mut run));
                keys_in_run.insert(key);
            }
            applied = applied.saturating_add(1);
            let [sets, dels] = &mut run;
            match change {
                MEventType::SET => sets.push(item),
                MEventType::DEL => dels.push(item),
            }
        }
        runs.push(run);

        if applied == 0 {
            return Ok(0);
        }

        tracing::trace!(
            target: "myko::server::context",
            "apply_event_batch parsed: input_events={} applied={} runs={}",
            input_len,
            applied,
            runs.len()
        );

        // Ingested wire events are Local (cascade + produce); the shared batch
        // path groups by type, reduces, then runs the cascade/produce tail.
        // `emit_grouped` itself opens the `hyphae::batch` window (scoped to
        // just its reduce loop — see the comment there for why).
        for [set_items, del_items] in runs {
            for (items, change) in [(set_items, MEventType::SET), (del_items, MEventType::DEL)] {
                if !items.is_empty() {
                    self.submit_mutation_mode(
                        writer,
                        items,
                        change,
                        Origin::Local,
                        EdgeApplyMode::Import,
                    )?;
                }
            }
        }

        Ok(applied)
    }

    /// Whether this context already stores `item` exactly.
    fn stores_equal(&self, item: &Arc<dyn AnyItem>) -> bool {
        self.registry
            .get(item.entity_type())
            .and_then(|store| store.get_value(&item.id()))
            .is_some_and(|stored| stored.equals(item.as_ref()))
    }

    fn ingest_buffer_for(&self, entity_type: Arc<str>) -> Arc<BufferedIngestType> {
        self.ingest_buffers
            .entry(entity_type)
            .or_insert_with(|| Arc::new(BufferedIngestType::new()))
            .clone()
    }

    fn enqueue_buffered_events(
        &self,
        writer: &WriteAuthority,
        entity_type: Arc<str>,
        window_ms: u64,
        events: Vec<IngestEvent>,
    ) {
        let buffer = self.ingest_buffer_for(entity_type.clone());
        let should_schedule = {
            let Ok(mut state) = buffer.state.lock() else {
                tracing::error!(
                    "Could not acquire ingest buffer lock for entity_type={}",
                    entity_type
                );
                if let Err(e) = self.apply_items_immediate(writer, events) {
                    tracing::error!("Failed to apply buffered events for {}: {}", entity_type, e);
                }
                return;
            };

            state
                .events
                .extend(events.into_iter().map(|event| (writer.clone(), event)));
            if state.flush_scheduled {
                false
            } else {
                state.flush_scheduled = true;
                true
            }
        };

        if !should_schedule {
            return;
        }

        let ctx = self.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(window_ms));
            ctx.flush_buffered_events_for_type(&entity_type);
        });
    }

    fn flush_buffered_events_for_type(&self, entity_type: &Arc<str>) -> usize {
        let Some(buffer) = self
            .ingest_buffers
            .get(entity_type.as_ref())
            .map(|entry| entry.clone())
        else {
            return 0;
        };

        let events = {
            let Ok(mut state) = buffer.state.lock() else {
                tracing::error!(
                    "Could not acquire ingest buffer lock for flush entity_type={}",
                    entity_type
                );
                return 0;
            };

            state.flush_scheduled = false;
            if state.events.is_empty() {
                return 0;
            }

            std::mem::take(&mut state.events)
        };

        tracing::trace!(
            target: "myko::server::context",
            "flush_buffered_events entity_type={} count={}",
            entity_type,
            events.len()
        );

        let mut applied = 0usize;
        let mut events = events.into_iter().peekable();
        while let Some((writer, first)) = events.next() {
            let mut run = vec![first];
            while let Some((_, event)) = events.next_if(|(next, _)| next.same_as(&writer)) {
                run.push(event);
            }
            match self.apply_items_immediate(&writer, run) {
                Ok(count) => applied = applied.saturating_add(count),
                Err(e) => {
                    tracing::error!("Failed to flush buffered events for {}: {}", entity_type, e);
                }
            }
        }
        applied
    }

    #[cfg(test)]
    fn flush_all_buffered_events(&self) -> usize {
        let entity_types: Vec<Arc<str>> = self
            .ingest_buffers
            .iter()
            .map(|entry| entry.key().clone())
            .collect();

        entity_types
            .into_iter()
            .map(|entity_type| self.flush_buffered_events_for_type(&entity_type))
            .sum()
    }

    // ─────────────────────────────────────────────────────────────────────────
    // shared emission pipeline (batch is first-class; single is a thin wrapper)
    // ─────────────────────────────────────────────────────────────────────────

    /// Replace loop-protection budgets for subsequently started root mutations.
    pub fn set_causal_limits(&self, limits: CausalLimits) {
        *self
            .causal_limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = limits;
    }

    /// Snapshot lifetime causal-loop counters.
    #[must_use]
    pub fn causal_diagnostics(&self) -> CausalDiagnostics {
        CausalDiagnostics {
            roots: self.causal_counters.roots.load(Ordering::Relaxed),
            derived_mutations: self
                .causal_counters
                .derived_mutations
                .load(Ordering::Relaxed),
            duplicate_transitions_suppressed: self
                .causal_counters
                .duplicate_transitions_suppressed
                .load(Ordering::Relaxed),
            budget_exhaustions: self
                .causal_counters
                .budget_exhaustions
                .load(Ordering::Relaxed),
            max_observed_depth: self
                .causal_counters
                .max_observed_depth
                .load(Ordering::Relaxed),
        }
    }

    #[allow(clippy::needless_pass_by_value)]
    fn causal_error(item: &dyn AnyItem, message: String) -> PersistError {
        PersistError {
            entity_type: Arc::from(item.entity_type()),
            message: format!("causal loop protection: {message}"),
        }
    }

    fn enqueue_causal(
        &self,
        items: Vec<Arc<dyn AnyItem>>,
        change: MEventType,
        origin: Origin,
        requested_mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        if items.is_empty() {
            return Ok(());
        }
        let Some(first) = items.first().cloned() else {
            return Ok(());
        };
        let limits = *self
            .causal_limits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        CAUSAL_STATES.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(state) = slot
                .iter_mut()
                .find(|state| Arc::ptr_eq(&state.owner, &self.causal_counters))
            else {
                return Err(Self::causal_error(
                    first.as_ref(),
                    "internal causal state was not initialized".to_string(),
                ));
            };
            let mode = state.current_mode.unwrap_or(requested_mode);
            let depth = state
                .current_depth
                .map_or(0, |depth| depth.saturating_add(1));
            let mut chain = state.current_chain.clone();
            chain.push(format!("{origin:?}:{change:?}@{depth}"));
            if depth > limits.max_depth {
                self.causal_counters
                    .budget_exhaustions
                    .fetch_add(1, Ordering::Relaxed);
                return Err(Self::causal_error(
                    first.as_ref(),
                    format!(
                        "root={} exceeded max depth {}: {}",
                        state.root_tx,
                        limits.max_depth,
                        chain.join(" -> ")
                    ),
                ));
            }

            let mut accepted = Vec::with_capacity(items.len());
            for item in items {
                if !state.seen.insert(&item, change) {
                    self.causal_counters
                        .duplicate_transitions_suppressed
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        root_tx = %state.root_tx,
                        entity_type = item.entity_type(),
                        id = %item.id(),
                        ?change,
                        chain = %chain.join(" -> "),
                        "suppressed repeated causal transition"
                    );
                    continue;
                }
                if depth > 0 {
                    state.derived_count = state.derived_count.saturating_add(1);
                    if state.derived_count > limits.max_derived_mutations {
                        self.causal_counters
                            .budget_exhaustions
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(Self::causal_error(
                            item.as_ref(),
                            format!(
                                "root={} exceeded derived mutation budget {}: {}",
                                state.root_tx,
                                limits.max_derived_mutations,
                                chain.join(" -> ")
                            ),
                        ));
                    }
                    self.causal_counters
                        .derived_mutations
                        .fetch_add(1, Ordering::Relaxed);
                }
                accepted.push(item);
            }
            if !accepted.is_empty() {
                self.causal_counters
                    .max_observed_depth
                    .fetch_max(u64::try_from(depth).unwrap_or(u64::MAX), Ordering::Relaxed);
                state.queue.push_back(PendingMutation {
                    provenance: self.current_provenance(),
                    kind: PendingMutationKind::Uniform {
                        items: accepted,
                        change,
                    },
                    origin,
                    mode,
                    depth,
                    chain,
                });
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_lines)]
    fn enqueue_causal_replace(
        &self,
        upserts: Vec<Arc<dyn AnyItem>>,
        deletes: Vec<Arc<dyn AnyItem>>,
        origin: Origin,
        requested_mode: EdgeApplyMode,
        expected_graph_generation: Option<u64>,
    ) -> Result<(), PersistError> {
        let Some(first) = upserts.first().or_else(|| deletes.first()).cloned() else {
            return Ok(());
        };
        let limits = *self
            .causal_limits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        CAUSAL_STATES.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(state) = slot
                .iter_mut()
                .find(|state| Arc::ptr_eq(&state.owner, &self.causal_counters))
            else {
                return Err(Self::causal_error(
                    first.as_ref(),
                    "internal causal state was not initialized".to_string(),
                ));
            };
            let mode = state.current_mode.unwrap_or(requested_mode);
            let depth = state
                .current_depth
                .map_or(0, |depth| depth.saturating_add(1));
            let mut chain = state.current_chain.clone();
            chain.push(format!("{origin:?}:REPLACE@{depth}"));
            if depth > limits.max_depth {
                self.causal_counters
                    .budget_exhaustions
                    .fetch_add(1, Ordering::Relaxed);
                return Err(Self::causal_error(
                    first.as_ref(),
                    format!(
                        "root={} exceeded max depth {}: {}",
                        state.root_tx,
                        limits.max_depth,
                        chain.join(" -> ")
                    ),
                ));
            }

            let mut accept = |items: Vec<Arc<dyn AnyItem>>, change| {
                let mut accepted = Vec::with_capacity(items.len());
                for item in items {
                    if !state.seen.insert(&item, change) {
                        self.causal_counters
                            .duplicate_transitions_suppressed
                            .fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            root_tx = %state.root_tx,
                            entity_type = item.entity_type(),
                            id = %item.id(),
                            ?change,
                            chain = %chain.join(" -> "),
                            "suppressed repeated causal transition"
                        );
                        continue;
                    }
                    if depth > 0 {
                        state.derived_count = state.derived_count.saturating_add(1);
                        if state.derived_count > limits.max_derived_mutations {
                            self.causal_counters
                                .budget_exhaustions
                                .fetch_add(1, Ordering::Relaxed);
                            return Err(Self::causal_error(
                                item.as_ref(),
                                format!(
                                    "root={} exceeded derived mutation budget {}: {}",
                                    state.root_tx,
                                    limits.max_derived_mutations,
                                    chain.join(" -> ")
                                ),
                            ));
                        }
                        self.causal_counters
                            .derived_mutations
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    accepted.push(item);
                }
                Ok(accepted)
            };
            let deletes = accept(deletes, MEventType::DEL)?;
            let upserts = accept(upserts, MEventType::SET)?;
            if !upserts.is_empty() || !deletes.is_empty() {
                self.causal_counters
                    .max_observed_depth
                    .fetch_max(u64::try_from(depth).unwrap_or(u64::MAX), Ordering::Relaxed);
                state.queue.push_back(PendingMutation {
                    provenance: self.current_provenance(),
                    kind: PendingMutationKind::Replace {
                        upserts,
                        deletes,
                        expected_graph_generation,
                    },
                    origin,
                    mode,
                    depth,
                    chain,
                });
            }
            Ok(())
        })
    }

    /// Submit into the active root's FIFO queue, or establish and drain a new
    /// root transaction. Derived calls therefore never recurse through the
    /// mutation pipeline.
    fn submit_mutation(
        &self,
        writer: &WriteAuthority,
        items: Vec<Arc<dyn AnyItem>>,
        change: MEventType,
        origin: Origin,
    ) -> Result<(), PersistError> {
        self.submit_mutation_mode(writer, items, change, origin, EdgeApplyMode::Authoritative)
    }

    fn mutation_request(&self) -> Option<Arc<RequestContext>> {
        self.current_provenance().map(|provenance| {
            Arc::new(RequestContext::internal(
                provenance.request_tx,
                self.host_id,
                "mutation",
            ))
        })
    }

    fn rewrite_plan(
        &self,
        upserts: &[Arc<dyn AnyItem>],
        deletes: &[Arc<dyn AnyItem>],
        origin: Origin,
    ) -> Result<Option<super::MutationReplacement>, PersistError> {
        if matches!(origin, Origin::Transient)
            || !super::proposed_state::has_rewriter(upserts, deletes)
            || self
                .current_provenance()
                .is_some_and(|provenance| provenance.undo_of_tx.is_some())
        {
            return Ok(None);
        }
        let proposal = super::ProposedState {
            server: Some(self),
            request: self.mutation_request(),
            host_id: self.host_id,
            registry: &self.registry,
            upserts,
            deletes,
        };
        let Some(mut plan) = proposal.rewrite().map_err(|message| PersistError {
            entity_type: Arc::from("mutation"),
            message,
        })?
        else {
            return Ok(None);
        };
        for _ in 0..16 {
            let proposal = super::ProposedState {
                server: Some(self),
                request: self.mutation_request(),
                host_id: self.host_id,
                registry: &self.registry,
                upserts: &plan.upserts,
                deletes: &plan.deletes,
            };
            match proposal.rewrite().map_err(|message| PersistError {
                entity_type: Arc::from("mutation"),
                message,
            })? {
                Some(next) => plan = next,
                None => return Ok(Some(plan)),
            }
        }
        Err(PersistError {
            entity_type: Arc::from("mutation"),
            message: "mutation representation rewrite did not converge".into(),
        })
    }

    fn validate_mutation(
        &self,
        items: &[Arc<dyn AnyItem>],
        change: MEventType,
    ) -> Result<(), PersistError> {
        if change == MEventType::SET {
            self.validate_plan(items, &[])
        } else {
            self.validate_plan(&[], items)
        }
    }

    fn validate_plan(
        &self,
        upserts: &[Arc<dyn AnyItem>],
        deletes: &[Arc<dyn AnyItem>],
    ) -> Result<(), PersistError> {
        self.validate_plan_over(upserts, deletes, None)
    }

    /// [`Self::validate_plan`], reading each written row as `admitted`
    /// gives it when set: its latest admitted value, which this context's
    /// store may not hold yet.
    fn validate_plan_over(
        &self,
        upserts: &[Arc<dyn AnyItem>],
        deletes: &[Arc<dyn AnyItem>],
        admitted: Option<&super::AdmittedRow<'_>>,
    ) -> Result<(), PersistError> {
        super::authorize_rows(
            super::current_writer().as_ref(),
            admitted,
            &super::ProposedState {
                server: Some(self),
                request: None,
                host_id: self.host_id,
                registry: &self.registry,
                upserts,
                deletes,
            },
        )
        .map_err(|denied| PersistError {
            entity_type: Arc::from(denied.denied.entity_type),
            message: denied.to_string(),
        })?;
        // Checked as a reversal first, which runs the most validators, so the
        // common case with none to run never reads the provenance.
        if !super::proposed_state::has_validator(upserts, deletes, true) {
            return Ok(());
        }
        let reversal = self
            .current_provenance()
            .is_some_and(|provenance| provenance.undo_of_tx.is_some());
        if !super::proposed_state::has_validator(upserts, deletes, reversal) {
            return Ok(());
        }
        super::ProposedState {
            server: Some(self),
            request: self.mutation_request(),
            host_id: self.host_id,
            registry: &self.registry,
            upserts,
            deletes,
        }
        .validate(reversal)
        .map_err(|message| PersistError {
            entity_type: Arc::from("mutation"),
            message,
        })
    }

    /// Start loading a snapshot of a persisted log: the latest event of each
    /// item, as a backend reads it. Every row lands where this server keeps
    /// it; see [`LogLoad`](super::LogLoad).
    #[must_use]
    pub fn load_log(&self) -> super::LogLoad {
        super::LogLoad::new(self)
    }

    /// Apply one event as a backend tails the log.
    ///
    /// An event another host wrote is applied. An event this host wrote is
    /// already held, and is applied again only when another host's row for
    /// the same item was applied in between: the log orders that row first,
    /// so every host must end on this host's.
    pub fn apply_logged(&self, event: &MEvent) {
        let own = event.source_id.as_deref() == Some(self.host_id_str.as_ref());
        if own && self.partitions().is_some() {
            return;
        }
        let Some(id) = event.item.get("id").and_then(|id| id.as_str()) else {
            if !own {
                self.apply_foreign_logged(event);
            }
            return;
        };
        let key = (event.item_type.clone(), Arc::<str>::from(id));
        if own {
            if self.read_back_own(&key) {
                self.reapply_own_logged(event);
            }
            return;
        }
        if let Some(unseen) = self
            .unseen_own
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&key)
        {
            unseen.crossed = true;
        }
        self.apply_foreign_logged(event);
    }

    /// Note that this host's own row for `key` was read back, and say whether
    /// another host's row crossed it.
    fn read_back_own(&self, key: &(Arc<str>, Arc<str>)) -> bool {
        let mut unseen = self
            .unseen_own
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = unseen.get_mut(key) else {
            return false;
        };
        entry.count = entry.count.saturating_sub(1);
        let crossed = entry.crossed;
        if entry.count == 0 {
            unseen.remove(key);
        }
        crossed
    }

    fn note_unseen_own(
        &self,
        backend: &Arc<dyn crate::server::Persister>,
        record: &super::EventRecord,
    ) {
        if !backend.tails_own_rows() {
            return;
        }
        let Some(id) = record.event.item.get("id").and_then(|id| id.as_str()) else {
            return;
        };
        let mut unseen = self
            .unseen_own
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = unseen
            .entry((record.event.item_type.clone(), Arc::from(id)))
            .or_default();
        entry.count = entry.count.saturating_add(1);
        drop(unseen);
    }

    /// Apply this host's own row again at its log position, unless the item
    /// already holds it. Sagas saw the row when it was written.
    fn reapply_own_logged(&self, event: &MEvent) {
        let current = self.parse_logged(event).map(|item| {
            let held = self.canonical_item(item.as_ref());
            (item, held)
        });
        let unchanged = match (&current, event.change_type) {
            (Some((item, Some(held))), MEventType::SET) => held.to_value() == item.to_value(),
            (Some((_, None)), MEventType::DEL) => true,
            _ => false,
        };
        if !unchanged {
            self.apply_logged_item(event, false);
        }
    }

    fn apply_foreign_logged(&self, event: &MEvent) {
        if self.partitions().is_some() {
            if let Err(error) = self.replay([event.clone()]) {
                tracing::error!(entity_type = %event.item_type, %error, "a logged event was refused");
                self.note_unparsed(event);
            }
            return;
        }
        self.apply_logged_item(event, true);
    }

    /// Record what a logged event that does not parse says about its row: a
    /// SET left one that this server did not load, and a DEL removed it.
    fn note_unparsed(&self, event: &MEvent) {
        let (Err(why), Some(id)) = (
            self.try_parse_logged(event),
            event.item.get("id").and_then(|id| id.as_str()),
        ) else {
            return;
        };
        let unloaded = self.registry.unloaded();
        match event.change_type {
            MEventType::SET => unloaded.leave(&event.item_type, id, &why),
            MEventType::DEL => unloaded.removed(&event.item_type, id),
        }
    }

    fn apply_logged_item(&self, event: &MEvent, to_sagas: bool) {
        match self.parse_logged(event) {
            Some(item) => {
                if let Err(error) = self.submit_local(
                    vec![item],
                    event.change_type,
                    Origin::Logged,
                    EdgeApplyMode::Authoritative,
                ) {
                    tracing::error!(entity_type = %event.item_type, %error, "a logged event was refused");
                } else if to_sagas
                    && let Some(sink) =
                        self.matching_event_sink(&event.item_type, event.change_type)
                {
                    self.send_record_to_saga(sink, self.event_record(event.clone()));
                }
            }
            // A delete whose row no longer parses into the current shape still
            // removes it: dropping the delete would resurrect the row here.
            None if event.change_type == MEventType::DEL => {
                self.note_unparsed(event);
                if let Some(id) = event.item.get("id").and_then(|id| id.as_str()) {
                    let registry = &self.registry;
                    registry.with_mutation(|| {
                        let store = registry.get_or_create(&event.item_type);
                        registry.step([&*event.item_type], || {
                            store.remove(&id.into());
                        });
                    });
                } else {
                    tracing::error!(entity_type = %event.item_type, "a logged delete names no id");
                }
            }
            None => {
                self.note_unparsed(event);
                tracing::error!(entity_type = %event.item_type, "a logged event does not parse");
            }
        }
    }

    /// Hand one logged event to this host's sagas without applying it, as a
    /// backend does when it replays a saga cursor: the store already holds the
    /// event's effect. It skips an event that does not parse into its type's
    /// current shape. Unlike [`apply_logged`](Self::apply_logged), it keeps
    /// events under this host's id: a replay holds rows written before this
    /// process started, and a restart may reuse the id.
    pub fn react_to_logged(&self, event: &MEvent) {
        if self.parse_logged(event).is_none() {
            return;
        }
        if let Some(sink) = self.matching_event_sink(&event.item_type, event.change_type) {
            self.send_record_to_saga(sink, self.event_record(event.clone()));
        }
    }

    /// Apply events another host wrote, as a backend tails the log, in log
    /// order. A run of consecutive events sharing a transaction id is one
    /// change by its writer, so it is applied together: observers see the
    /// state before the run or after it, never between its rows. A role
    /// deleted together with its bindings never leaves a policy that refers to
    /// a role that is gone.
    pub fn apply_logged_events(&self, events: &[MEvent]) {
        let mut rest = events;
        while let Some(first) = rest.first() {
            let run = rest.iter().take_while(|event| event.tx == first.tx).count();
            let (group, tail) = rest.split_at(run);
            self.apply_logged_group(group);
            rest = tail;
        }
    }

    fn apply_logged_group(&self, group: &[MEvent]) {
        let own = self.host_id.to_string();
        let foreign: Vec<&MEvent> = group
            .iter()
            .filter(|event| event.source_id.as_deref() != Some(own.as_str()))
            .collect();
        // Rows a partition holds go through its replay, which applies one
        // event at a time; only rows kept in the root's own store batch.
        let batchable = foreign.len() > 1
            && foreign
                .iter()
                .all(|event| !self.places(&event.item_type) && self.parse_logged(event).is_some());
        if !batchable {
            for event in foreign {
                self.apply_logged(event);
            }
            return;
        }
        // One batch may name a row once: the last event on it is its state.
        let mut latest: Vec<(Arc<dyn AnyItem>, &MEvent)> = Vec::with_capacity(foreign.len());
        for event in foreign {
            let Some(item) = self.parse_logged(event) else {
                continue;
            };
            if let Some(slot) = latest.iter_mut().find(|(held, _)| {
                held.entity_type() == item.entity_type() && held.id() == item.id()
            }) {
                *slot = (item, event);
            } else {
                latest.push((item, event));
            }
        }
        let (upserts, deletes): (Vec<_>, Vec<_>) = latest
            .iter()
            .partition(|(_, event)| event.change_type == MEventType::SET);
        let upserts: Vec<_> = upserts.into_iter().map(|(item, _)| item.clone()).collect();
        let deletes: Vec<_> = deletes.into_iter().map(|(item, _)| item.clone()).collect();
        if let Err(error) = self.submit_replace_mutation(&SERVER, upserts, deletes, Origin::Logged)
        {
            tracing::error!(%error, "a logged change was refused");
            return;
        }
        for (_, event) in latest {
            if let Some(sink) = self.matching_event_sink(&event.item_type, event.change_type) {
                self.send_record_to_saga(sink, self.event_record(event.clone()));
            }
        }
    }

    /// The item a logged event holds, or `None` when its type is unknown
    /// here or it does not parse into the type's current shape.
    pub(crate) fn parse_logged(&self, event: &MEvent) -> Option<Arc<dyn AnyItem>> {
        self.try_parse_logged(event).ok()
    }

    pub(crate) fn try_parse_logged(
        &self,
        event: &MEvent,
    ) -> Result<Arc<dyn AnyItem>, super::NotLoaded> {
        let parse = self
            .handler_registry
            .item_parser(&event.item_type)
            .ok_or(super::NotLoaded::Unregistered)?;
        parse(event.item.clone())
            .map_err(|error| super::NotLoaded::Undecodable(format!("{error:#}")))
    }

    /// Whether a loaded row of `entity_type` goes through the partition
    /// schema rather than straight into root's store.
    pub(crate) fn places(&self, entity_type: &str) -> bool {
        self.partitions()
            .is_some_and(|partitions| partitions.places(entity_type))
    }

    pub(crate) fn place_logged(&self, rows: Vec<Arc<dyn AnyItem>>) -> Result<(), PersistError> {
        self.partitions()
            .map_or(Ok(()), |partitions| partitions.load(rows))
    }

    pub(crate) fn held_rows(&self) -> std::collections::BTreeMap<Arc<str>, usize> {
        self.partitions()
            .map(|partitions| partitions.held_rows())
            .unwrap_or_default()
    }

    /// Apply a persisted event log at startup, oldest event first.
    ///
    /// Nothing is validated, recorded or cascaded again: the log holds every
    /// effect. With partitions, every shared event is applied first, then
    /// every partitioned event in log order, each in the partition that holds
    /// its row once shared data is applied. A partition the application opens
    /// itself, rather than through its lifecycle type, must be open first.
    ///
    /// Returns the number of events applied.
    ///
    /// # Errors
    ///
    /// Returns an error when an event names a type this server cannot parse.
    pub fn replay(&self, events: impl IntoIterator<Item = MEvent>) -> Result<usize, PersistError> {
        let events = events
            .into_iter()
            .map(|event| {
                let parse = self
                    .handler_registry
                    .item_parser(&event.item_type)
                    .ok_or_else(|| PersistError {
                        entity_type: event.item_type.clone(),
                        message: "no parser for this entity type".into(),
                    })?;
                let item = parse(event.item).map_err(|error| PersistError {
                    entity_type: event.item_type.clone(),
                    message: error.to_string(),
                })?;
                Ok((item, event.change_type))
            })
            .collect::<Result<Vec<_>, PersistError>>()?;
        let count = events.len();
        match self.partitions() {
            Some(partitions) => partitions.replay(events)?,
            None => {
                for (item, change) in events {
                    self.submit_local(
                        vec![item],
                        change,
                        Origin::Replay,
                        EdgeApplyMode::Authoritative,
                    )?;
                }
            }
        }
        Ok(count)
    }

    fn submit_mutation_mode(
        &self,
        writer: &WriteAuthority,
        items: Vec<Arc<dyn AnyItem>>,
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        if origin.should_persist() && self.sets_off(&items, change) {
            let name = name_of(&items, change);
            return self.as_command(writer, name, || {
                self.submit_mutation_named(writer, items, change, origin, mode)
            });
        }
        self.submit_mutation_named(writer, items, change, origin, mode)
    }

    fn submit_mutation_named(
        &self,
        writer: &WriteAuthority,
        items: Vec<Arc<dyn AnyItem>>,
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        let _writer = WriterScope::enter(writer);
        // Exclusive for a checked write, so its check and its admission are
        // one step; shared for one that can change what a check reads.
        // Taken before anything a write locks, so a routed row's lock or a
        // transaction gate is never held waiting for it.
        let exclusive = writer.checks(items.iter());
        let shared = super::reaches_access(items.iter());
        let gate = self.registry.access_gate();
        let Some(partitions) = self.partitions() else {
            return gate.hold(exclusive, shared, || {
                self.submit_local(items, change, origin, mode)
            });
        };
        if exclusive || shared {
            // Whoever holds the gate waits for no partition, so the wait of a
            // write for the partition it goes to comes first.
            partitions.catch_up(&items);
        }
        gate.hold(exclusive, shared, || {
            partitions.submit(self, items, change, origin, mode)
        })
    }

    /// Whether a change of `items` can write other rows, by a relation or as
    /// edges of a graph. A row that is there already has what its type ensures,
    /// so a value that is set again and again sets off nothing. With peers that
    /// is looked up, since a row that one of them wrote came without it.
    fn sets_off(&self, items: &[Arc<dyn AnyItem>], change: MEventType) -> bool {
        items.iter().any(|item| {
            self.derives_into(item.entity_type(), change, &|_| true)
                && (change == MEventType::DEL
                    || self.canonical_item(item.as_ref()).is_none()
                    || self.registry.shares_with_peers()
                        && self.relationship_manager.lacks_ensured(item.as_ref(), self))
        })
    }

    /// Runs `work`, which writes more than one row and comes from no command,
    /// as a command with this `name`. A store that answers wait for then keeps
    /// it whole, or lists it after a crash. When the `writer` is a person, they
    /// can undo it. Inside a command it is a part of that one.
    fn as_command<R>(
        &self,
        writer: &WriteAuthority,
        name: Arc<str>,
        work: impl FnOnce() -> R,
    ) -> R {
        if super::Operation::current().is_some() || self.persisters.operations().next().is_none() {
            return work();
        }
        // Nobody waits for an answer.
        let (done, _) = super::Operation::run(|| {
            if let Some(operation) = super::Operation::current() {
                operation.set_name(&name);
            }
            let Some(user) = writer
                .user()
                .filter(|_| self.current_provenance().is_none())
            else {
                return work();
            };
            let tx: Arc<str> = Uuid::new_v4().to_string().into();
            let _activity = self
                .registry
                .transactions
                .begin(Arc::clone(&tx), Some(user.clone()));
            let _scope = self.operation_scope(super::OperationProvenance {
                request_tx: tx,
                actor_user_id: Some(user),
                undo_of_tx: None,
                unverified_client_id: None,
                command_id: name,
                lineage: Vec::new(),
            });
            work()
        });
        done
    }

    /// Apply a write to this context's own stores. With partitions, the
    /// caller has routed `items` here.
    pub(crate) fn submit_local(
        &self,
        items: Vec<Arc<dyn AnyItem>>,
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        self.submit_local_when(items, change, origin, mode, || Ok(()))
    }

    /// [`Self::submit_local`], if `may` agrees once no reversal can come
    /// between. What `may` returns is held until the write is applied.
    pub(crate) fn submit_local_when<Held>(
        &self,
        items: Vec<Arc<dyn AnyItem>>,
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
        may: impl FnOnce() -> Result<Held, PersistError>,
    ) -> Result<(), PersistError> {
        let entity_type = items.first().map(|item| item.entity_type());
        let writer = super::current_writer();
        self.registry.transactions.coordinate_guarded(
            super::proposed_state::requires_authority(items.iter())
                || writer.is_some_and(|writer| writer.checks(items.iter())),
            super::affects_access(items.iter()),
            || {
                let _held = may()?;
                self.submit_mutation_mode_coordinated(items, change, origin, mode)
            },
        )?;
        self.bring_back_edges();
        if self.home.is_some()
            && let (Some(entity_type), Some(partitions)) = (entity_type, self.partitions())
            && partitions.places_by(entity_type)
        {
            // Placed off this partition's work: the watches are shared by
            // every partition, and the hook reads root.
            crate::core::off_wave::off_wave(move || partitions.place_unplaced());
        }
        Ok(())
    }

    /// Apply the replacement of a reversal here. It was admitted before, so
    /// nothing is checked or stored again.
    pub(crate) fn apply_admitted_replacement(
        &self,
        upserts: Vec<Arc<dyn AnyItem>>,
        deletes: Vec<Arc<dyn AnyItem>>,
    ) -> Result<(), PersistError> {
        self.registry
            .with_mutation(|| {
                self.submit_replace_mutation_inner_coordinated(
                    upserts,
                    deletes,
                    Origin::Admitted,
                    None,
                    EdgeApplyMode::Replay,
                )
            })
            .map(|_| self.bring_back_edges())
    }

    /// Whether the graph projected here takes this replacement.
    pub(crate) fn preflight_replacement(
        &self,
        upserts: &[Arc<dyn AnyItem>],
        deletes: &[Arc<dyn AnyItem>],
    ) -> Result<(), String> {
        self.graph_index.as_ref().map_or(Ok(()), |graph| {
            graph
                .preflight_replace_batch(upserts, deletes, EdgeApplyMode::Authoritative)
                .map_err(|error| error.to_string())
        })
    }

    /// Admit a write that is applied later or elsewhere: run everything that
    /// can refuse it and record its events now, on the writer's path, so
    /// applying it cannot fail and its events are in admission order.
    /// `before` gives each row's value as of this admission.
    ///
    /// `queue` is called with the origin to apply it with, while the rows are
    /// held. It puts the write where it waits, so that two writes of a row are
    /// applied in the order of their events. It calls nothing else. The origin
    /// is returned too.
    pub(crate) fn admit(
        &self,
        items: &[Arc<dyn AnyItem>],
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
        before: impl Fn(&Arc<dyn AnyItem>) -> Option<Arc<dyn AnyItem>>,
        queue: impl FnOnce(Origin),
    ) -> Result<Origin, PersistError> {
        if origin.should_prepare()
            && matches!(mode, EdgeApplyMode::Authoritative | EdgeApplyMode::Import)
        {
            let (upserts, deletes) = if change == MEventType::SET {
                (items, &[][..])
            } else {
                (&[][..], items)
            };
            if self.rewrite_plan(upserts, deletes, origin)?.is_some() {
                return Err(PersistError {
                    entity_type: Arc::from(
                        items.first().map_or("mutation", |item| item.entity_type()),
                    ),
                    message: "a write a rewriter would change cannot be applied after its \
                              admission; write it outside a shared write"
                        .into(),
                });
            }
            let (upserts, deletes) = if change == MEventType::SET {
                (items, &[][..])
            } else {
                (&[][..], items)
            };
            self.validate_plan_over(upserts, deletes, Some(&before))?;
        }
        let handed = if origin.should_persist() {
            self.make_first(items.iter().map(|item| (item, change)))
        } else {
            Vec::new()
        };
        let _held = self.hold_changes(items, change);
        if origin.should_persist() {
            self.hand_over_first(handed, &before)?;
            for item in items {
                if !self.hands_over_first(item.entity_type()) {
                    self.persist_mutation(item, change, before(item).as_ref())?;
                }
            }
        }
        let admitted = match origin {
            Origin::Local | Origin::Cascade => Origin::Admitted,
            other => other,
        };
        queue(admitted);
        Ok(admitted)
    }

    fn prepare_mutation(
        &self,
        items: &[Arc<dyn AnyItem>],
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<bool, PersistError> {
        if origin.should_prepare()
            && matches!(mode, EdgeApplyMode::Authoritative | EdgeApplyMode::Import)
        {
            let (upserts, deletes) = if change == MEventType::SET {
                (items, &[][..])
            } else {
                (&[][..], items)
            };
            if let Some(plan) = self.rewrite_plan(upserts, deletes, origin)? {
                self.submit_replace_mutation_inner_coordinated(
                    plan.upserts,
                    plan.deletes,
                    origin,
                    None,
                    mode,
                )?;
                return Ok(true);
            }
            self.validate_mutation(items, change)?;
        }
        Ok(false)
    }

    fn submit_mutation_mode_coordinated(
        &self,
        items: Vec<Arc<dyn AnyItem>>,
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        if self.prepare_mutation(&items, change, origin, mode)? {
            return Ok(());
        }
        let nested = CAUSAL_STATES.with(|slot| {
            slot.borrow()
                .iter()
                .any(|state| Arc::ptr_eq(&state.owner, &self.causal_counters))
        });
        if nested {
            return self.enqueue_causal(items, change, origin, mode);
        }
        let needs_causal_root = origin.should_cascade(change)
            && items.iter().any(|item| {
                self.relationship_manager
                    .coordinates(item.entity_type(), change)
                    || self
                        .graph_index
                        .as_ref()
                        .is_some_and(|graph| graph.coordinates(item.as_ref(), change))
            });
        if !needs_causal_root {
            return if items.len() == 1 {
                let Some(item) = items.into_iter().next() else {
                    return Ok(());
                };
                self.emit_one(item, change, origin, mode)
            } else {
                self.emit_grouped(&items, change, origin, mode)
            };
        }

        self.causal_counters.roots.fetch_add(1, Ordering::Relaxed);
        CAUSAL_STATES.with(|slot| {
            slot.borrow_mut().push(CausalState {
                owner: self.causal_counters.clone(),
                root_tx: Uuid::new_v4(),
                queue: VecDeque::new(),
                seen: SeenTransitions::default(),
                derived_count: 0,
                current_depth: None,
                current_mode: None,
                current_chain: Vec::new(),
            });
        });

        let result = (|| {
            self.enqueue_causal(items, change, origin, mode)?;
            loop {
                let pending = CAUSAL_STATES.with(|slot| {
                    let mut slot = slot.borrow_mut();
                    let state = slot
                        .iter_mut()
                        .find(|state| Arc::ptr_eq(&state.owner, &self.causal_counters))?;
                    let pending = state.queue.pop_front();
                    if let Some(pending) = &pending {
                        state.current_depth = Some(pending.depth);
                        state.current_mode = Some(pending.mode);
                        state.current_chain.clone_from(&pending.chain);
                    }
                    pending
                });
                let Some(pending) = pending else { break };
                let _operation = self.restore_operation(pending.provenance);
                match pending.kind {
                    PendingMutationKind::Uniform { items, change } if items.len() == 1 => {
                        let Some(item) = items.into_iter().next() else {
                            continue;
                        };
                        self.emit_one(item, change, pending.origin, pending.mode)?;
                    }
                    PendingMutationKind::Uniform { items, change } => {
                        self.emit_grouped(&items, change, pending.origin, pending.mode)?;
                    }
                    PendingMutationKind::Replace {
                        upserts,
                        deletes,
                        expected_graph_generation,
                    } => {
                        let applied = self.emit_replace_grouped(
                            &upserts,
                            &deletes,
                            pending.origin,
                            pending.mode,
                            expected_graph_generation,
                            None,
                        )?;
                        debug_assert!(applied, "unconditional replacement must apply");
                    }
                }
            }
            Ok(())
        })();
        CAUSAL_STATES.with(|slot| {
            slot.borrow_mut()
                .retain(|state| !Arc::ptr_eq(&state.owner, &self.causal_counters));
        });
        result
    }

    pub(crate) fn submit_replace_mutation(
        &self,
        writer: &WriteAuthority,
        upserts: Vec<Arc<dyn AnyItem>>,
        deletes: Vec<Arc<dyn AnyItem>>,
        origin: Origin,
    ) -> Result<(), PersistError> {
        let applied = self.submit_replace_mutation_inner(writer, upserts, deletes, origin, None)?;
        debug_assert!(applied, "unconditional replacement must apply");
        Ok(())
    }

    fn submit_replace_mutation_inner(
        &self,
        writer: &WriteAuthority,
        upserts: Vec<Arc<dyn AnyItem>>,
        deletes: Vec<Arc<dyn AnyItem>>,
        origin: Origin,
        expected_graph_generation: Option<u64>,
    ) -> Result<bool, PersistError> {
        let removes = self.sets_off(&deletes, MEventType::DEL);
        if origin.should_persist() && (removes || self.sets_off(&upserts, MEventType::SET)) {
            let name = if removes {
                name_of(&deletes, MEventType::DEL)
            } else {
                name_of(&upserts, MEventType::SET)
            };
            return self.as_command(writer, name, || {
                self.submit_replace_mutation_named(
                    writer,
                    upserts,
                    deletes,
                    origin,
                    expected_graph_generation,
                )
            });
        }
        self.submit_replace_mutation_named(
            writer,
            upserts,
            deletes,
            origin,
            expected_graph_generation,
        )
    }

    fn submit_replace_mutation_named(
        &self,
        writer: &WriteAuthority,
        upserts: Vec<Arc<dyn AnyItem>>,
        deletes: Vec<Arc<dyn AnyItem>>,
        origin: Origin,
        expected_graph_generation: Option<u64>,
    ) -> Result<bool, PersistError> {
        let _writer = WriterScope::enter(writer);
        let exclusive = writer.checks(upserts.iter().chain(&deletes));
        let shared = super::reaches_access(upserts.iter().chain(&deletes));
        self.registry.access_gate().hold(exclusive, shared, || {
            self.submit_replace_mutation_gated(
                writer,
                upserts,
                deletes,
                origin,
                expected_graph_generation,
            )
        })
    }

    fn submit_replace_mutation_gated(
        &self,
        writer: &WriteAuthority,
        upserts: Vec<Arc<dyn AnyItem>>,
        deletes: Vec<Arc<dyn AnyItem>>,
        origin: Origin,
        expected_graph_generation: Option<u64>,
    ) -> Result<bool, PersistError> {
        if let Some(root) = self.unrouted_owner(
            upserts
                .iter()
                .chain(&deletes)
                .map(|item| item.entity_type()),
        )? {
            return root.submit_replace_mutation_inner(
                writer,
                upserts,
                deletes,
                origin,
                expected_graph_generation,
            );
        }
        let partitions = self.partitions().filter(|_| self.home.is_some());
        let leaving = match &partitions {
            Some(partitions) if origin.should_prepare() => {
                partitions.check_ends(&upserts, &deletes, EdgeApplyMode::Authoritative)?
            }
            _ => Vec::new(),
        };
        let applied = self.registry.transactions.coordinate_guarded(
            super::proposed_state::requires_authority(upserts.iter().chain(&deletes))
                || writer.checks(upserts.iter().chain(&deletes)),
            super::affects_access(upserts.iter().chain(&deletes)),
            || {
                self.submit_replace_mutation_inner_coordinated(
                    upserts,
                    deletes,
                    origin,
                    expected_graph_generation,
                    EdgeApplyMode::Authoritative,
                )
            },
        )?;
        if let Some(partitions) = partitions.filter(|_| applied) {
            self.bring_back_edges();
            partitions.take_out(leaving);
        }
        Ok(applied)
    }

    fn submit_replace_mutation_inner_coordinated(
        &self,
        upserts: Vec<Arc<dyn AnyItem>>,
        deletes: Vec<Arc<dyn AnyItem>>,
        origin: Origin,
        expected_graph_generation: Option<u64>,
        mode: EdgeApplyMode,
    ) -> Result<bool, PersistError> {
        if origin.should_prepare() {
            if let Some(plan) = self.rewrite_plan(&upserts, &deletes, origin)? {
                return self.submit_replace_mutation_inner_coordinated(
                    plan.upserts,
                    plan.deletes,
                    origin,
                    expected_graph_generation,
                    mode,
                );
            }
            self.validate_plan(&upserts, &deletes)?;
        }
        if upserts.is_empty() && deletes.is_empty() {
            return Ok(true);
        }
        if CAUSAL_STATES.with(|slot| {
            slot.borrow()
                .iter()
                .any(|state| Arc::ptr_eq(&state.owner, &self.causal_counters))
        }) {
            if expected_graph_generation.is_some() {
                return Ok(false);
            }
            self.enqueue_causal_replace(upserts, deletes, origin, mode, None)?;
            return Ok(true);
        }

        self.causal_counters.roots.fetch_add(1, Ordering::Relaxed);
        CAUSAL_STATES.with(|slot| {
            slot.borrow_mut().push(CausalState {
                owner: self.causal_counters.clone(),
                root_tx: Uuid::new_v4(),
                queue: VecDeque::new(),
                seen: SeenTransitions::default(),
                derived_count: 0,
                current_depth: None,
                current_mode: None,
                current_chain: Vec::new(),
            });
        });

        let result = (|| {
            self.enqueue_causal_replace(upserts, deletes, origin, mode, expected_graph_generation)?;
            loop {
                let pending = CAUSAL_STATES.with(|slot| {
                    let mut slot = slot.borrow_mut();
                    let state = slot
                        .iter_mut()
                        .find(|state| Arc::ptr_eq(&state.owner, &self.causal_counters))?;
                    let pending = state.queue.pop_front();
                    if let Some(pending) = &pending {
                        state.current_depth = Some(pending.depth);
                        state.current_mode = Some(pending.mode);
                        state.current_chain.clone_from(&pending.chain);
                    }
                    pending
                });
                let Some(pending) = pending else { break };
                let _operation = self.restore_operation(pending.provenance);
                match pending.kind {
                    PendingMutationKind::Uniform { items, change } if items.len() == 1 => {
                        let Some(item) = items.into_iter().next() else {
                            continue;
                        };
                        self.emit_one(item, change, pending.origin, pending.mode)?;
                    }
                    PendingMutationKind::Uniform { items, change } => {
                        self.emit_grouped(&items, change, pending.origin, pending.mode)?;
                    }
                    PendingMutationKind::Replace {
                        upserts,
                        deletes,
                        expected_graph_generation,
                    } => {
                        let applied = self.emit_replace_grouped(
                            &upserts,
                            &deletes,
                            pending.origin,
                            pending.mode,
                            expected_graph_generation,
                            None,
                        )?;
                        if !applied {
                            return Ok(false);
                        }
                    }
                }
            }
            Ok(true)
        })();
        CAUSAL_STATES.with(|slot| {
            slot.borrow_mut()
                .retain(|state| !Arc::ptr_eq(&state.owner, &self.causal_counters));
        });
        result
    }

    /// Return the graph projection when this application registered graph metadata.
    #[must_use]
    pub const fn graph_index(&self) -> Option<&Arc<GraphIndex>> {
        self.graph_index.as_ref()
    }

    /// Configure validation for one registered graph edge type.
    ///
    /// `Observe` retains ordinary mutations while recording diagnostics, so
    /// existing item types can be introduced as edges without a flag day.
    ///
    /// # Errors
    ///
    /// Returns an error when the edge type is not registered or the server has
    /// no linked graph registrations.
    pub fn set_edge_apply_mode<E: crate::graph::GraphEdge>(
        &self,
        mode: EdgeApplyMode,
    ) -> anyhow::Result<()> {
        self.graph_index
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no graph registrations are linked"))?
            .set_apply_mode::<E>(mode)
    }

    /// Benchmark-only control context that removes graph coordination while
    /// retaining every other server component.
    #[cfg(feature = "bench")]
    #[must_use]
    pub fn without_graph_for_benchmark(mut self) -> Self {
        self.graph_index = None;
        self
    }

    fn graph_error(item: &dyn AnyItem, error: impl std::fmt::Display) -> PersistError {
        PersistError {
            entity_type: Arc::from(item.entity_type()),
            message: format!("graph mutation rejected: {error}"),
        }
    }

    /// Whether a SET of `item` puts a row into this partition that it lacks,
    /// in memory or once what is on its way is applied.
    fn is_new_here(&self, item: &Arc<dyn AnyItem>) -> bool {
        let is_new = self.canonical_item(item.as_ref()).is_none()
            || matches!(
                self.leaves_in_transit(item.entity_type(), &item.id()),
                Some(Leaves::Nothing)
            );
        is_new && self.keyed_to(item).is_some()
    }

    /// The row, when it has its place in the log and no partition shows it.
    fn waiting_row(&self, entity_type: &str, id: &Arc<str>) -> Option<Arc<dyn AnyItem>> {
        let partitions = self.partitions().filter(|_| self.home.is_some())?;
        partitions.waiting_row(entity_type, id)
    }

    fn canonical_item(&self, item: &dyn AnyItem) -> Option<Arc<dyn AnyItem>> {
        self.registry
            .get(item.entity_type())
            .and_then(|store| store.get_value(&item.id()))
    }

    /// Single authoritative mutation. Reduction, projection, and persistence
    /// enqueue occur inside one closed Hyphae batch; downstream effects drain
    /// only after persistence has been attempted.
    fn emit_one(
        &self,
        item: Arc<dyn AnyItem>,
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        let coordinated_graph = self
            .graph_index
            .as_ref()
            .filter(|graph| graph.coordinates(item.as_ref(), change));
        // Let go before the batch below closes: what the batch delivers can write
        // an edge, here or on a thread that this one waits for.
        let authority = coordinated_graph.map(|graph| graph.lock_authority());
        let handed = if origin.should_persist() {
            self.make_first(std::iter::once((&item, change)))
        } else {
            Vec::new()
        };
        let held = self.hold_changes(std::slice::from_ref(&item), change);
        let arrival = self.arrives(&item, origin);
        if arrival == Arrival::Late {
            drop(held);
            self.tell_sagas_of_late(std::slice::from_ref(&item), change, origin);
            return Ok(());
        }
        let old = self.canonical_item(item.as_ref());
        let mut graph_cascades = Vec::new();
        if let Some(graph) = coordinated_graph {
            if change == MEventType::DEL {
                graph_cascades = graph
                    .endpoint_delete_plan(&crate::graph::EntityRef::new(
                        item.entity_type(),
                        item.id(),
                    ))
                    .map_err(|error| Self::graph_error(item.as_ref(), error))?
                    .cascade_edges;
            }
            let new = (change == MEventType::SET).then_some(item.as_ref());
            let waiting = self.waiting_row(item.entity_type(), &item.id());
            graph
                .preflight(old.as_deref().or(waiting.as_deref()), new, mode)
                .map_err(|error| Self::graph_error(item.as_ref(), error))?;
        }

        crate::store::order::batch(|| -> Result<(), PersistError> {
            let first = !handed.is_empty();
            let replaced = if origin.should_persist() {
                self.row_before(&item, old.as_ref())
            } else {
                None
            };
            self.hand_over_first(handed, |_| replaced.clone())?;
            if origin.should_persist() {
                self.overtake(std::iter::once(&item));
            }
            self.reduce_one(&item, change);
            let new = (change == MEventType::SET).then_some(item.as_ref());
            if let Some(graph) = coordinated_graph.filter(|_| old.is_some() || new.is_some()) {
                graph
                    .apply(old.as_deref(), new)
                    .map_err(|error| Self::graph_error(item.as_ref(), error))?;
            }
            let persist_result = if first {
                Ok(())
            } else if origin.should_persist() {
                self.persist_mutation(&item, change, replaced.as_ref())
            } else {
                if !matches!(origin, Origin::Admitted) && arrival == Arrival::Direct {
                    self.remember_partition_row(&item, change);
                }
                Ok(())
            };
            drop(held);
            let watch_result = coordinated_graph
                .filter(|graph| {
                    graph.has_watch_subscribers()
                        && graph.registration(item.entity_type()).is_some()
                })
                .map_or(Ok(()), |graph| {
                    let new = (change == MEventType::SET).then(|| item.clone());
                    graph
                        .publish_watch_change(old.clone(), new)
                        .map_err(|error| Self::graph_error(item.as_ref(), error))
                });
            persist_result?;
            watch_result?;
            // Two writes of an edge have their effects in the order of the
            // writes.
            if authority.is_some() {
                self.index(std::slice::from_ref(&item), change);
                self.apply_effects_here(std::slice::from_ref(&item), change, origin, true)?;
            }
            drop(authority);
            Ok(())
        })?;

        if coordinated_graph.is_none() {
            self.index(std::slice::from_ref(&item), change);
            self.apply_effects_here(std::slice::from_ref(&item), change, origin, true)?;
        }
        self.tell_partitions(std::slice::from_ref(&item), change, origin);
        let result =
            self.submit_mutation(&CASCADE, graph_cascades, MEventType::DEL, Origin::Cascade);
        drop(item);
        result
    }

    /// Single-item store reduce — **no allocation**. Records the stat and applies
    /// the store insert/remove for one item. Paired with
    /// `apply_effects_here(slice::from_ref(&item), …)` by the single-item entry points
    /// so a single mutation never allocates a Vec or groups by type.
    fn reduce_one(&self, item: &Arc<dyn AnyItem>, change: MEventType) {
        let entity_type = item.entity_type();
        // Every SET/DEL entry point (typed set/del, batch_*, apply_event,
        // set_dyn/del_dyn) funnels through here — the true root of a fanout
        // cascade. One span here, discriminated by entity_type (bounded
        // cardinality — never per-instance id), lets a span-based profiler
        // (e.g. a tracing-Tracy layer) show the whole downstream
        // `hyphae.fanout` subtree nested under one legible typed zone
        // instead of an anonymous root.
        let _span = tracing::trace_span!("myko.reduce", ty = entity_type, op = ?change).entered();
        self.row_written(entity_type, &item.id());
        match change {
            MEventType::SET => {
                crate::server::entity_set_stats::record_set(entity_type);
                let store = self.registry.get_or_create(entity_type);
                self.registry.step([entity_type], || {
                    store.insert(item.id(), item.clone());
                });
                self.relationship_manager
                    .release_ensure_reservation_for_item(item.as_ref());
            }
            MEventType::DEL => {
                crate::server::entity_set_stats::record_del(entity_type);
                let store = self.registry.get_or_create(entity_type);
                self.registry.step([entity_type], || {
                    store.remove(&item.id());
                });
            }
        }
    }

    /// The batch emission path (first-class). Groups `items` by entity type,
    /// applies one grouped store reduce per type (a single store diff each) for
    /// **all** groups before any cascade runs, then runs the shared
    /// `apply_effects_here` tail per (same-type) group.
    ///
    /// Every batch entry point and the wire-ingest path funnel through here. The
    /// single-item entry points deliberately do **not** — they call
    /// `reduce_one` + `apply_effects_here` directly to avoid the grouping/Vec cost.
    #[allow(clippy::too_many_lines)]
    fn emit_grouped(
        &self,
        items: &[Arc<dyn AnyItem>],
        change: MEventType,
        origin: Origin,
        mode: EdgeApplyMode,
    ) -> Result<(), PersistError> {
        if items.is_empty() {
            return Ok(());
        }
        let Some(first_item) = items.first() else {
            return Ok(());
        };

        let mut by_type: std::collections::BTreeMap<&'static str, Vec<Arc<dyn AnyItem>>> =
            std::collections::BTreeMap::new();
        for item in items {
            by_type
                .entry(item.entity_type())
                .or_default()
                .push(item.clone());
        }

        let coordinated_graph = self.graph_index.as_ref().filter(|graph| {
            by_type
                .values()
                .flatten()
                .any(|item| graph.coordinates(item.as_ref(), change))
        });
        // Let go before the batch below closes: what the batch delivers can write
        // an edge, here or on a thread that this one waits for.
        let authority = coordinated_graph.map(|graph| graph.lock_authority());
        if change == MEventType::SET
            && let Some(graph) = coordinated_graph
        {
            graph
                .preflight_batch(items, mode)
                .map_err(|error| Self::graph_error(first_item.as_ref(), error))?;
        }
        // The rows of a batch are there for its edges.
        let beside = coordinated_graph
            .filter(|_| change == MEventType::SET)
            .map_or_else(Beside::default, |_| Beside::after(items, &[]));

        let handed = if origin.should_persist() {
            self.make_first(by_type.values().flatten().map(|item| (item, change)))
        } else {
            Vec::new()
        };
        let held = self.hold_changes(items, change);
        let mut late = Vec::new();
        let mut in_time = HashSet::new();
        if self.home.is_some() && !origin.should_persist() {
            for group in by_type.values_mut() {
                group.retain(|item| match self.arrives(item, origin) {
                    Arrival::Direct => true,
                    Arrival::InTime => {
                        in_time.insert((item.entity_type(), item.id()));
                        true
                    }
                    Arrival::Late => {
                        late.push(Arc::clone(item));
                        false
                    }
                });
            }
            by_type.retain(|_, group| !group.is_empty());
        }
        let mut old_by_key = HashMap::new();
        let mut graph_cascades = Vec::new();
        for group in by_type.values() {
            for item in group {
                let old = self.canonical_item(item.as_ref());
                if let Some(graph) = coordinated_graph {
                    if change == MEventType::DEL {
                        graph_cascades.extend(
                            graph
                                .endpoint_delete_plan(&crate::graph::EntityRef::new(
                                    item.entity_type(),
                                    item.id(),
                                ))
                                .map_err(|error| Self::graph_error(item.as_ref(), error))?
                                .cascade_edges,
                        );
                    }
                    let new = (change == MEventType::SET).then_some(item.as_ref());
                    graph
                        .preflight_beside(old.as_deref(), new, mode, &beside)
                        .map_err(|error| Self::graph_error(item.as_ref(), error))?;
                }
                old_by_key.insert((item.entity_type(), item.id()), old);
            }
        }
        let graph_watch_changes = coordinated_graph
            .filter(|graph| graph.has_watch_subscribers())
            .map_or_else(Vec::new, |graph| {
                by_type
                    .values()
                    .flatten()
                    .filter(|item| graph.registration(item.entity_type()).is_some())
                    .map(|item| {
                        let old = old_by_key
                            .get(&(item.entity_type(), item.id()))
                            .cloned()
                            .flatten();
                        let new = (change == MEventType::SET).then(|| item.clone());
                        (old, new)
                    })
                    .collect()
            });

        // Reduce: one store diff per type, across all groups, before any cascade
        // (so the store is fully settled — load-bearing for transitive cascade).
        //
        // Wrapped in `hyphae::batch` so N distinct types' stores settle in one
        // glitch-free drain instead of firing eagerly per type — but scoped to
        // *only* this loop, not the `apply_effects_here` tail below. `by_type`
        // guarantees each type's `diffs_cell` is set at most once in this loop,
        // which is the invariant `batch`'s last-write-wins coalescing needs
        // (`diffs_cell` carries diff *events*, not latest-value state, and
        // isn't `no_coalesce`-stamped — two sets to the same one in one window
        // silently drops the first). `apply_effects_here` runs after this batch has
        // already drained, specifically because cascades recurse back into
        // `emit_grouped` (e.g. `handle_belongs_to_cascade_batch` ->
        // `publish_del_cascade_batch` -> `batch_del_dyn_with_origin` ->
        // `emit_grouped`) and could touch a type already reduced in this same
        // window — running effects outside the batch means that recursive call
        // opens its own fresh window instead of joining (and colliding with)
        // this one.
        //
        // With edges the effects run before the batch closes, since the
        // authority has to cover them and must not be held while it delivers.
        // Every cascade of such a write waits in the causal queue meanwhile.
        //
        // Effects: search + cascade + produce, per same-type group.
        let effects = || {
            by_type.values().try_for_each(|group| {
                self.index(group, change);
                self.apply_effects_here(group, change, origin, true)
            })
        };
        crate::store::order::batch(|| -> Result<(), PersistError> {
            let first = |item: &Arc<dyn AnyItem>| {
                origin.should_persist() && self.hands_over_first(item.entity_type())
            };
            let replaced = |item: &Arc<dyn AnyItem>| {
                let old = old_by_key.get(&(item.entity_type(), item.id()));
                self.row_before(item, old.and_then(Option::as_ref))
            };
            self.hand_over_first(handed, replaced)?;
            let others: HashMap<_, _> = if origin.should_persist() && self.home.is_some() {
                let items = by_type.values().flatten();
                let others = items.clone().filter(|item| !first(item));
                let others = others
                    .map(|item| ((item.entity_type(), item.id()), replaced(item)))
                    .collect();
                self.overtake(items);
                others
            } else {
                HashMap::new()
            };
            // Made ready first, so that the step holds only the calls to the
            // stores.
            let (mut sets, mut dels) = (Vec::new(), Vec::new());
            for (entity_type, group) in &by_type {
                let store = self.registry.get_or_create(entity_type);
                for item in group {
                    self.row_written(entity_type, &item.id());
                }
                match change {
                    MEventType::SET => {
                        let mut entries: Vec<(Arc<str>, Arc<dyn AnyItem>)> =
                            Vec::with_capacity(group.len());
                        for item in group {
                            crate::server::entity_set_stats::record_set(entity_type);
                            entries.push((item.id(), item.clone()));
                        }
                        sets.push((store, entries));
                    }
                    MEventType::DEL => {
                        let mut ids: Vec<Arc<str>> = Vec::with_capacity(group.len());
                        for item in group {
                            crate::server::entity_set_stats::record_del(entity_type);
                            ids.push(item.id());
                        }
                        dels.push((store, ids));
                    }
                }
            }
            let types = by_type.keys().map(|entity_type| -> &str { entity_type });
            self.registry.step(types, || {
                for (store, entries) in sets {
                    store.insert_many(entries);
                    crate::store::hooks::reach(crate::store::hooks::Place::StoredType);
                }
                for (store, ids) in dels {
                    store.remove_many(ids);
                    crate::store::hooks::reach(crate::store::hooks::Place::StoredType);
                }
            });

            // Canonical state is now locally visible inside the closed batch.
            // Keep projection and durability enqueue ahead of reactive drain.
            let mutation_result = (|| -> Result<(), PersistError> {
                for group in by_type.values() {
                    for item in group {
                        if let Some(graph) = coordinated_graph {
                            let old = old_by_key
                                .get(&(item.entity_type(), item.id()))
                                .and_then(Option::as_deref);
                            let new = (change == MEventType::SET).then_some(item.as_ref());
                            graph
                                .apply(old, new)
                                .map_err(|error| Self::graph_error(item.as_ref(), error))?;
                        }
                        if first(item) {
                            continue;
                        }
                        if origin.should_persist() {
                            let key = (item.entity_type(), item.id());
                            let old = others.get(&key).or_else(|| old_by_key.get(&key));
                            self.persist_mutation(item, change, old.and_then(Option::as_ref))?;
                        } else if !matches!(origin, Origin::Admitted)
                            && !in_time.contains(&(item.entity_type(), item.id()))
                        {
                            self.remember_partition_row(item, change);
                        }
                    }
                }
                Ok(())
            })();
            drop(held);
            let watch_result = if graph_watch_changes.is_empty() {
                Ok(())
            } else if let Some(graph) = coordinated_graph {
                graph
                    .publish_watch_changes(graph_watch_changes)
                    .map_err(|error| Self::graph_error(first_item.as_ref(), error))
            } else {
                Ok(())
            };
            mutation_result?;
            watch_result?;
            if authority.is_some() {
                effects()?;
            }
            drop(authority);
            Ok(())
        })?;

        if coordinated_graph.is_none() {
            effects()?;
        }
        for group in by_type.values() {
            self.tell_partitions(group, change, origin);
        }
        self.tell_sagas_of_late(&late, change, origin);
        self.submit_mutation(&CASCADE, graph_cascades, MEventType::DEL, Origin::Cascade)
    }

    /// Mixed final-state batch used by authoritative graph reconciliation.
    /// Every entity type emits one `MapDiff::Batch`, even when that type has
    /// both deletions and upserts.
    #[allow(clippy::too_many_lines)]
    fn emit_replace_grouped(
        &self,
        upserts: &[Arc<dyn AnyItem>],
        deletes: &[Arc<dyn AnyItem>],
        origin: Origin,
        mode: EdgeApplyMode,
        expected_graph_generation: Option<u64>,
        shows: Option<&mut ShowsPeerRow<'_>>,
    ) -> Result<bool, PersistError> {
        let Some(first_item) = upserts.first().or_else(|| deletes.first()) else {
            return Ok(true);
        };
        let mut seen = HashSet::new();
        for item in deletes.iter().chain(upserts) {
            if !seen.insert((item.entity_type(), item.id())) {
                return Err(Self::graph_error(
                    item.as_ref(),
                    "replacement batch contains the same entity ID more than once",
                ));
            }
        }

        let coordinated_graph = self.graph_index.as_ref().filter(|graph| {
            deletes
                .iter()
                .any(|item| graph.coordinates(item.as_ref(), MEventType::DEL))
                || upserts
                    .iter()
                    .any(|item| graph.coordinates(item.as_ref(), MEventType::SET))
        });
        // Let go before the batch below closes: what the batch delivers can write
        // an edge, here or on a thread that this one waits for.
        let authority = coordinated_graph.map(|graph| graph.lock_authority());
        if let (Some(graph), Some(expected)) = (coordinated_graph, expected_graph_generation)
            && graph.generation() != expected
        {
            return Ok(false);
        }
        let mut handed = if origin.should_persist() {
            let deletes = deletes.iter().map(|item| (item, MEventType::DEL));
            let upserts = upserts.iter().map(|item| (item, MEventType::SET));
            self.make_first(deletes.chain(upserts))
        } else {
            Vec::new()
        };
        let held = self.hold_replacement(upserts, deletes);
        let mut shows = shows;
        let mut late = Vec::new();
        let can_be_late = self.home.is_some() && !origin.should_persist();
        let kept = (can_be_late || shows.is_some()).then(|| {
            let mut keep = |items: &[Arc<dyn AnyItem>], change| -> Vec<_> {
                items
                    .iter()
                    .filter(|item| {
                        if self.arrives(item, origin) == Arrival::Late {
                            late.push((Arc::clone(item), change));
                            return false;
                        }
                        shows.as_mut().is_none_or(|shows| {
                            shows(item, change, self.canonical_item(item.as_ref()))
                        })
                    })
                    .cloned()
                    .collect()
            };
            (
                keep(upserts, MEventType::SET),
                keep(deletes, MEventType::DEL),
            )
        });
        let (upserts, deletes) = kept
            .as_ref()
            .map_or((upserts, deletes), |(upserts, deletes)| {
                (upserts.as_slice(), deletes.as_slice())
            });
        let mut old_by_key = HashMap::new();
        let mut absent = HashSet::new();
        let mut effective_deletes = Vec::with_capacity(deletes.len());
        let mut graph_cascades = Vec::new();
        for item in deletes {
            let old = self.canonical_item(item.as_ref());
            // A write of the row can be on its way.
            let is_there =
                old.is_some() || origin.should_persist() && self.row_before(item, None).is_some();
            if !is_there {
                absent.insert((item.entity_type(), item.id()));
                self.row_written(item.entity_type(), &item.id());
                old_by_key.insert((item.entity_type(), item.id()), None);
                continue;
            }
            if let Some(graph) = coordinated_graph.filter(|_| origin != Origin::Peer) {
                graph_cascades.extend(
                    graph
                        .endpoint_delete_plan(&crate::graph::EntityRef::new(
                            item.entity_type(),
                            item.id(),
                        ))
                        .map_err(|error| Self::graph_error(item.as_ref(), error))?
                        .cascade_edges,
                );
            }
            old_by_key.insert((item.entity_type(), item.id()), old);
            effective_deletes.push(item.clone());
        }
        handed.retain(|handed| !absent.contains(&(handed.item.entity_type(), handed.item.id())));
        for item in upserts {
            old_by_key.insert(
                (item.entity_type(), item.id()),
                self.canonical_item(item.as_ref()),
            );
        }
        if let Some(graph) = coordinated_graph.filter(|_| origin != Origin::Peer) {
            graph
                .preflight_replace_batch(upserts, &effective_deletes, mode)
                .map_err(|error| Self::graph_error(first_item.as_ref(), error))?;
        }
        // An edge that the replacement writes is where it says, and not at the
        // end that it was at before.
        graph_cascades.retain(|edge| !seen.contains(&(edge.entity_type(), edge.id())));

        let graph_watch_changes = coordinated_graph
            .filter(|graph| graph.has_watch_subscribers())
            .map_or_else(Vec::new, |graph| {
                effective_deletes
                    .iter()
                    .filter(|item| graph.registration(item.entity_type()).is_some())
                    .filter_map(|item| {
                        old_by_key
                            .get(&(item.entity_type(), item.id()))
                            .cloned()
                            .flatten()
                            .map(|old| (Some(old), None))
                    })
                    .chain(
                        upserts
                            .iter()
                            .filter(|item| graph.registration(item.entity_type()).is_some())
                            .map(|item| {
                                let old = old_by_key
                                    .get(&(item.entity_type(), item.id()))
                                    .cloned()
                                    .flatten();
                                (old, Some(item.clone()))
                            }),
                    )
                    .collect()
            });

        let mut by_type = std::collections::BTreeMap::<
            &'static str,
            (Vec<Arc<dyn AnyItem>>, Vec<Arc<dyn AnyItem>>),
        >::new();
        for item in &effective_deletes {
            by_type
                .entry(item.entity_type())
                .or_default()
                .0
                .push(item.clone());
        }
        for item in upserts {
            by_type
                .entry(item.entity_type())
                .or_default()
                .1
                .push(item.clone());
        }

        // A store that gets the write first is the only writer of its log, so
        // a guard holds there.
        let prepersisted = if origin.should_persist()
            && let Some(guard) = self.take_checked_guard()
            && !self.hands_over_first(&guard.entity_type)
        {
            self.persist_replace_checked(&effective_deletes, upserts, &guard)?;
            true
        } else {
            false
        };

        let effects = || {
            // A cascade reads the relation indexes. The indexes follow all of
            // the replacement before any of it cascades, so a row that it
            // moved away from a deleted one does not go with that one.
            for (deletes, upserts) in by_type.values() {
                self.index(deletes, MEventType::DEL);
                self.index(upserts, MEventType::SET);
            }
            by_type.values().try_for_each(|(deletes, upserts)| {
                self.apply_effects_here(deletes, MEventType::DEL, origin, true)?;
                self.apply_effects_here(upserts, MEventType::SET, origin, true)
            })
        };
        crate::store::order::batch(|| -> Result<(), PersistError> {
            let first = |item: &Arc<dyn AnyItem>| {
                !prepersisted
                    && origin.should_persist()
                    && self.hands_over_first(item.entity_type())
            };
            let replaced = |item: &Arc<dyn AnyItem>| {
                let old = old_by_key.get(&(item.entity_type(), item.id()));
                self.row_before(item, old.and_then(Option::as_ref))
            };
            if !prepersisted {
                self.hand_over_first(handed, replaced)?;
            }
            if origin.should_persist() {
                self.overtake(effective_deletes.iter().chain(upserts));
            }
            // Made ready first, so that the step holds only the calls to the
            // stores.
            let mut ready = Vec::with_capacity(by_type.len());
            for (entity_type, (type_deletes, type_upserts)) in &by_type {
                let store = self.registry.get_or_create(entity_type);
                let mut changes =
                    Vec::with_capacity(type_deletes.len().saturating_add(type_upserts.len()));
                for item in type_deletes.iter().chain(type_upserts) {
                    self.row_written(entity_type, &item.id());
                }
                for item in type_deletes {
                    let Some(old_value) = old_by_key
                        .get(&(item.entity_type(), item.id()))
                        .cloned()
                        .flatten()
                    else {
                        continue;
                    };
                    crate::server::entity_set_stats::record_del(entity_type);
                    changes.push(MapDiff::Remove {
                        key: item.id(),
                        old_value,
                    });
                }
                for item in type_upserts {
                    crate::server::entity_set_stats::record_set(entity_type);
                    let key = item.id();
                    changes.push(
                        old_by_key
                            .get(&(item.entity_type(), key.clone()))
                            .cloned()
                            .flatten()
                            .map_or_else(
                                || MapDiff::Insert {
                                    key: key.clone(),
                                    value: item.clone(),
                                },
                                |old_value| MapDiff::Update {
                                    key: key.clone(),
                                    old_value,
                                    new_value: item.clone(),
                                },
                            ),
                    );
                }
                ready.push((store, changes));
            }
            let types = by_type.keys().map(|entity_type| -> &str { entity_type });
            self.registry.step(types, || {
                for (store, changes) in ready {
                    store.apply_batch(changes);
                    crate::store::hooks::reach(crate::store::hooks::Place::StoredType);
                }
            });

            for item in &effective_deletes {
                let old = old_by_key
                    .get(&(item.entity_type(), item.id()))
                    .and_then(Option::as_deref);
                if let Some(graph) = coordinated_graph.filter(|_| old.is_some()) {
                    graph
                        .apply(old, None)
                        .map_err(|error| Self::graph_error(item.as_ref(), error))?;
                }
                if origin.should_persist() && !prepersisted && !first(item) {
                    self.persist_mutation(
                        item,
                        MEventType::DEL,
                        old_by_key
                            .get(&(item.entity_type(), item.id()))
                            .and_then(Option::as_ref),
                    )?;
                }
            }
            for item in upserts {
                if let Some(graph) = coordinated_graph {
                    let old = old_by_key
                        .get(&(item.entity_type(), item.id()))
                        .and_then(Option::as_deref);
                    graph
                        .apply(old, Some(item.as_ref()))
                        .map_err(|error| Self::graph_error(item.as_ref(), error))?;
                }
                if origin.should_persist() && !prepersisted && !first(item) {
                    self.persist_mutation(
                        item,
                        MEventType::SET,
                        old_by_key
                            .get(&(item.entity_type(), item.id()))
                            .and_then(Option::as_ref),
                    )?;
                }
            }
            drop(held);
            if !graph_watch_changes.is_empty()
                && let Some(graph) = coordinated_graph
            {
                graph
                    .publish_watch_changes(graph_watch_changes)
                    .map_err(|error| Self::graph_error(first_item.as_ref(), error))?;
            }
            if authority.is_some() {
                effects()?;
            }
            drop(authority);
            Ok(())
        })?;

        if coordinated_graph.is_none() {
            effects()?;
        }
        for (type_deletes, type_upserts) in by_type.values() {
            self.tell_partitions(type_deletes, MEventType::DEL, origin);
            self.tell_partitions(type_upserts, MEventType::SET, origin);
        }
        for (item, change) in late {
            self.tell_sagas_of_late(&[item], change, origin);
        }
        self.submit_mutation(&CASCADE, graph_cascades, MEventType::DEL, Origin::Cascade)?;
        Ok(true)
    }

    /// Shared post-reduce tail: relationship cascade (gated by `origin`), and
    /// produce (gated by `origin`). The indexes follow `items` before it.
    ///
    /// Operates on a slice of items **of the same entity type** whose store
    /// reduce has already run. Single-item callers pass `slice::from_ref(&item)`
    /// (zero alloc); `emit_grouped` passes each type-group. The type-erased
    /// produce path is equivalent to the typed one (`MEvent::from_item` ≡
    /// `MEvent::set_from_value(item.to_value())`, modulo the fresh `created_at`/`tx`).
    fn apply_effects_here(
        &self,
        items: &[Arc<dyn AnyItem>],
        change: MEventType,
        origin: Origin,
        persister_already_enqueued: bool,
    ) -> Result<(), PersistError> {
        // Separate from `myko.reduce` so the relationship-cascade/persist
        // tail is distinguishable from the direct state-cell write in a
        // profiler trace. `items` is always a single entity-type group by
        // the time it reaches here (see the doc comment above).
        let _span = tracing::trace_span!(
            "myko.apply_effects",
            ty = items.first().map_or("empty", |i| i.entity_type()),
            op = ?change,
        )
        .entered();

        // Run cascades unless this origin must not descend.
        if origin.should_cascade(change) {
            match change {
                MEventType::SET => {
                    self.relationship_manager.forward_set_batch(items, self)?;
                }
                MEventType::DEL => self.relationship_manager.forward_del_batch(items, self)?,
            }
        }

        // Produce after reduce/cascade. Batch paths enqueue the durable side
        // before their reactive drain, so only the saga sink remains here.
        if origin.should_produce() {
            match change {
                MEventType::SET => {
                    for item in items {
                        if persister_already_enqueued {
                            self.send_set_to_sink(item);
                        } else {
                            self.produce_set_dyn(item)?;
                        }
                    }
                }
                MEventType::DEL => {
                    for item in items {
                        if persister_already_enqueued {
                            self.send_del_to_sink(item);
                        } else {
                            self.produce_del_dyn(item)?;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// The effects that a write of shared rows has in the partitions. Apart
    /// from the effects here, and never with a lock held: a partition can be
    /// waited for, and root's deliveries can run meanwhile.
    fn tell_partitions(&self, items: &[Arc<dyn AnyItem>], change: MEventType, origin: Origin) {
        if change == MEventType::SET {
            self.ends_came(items);
        }
        if self.home.is_none()
            && let Some(partitions) = self.partitions()
        {
            partitions.shared_write_applied(items, change, origin.should_cascade(change));
        }
    }

    /// Bring the search index and the relationship indexes to a change of
    /// `items`, whatever its origin.
    fn index(&self, items: &[Arc<dyn AnyItem>], change: MEventType) {
        if self.registry.shares_with_peers() {
            self.index_as_stored(items);
        } else {
            self.index_rows(items, change);
        }
    }

    fn index_rows(&self, items: &[Arc<dyn AnyItem>], change: MEventType) {
        for item in items {
            match change {
                MEventType::SET => self.search_index.index_item(item),
                MEventType::DEL => self
                    .search_index
                    .remove_entity(item.entity_type(), &item.id()),
            }
        }
        self.relationship_manager.track(items, change, self);
    }

    /// Bring those indexes to what the store holds for `items` now. This runs
    /// after the rows were let go, so a peer's row and a local write of one
    /// row can come here in the other order than they had in the store.
    fn index_as_stored(&self, items: &[Arc<dyn AnyItem>]) {
        for item in items {
            let _held = self.registry.hold_row(item.entity_type(), &item.id());
            match self.canonical_item(item.as_ref()) {
                Some(stored) => self.index_rows(std::slice::from_ref(&stored), MEventType::SET),
                None => self.index_rows(std::slice::from_ref(item), MEventType::DEL),
            }
        }
    }

    /// Show rows another node wrote, in one step. `shows` is asked for each
    /// row with the row held, so no local write of it is half made. `events`
    /// are all the rows of the step, also those that memory has already.
    pub(super) fn show_peer_rows<'a>(
        &self,
        events: impl Iterator<Item = &'a MEvent>,
        upserts: &[Arc<dyn AnyItem>],
        deletes: &[Arc<dyn AnyItem>],
        shows: &mut ShowsPeerRow<'_>,
    ) -> Result<(), PersistError> {
        let access = super::affects_access(upserts.iter().chain(deletes));
        let reaches = super::reaches_access(upserts.iter().chain(deletes));
        self.registry.access_gate().hold(false, reaches, || {
            self.registry
                .transactions
                .coordinate_guarded(false, access, || {
                    events.for_each(|event| self.registry.transactions.shown(event));
                    self.emit_replace_grouped(
                        upserts,
                        deletes,
                        Origin::Peer,
                        EdgeApplyMode::Federated,
                        None,
                        Some(shows),
                    )
                })
        })?;
        Ok(())
    }

    /// Filter the optional event sink before constructing its JSON event.
    ///
    /// Durable persisters are unaffected. Contexts without a filter retain all
    /// sink events. Clones share the filter; install it before sharing a context.
    #[must_use]
    pub fn with_event_sink_filter(
        mut self,
        filter: impl Fn(&str, MEventType) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.event_sink_filter = Some(Arc::new(filter));
        self
    }

    fn matching_event_sink(
        &self,
        entity_type: &str,
        change: MEventType,
    ) -> Option<&flume::Sender<super::SagaEvent>> {
        self.event_sink.as_ref().filter(|_| {
            self.event_sink_filter
                .as_ref()
                .is_none_or(|filter| filter(entity_type, change))
        })
    }

    // ─────────────────────────────────────────────────────────────────────────
    // durable backend production (private)
    // ─────────────────────────────────────────────────────────────────────────

    /// Fan one produced event out to the durable persister and/or the saga
    /// event sink. `build` is the change-type-specific event constructor
    /// (SET vs DEL); it is invoked ONCE per call — event construction
    /// serializes the whole item into a JSON tree, so the persister/sink pair
    /// shares a single build and clones the cheaper `MEvent` for the sink.
    fn produce_dyn(
        &self,
        item: &Arc<dyn AnyItem>,
        change: MEventType,
        build: impl Fn() -> MEvent,
    ) -> Result<(), PersistError> {
        match (
            self.persisters.resolve(item.entity_type()),
            self.matching_event_sink(item.entity_type(), change),
        ) {
            (None, None) => {}
            (Some(persister), None) => {
                self.persist_record(persister, &self.event_record(build()))?;
            }
            (None, Some(sink)) => {
                self.send_record_to_saga(sink, self.event_record(build()));
            }
            (Some(persister), Some(sink)) => {
                let record = self.event_record(build());
                self.persist_record(persister, &record)?;
                self.send_record_to_saga(sink, record);
            }
        }
        Ok(())
    }

    /// How many sagas take `event`.
    fn saga_deliveries(event: &MEvent, from_peer: bool) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        let deliveries = inventory::iter::<crate::saga::SagaRegistration>
            .into_iter()
            .filter(|registration| {
                registration.event_entity_type == event.item_type.as_ref()
                    && registration.event_change_type == event.change_type
                    && (registration.peer_rows || !from_peer)
            })
            .count();
        #[cfg(target_arch = "wasm32")]
        let deliveries = {
            let _ = (event, from_peer);
            0
        };
        deliveries
    }

    /// Hand a peer's change, once shown, to the sagas that asked for such
    /// rows. A removal carries the row as it was: its entry names only the id.
    pub(super) fn tell_sagas_of_peer_row(&self, event: &MEvent, old: Option<&Arc<dyn AnyItem>>) {
        let Some(sink) = self.matching_event_sink(&event.item_type, event.change_type) else {
            return;
        };
        if Self::saga_deliveries(event, true) == 0 {
            return;
        }
        let mut event = event.clone();
        if event.change_type == MEventType::DEL
            && let Some(old) = old
        {
            event.item = old.to_value();
        }
        let record = super::EventRecord {
            event,
            provenance: None,
        };
        self.send_to_sagas(sink, record, true);
    }

    fn send_record_to_saga(
        &self,
        sink: &flume::Sender<super::SagaEvent>,
        record: super::EventRecord,
    ) {
        self.send_to_sagas(sink, record, false);
    }

    fn send_to_sagas(
        &self,
        sink: &flume::Sender<super::SagaEvent>,
        record: super::EventRecord,
        from_peer: bool,
    ) {
        let deliveries = Self::saga_deliveries(&record.event, from_peer);
        let tx = record.event.tx.clone();
        self.registry
            .transactions
            .queue(tx.clone(), record.provenance, deliveries);
        let event = super::SagaEvent {
            event: record.event,
            from_peer,
        };
        if sink.send(event).is_err() {
            for _ in 0..deliveries {
                drop(self.registry.transactions.receive(&tx));
            }
        }
    }

    /// Runs `work` as one [`Operation`](super::Operation) of this server. What
    /// it returns is told to somebody, so it can rest on any row of the
    /// server's stores.
    pub fn operate<R>(&self, work: impl FnOnce() -> R) -> (R, super::Unstored) {
        super::Operation::run(|| {
            if let Some(operation) = super::Operation::current() {
                for store in self.persisters.operations() {
                    operation.rest_on(&store);
                }
            }
            work()
        })
    }

    /// Waits until the history has every write made before this. The caller
    /// holds no lock.
    pub(crate) fn settle_history(&self) -> Result<(), String> {
        super::aside(|| self.persisters.settle_all())
    }

    /// Removes what belongs to each row that an interrupted command removed, as
    /// a part of that command. It would have done so itself. Called on root.
    pub(crate) fn resume_interrupted_deletes(&self) -> Result<(), PersistError> {
        for store in self.persisters.histories() {
            let deletes = store
                .interrupted_deletes()
                .map_err(|message| PersistError {
                    entity_type: Arc::from("interrupted command"),
                    message,
                })?;
            for delete in deletes {
                let event = &delete.record.event;
                let Some(item) = self.parse_item(&event.item_type, event.item.clone()) else {
                    continue;
                };
                let partitions = self
                    .partition_keys()
                    .into_iter()
                    .filter_map(|key| self.partition(&key));
                let contexts: Vec<Self> = std::iter::once(self.clone()).chain(partitions).collect();
                let Some(home) = contexts.iter().find(|ctx| ctx.holds(item.as_ref())) else {
                    continue;
                };
                // Somebody can have made the row again, also as one that this
                // server does not load.
                let (ty, id) = (item.entity_type(), item.id());
                if home.registry.one_row(ty, &id).is_some() || home.exists_unloaded(ty, &id) {
                    continue;
                }
                // A shared row has children in every partition.
                let is_shared = home.partition_key().is_none();
                let mut done = Ok(());
                store.as_part_of(&delete.id, &mut || {
                    done = contexts
                        .iter()
                        .filter(|ctx| is_shared || ctx.holds(item.as_ref()))
                        .try_for_each(|ctx| {
                            // What a shared row takes with it in a partition
                            // is of no transaction, also without a crash.
                            let by = delete.record.provenance.clone();
                            let by = by.filter(|_| !is_shared || ctx.partition_key().is_none());
                            let _scope = ctx.restore_operation(by);
                            ctx.derive_relations(std::slice::from_ref(&item), MEventType::DEL)
                        });
                });
                done?;
            }
        }
        Ok(())
    }

    /// Says that each interrupted command is now all that it will be.
    pub(crate) fn end_interrupted(&self) -> Result<(), PersistError> {
        self.persisters
            .histories()
            .try_for_each(|store| store.end_interrupted())
            .map_err(|message| PersistError {
                entity_type: Arc::from("interrupted command"),
                message,
            })
    }

    /// The commands that a crash interrupted, see
    /// [`Persister::interrupted`](super::Persister::interrupted).
    #[must_use]
    pub fn interrupted_commands(&self) -> Vec<super::InterruptedCommand> {
        self.persisters.interrupted()
    }

    pub(crate) fn see_interrupted(&self, ids: &[Arc<str>]) -> Result<(), String> {
        super::aside(|| self.persisters.see_interrupted(ids))
    }

    pub(crate) fn see_form_notes(&self, types: &[Arc<str>]) -> Result<(), String> {
        super::aside(|| self.persisters.see_form_notes(types))
    }

    /// Waits for the stores that keep a history and that no answer waits for.
    pub(crate) fn flush_what_no_answer_waits_for(&self) -> Result<(), String> {
        super::aside(|| self.persisters.flush_what_no_answer_waits_for())
    }

    /// Runs `emit`, and has everything it writes in this operation stored as
    /// one whole, with the end of the transaction `tx` of `user`, which it is
    /// all of. The answer to the operation waits until it is on the disk.
    ///
    /// When `emit` fails, what it wrote until then is in memory, so it is
    /// stored all the same, and the transaction is not at its end.
    pub(crate) fn persist_whole<T, E>(
        &self,
        (tx, user): (&str, &crate::identity::UserId),
        emit: impl FnOnce() -> Result<T, E>,
        failed: impl Fn(String) -> E,
    ) -> Result<T, E> {
        /// Ends the whole, also when what ran in it panics.
        struct Whole(Vec<Arc<dyn crate::server::Persister>>);
        impl Drop for Whole {
            fn drop(&mut self) {
                for backend in &self.0 {
                    drop(backend.end_whole(None));
                }
            }
        }
        let mut whole = Whole(self.persisters.histories().cloned().collect());
        whole.0.iter().for_each(|backend| backend.begin_whole());
        let emitted = emit();
        let finished = emitted.is_ok().then_some((tx, user));
        let mut ended = Ok(());
        // Each one ends, also after another refused.
        for backend in std::mem::take(&mut whole.0) {
            let this = backend.end_whole(finished);
            ended = ended.and(this);
        }
        let value = emitted?;
        ended.map_err(failed)?;
        Ok(value)
    }

    /// Whether the backend of `entity_type` was closed on purpose, so a write
    /// it refuses now is part of the stop.
    #[must_use]
    pub fn is_store_closed(&self, entity_type: &str) -> bool {
        self.persisters
            .resolve(entity_type)
            .is_some_and(|backend| backend.closed())
    }

    pub(crate) fn require_undo_backend(&self, entity_type: &str) -> Result<(), String> {
        let identity = self
            .history_replay()
            .and_then(|provider| provider.history_identity())
            .ok_or("history provider has no durable backend identity")?;
        if self.persisters.resolve(entity_type).is_some_and(|backend| {
            backend.supports_provenance() && backend.history_identity().as_ref() == Some(&identity)
        }) {
            Ok(())
        } else {
            Err(format!(
                "{entity_type} does not write the configured attributed history"
            ))
        }
    }

    pub(crate) fn relations(&self) -> &RelationshipManager {
        &self.relationship_manager
    }

    /// See [`Partitions::dropped_with`](super::partition::Partitions).
    pub(crate) fn dropped_with(&self, entity_type: &str) -> Vec<&'static str> {
        self.partitions()
            .map_or_else(Vec::new, |partitions| partitions.dropped_with(entity_type))
    }

    /// The partition that `item` is kept in by its own fields.
    pub(crate) fn keyed_to(&self, item: &Arc<dyn AnyItem>) -> Option<PartitionKey> {
        self.partitions()
            .and_then(|partitions| partitions.key_of(item))
    }

    /// The transaction id of the root mutation being applied on this thread,
    /// which every event it produces shares when no command supplies one.
    pub(crate) fn current_root_tx(&self) -> Option<Arc<str>> {
        CAUSAL_STATES.with(|slot| {
            slot.borrow()
                .iter()
                .find(|state| Arc::ptr_eq(&state.owner, &self.causal_counters))
                .map(|state| Arc::from(state.root_tx.to_string()))
        })
    }

    pub(crate) fn operation_owner(&self) -> *const () {
        Arc::as_ptr(&self.operation_identity).cast()
    }

    fn persist_record(
        &self,
        backend: Arc<dyn crate::server::Persister>,
        record: &super::EventRecord,
    ) -> Result<(), PersistError> {
        backend.persist_record(record.clone())?;
        self.note_unseen_own(&backend, record);
        self.registry.transactions.recorded(record, backend);
        Ok(())
    }

    pub(crate) fn persist_mutation(
        &self,
        item: &Arc<dyn AnyItem>,
        change: MEventType,
        old: Option<&Arc<dyn AnyItem>>,
    ) -> Result<(), PersistError> {
        let Some(backend) = self.persisters.resolve(item.entity_type()) else {
            self.remember_partition_row(item, change);
            return Ok(());
        };
        let super::GroupedWrite { record, preview } =
            self.write_of(backend.as_ref(), item, change, old);
        backend.persist_record_with_preview(record.clone(), preview)?;
        self.note_unseen_own(&backend, &record);
        self.registry.transactions.recorded(&record, backend);
        self.remember_partition_row(item, change);
        Ok(())
    }

    fn write_of(
        &self,
        backend: &dyn crate::server::Persister,
        item: &Arc<dyn AnyItem>,
        change: MEventType,
        old: Option<&Arc<dyn AnyItem>>,
    ) -> super::GroupedWrite {
        let record = self.record_of(item, change);
        let preview = Self::preview_of(backend, item, change, &record, old);
        super::GroupedWrite { record, preview }
    }

    fn record_of(&self, item: &Arc<dyn AnyItem>, change: MEventType) -> super::EventRecord {
        self.event_record(match change {
            MEventType::SET => {
                MEvent::set_from_value(item.entity_type(), item.to_value(), &self.host_id_str)
            }
            MEventType::DEL => MEvent::del_from_any(item, &self.host_id_str),
        })
    }

    fn preview_of(
        backend: &dyn crate::server::Persister,
        item: &Arc<dyn AnyItem>,
        change: MEventType,
        record: &super::EventRecord,
        old: Option<&Arc<dyn AnyItem>>,
    ) -> Option<Arc<crate::entities::undo::UndoPreviewInput>> {
        (backend.wants_undo_preview()
            && crate::item::is_undoable_entity(item.entity_type())
            && record
                .provenance
                .as_ref()
                .is_some_and(|p| p.actor_user_id.is_some()))
        .then(|| {
            let before = old.map(ToValue::to_value);
            let after = (change == MEventType::SET).then_some(&record.event.item);
            Arc::new(crate::entities::undo::UndoPreviewInput::capture(
                &super::HistoryEntityKey::new(item.entity_type(), item.id()),
                before.as_ref(),
                after,
            ))
        })
    }

    /// Gives `rows` their place in the order of their store, for an undo, which
    /// applies them later. `before` says what each was. A store that takes a
    /// group as one has all of them or none.
    ///
    /// `then` gets the ones that have a place while the rows of `also` and
    /// `rows` are held. It says that they are on their way, as `queue` does in
    /// [`admit`](Self::admit).
    ///
    /// # Errors
    /// Says why the next one has no place.
    pub(crate) fn hand_over<'a>(
        &self,
        rows: &[(&'a Arc<dyn AnyItem>, MEventType)],
        also: &[&Arc<dyn AnyItem>],
        before: impl Fn(&Arc<dyn AnyItem>) -> Option<Arc<dyn AnyItem>>,
        then: impl FnOnce(Vec<&'a Arc<dyn AnyItem>>),
    ) -> Result<(), PersistError> {
        let handed = self.make_first(rows.iter().copied());
        let all = rows.iter().map(|(item, _)| *item);
        let _held = self.hold_rows(all.chain(also.iter().copied()));
        self.hand_over_first(handed, &before)?;
        // The rows of an undo are all with the store of its history.
        let (mut taken, after): (Vec<_>, Vec<_>) = rows
            .iter()
            .partition(|(item, _)| self.hands_over_first(item.entity_type()));
        let mut result = Ok(());
        for (item, change) in after {
            result = self.persist_mutation(item, change, before(item).as_ref());
            if result.is_err() {
                break;
            }
            taken.push((item, change));
        }
        then(taken.into_iter().map(|(item, _)| item).collect());
        result
    }

    /// Whether the store of `entity_type` gets a write before anybody sees it.
    ///
    /// A store that answers wait for does. It keeps the writes in the order in
    /// which it gets them, and whoever sees a change and ends then ends after
    /// it in that order.
    // NOTE(ts): a backend that tails its log does not. It could read a write
    // of this host back before the row is in memory.
    fn hands_over_first(&self, entity_type: &str) -> bool {
        self.persisters
            .resolve(entity_type)
            .is_some_and(|backend| backend.operations().is_some())
    }

    /// [`hold_replacement`](Self::hold_replacement) for rows with one change.
    fn hold_changes(&self, items: &[Arc<dyn AnyItem>], change: MEventType) -> Held<'_> {
        match change {
            MEventType::SET => self.hold_replacement(items, &[]),
            MEventType::DEL => self.hold_replacement(&[], items),
        }
    }

    /// Holds what a write needs until memory shows it: its rows, and before
    /// them the arrivals when one of `upserts` is new in this partition. An
    /// undo that looks for a row elsewhere keeps others from those.
    fn hold_replacement(
        &self,
        upserts: &[Arc<dyn AnyItem>],
        deletes: &[Arc<dyn AnyItem>],
    ) -> Held<'_> {
        let is_arrival =
            || self.home.is_some() && upserts.iter().any(|item| self.is_new_here(item));
        let rows = || self.hold_rows(deletes.iter().chain(upserts));
        if !is_arrival() {
            let rows = rows();
            // Another can have removed one before it was held.
            if !is_arrival() {
                return Held {
                    _rows: rows,
                    _arrival: None,
                };
            }
        }
        let arrival = self.registry.arrival();
        Held {
            _rows: rows(),
            _arrival: arrival,
        }
    }

    /// Holds `rows` when others can write them at the same time and the order
    /// counts: when their store gets a write first, or when peers write here.
    fn hold_rows<'a>(
        &self,
        rows: impl Iterator<Item = &'a Arc<dyn AnyItem>> + Clone,
    ) -> Option<crate::store::RowsHeld<'_>> {
        let is_ordered = self.registry.shares_with_peers()
            || rows
                .clone()
                .any(|item| self.hands_over_first(item.entity_type()));
        is_ordered.then(|| self.registry.hold_rows(rows))
    }

    /// The row before a write of `item`, given what memory shows. In a
    /// partition a write that has its place already can be on its way, and
    /// that one is newer. The preview of an undo says this. The store does not
    /// ask for it, since it compares a write with what it holds. The row is
    /// held.
    fn row_before(
        &self,
        item: &Arc<dyn AnyItem>,
        stored: Option<&Arc<dyn AnyItem>>,
    ) -> Option<Arc<dyn AnyItem>> {
        self.leaves_in_transit(item.entity_type(), &item.id())
            .map_or_else(|| stored.cloned(), Leaves::into_row)
            .or_else(|| self.waiting_row(item.entity_type(), &item.id()))
    }

    /// Whether rows of the type can be admitted here before memory has them:
    /// this is a partition, and the type is not a shared one.
    pub(crate) fn admits_ahead(&self, entity_type: &str) -> bool {
        self.home.is_some()
            && std::ptr::eq(self.registry.owner(entity_type), self.registry.as_ref())
    }

    /// The row with every write of it that is admitted here, also one that
    /// memory does not have yet. `stored` reads memory.
    pub(crate) fn admitted_row(
        &self,
        entity_type: &str,
        id: &Arc<str>,
        stored: impl FnOnce() -> Option<Arc<dyn AnyItem>>,
    ) -> Option<Arc<dyn AnyItem>> {
        let Some(home) = &self.home else {
            return stored();
        };
        let placed = self
            .partitions()
            .and_then(|partitions| partitions.placed_in(entity_type, &home.key, id));
        if let Some(placed) = placed {
            return placed;
        }
        // Read before memory: a write that is applied in between is then
        // counted from here, and not missed.
        let on_its_way = home.transit.leaves(entity_type, id);
        on_its_way.map_or_else(stored, Leaves::into_row)
    }

    /// The rows of a type with every write that is admitted here.
    pub(crate) fn admitted_rows(
        &self,
        entity_type: &str,
        stored: impl FnOnce() -> Vec<Arc<dyn AnyItem>>,
    ) -> Vec<Arc<dyn AnyItem>> {
        let Some(home) = &self.home else {
            return stored();
        };
        let placed = self
            .partitions()
            .and_then(|partitions| partitions.all_placed_in(entity_type, &home.key));
        if let Some(placed) = placed {
            return placed;
        }
        let on_their_way = home.transit.all_leave(entity_type);
        let stored = stored();
        if on_their_way.is_empty() {
            return stored;
        }
        let mut rows: std::collections::BTreeMap<Arc<str>, Arc<dyn AnyItem>> =
            stored.into_iter().map(|row| (row.id(), row)).collect();
        for (id, leaves) in on_their_way {
            match leaves.into_row() {
                Some(row) => drop(rows.insert(id, row)),
                None => drop(rows.remove(&id)),
            }
        }
        rows.into_values().collect()
    }

    /// What the newest write on its way here leaves of a row.
    fn leaves_in_transit(&self, entity_type: &str, id: &Arc<str>) -> Option<Leaves> {
        self.home.as_ref()?.transit.leaves(entity_type, id)
    }

    /// Says that a write of each of `rows` has its place and changes memory
    /// now, ahead of older ones that are on their way. The rows are held.
    fn overtake<'a>(&self, rows: impl Iterator<Item = &'a Arc<dyn AnyItem>>) {
        if let Some(home) = &self.home {
            for item in rows {
                home.transit.overtaken(item.entity_type(), &item.id());
            }
        }
    }

    /// Whether a write that was admitted before still changes memory. The row
    /// is held.
    fn arrives(&self, item: &Arc<dyn AnyItem>, origin: Origin) -> Arrival {
        self.home
            .as_ref()
            .filter(|_| !origin.should_persist())
            .map_or(Arrival::Direct, |home| home.transit.arrives(item))
    }

    /// A write that came late to memory was made and is stored all the same,
    /// so the sagas hear of it. What it would have set off, the later write of
    /// the row does or has undone.
    fn tell_sagas_of_late(&self, items: &[Arc<dyn AnyItem>], change: MEventType, origin: Origin) {
        if !origin.should_produce() {
            return;
        }
        for item in items {
            match change {
                MEventType::SET => self.send_set_to_sink(item),
                MEventType::DEL => self.send_del_to_sink(item),
            }
        }
    }

    /// The records of those `rows` whose store gets them first. They are made
    /// before the rows are held, so that others wait less.
    fn make_first<'a>(
        &self,
        rows: impl Iterator<Item = (&'a Arc<dyn AnyItem>, MEventType)>,
    ) -> Vec<Made> {
        rows.filter_map(|(item, change)| {
            let backend = self.persisters.resolve(item.entity_type())?;
            backend.operations()?;
            Some(Made {
                record: self.record_of(item, change),
                item: Arc::clone(item),
                change,
                backend,
            })
        })
        .collect()
    }

    /// Gives `handed` its place in the order of the store as one item.
    /// `replaced` says what each row was before. When it is refused, none of
    /// them has a place and memory stays as it is.
    ///
    /// The caller holds the rows until memory has the change too. So nobody
    /// else writes these rows meanwhile, and memory has the writes of a row in
    /// the order of the store.
    fn hand_over_first(
        &self,
        handed: Vec<Made>,
        replaced: impl Fn(&Arc<dyn AnyItem>) -> Option<Arc<dyn AnyItem>>,
    ) -> Result<(), PersistError> {
        let mut batches: Vec<(Arc<dyn crate::server::Persister>, Vec<_>)> = Vec::new();
        let mut rows = Vec::with_capacity(handed.len());
        for Made {
            item,
            change,
            backend,
            record,
        } in handed
        {
            let old = replaced(&item);
            let preview = Self::preview_of(backend.as_ref(), &item, change, &record, old.as_ref());
            let write = super::GroupedWrite { record, preview };
            rows.push((item, change));
            match batches
                .iter_mut()
                .find(|(held, _)| Arc::ptr_eq(held, &backend))
            {
                Some((_, writes)) => writes.push(write),
                None => batches.push((backend, vec![write])),
            }
        }
        for (backend, writes) in batches {
            let transactions = &self.registry.transactions;
            let mut noted = Vec::with_capacity(writes.len());
            for super::GroupedWrite { record, .. } in &writes {
                transactions.completed_by(record, Arc::clone(&backend));
                noted.push(Noted::of(&record.event, record.provenance.as_ref()));
            }
            backend.persist_batch(writes)?;
            // Not before: a watch made in between would lack them, and the
            // store as well.
            for noted in &noted {
                transactions.note(noted);
            }
        }
        for (item, change) in &rows {
            self.remember_partition_row(item, *change);
        }
        Ok(())
    }

    /// Write a replacement's rows to the log before any of it is applied
    /// here, and only if `guard` still holds there. Nothing is applied or
    /// written when it does not.
    ///
    /// Rows bound for another persister than the guarded item's are written
    /// after, as an ordinary write: no single log could check them.
    fn persist_replace_checked(
        &self,
        deletes: &[Arc<dyn AnyItem>],
        upserts: &[Arc<dyn AnyItem>],
        guard: &RevisionGuard,
    ) -> Result<(), PersistError> {
        let guarded = self.persisters.resolve(&guard.entity_type);
        let mut checked = Vec::new();
        let mut ordinary = Vec::new();
        let rows = deletes
            .iter()
            .map(|item| (item, MEventType::DEL))
            .chain(upserts.iter().map(|item| (item, MEventType::SET)));
        for (item, change) in rows {
            let Some(backend) = self.persisters.resolve(item.entity_type()) else {
                continue;
            };
            let event = match change {
                MEventType::SET => {
                    MEvent::set_from_value(item.entity_type(), item.to_value(), &self.host_id_str)
                }
                MEventType::DEL => MEvent::del_from_any(item, &self.host_id_str),
            };
            let record = self.event_record(event);
            if guarded
                .as_ref()
                .is_some_and(|guarded| Arc::ptr_eq(guarded, &backend))
            {
                checked.push((backend, record));
            } else {
                ordinary.push((backend, record));
            }
        }
        if let Some((backend, _)) = checked.first().cloned() {
            let records: Vec<_> = checked.iter().map(|(_, record)| record.clone()).collect();
            match backend.persist_checked(records, guard) {
                Ok(()) => {}
                Err(CheckedPersistError::Conflict { actual }) => {
                    CHECKED_WRITE.with(|slot| *slot.borrow_mut() = CheckedWrite::Refused(actual));
                    return Err(PersistError {
                        entity_type: guard.entity_type.clone(),
                        message: format!(
                            "{} {} changed in the shared log: expected revision {:?}, found {actual:?}",
                            guard.entity_type, guard.item_id, guard.expected
                        ),
                    });
                }
                Err(CheckedPersistError::Failed(error)) => return Err(error),
            }
        }
        for (backend, record) in checked.into_iter().chain(ordinary) {
            if guarded
                .as_ref()
                .is_none_or(|guarded| !Arc::ptr_eq(guarded, &backend))
            {
                backend.persist_record(record.clone())?;
            }
            self.note_unseen_own(&backend, &record);
            self.registry.transactions.recorded(&record, backend);
        }
        Ok(())
    }

    /// Take the guard of the checked write this context's thread is running.
    fn take_checked_guard(&self) -> Option<RevisionGuard> {
        CHECKED_WRITE.with(|slot| {
            let mut slot = slot.borrow_mut();
            match std::mem::replace(&mut *slot, CheckedWrite::Idle) {
                CheckedWrite::Armed(owner, guard)
                    if Arc::ptr_eq(&owner, &self.operation_identity) =>
                {
                    Some(guard)
                }
                other => {
                    *slot = other;
                    None
                }
            }
        })
    }

    fn send_dyn_to_sink(
        &self,
        entity_type: &str,
        change: MEventType,
        build: impl FnOnce() -> MEvent,
    ) {
        if let Some(sink) = self.matching_event_sink(entity_type, change) {
            self.send_record_to_saga(sink, self.event_record(build()));
        }
    }

    fn send_del_to_sink(&self, item: &Arc<dyn AnyItem>) {
        self.send_dyn_to_sink(item.entity_type(), MEventType::DEL, || {
            MEvent::del_from_any(item, &self.host_id_str)
        });
    }

    fn send_set_to_sink(&self, item: &Arc<dyn AnyItem>) {
        self.send_dyn_to_sink(item.entity_type(), MEventType::SET, || {
            MEvent::set_from_value(item.entity_type(), item.to_value(), &self.host_id_str)
        });
    }

    fn produce_del_dyn(&self, item: &Arc<dyn AnyItem>) -> Result<(), PersistError> {
        self.produce_dyn(item, MEventType::DEL, || {
            MEvent::del_from_any(item, &self.host_id_str)
        })
    }

    fn produce_set_dyn(&self, item: &Arc<dyn AnyItem>) -> Result<(), PersistError> {
        self.produce_dyn(item, MEventType::SET, || {
            MEvent::set_from_value(item.entity_type(), item.to_value(), &self.host_id_str)
        })
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Query methods
    // ─────────────────────────────────────────────────────────────────────────

    /// Run a reactive query and return a typed map keyed by the item's typed id.
    ///
    /// The typed projection is cached — multiple callers with the same query
    /// share a single underlying map instead of each creating their own copy.
    ///
    /// The map follows the store through diffs the scheduler delivers. While
    /// another thread drains the domain, a write that has returned can reach
    /// the map after it is built, so its first contents may predate that
    /// write. Read a point-in-time result, your own writes included, with
    /// [`query_snapshot`](Self::query_snapshot).
    pub fn query_map<Q>(
        &self,
        query: Q,
        request: Arc<RequestContext>,
    ) -> CellMap<<Q::Item as WithTypedId>::Id, Arc<Q::Item>, CellImmutable>
    where
        Q: QueryParams + 'static,
        Q::Item: Eventable
            + WithId
            + WithTypedId
            + DeserializeOwned
            + Clone
            + std::fmt::Debug
            + Send
            + Sync
            + 'static,
    {
        let key = Self::cache_key("query", Q::query_id_static().as_ref(), &query, &request);
        // Hold the untyped map alive so the weak ref in the cache entry stays valid.
        let untyped = self.query_map_untyped(query, request);
        self.in_domain(|| {
            Self::typed_projection(&self.query_cache, &key, &untyped, |source| {
                typed_map_from_any_item_with_typed_id(source, "MykoServerContext::query_map")
            })
        })
    }

    /// Reactive filter parameters: `filter_cell` replaces a value-based
    /// `GetXsByQuery` with a live `Cell`, so a filter derived from other
    /// cells no longer needs a `switch_map` wrapper — see
    /// `query::query_live` for the mechanics
    /// (incremental bucket-diffing on `In`/`Eq` field changes, scoped
    /// rescan on `Range`/`Contains` changes, never a graph teardown).
    ///
    /// Deliberately uncached, unlike `query_map`'s typed-projection cache:
    /// a `Cell` is object identity, not a value, so there's no meaningful
    /// key to share a projection under — each call site gets its own
    /// independent graph node (spec §5: "no value-identity cache sharing").
    pub fn query_live<F>(
        &self,
        filter_cell: impl Watchable<F>,
    ) -> CellMap<<F::Item as WithTypedId>::Id, Arc<F::Item>, CellImmutable>
    where
        F: LiveFilterQuery,
        F::Item: WithTypedId,
    {
        self.in_domain(|| {
            let untyped =
                crate::query::query_live(self.registry.clone(), self.host_id, filter_cell);
            typed_map_from_any_item_with_typed_id(untyped, "MykoServerContext::query_live")
        })
    }

    /// Build a live-filter query in the originating request context.
    pub fn query_live_with_request<F>(
        &self,
        filter_cell: impl Watchable<F>,
        request: Arc<RequestContext>,
    ) -> CellMap<<F::Item as WithTypedId>::Id, Arc<F::Item>, CellImmutable>
    where
        F: LiveFilterQuery,
        F::Item: WithTypedId,
    {
        self.in_domain(|| {
            let untyped =
                crate::query::query_live_in_context(self.registry.clone(), request, filter_cell);
            typed_map_from_any_item_with_typed_id(untyped, "MykoServerContext::query_live")
        })
    }

    /// Run a reactive query and return a typed map keyed by canonical string ids.
    ///
    /// Prefer `query_map()` unless you specifically need string ids.
    pub fn query_map_by_str<Q>(
        &self,
        query: Q,
        request: Arc<RequestContext>,
    ) -> CellMap<Arc<str>, Arc<Q::Item>, CellImmutable>
    where
        Q: QueryParams + 'static,
        Q::Item:
            Eventable + WithId + DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        let key = Self::cache_key("query", Q::query_id_static().as_ref(), &query, &request);
        let untyped = self.query_map_untyped(query, request);
        self.in_domain(|| {
            Self::typed_projection(&self.query_cache, &key, &untyped, |source| {
                typed_map_arc_from_any_item(source, "MykoServerContext::query_map_by_str")
            })
        })
    }

    /// Run a reactive query.
    ///
    /// Returns a type-erased map that updates whenever the query results change.
    /// The query's `test_entity` is applied with proper server context.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use std::sync::Arc;
    /// use myko::entities::server::GetPeerServers;
    /// use myko::request::RequestContext;
    /// use myko::server::MykoServerContext;
    ///
    /// fn demo(ctx: &MykoServerContext, req: Arc<RequestContext>) {
    ///     let _peer_servers = ctx.query_map_untyped(GetPeerServers {}, req);
    ///     // _peer_servers is CellMap<Arc<str>, Arc<dyn AnyItem>, CellImmutable>
    /// }
    /// ```
    pub fn query_map_untyped<Q>(&self, query: Q, request: Arc<RequestContext>) -> FilteredCellMap
    where
        Q: QueryFactory + QueryHandler + QueryParams + Clone + Send + Sync + 'static,
        Q::Item: DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        let key = Self::cache_key("query", Q::query_id_static().as_ref(), &query, &request);
        self.compute_or_cache(&key, &self.query_cache, || {
            let query_req = QueryRequest::with_tx(query, request.tx.clone());
            let any_query: Arc<dyn crate::query::AnyQuery> = Arc::new(query_req);
            Q::cell_factory(
                any_query,
                self.registry.clone(),
                request,
                Some(Arc::new(self.clone())),
            )
            .unwrap_or_else(|error| {
                tracing::error!(
                    query_id = %Q::query_id_static(),
                    %error,
                    "typed query factory failed; returning an empty query"
                );
                CellMap::new().lock()
            })
        })
    }

    /// Fast-path lookup shared by the query and view untyped-map caches:
    /// return the live shared map if the weak ref still upgrades, otherwise
    /// evict the dead entry and report a miss.
    fn remember_refusal(&self, key: &str, refused: Option<Arc<str>>) {
        if let Some(entity_type) = refused {
            self.refused_builds.insert(key.to_owned(), entity_type);
        }
    }

    fn repeat_refusal(&self, key: &str) {
        if let Some(entity_type) = self.refused_builds.get(key) {
            crate::store::record_root_read(entity_type.value());
        }
    }

    fn try_get_cached(
        cache: &DashMap<String, MapCacheEntry, ahash::RandomState>,
        key: &str,
    ) -> Option<FilteredCellMap> {
        let existing = cache.get(key)?;
        if let Some(shared) = existing.value().get() {
            return Some(shared);
        }
        drop(existing);
        cache.remove(key);
        None
    }

    /// Shared typed-projection retrieval for `query_map` and `query_map_by_str`.
    ///
    /// Returns the cached typed projection under `key`; if a concurrent cache
    /// sweep evicted the untyped entry between computing `untyped` and this
    /// lookup, re-inserts it from `untyped` and retries. `project` builds the
    /// typed map from the untyped source and is the only per-caller difference.
    fn typed_projection<K, V>(
        cache: &DashMap<String, MapCacheEntry, ahash::RandomState>,
        key: &str,
        untyped: &FilteredCellMap,
        project: impl Fn(FilteredCellMap) -> CellMap<K, V, CellImmutable>,
    ) -> CellMap<K, V, CellImmutable>
    where
        K: std::hash::Hash + Eq + hyphae::CellValue + 'static,
        V: hyphae::CellValue + 'static,
    {
        if let Some(entry) = cache.get(key)
            && let Some(typed) = entry.value().get_or_create_typed(&project)
        {
            return typed;
        }
        // Concurrent cache sweep may have evicted the entry — re-insert and retry
        cache.insert(key.to_owned(), MapCacheEntry::new(untyped));
        if let Some(entry) = cache.get(key)
            && let Some(typed) = entry.value().get_or_create_typed(&project)
        {
            return typed;
        }
        tracing::error!(%key, "typed projection cache entry disappeared after insertion");
        project(untyped.clone())
    }

    /// Compute-gate + double-checked caching shared by `query_map_untyped` and
    /// `view_map_untyped`. Returns the cached untyped map on a fast-path or
    /// post-gate hit; otherwise runs `build` under the per-key compute gate,
    /// caches the result, and releases the gate. Who must not wait for the
    /// gate builds it too, see [`ComputeGates`](super::compute_gate::ComputeGates).
    ///
    /// `build` is the only per-caller difference — each caller keeps its exact
    /// request-wrap and `cell_factory` invocation (queries pass
    /// `Some(server_ctx)`, views pass `server_ctx`) inside the closure.
    fn compute_or_cache(
        &self,
        key: &str,
        cache: &DashMap<String, MapCacheEntry, ahash::RandomState>,
        compute: impl FnOnce() -> FilteredCellMap,
    ) -> FilteredCellMap {
        // Fast path
        if let Some(cell) = Self::try_get_cached(cache, key) {
            self.repeat_refusal(key);
            return cell;
        }

        let building = self.compute_gates.enter(key);

        // Re-check after gate
        if let Some(cell) = Self::try_get_cached(cache, key) {
            self.repeat_refusal(key);
            return cell;
        }

        let (computed, refused) = watch_root_reads(|| self.in_domain(compute));
        self.remember_refusal(key, refused);
        // One that could not wait can have built it meanwhile. Everybody has
        // the same one from here on.
        if let Some(cell) = Self::try_get_cached(cache, key) {
            return cell;
        }
        cache.insert(key.to_string(), MapCacheEntry::new(&computed));
        // Whoever waited finds the answer in the cache now.
        drop(building);
        computed
    }

    /// Build a reactive view cell map (type-erased for framework internals).
    pub fn view_map_untyped<V>(&self, view: V, request: Arc<RequestContext>) -> FilteredViewCellMap
    where
        V: ViewFactory + Clone + Send + Sync + 'static,
        V::Item: DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        if self.partitions().is_some() && super::partition::is_merged(&V::view_id_static()) {
            tracing::error!(
                view_id = %V::view_id_static(),
                "a view merged across partitions exists only for its subscriber; no graph \
                 may read it, so this read is refused and returns no rows"
            );
            return CellMap::new().lock();
        }
        let key = Self::cache_key_with_scope(
            "view",
            V::view_id_static().as_ref(),
            &view,
            &request,
            V::request_cache_scope(),
        );
        self.compute_or_cache(&key, &self.view_cache, || {
            let view_req = crate::view::ViewRequest::with_tx(view, request.tx.clone());
            let any_view: Arc<dyn crate::view::AnyView> = Arc::new(view_req);
            V::cell_factory(
                any_view,
                self.registry.clone(),
                request,
                Arc::new(self.clone()),
            )
            .unwrap_or_else(|error| {
                tracing::error!(
                    view_id = %V::view_id_static(),
                    %error,
                    "typed view factory failed; returning an empty view"
                );
                CellMap::new().lock()
            })
        })
    }

    /// Build a typed reactive view cell map.
    pub fn view<V>(&self, view: V, request: Arc<RequestContext>) -> TypedViewCellMap<V::Item>
    where
        V: ViewFactory + Clone + Send + Sync + 'static,
        V::Item: DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        let key = Self::cache_key_with_scope(
            "view",
            V::view_id_static().as_ref(),
            &view,
            &request,
            V::request_cache_scope(),
        );
        let untyped = self.view_map_untyped(view, request);
        if let Some(entry) = self.view_cache.get(&key)
            && let Some(typed) = self.in_domain(|| {
                entry.value().get_or_create_typed(|source| {
                    typed_map_arc_from_any_item(source, "MykoServerContext::view")
                })
            })
        {
            return typed;
        }
        tracing::error!(
            view_id = %V::view_id_static(),
            "view cache entry disappeared after construction; using an uncached projection"
        );
        typed_map_arc_from_any_item(untyped, "MykoServerContext::view fallback")
    }

    /// Run a one-shot (non-reactive) query.
    ///
    /// Reads the rows the query's route selects, or every row of the store
    /// when it has none, and returns the ones that match. No reactive cell
    /// or subscription is created. A write that has returned is visible to
    /// the next snapshot. Use this for command handlers and other contexts
    /// where you need a point-in-time snapshot, not a live query.
    pub fn query_snapshot<Q>(&self, query: Q, request: Arc<RequestContext>) -> Vec<Arc<Q::Item>>
    where
        Q: QueryHandler + QueryParams + Clone + Send + Sync + 'static,
        Q::Item: DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        match self.one_shot_reader(&Q::query_item_type_static()) {
            OneShot::Here => self.in_domain(|| self.query_snapshot_here(query, request)),
            OneShot::In(partition) => partition.query_snapshot_here(query, request),
            OneShot::NoRows => Vec::new(),
        }
    }

    /// Where a one-shot read of `entity_type` on this context runs.
    ///
    /// A one-shot read may be taken from any thread, a partition's wave
    /// included, and may build what it routes through (an index, a
    /// registered source). From inside a partition's wave, a read on the
    /// root context cannot build root state, so it runs on that partition's
    /// context: the same shared rows, through the partition's own copies of
    /// root's indexes, as of the point in root's order the partition has
    /// reached. A partitioned type read on root has no rows, as everywhere.
    fn one_shot_reader(&self, entity_type: &str) -> OneShot {
        if self.home.is_some() {
            return OneShot::Here;
        }
        let Some(partitions) = self.partitions() else {
            return OneShot::Here;
        };
        let Some(partition) = partitions.propagating() else {
            return OneShot::Here;
        };
        if partitions.is_partitioned(entity_type) {
            OneShot::NoRows
        } else {
            OneShot::In(Box::new(partition))
        }
    }

    fn query_snapshot_here<Q>(&self, query: Q, request: Arc<RequestContext>) -> Vec<Arc<Q::Item>>
    where
        Q: QueryHandler + QueryParams + Clone + Send + Sync + 'static,
        Q::Item: DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        let query_item_type = Q::query_item_type_static();
        let store = self.registry.get_or_create(&query_item_type);

        let mut read = request.read_access();
        let query_context = Arc::new(QueryContext { req: request });
        let query = Arc::new(query);

        // Nothing else knows what such a query gives.
        if query.snapshot_route().is_none()
            && let Some(rows) =
                crate::query::built_now(&query, &query_context, &Arc::new(self.clone()))
        {
            return rows
                .iter()
                .filter_map(|row| {
                    downcast_any_item_arc::<Q::Item>(row, "MykoServerContext::query_snapshot")
                })
                .collect();
        }

        let scoped = crate::query::registered_entity_source(
            &crate::query::QueryBuildContext::new(
                query_context.clone(),
                self.registry.clone(),
                Some(Arc::new(self.clone())),
            )
            .giving(&query_item_type),
            &query_item_type,
            query.as_ref(),
        );
        let all_rows = |store: &crate::store::EntityStore| -> Vec<Arc<dyn AnyItem>> {
            store.snapshot().into_iter().map(|(_, item)| item).collect()
        };
        let candidates: Vec<Arc<dyn AnyItem>> = match (scoped, query.snapshot_route()) {
            (Some(source), _) => source
                .snapshot()
                .into_iter()
                .map(|(_, item)| item)
                .collect(),
            (None, Some(crate::query::QueryRoute::Ids(ids))) => {
                let ids: HashSet<Arc<str>> = ids.into_iter().collect();
                ids.iter().filter_map(|id| store.get_value(id)).collect()
            }
            (None, Some(crate::query::QueryRoute::BelongsTo(route))) => {
                crate::query::belongs_to_route_snapshot(&self.registry, &query_item_type, &route)
                    .unwrap_or_else(|| all_rows(&store))
            }
            (None, None) => all_rows(&store),
        };
        candidates
            .into_iter()
            .filter_map(|item| crate::query::readable_now(item, &mut read, &self.registry))
            .filter_map(|item| {
                let typed_item =
                    downcast_any_item_arc::<Q::Item>(&item, "MykoServerContext::query_snapshot")?;
                let ctx = QueryTestContext {
                    item: typed_item.clone(),
                    query: query.clone(),
                    query_context: query_context.clone(),
                };
                if Q::test_entity(ctx) {
                    Some(typed_item)
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn report<R>(
        &self,
        report: R,
        request: Arc<RequestContext>,
    ) -> Cell<Arc<R::Output>, CellImmutable>
    where
        R: ReportHandler + ReportId + CacheKey + Clone + serde::Serialize + 'static,
    {
        let key = Self::cache_key_with_scope(
            "report",
            report.report_id().as_ref(),
            &report,
            &request,
            R::request_cache_scope(),
        );
        let report_id = report.report_id();

        // Fast path: cache hit with live cell.
        if let Some(cell) = self.try_get_cached_report::<R>(&key) {
            self.repeat_refusal(&key);
            crate::server::report_cache_stats::record_hit(&report_id);
            tracing::trace!(
                target: "myko::server::context::report_cache",
                "report_cache HIT report_id={} key={}",
                report_id,
                key,
            );
            return cell;
        }

        // NOTE(ts): Per-key gate prevents duplicate computation when multiple threads
        // request the same report concurrently. First thread computes, others wait.
        // One that must not wait computes too.
        let building = self.compute_gates.enter(&key);

        // Re-check after acquiring the gate — another thread may have computed while we waited.
        if let Some(cell) = self.try_get_cached_report::<R>(&key) {
            self.repeat_refusal(&key);
            crate::server::report_cache_stats::record_hit_after_gate(&report_id);
            tracing::trace!(
                target: "myko::server::context::report_cache",
                "report_cache HIT_AFTER_GATE report_id={} key={}",
                report_id,
                key,
            );
            return cell;
        }

        // Emit MISS_COMPUTE *before* compute() so the analyze pass can correlate
        // the miss with the work that follows even if compute panics or hangs.
        // Payload is only serialized when the trace target is enabled.
        if tracing::enabled!(target: "myko::server::context::report_cache", tracing::Level::TRACE) {
            let payload = serde_json::to_string(&report)
                .unwrap_or_else(|e| format!("<serialize error: {e}>"));
            tracing::trace!(
                target: "myko::server::context::report_cache",
                "report_cache MISS_COMPUTE report_id={} key={} payload={}",
                report_id,
                key,
                payload,
            );
        }

        // Bounded cardinality (one name per report *type*, not per invocation),
        // matching the `myko.reduce`/`myko.command` spans — this is the one-time
        // cache-miss materialization, not a per-subscriber-update hot path.
        let _span = tracing::trace_span!("myko.report", report = report_id.as_ref()).entered();
        crate::server::dispatch_metrics::record_report(report_id.as_ref(), request.origin());
        let nested_ctx = ReportContext::new(request, Arc::new(self.clone()));
        // The trait returns `impl Pipeline<...>`; materialize once here so the
        // cache and downstream consumers get a concrete `Cell`. This is the only
        // materialization per report, regardless of how deep the inner chain is.
        let (built, refused) =
            watch_root_reads(|| self.in_domain(|| report.compute(nested_ctx).materialize()));
        drop(report);
        self.remember_refusal(&key, refused);
        crate::server::report_cache_stats::record_miss(&report_id);
        // As in `compute_or_cache`.
        if let Some(cell) = self.try_get_cached_report::<R>(&key) {
            return cell;
        }
        self.report_cache
            .insert(key.clone(), Arc::new(ReportCacheEntry::new(&built)));
        drop(building);

        built
    }

    /// Try to get a cached report cell. Returns None if missing or dead.
    fn try_get_cached_report<R>(&self, key: &str) -> Option<Cell<Arc<R::Output>, CellImmutable>>
    where
        R: ReportHandler + 'static,
    {
        let existing = self.report_cache.get(key)?;
        if let Some(entry) = existing
            .value()
            .as_any()
            .downcast_ref::<ReportCacheEntry<Arc<R::Output>>>()
            && let Some(shared) = entry.get()
        {
            return Some(shared);
        }
        // Dead entry — drop the ref before removing to avoid DashMap deadlock
        drop(existing);
        self.report_cache.remove(key);
        None
    }

    #[must_use]
    pub fn new_server_transaction(&self) -> Arc<RequestContext> {
        Arc::new(RequestContext {
            auth: None,
            tx: Arc::<str>::from(Uuid::new_v4().to_string()),
            client_id: None,
            lineage: vec![],
            host_id: self.host_id,
            created_at: chrono::Utc::now().to_string(),
            windback: None,
        })
    }
}

impl std::fmt::Debug for MykoServerContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MykoServerContext").finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use uuid::Uuid;

    use super::{MykoServerContext, MykoServerRuntime};
    use crate::{
        common::{to_value::ToValue, with_id::WithId},
        core::item::{
            AnyItem, Eventable, IngestBufferPolicy, IngestBufferRegistration, ItemRegistration,
        },
        hyphae::{Gettable, Materialize, ReactiveKeys, Watchable},
        search::SearchIndex,
        server::{
            HandlerRegistry, PersistError, Persister, RelationshipManager,
            persister::PersisterRouter,
        },
        store::StoreRegistry,
        test_util::scheduler_test_serial,
        wire::{MEvent, MEventType},
    };

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct BufferedTestItem {
        id: Arc<str>,
        value: i32,
    }

    impl WithId for BufferedTestItem {
        fn id(&self) -> Arc<str> {
            self.id.clone()
        }
    }

    impl AnyItem for BufferedTestItem {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn entity_type(&self) -> &'static str {
            "BufferedTestItem"
        }

        fn equals(&self, other: &dyn AnyItem) -> bool {
            other
                .as_any()
                .downcast_ref::<Self>()
                .is_some_and(|typed| self == typed)
        }
    }

    impl Eventable for BufferedTestItem {
        const ENTITY_NAME_STATIC: &'static str = "BufferedTestItem";
    }

    inventory::submit! {
        ItemRegistration {
            entity_type: "BufferedTestItem",
            crate_name: env!("CARGO_PKG_NAME"),
            parse: BufferedTestItem::parse,
            parse_bytes: BufferedTestItem::parse_bytes,
            serialize_json: |any| {
                let typed = any.as_any().downcast_ref::<BufferedTestItem>().ok_or_else(|| {
                    serde_json::Error::io(std::io::Error::other("BufferedTestItem type mismatch"))
                })?;
                ::serde_json::value::to_raw_value(typed)
            },
        }
    }

    inventory::submit! {
        IngestBufferRegistration {
            entity_type: "BufferedTestItem",
            policy: IngestBufferPolicy::TimeWindow { window_ms: 60_000 },
        }
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct ImmediateTestItem {
        id: Arc<str>,
        value: i32,
    }

    impl WithId for ImmediateTestItem {
        fn id(&self) -> Arc<str> {
            self.id.clone()
        }
    }

    impl AnyItem for ImmediateTestItem {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn entity_type(&self) -> &'static str {
            "ImmediateTestItem"
        }

        fn equals(&self, other: &dyn AnyItem) -> bool {
            other
                .as_any()
                .downcast_ref::<Self>()
                .is_some_and(|typed| self == typed)
        }
    }

    impl Eventable for ImmediateTestItem {
        const ENTITY_NAME_STATIC: &'static str = "ImmediateTestItem";
    }

    inventory::submit! {
        ItemRegistration {
            entity_type: "ImmediateTestItem",
            crate_name: env!("CARGO_PKG_NAME"),
            parse: ImmediateTestItem::parse,
            parse_bytes: ImmediateTestItem::parse_bytes,
            serialize_json: |any| {
                let typed = any.as_any().downcast_ref::<ImmediateTestItem>().ok_or_else(|| {
                    serde_json::Error::io(std::io::Error::other("ImmediateTestItem type mismatch"))
                })?;
                ::serde_json::value::to_raw_value(typed)
            },
        }
    }

    fn make_ctx() -> MykoServerContext {
        MykoServerContext::new(
            Uuid::new_v4(),
            Arc::new(StoreRegistry::new()),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(PersisterRouter::default()),
            Arc::new(SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        )
    }

    #[derive(Clone, Debug)]
    struct FingerprintTestItem {
        id: Arc<str>,
        value: u64,
        family: &'static str,
        fail_serialization: bool,
        serializations: Arc<AtomicUsize>,
    }

    impl Serialize for FingerprintTestItem {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.serializations.fetch_add(1, Ordering::Relaxed);
            if self.fail_serialization {
                return Err(serde::ser::Error::custom("deliberate fingerprint failure"));
            }
            (&self.id, self.value).serialize(serializer)
        }
    }
    impl WithId for FingerprintTestItem {
        fn id(&self) -> Arc<str> {
            self.id.clone()
        }
    }
    impl AnyItem for FingerprintTestItem {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn entity_type(&self) -> &'static str {
            self.family
        }
        fn equals(&self, other: &dyn AnyItem) -> bool {
            other.as_any().downcast_ref::<Self>().is_some_and(|other| {
                self.id == other.id
                    && self.value == other.value
                    && self.family == other.family
                    && self.fail_serialization == other.fail_serialization
            })
        }
    }
    fn fingerprint_test_item(id: &str, value: u64, count: &Arc<AtomicUsize>) -> Arc<dyn AnyItem> {
        Arc::new(FingerprintTestItem {
            id: id.into(),
            value,
            family: "FingerprintTestItem",
            fail_serialization: false,
            serializations: count.clone(),
        })
    }

    #[test]
    fn causal_unique_identities_do_not_serialize_payloads() {
        let count = Arc::new(AtomicUsize::new(0));
        let mut seen = super::SeenTransitions::default();
        for index in 0..1000 {
            let item = fingerprint_test_item(&format!("unique-{index}"), index, &count);
            assert!(seen.insert(&item, MEventType::SET));
        }
        assert_eq!(count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn causal_same_snapshot_replay_does_not_serialize() {
        let count = Arc::new(AtomicUsize::new(0));
        let item = fingerprint_test_item("same", 1, &count);
        let mut seen = super::SeenTransitions::default();
        assert!(seen.insert(&item, MEventType::SET));
        assert!(!seen.insert(&item, MEventType::SET));
        assert_eq!(count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn causal_repeated_identity_fingerprints_once_then_releases_first_snapshot() {
        let count = Arc::new(AtomicUsize::new(0));
        let first = fingerprint_test_item("same", 1, &count);
        let first_weak = Arc::downgrade(&first);
        let mut seen = super::SeenTransitions::default();
        assert!(seen.insert(&first, MEventType::SET));
        drop(first);
        assert!(first_weak.upgrade().is_some());
        let repeated = fingerprint_test_item("same", 1, &count);
        assert!(!seen.insert(&repeated, MEventType::SET));
        assert_eq!(count.load(Ordering::Relaxed), 2);
        assert!(first_weak.upgrade().is_none());
        assert!(seen.insert(&fingerprint_test_item("same", 2, &count), MEventType::SET));
        assert!(!seen.insert(&repeated, MEventType::SET));
        assert_eq!(count.load(Ordering::Relaxed), 4);
        assert!(seen.insert(&repeated, MEventType::DEL));
        assert_eq!(count.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn causal_lazy_fingerprints_match_eager_reference_including_serialization_failures() {
        use std::hash::{Hash, Hasher};
        let count = Arc::new(AtomicUsize::new(0));
        let mut lazy = super::SeenTransitions::default();
        let mut eager = std::collections::HashSet::new();
        let mut seed = 17_u64;
        for _ in 0..5000 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let item: Arc<dyn AnyItem> = Arc::new(FingerprintTestItem {
                id: format!("id-{}", seed.checked_rem(7).unwrap_or_default()).into(),
                value: seed
                    .checked_shr(8)
                    .unwrap_or_default()
                    .checked_rem(11)
                    .unwrap_or_default(),
                family: if seed & 1 == 0 {
                    "FirstFamily"
                } else {
                    "SecondFamily"
                },
                fail_serialization: seed.checked_rem(13) == Some(0),
                serializations: count.clone(),
            });
            let (operation, change) = if seed & 2 == 0 {
                (1_u8, MEventType::SET)
            } else {
                (2_u8, MEventType::DEL)
            };
            // Preserve the previous eager algorithm as the independent oracle.
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            match serde_json::to_vec(item.as_ref()) {
                Ok(bytes) => bytes.hash(&mut hasher),
                Err(_) => item.id().hash(&mut hasher),
            }
            let expected =
                eager.insert((item.entity_type(), item.id(), operation, hasher.finish()));
            assert_eq!(lazy.insert(&item, change), expected);
        }
    }

    #[test]
    fn event_sink_filter_skips_unmatched_serialization_and_keeps_matches() -> anyhow::Result<()> {
        let (tx, rx) = flume::unbounded();
        let mut ctx = make_ctx()
            .with_event_sink_filter(|ty, op| ty == "ImmediateTestItem" && op == MEventType::DEL);
        ctx.event_sink = Some(tx);
        let item: Arc<dyn AnyItem> = Arc::new(ImmediateTestItem {
            id: "filter".into(),
            value: 7,
        });
        let builds = AtomicUsize::new(0);
        let build = || {
            builds.fetch_add(1, Ordering::Relaxed);
            MEvent::del_from_any(&item, &ctx.host_id_str)
        };
        ctx.produce_dyn(&item, MEventType::SET, build)?;
        ctx.send_dyn_to_sink("Other", MEventType::DEL, build);
        anyhow::ensure!(builds.load(Ordering::Relaxed) == 0);
        anyhow::ensure!(rx.is_empty());
        ctx.produce_del_dyn(&item)?;
        ctx.send_del_to_sink(&item);
        anyhow::ensure!(rx.len() == 2);
        anyhow::ensure!(
            rx.try_iter()
                .all(|event| event.change_type == MEventType::DEL
                    && event.item_type.as_ref() == "ImmediateTestItem")
        );
        Ok(())
    }

    #[test]
    fn event_sink_filter_preserves_durable_delivery_and_single_construction() -> anyhow::Result<()>
    {
        struct Capture(flume::Sender<MEvent>);
        impl Persister for Capture {
            fn persist(&self, event: MEvent) -> Result<(), PersistError> {
                let _ = self.0.send(event);
                Ok(())
            }
        }
        for accept in [false, true] {
            let (tx, rx) = flume::unbounded();
            let mut ctx = make_ctx().with_event_sink_filter(move |_, _| accept);
            ctx.event_sink = Some(tx);
            let (durable_tx, durable_rx) = flume::unbounded();
            let mut router = PersisterRouter::default();
            router.set_default(Some(Arc::new(Capture(durable_tx))));
            ctx.persisters = Arc::new(router);
            let item: Arc<dyn AnyItem> = Arc::new(ImmediateTestItem {
                id: "durable".into(),
                value: 9,
            });
            let builds = AtomicUsize::new(0);
            ctx.produce_dyn(&item, MEventType::SET, || {
                builds.fetch_add(1, Ordering::Relaxed);
                MEvent::set_from_value(item.entity_type(), item.to_value(), &ctx.host_id_str)
            })?;
            anyhow::ensure!(builds.load(Ordering::Relaxed) == 1);
            anyhow::ensure!(durable_rx.len() == 1);
            anyhow::ensure!(rx.len() == usize::from(accept));
            if accept {
                anyhow::ensure!(rx.recv()?.tx == durable_rx.recv()?.tx);
            }
        }
        Ok(())
    }

    #[test]
    fn event_sink_filter_defaults_to_unfiltered_delivery() -> anyhow::Result<()> {
        let (tx, rx) = flume::unbounded();
        let mut ctx = make_ctx();
        ctx.event_sink = Some(tx);
        let item: Arc<dyn AnyItem> = Arc::new(ImmediateTestItem {
            id: "default".into(),
            value: 1,
        });
        ctx.produce_set_dyn(&item)?;
        ctx.produce_del_dyn(&item)?;
        anyhow::ensure!(rx.len() == 2);
        Ok(())
    }

    #[derive(Clone, Copy)]
    enum ForwardMutation {
        Set,
        Replace,
    }

    struct ForwardingPersister {
        destination: MykoServerContext,
        mutation: ForwardMutation,
    }

    impl Persister for ForwardingPersister {
        fn persist(&self, _event: MEvent) -> Result<(), PersistError> {
            let item = ImmediateTestItem {
                id: "forwarded".into(),
                value: 2,
            };
            match self.mutation {
                ForwardMutation::Set => self.destination.set(&item),
                ForwardMutation::Replace => {
                    let item: Arc<dyn AnyItem> = Arc::new(item);
                    self.destination.replace_batch_any([item], [])
                }
            }
        }
    }

    fn nested_server_mutation(mutation: ForwardMutation) {
        let _serial = scheduler_test_serial();
        let destination = make_ctx();
        let registry = Arc::new(StoreRegistry::new());
        let mut persister = PersisterRouter::default();
        persister.set_default(Some(Arc::new(ForwardingPersister {
            destination: destination.clone(),
            mutation,
        })));
        let source = MykoServerContext::new(
            Uuid::new_v4(),
            registry.clone(),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(persister),
            Arc::new(SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        );
        assert!(
            source
                .replace_batch_any([immediate_item("source", 1)], [])
                .is_ok()
        );
        let destination_items = destination.registry.get_or_create("ImmediateTestItem");
        assert!(
            destination_items
                .get(&Arc::from("forwarded"))
                .materialize()
                .get()
                .is_some(),
            "nested mutation must reach its destination server"
        );
        let source_items = registry.get_or_create("ImmediateTestItem");
        assert!(
            source_items
                .get(&Arc::from("source"))
                .materialize()
                .get()
                .is_some()
        );
        assert!(
            source_items
                .get(&Arc::from("forwarded"))
                .materialize()
                .get()
                .is_none(),
            "a foreign server's mutation must not enter the source queue"
        );
        assert_eq!(source.causal_diagnostics().roots, 1);
    }

    #[test]
    fn nested_server_set_uses_destination_causal_queue() {
        nested_server_mutation(ForwardMutation::Set);
    }

    #[test]
    fn nested_server_replace_uses_destination_causal_queue() {
        nested_server_mutation(ForwardMutation::Replace);
    }

    fn immediate_item(id: &str, value: i32) -> Arc<dyn AnyItem> {
        Arc::new(ImmediateTestItem {
            id: Arc::from(id),
            value,
        })
    }

    #[test]
    fn reactive_writes_keep_their_server_context() {
        let _serial = scheduler_test_serial();
        for replace in [false, true] {
            let source = make_ctx();
            let receiver = Arc::new(make_ctx());
            let store = source.registry.get_or_create("ImmediateTestItem");
            let fired = Arc::new(AtomicBool::new(false));
            let fired_callback = fired.clone();
            let receiver_callback = receiver.clone();
            let source_callback = store.clone();
            let _subscription = store.subscribe_keys(move |_| {
                if source_callback.snapshot().is_empty()
                    || fired_callback.swap(true, Ordering::SeqCst)
                {
                    return;
                }
                let item = ImmediateTestItem {
                    id: Arc::from("receiver"),
                    value: 2,
                };
                if replace {
                    let item_arc: Arc<dyn AnyItem> = Arc::new(item);
                    assert!(
                        receiver_callback.replace_batch_any([item_arc], []).is_ok(),
                        "receiver replacement"
                    );
                } else {
                    assert!(receiver_callback.set(&item).is_ok(), "receiver write");
                }
            });
            assert!(
                source
                    .replace_batch_any([immediate_item("source", 1)], [],)
                    .is_ok(),
                "source replacement"
            );
            assert!(fired.load(Ordering::SeqCst));
            assert_eq!(
                store.snapshot().len(),
                1,
                "receiver data entered source store"
            );
            assert_eq!(
                receiver
                    .registry
                    .get("ImmediateTestItem")
                    .map_or(0, |store| store.snapshot().len()),
                1
            );
        }
    }

    #[test]
    fn cross_context_reentry_keeps_the_outer_causal_queue() {
        let _serial = scheduler_test_serial();
        let source = make_ctx();
        let receiver = Arc::new(make_ctx());
        let source_store = source.registry.get_or_create("ImmediateTestItem");
        let receiver_store = receiver.registry.get_or_create("ImmediateTestItem");
        let source_callback = source.clone();
        let receiver_snapshot = receiver_store.clone();
        let returned = Arc::new(AtomicBool::new(false));
        let returned_callback = returned.clone();
        let _receiver_subscription = receiver_store.subscribe_keys(move |_| {
            if receiver_snapshot.snapshot().is_empty()
                || returned_callback.swap(true, Ordering::SeqCst)
            {
                return;
            }
            assert!(
                source_callback
                    .set(&ImmediateTestItem {
                        id: Arc::from("returned"),
                        value: 3,
                    })
                    .is_ok(),
                "return to source context"
            );
        });
        let sent = Arc::new(AtomicBool::new(false));
        let source_snapshot = source_store.clone();
        let receiver_callback = receiver.clone();
        let _source_subscription = source_store.subscribe_keys(move |_| {
            if source_snapshot.snapshot().is_empty() || sent.swap(true, Ordering::SeqCst) {
                return;
            }
            assert!(
                receiver_callback
                    .replace_batch_any([immediate_item("receiver", 2)], [],)
                    .is_ok(),
                "nested receiver root"
            );
        });
        assert!(
            source
                .replace_batch_any([immediate_item("source", 1)], [],)
                .is_ok(),
            "outer source root"
        );
        assert!(returned.load(Ordering::SeqCst));
        assert_eq!(source_store.snapshot().len(), 2);
        assert_eq!(receiver_store.snapshot().len(), 1);
        assert_eq!(source.causal_diagnostics().roots, 1);
        assert_eq!(source.causal_diagnostics().derived_mutations, 1);
        assert_eq!(receiver.causal_diagnostics().roots, 1);
        assert_eq!(receiver.causal_diagnostics().derived_mutations, 0);
        assert!(super::CAUSAL_STATES.with(|states| states.borrow().is_empty()));
    }

    struct OrderingPersister {
        registry: Arc<StoreRegistry>,
        calls: AtomicUsize,
        all_after_reduce: AtomicBool,
        reactive_drained: Arc<AtomicBool>,
        all_before_reactive_drain: AtomicBool,
    }

    impl Persister for OrderingPersister {
        fn persist(&self, _event: MEvent) -> Result<(), PersistError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self
                .registry
                .get("ImmediateTestItem")
                .is_none_or(|store| store.snapshot().is_empty())
            {
                self.all_after_reduce.store(false, Ordering::Relaxed);
            }
            if self.reactive_drained.load(Ordering::Relaxed) {
                self.all_before_reactive_drain
                    .store(false, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    #[test]
    fn batch_reduces_before_persistence_and_before_reactive_drain() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let store = registry.get_or_create("ImmediateTestItem");
        let reactive_drained = Arc::new(AtomicBool::new(false));
        let drained_for_subscription = reactive_drained.clone();
        let _subscription = store.subscribe_keys(move |_| {
            drained_for_subscription.store(true, Ordering::Relaxed);
        });
        reactive_drained.store(false, Ordering::Relaxed);
        let persister = Arc::new(OrderingPersister {
            registry: registry.clone(),
            calls: AtomicUsize::new(0),
            all_after_reduce: AtomicBool::new(true),
            reactive_drained: reactive_drained.clone(),
            all_before_reactive_drain: AtomicBool::new(true),
        });
        let mut router = PersisterRouter::default();
        router.set_default(Some(persister.clone()));
        let ctx = MykoServerContext::new(
            Uuid::new_v4(),
            registry.clone(),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(router),
            Arc::new(SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        );
        let items = [
            ImmediateTestItem {
                id: "pre-reduce-1".into(),
                value: 1,
            },
            ImmediateTestItem {
                id: "pre-reduce-2".into(),
                value: 2,
            },
        ];

        assert!(ctx.batch_set(&items).is_ok());
        assert_eq!(persister.calls.load(Ordering::Relaxed), items.len());
        assert!(persister.all_after_reduce.load(Ordering::Relaxed));
        assert!(persister.all_before_reactive_drain.load(Ordering::Relaxed));
        assert!(reactive_drained.load(Ordering::Relaxed));
        assert_eq!(
            registry
                .get("ImmediateTestItem")
                .map_or(0, |store| store.snapshot().len()),
            items.len()
        );
    }

    #[test]
    fn transient_set_updates_live_state_without_persistence() {
        let _serial = scheduler_test_serial();
        let registry = Arc::new(StoreRegistry::new());
        let persister = Arc::new(OrderingPersister {
            registry: registry.clone(),
            calls: AtomicUsize::new(0),
            all_after_reduce: AtomicBool::new(true),
            reactive_drained: Arc::new(AtomicBool::new(false)),
            all_before_reactive_drain: AtomicBool::new(true),
        });
        let mut router = PersisterRouter::default();
        router.set_default(Some(persister.clone()));
        let ctx = MykoServerContext::new(
            Uuid::new_v4(),
            registry.clone(),
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(router),
            Arc::new(SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: None,
            },
        );

        assert!(
            ctx.set_transient(&ImmediateTestItem {
                id: "transient-1".into(),
                value: 9,
            })
            .is_ok()
        );

        assert_eq!(persister.calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            registry
                .get("ImmediateTestItem")
                .map_or(0, |store| store.snapshot().len()),
            1
        );
    }

    #[test]
    fn apply_event_batch_keeps_default_entities_immediate() {
        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let applied = ctx
            .apply_event_batch(vec![MEvent {
                item: json!({
                    "id": "immediate-1",
                    "value": 7,
                }),
                change_type: MEventType::SET,
                item_type: "ImmediateTestItem".into(),
                created_at: "2026-03-12T00:00:00Z".into(),
                tx: "tx-immediate".into(),
                source_id: Some("test".into()),
            }])
            .ok();

        assert_eq!(applied, Some(1));
        let store = ctx.registry.get_or_create("ImmediateTestItem");
        assert!(
            store
                .get(&Arc::<str>::from("immediate-1"))
                .materialize()
                .get()
                .is_some()
        );
    }

    #[test]
    fn apply_event_batch_buffers_opted_in_entities() {
        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let applied = ctx
            .apply_event_batch(vec![MEvent {
                item: json!({
                    "id": "buffered-1",
                    "value": 42,
                }),
                change_type: MEventType::SET,
                item_type: "BufferedTestItem".into(),
                created_at: "2026-03-12T00:00:00Z".into(),
                tx: "tx-buffered".into(),
                source_id: Some("test".into()),
            }])
            .ok();

        assert_eq!(applied, Some(1));
        let store = ctx.registry.get_or_create("BufferedTestItem");
        assert!(
            store
                .get(&Arc::<str>::from("buffered-1"))
                .materialize()
                .get()
                .is_none()
        );

        let flushed = ctx.flush_all_buffered_events();
        assert_eq!(flushed, 1);
        assert!(
            store
                .get(&Arc::<str>::from("buffered-1"))
                .materialize()
                .get()
                .is_some()
        );
    }

    #[test]
    #[ignore = "known loss without the process-wide write window (ac03eb4d reverted): when two threads write at \
                once the scheduler keeps one pending update per cell, so an intermediate value is replaced. The \
                fix belongs in hyphae (a writer's batch close must not return before its own operations have run)."]
    fn a_write_on_another_thread_waits_for_the_window_being_settled() {
        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let armed = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let slow_armed = armed.clone();
        let _slow = ctx
            .registry
            .get_or_create("BufferedTestItem")
            .subscribe_diffs(move |_| {
                if slow_armed.load(Ordering::Relaxed) {
                    let _ = entered_tx.send(());
                    let _ = release_rx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recv();
                }
            });
        // A row read by key is a value cell: the scheduler keeps one pending
        // update for it, so a second write before the first is delivered
        // replaces it.
        let delivered = Arc::new(AtomicUsize::new(0));
        let counter = delivered.clone();
        let counter_armed = armed.clone();
        let row = ctx
            .registry
            .get_or_create("ImmediateTestItem")
            .get(&Arc::<str>::from("row"))
            .materialize();
        let _fast = row.subscribe(move |_| {
            if counter_armed.load(Ordering::Relaxed) {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        });
        armed.store(true, Ordering::Relaxed);

        let slow_ctx = ctx.clone();
        let settling = std::thread::spawn(move || {
            slow_ctx.set_dyn(Arc::new(BufferedTestItem {
                id: "slow".into(),
                value: 0,
            }))
        });
        assert!(entered_rx.recv().is_ok(), "the slow subscriber never ran");

        let writer_ctx = ctx;
        let writer_delivered = delivered.clone();
        let writer = std::thread::spawn(move || {
            (1..=2)
                .map(|value| {
                    let written = writer_ctx.set_dyn(Arc::new(ImmediateTestItem {
                        id: "row".into(),
                        value,
                    }));
                    (written.is_ok(), writer_delivered.load(Ordering::Relaxed))
                })
                .collect::<Vec<_>>()
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(release_tx.send(()).is_ok());
        assert!(settling.join().is_ok_and(|written| written.is_ok()));
        let seen_at_return = writer.join().unwrap_or_default();

        assert_eq!(
            delivered.load(Ordering::Relaxed),
            2,
            "a write was merged into the next one while another thread was settling"
        );
        assert_eq!(
            seen_at_return,
            vec![(true, 1), (true, 2)],
            "each write must be delivered by the time its call returns"
        );
    }

    #[test]
    fn a_subscriber_on_the_wave_pool_can_write() {
        struct RestoreThreshold;
        impl Drop for RestoreThreshold {
            fn drop(&mut self) {
                hyphae::scheduler::set_wave_threshold(256);
            }
        }
        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let armed = Arc::new(AtomicBool::new(false));
        let writer_armed = armed.clone();
        let writer_ctx = ctx.clone();
        let _relay = ctx
            .registry
            .get_or_create("BufferedTestItem")
            .subscribe_diffs(move |_| {
                if writer_armed.swap(false, Ordering::Relaxed) {
                    let _ = writer_ctx.set_dyn(Arc::new(ImmediateTestItem {
                        id: "relayed".into(),
                        value: 1,
                    }));
                }
            });
        armed.store(true, Ordering::Relaxed);
        // Every wave now runs on hyphae's pool while this write holds the
        // window and waits for it.
        hyphae::scheduler::set_wave_threshold(1);
        let _restore = RestoreThreshold;

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let write_ctx = ctx.clone();
        std::thread::spawn(move || {
            let written = write_ctx.set_dyn(Arc::new(BufferedTestItem {
                id: "source".into(),
                value: 0,
            }));
            let _ = done_tx.send(written.is_ok());
        });

        assert_eq!(
            done_rx.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(true),
            "a write from a pool thread waited for the window its own drain holds"
        );
        assert!(
            ctx.registry
                .get_or_create("ImmediateTestItem")
                .get(&Arc::<str>::from("relayed"))
                .materialize()
                .get()
                .is_some()
        );
    }

    #[test]
    fn apply_event_batch_skips_a_set_equal_to_the_stored_row() {
        fn event(value: i32) -> MEvent {
            MEvent {
                item: json!({ "id": "row", "value": value }),
                change_type: MEventType::SET,
                item_type: "ImmediateTestItem".into(),
                created_at: "2026-03-12T00:00:00Z".into(),
                tx: "tx-resend".into(),
                source_id: Some("test".into()),
            }
        }
        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        assert_eq!(ctx.apply_event_batch(vec![event(1)]).ok(), Some(1));
        let row = ctx
            .registry
            .get_or_create("ImmediateTestItem")
            .get(&Arc::<str>::from("row"))
            .materialize();
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = seen.clone();
        let _guard = row.subscribe(move |signal| {
            if let hyphae::Signal::Value(_) = signal {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let initial = seen.load(std::sync::atomic::Ordering::SeqCst);

        assert_eq!(
            ctx.apply_event_batch(vec![event(1), event(1)]).ok(),
            Some(0),
            "a re-sent unchanged row writes nothing"
        );
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), initial);

        assert_eq!(ctx.apply_event_batch(vec![event(2)]).ok(), Some(1));
        assert_eq!(
            seen.load(std::sync::atomic::Ordering::SeqCst),
            initial + 1,
            "a changed row is still written"
        );
    }

    #[test]
    fn apply_event_batch_judges_unchanged_against_earlier_events_of_the_batch() {
        fn event(value: i32, change_type: MEventType) -> MEvent {
            MEvent {
                item: json!({ "id": "row", "value": value }),
                change_type,
                item_type: "ImmediateTestItem".into(),
                created_at: "2026-03-12T00:00:00Z".into(),
                tx: "tx-toggle".into(),
                source_id: Some("test".into()),
            }
        }
        fn stored(ctx: &MykoServerContext) -> Option<i32> {
            ctx.registry
                .get_or_create("ImmediateTestItem")
                .get(&Arc::<str>::from("row"))
                .materialize()
                .get()
                .as_ref()
                .as_ref()
                .and_then(|item| {
                    item.as_any()
                        .downcast_ref::<ImmediateTestItem>()
                        .map(|typed| typed.value)
                })
        }
        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        assert_eq!(
            ctx.apply_event_batch(vec![event(1, MEventType::SET)]).ok(),
            Some(1)
        );

        let applied = ctx
            .apply_event_batch(vec![event(2, MEventType::SET), event(1, MEventType::SET)])
            .ok();
        assert_eq!(
            applied,
            Some(2),
            "the return to the stored value is a change"
        );
        assert_eq!(stored(&ctx), Some(1), "the row ends at the last value sent");

        let applied = ctx
            .apply_event_batch(vec![event(1, MEventType::DEL), event(1, MEventType::SET)])
            .ok();
        assert_eq!(
            applied,
            Some(2),
            "a SET after a DEL in the batch restores the row"
        );
        assert_eq!(stored(&ctx), Some(1));

        let applied = ctx
            .apply_event_batch(vec![event(3, MEventType::SET), event(3, MEventType::SET)])
            .ok();
        assert_eq!(
            applied,
            Some(1),
            "a repeat of the value just sent still writes nothing"
        );
        assert_eq!(stored(&ctx), Some(3));
    }

    #[test]
    fn apply_event_batch_applies_events_of_one_key_in_order() {
        fn event(id: &str, value: i32, change_type: MEventType) -> MEvent {
            MEvent {
                item: json!({ "id": id, "value": value }),
                change_type,
                item_type: "ImmediateTestItem".into(),
                created_at: "2026-03-12T00:00:00Z".into(),
                tx: "tx-burst".into(),
                source_id: Some("test".into()),
            }
        }
        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let store = ctx.registry.get_or_create("ImmediateTestItem");
        let row = store.get(&Arc::<str>::from("row")).materialize();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_by_subscriber = seen.clone();
        let _guard = row.subscribe(move |signal| {
            if let hyphae::Signal::Value(item) = signal {
                let value = item.as_ref().as_ref().and_then(|item| {
                    item.as_any()
                        .downcast_ref::<ImmediateTestItem>()
                        .map(|typed| typed.value)
                });
                seen_by_subscriber
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(value);
            }
        });
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        let applied = ctx
            .apply_event_batch(vec![
                event("row", 1, MEventType::SET),
                event("other", 1, MEventType::SET),
                event("row", 2, MEventType::SET),
                event("row", 2, MEventType::DEL),
                event("row", 3, MEventType::SET),
            ])
            .ok();

        assert_eq!(applied, Some(5));
        assert_eq!(
            *seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![Some(1), Some(2), None, Some(3)],
            "every event of the key must reach its subscriber, in the order sent"
        );
        assert!(
            store
                .get(&Arc::<str>::from("other"))
                .materialize()
                .get()
                .is_some()
        );
    }

    #[test]
    fn apply_event_batch_delivers_both_diffs_for_mixed_set_and_del_same_type() {
        // Regression test for the hazard documented on `emit` in
        // `apply_event_batch_immediate`: CellMap's `diffs_cell` coalesces
        // last-write-wins like any other cell under `hyphae::batch`, so a
        // single shared batch window across the SET and DEL groups would
        // silently drop whichever of the two diffs isn't last. Each
        // `emit_grouped` call now opens its own batch window instead, so a
        // wire batch mixing a SET and a DEL of the *same* entity type must
        // still deliver both diffs to subscribers.
        let _serial = scheduler_test_serial();
        let ctx = make_ctx();

        assert!(
            ctx.apply_event_batch(vec![MEvent {
                item: json!({ "id": "old-1", "value": 1 }),
                change_type: MEventType::SET,
                item_type: "ImmediateTestItem".into(),
                created_at: "2026-03-12T00:00:00Z".into(),
                tx: "tx-seed".into(),
                source_id: Some("test".into()),
            }])
            .is_ok()
        );

        let store = ctx.registry.get_or_create("ImmediateTestItem");
        let diffs_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let diffs_seen_for_closure = diffs_seen.clone();
        let _guard = store.subscribe_diffs(move |diff| {
            diffs_seen_for_closure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("{diff:?}"));
        });
        // subscribe_diffs replays the current snapshot synchronously on
        // subscribe -- drop that so only diffs from the batch below count.
        diffs_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        let applied = ctx
            .apply_event_batch(vec![
                MEvent {
                    item: json!({ "id": "new-1", "value": 2 }),
                    change_type: MEventType::SET,
                    item_type: "ImmediateTestItem".into(),
                    created_at: "2026-03-12T00:00:01Z".into(),
                    tx: "tx-mixed".into(),
                    source_id: Some("test".into()),
                },
                MEvent {
                    item: json!({ "id": "old-1", "value": 1 }),
                    change_type: MEventType::DEL,
                    item_type: "ImmediateTestItem".into(),
                    created_at: "2026-03-12T00:00:01Z".into(),
                    tx: "tx-mixed".into(),
                    source_id: Some("test".into()),
                },
            ])
            .ok();

        assert_eq!(applied, Some(2));
        assert!(
            store
                .get(&Arc::<str>::from("new-1"))
                .materialize()
                .get()
                .is_some()
        );
        assert!(
            store
                .get(&Arc::<str>::from("old-1"))
                .materialize()
                .get()
                .is_none()
        );

        let seen = diffs_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            seen.len(),
            2,
            "both the SET and DEL diffs must reach subscribers, not just the last one: {:?}",
            *seen
        );
        drop(seen);
    }

    #[crate::myko_view(crate::entities::client::Client)]
    struct CallerScopedClientView {}

    #[test]
    fn qualified_view_path_uses_canonical_item_name() {
        assert_eq!(
            <CallerScopedClientView as crate::prelude::ViewItemType>::view_item_type_static()
                .as_ref(),
            "Client"
        );
    }

    impl crate::view::ViewHandler for CallerScopedClientView {
        fn request_cache_scope() -> crate::request::RequestCacheScope {
            crate::request::RequestCacheScope::PerClient
        }

        fn build_cell(
            ctx: crate::view::ViewBuildArgs<Self>,
        ) -> impl crate::hyphae::MapQuery<Key = Arc<str>, Value = Arc<Self::Item>> {
            use crate::{
                core::capability::RequestScoped,
                entities::{client::ClientId, server::ServerId},
                hyphae::CellMap,
            };

            let client_id = Arc::<str>::from(ctx.view_context.client_id().unwrap_or("server"));
            let rows = CellMap::new();
            rows.insert(
                client_id.clone(),
                Arc::new(crate::entities::client::Client {
                    id: ClientId::from(client_id),
                    server_id: ServerId::from(Arc::<str>::from(
                        ctx.view_context.host_id().to_string(),
                    )),
                    address: None,
                    windback: None,
                }),
            );
            rows.lock()
        }
    }

    fn request_for(
        host_id: Uuid,
        tx: &str,
        client_id: Option<&str>,
    ) -> Arc<crate::request::RequestContext> {
        Arc::new(client_id.map_or_else(
            || crate::request::RequestContext::internal(Arc::<str>::from(tx), host_id, "test"),
            |client_id| {
                crate::request::RequestContext::from_client(
                    Arc::<str>::from(tx),
                    Arc::<str>::from(client_id),
                    host_id,
                )
            },
        ))
    }

    #[test]
    fn request_scoped_view_cache_partitions_callers_but_not_transactions() {
        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let first = ctx.view(
            CallerScopedClientView {},
            request_for(ctx.host_id, "tx-a-1", Some("client-a")),
        );
        let same_caller = ctx.view(
            CallerScopedClientView {},
            request_for(ctx.host_id, "tx-a-2", Some("client-a")),
        );
        assert_eq!(
            ctx.view_cache_len(),
            1,
            "transaction IDs must not split a caller cache"
        );
        assert!(
            same_caller
                .get_value(&Arc::<str>::from("client-a"))
                .is_some()
        );

        let other_caller = ctx.view(
            CallerScopedClientView {},
            request_for(ctx.host_id, "tx-b", Some("client-b")),
        );
        assert_eq!(ctx.view_cache_len(), 2);
        assert!(
            other_caller
                .get_value(&Arc::<str>::from("client-b"))
                .is_some()
        );
        assert!(
            other_caller
                .get_value(&Arc::<str>::from("client-a"))
                .is_none()
        );

        let server = ctx.view(
            CallerScopedClientView {},
            request_for(ctx.host_id, "tx-server", None),
        );
        assert_eq!(
            ctx.view_cache_len(),
            3,
            "internal callers need their own cache scope"
        );
        assert!(server.get_value(&Arc::<str>::from("server")).is_some());
        assert!(first.get_value(&Arc::<str>::from("server")).is_none());
    }

    #[test]
    fn context_free_handlers_remain_shared_across_callers() {
        use crate::entities::client::{ClientId, ClientStatus, ConnectedClients};

        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let first = request_for(ctx.host_id, "tx-a", Some("client-a"));
        let second = request_for(ctx.host_id, "tx-b", Some("client-b"));

        let first_view = ctx.view(ConnectedClients {}, first.clone());
        let second_view = ctx.view(ConnectedClients {}, second.clone());
        assert_eq!(ctx.view_cache_len(), 1);
        assert_eq!(
            first_view.len().materialize().get(),
            second_view.len().materialize().get()
        );

        let report = ClientStatus {
            client_id: ClientId::from(Arc::<str>::from("unconnected-client")),
        };
        let first_report = ctx.report(report.clone(), first);
        let second_report = ctx.report(report, second);
        assert_eq!(ctx.report_cache_len(), 1);
        assert_eq!(first_report.get(), second_report.get());
    }

    #[test]
    fn request_scoped_report_cache_partitions_callers_but_not_transactions() {
        use crate::{
            entities::{
                client::{Client, ClientId, WindbackStatus},
                server::ServerId,
            },
            request::RequestContext,
        };

        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let clients = ctx.registry.get_or_create(Client::ENTITY_NAME_STATIC);
        for (id, windback) in [
            ("client-a", "2026-01-01T00:00:00Z"),
            ("client-b", "2026-02-01T00:00:00Z"),
        ] {
            let client: Arc<dyn AnyItem> = Arc::new(Client {
                id: ClientId::from(Arc::<str>::from(id)),
                server_id: ServerId::from(Arc::<str>::from(ctx.host_id.to_string())),
                address: None,
                windback: Some(Arc::<str>::from(windback)),
            });
            clients.insert(Arc::<str>::from(id), client);
        }

        let first = ctx.report(
            WindbackStatus {},
            request_for(ctx.host_id, "tx-a-1", Some("client-a")),
        );
        let same_caller = ctx.report(
            WindbackStatus {},
            request_for(ctx.host_id, "tx-a-2", Some("client-a")),
        );
        assert_eq!(
            ctx.report_cache_len(),
            1,
            "transaction IDs must not split a caller cache"
        );
        assert_eq!(
            first.get().windback.as_deref(),
            Some("2026-01-01T00:00:00Z")
        );
        assert_eq!(
            same_caller.get().windback.as_deref(),
            Some("2026-01-01T00:00:00Z")
        );

        let other_caller = ctx.report(
            WindbackStatus {},
            request_for(ctx.host_id, "tx-b", Some("client-b")),
        );
        assert_eq!(ctx.report_cache_len(), 2);
        assert_eq!(
            other_caller.get().windback.as_deref(),
            Some("2026-02-01T00:00:00Z")
        );

        let server = ctx.report(
            WindbackStatus {},
            Arc::new(RequestContext::internal(
                Arc::<str>::from("tx-server"),
                ctx.host_id,
                "test",
            )),
        );
        assert_eq!(
            ctx.report_cache_len(),
            3,
            "internal callers need their own cache scope"
        );
        assert_eq!(server.get().windback, None);
    }

    #[test]
    fn compute_gates_does_not_leak_after_cache_populates() {
        // compute_gates only exists to dedupe concurrent first-computation
        // (see the comment on the removal call in query_map_untyped); once
        // the corresponding cache entry lands, the gate must not linger —
        // otherwise every distinct (kind, id, param-hash) ever computed
        // leaves a permanent entry, unbounded over the process lifetime.
        use crate::{entities::server::GetPeerServers, request::RequestContext};

        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let request = Arc::new(RequestContext::internal(
            Arc::<str>::from(Uuid::new_v4().to_string()),
            ctx.host_id,
            "test",
        ));

        // First call: cache miss — populates compute_gates transiently, then
        // must remove it once query_cache is populated.
        let _ = ctx.query_map_untyped(GetPeerServers {}, request.clone());
        assert!(
            ctx.compute_gates.is_empty(),
            "compute_gates must be empty once the query cache is populated, got {:?}",
            ctx.compute_gates
        );

        // Second call: cache hit on the fast path — must not touch
        // compute_gates at all.
        let _ = ctx.query_map_untyped(GetPeerServers {}, request);
        assert!(ctx.compute_gates.is_empty());
    }

    struct ClientStatusTestWriter;

    impl crate::server::WsWriter for ClientStatusTestWriter {
        fn send(&self, _msg: crate::wire::MykoMessage) {}

        fn send_serialized_command(
            &self,
            _tx: Arc<str>,
            _command_id: String,
            _payload: crate::wire::EncodedCommandMessage,
        ) {
        }
    }

    #[test]
    fn client_liveness_uses_live_writer_registry_not_replayed_entity() {
        use crate::{
            entities::{
                client::{Client, ClientId, ClientStatus, ConnectedClients},
                server::ServerId,
            },
            request::RequestContext,
            server::client_registry,
        };

        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let client_id: Arc<str> = format!("replayed-client-{}", Uuid::new_v4()).into();
        let stale_client = Arc::new(Client {
            id: ClientId::from(client_id.clone()),
            server_id: ServerId::from(Arc::<str>::from(ctx.host_id.to_string())),
            address: None,
            windback: None,
        });
        let stale_item: Arc<dyn AnyItem> = stale_client;
        let client_store = ctx.registry.get_or_create(Client::ENTITY_NAME_STATIC);
        client_store.insert(client_id.clone(), stale_item);

        let request = Arc::new(RequestContext::internal(
            Arc::<str>::from(Uuid::new_v4().to_string()),
            ctx.host_id,
            "test",
        ));
        let status = ctx.report(
            ClientStatus {
                client_id: ClientId::from(client_id.clone()),
            },
            request.clone(),
        );
        let connected_clients = ctx.view(ConnectedClients {}, request.clone());

        assert!(!status.get().online, "replayed entity is not a live client");
        assert!(
            connected_clients.get_value(&client_id).is_none(),
            "replayed entity is absent from connected clients"
        );

        let registry = client_registry();
        registry.register(client_id.clone(), Arc::new(ClientStatusTestWriter));
        assert!(
            status.get().online,
            "registered writer makes the client live"
        );
        assert!(
            connected_clients.get_value(&client_id).is_some(),
            "registered writer adds the client to the connected view"
        );

        registry.unregister(&client_id);
        assert!(
            !status.get().online,
            "unregistering the writer makes the client offline"
        );
        assert!(
            connected_clients.get_value(&client_id).is_none(),
            "unregistering the writer removes the client from the connected view"
        );
        assert!(
            client_store.get_value(&client_id).is_some(),
            "the stale entity remains, proving it is not the liveness source"
        );

        let bare_id: Arc<str> = format!("bare-client-{}", Uuid::new_v4()).into();
        registry.register(bare_id.clone(), Arc::new(ClientStatusTestWriter));
        let bare_status = ctx.report(
            ClientStatus {
                client_id: ClientId::from(bare_id.clone()),
            },
            request,
        );
        assert!(bare_status.get().online);
        assert!(connected_clients.get_value(&bare_id).is_none());
        registry.unregister(&bare_id);
        assert!(!bare_status.get().online);
    }

    #[test]
    fn compute_gates_does_not_leak_after_report_cache_populates() {
        // Same invariant as compute_gates_does_not_leak_after_cache_populates,
        // exercised through the report() call site's independent gate-removal
        // (a separate line, since it inserts into report_cache instead of
        // query_cache — verified both were fixed, not just the query one).
        use crate::{
            entities::client::{ClientId, ClientStatus},
            request::RequestContext,
        };

        let _serial = scheduler_test_serial();
        let ctx = make_ctx();
        let request = Arc::new(RequestContext::internal(
            Arc::<str>::from(Uuid::new_v4().to_string()),
            ctx.host_id,
            "test",
        ));

        let report = ClientStatus {
            client_id: ClientId::from(Arc::<str>::from("test-client")),
        };
        let _ = ctx.report(report.clone(), request.clone());
        assert!(
            ctx.compute_gates.is_empty(),
            "compute_gates must be empty once the report cache is populated, got {:?}",
            ctx.compute_gates
        );

        let _ = ctx.report(report, request);
        assert!(ctx.compute_gates.is_empty());
    }

    #[test]
    fn operation_scopes_isolate_servers_threads_and_restore_on_unwind() {
        let ctx = make_ctx();
        let clone = ctx.clone();
        let other = make_ctx();
        let provenance = super::super::OperationProvenance {
            request_tx: "request".into(),
            actor_user_id: None,
            undo_of_tx: None,
            unverified_client_id: None,
            command_id: "test".into(),
            lineage: Vec::new(),
        };
        {
            let _scope = ctx.operation_scope(provenance.clone());
            assert_eq!(clone.current_provenance(), Some(provenance.clone()));
            assert_eq!(other.current_provenance(), None);
            std::thread::scope(|scope| {
                let result = scope.spawn(|| ctx.current_provenance()).join();
                assert!(matches!(result, Ok(None)));
            });
            {
                let _unknown = ctx.restore_operation(None);
                assert_eq!(ctx.current_provenance(), None);
            }
            assert_eq!(ctx.current_provenance(), Some(provenance.clone()));
        }
        assert_eq!(ctx.current_provenance(), None);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _scope = ctx.operation_scope(provenance);
            std::panic::resume_unwind(Box::new(()));
        }));
        assert!(result.is_err());
        assert_eq!(ctx.current_provenance(), None);
    }

    #[test]
    fn operation_envelope_propagates_command_transaction() {
        let ctx = make_ctx();
        let provenance = super::super::OperationProvenance {
            request_tx: "caller-request".into(),
            actor_user_id: None,
            undo_of_tx: None,
            unverified_client_id: None,
            command_id: "test".into(),
            lineage: Vec::new(),
        };
        let mut event = MEvent::set_from_value(
            "ImmediateTestItem",
            serde_json::json!({"id": "one", "value": 1}),
            "source",
        );
        event.tx = "existing-event-transaction".into();
        assert_eq!(ctx.event_record(event.clone()).event, event);
        let _scope = ctx.operation_scope(provenance.clone());
        let record = ctx.event_record(event.clone());
        event.tx = provenance.request_tx.clone();
        assert_eq!(record.event, event);
        assert_eq!(record.provenance, Some(provenance));
    }

    /// A write looks whether its row is new in its partition, and holds the
    /// row only then. Somebody else can remove the row in between. The write
    /// is then one that brings a row to a partition, and an undo that looks
    /// for the row elsewhere has to keep it out. So it looks once more when it
    /// holds the row.
    #[test]
    #[allow(clippy::expect_used, reason = "the partition was opened just before")]
    fn a_write_whose_row_went_before_it_held_the_row_is_an_arrival() {
        use crate::server::{
            PartitionKey,
            partition::testing::{roomed, rooms},
        };
        let root = rooms();
        let a = root.partition(&PartitionKey::new("a")).expect("it is open");
        // An undo keeps the arrivals, so it waits for a write that holds them.
        let waits = |held: super::Held<'_>| {
            std::thread::scope(|scope| {
                let undo = scope.spawn(|| drop(root.registry.keep_arrivals()));
                std::thread::sleep(std::time::Duration::from_millis(50));
                let waits = !undo.is_finished();
                drop(held);
                waits
            })
        };
        // As with a store that takes a write first: a write holds its rows.
        a.registry.share_with_peers();
        let row = roomed("x", "a");
        let store = a.registry.get_or_create(row.entity_type());
        store.insert_many(vec![(row.id(), Arc::clone(&row))]);
        let update = std::slice::from_ref(&row);
        assert!(!waits(a.hold_replacement(update, &[])));

        let (holds, is_held) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let held = a.registry.hold_rows(std::iter::once(&row));
                assert!(holds.send(()).is_ok());
                std::thread::sleep(std::time::Duration::from_millis(100));
                store.remove(&row.id());
                drop(held);
            });
            assert!(is_held.recv().is_ok());
            assert!(waits(a.hold_replacement(update, &[])));
        });
    }
}
