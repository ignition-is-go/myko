//! Myko server runtime — WebSocket, durable event backends, peer federation.
//!
//! This crate contains the tokio-dependent parts of the Myko server:
//! - `MykoServer` — server lifecycle (durable catch-up init, WS accept loop)
//! - `postgres` — `PostgreSQL` producer/consumer (event-table + LISTEN/NOTIFY)
//! - `ws_handler` — WebSocket connection handling
//! - `peer_registry` — federation with other servers
//! - `mcp` — Model Context Protocol server
//!
//! Tokio-free server types (`MykoServerContext`, `HandlerRegistry`, etc.) live in `myko::server`.

mod blocking_work;
mod delivery_diagnostics;
mod gateway_access;
mod inbound_events;
mod outbound_queue;
mod saga_progress;
mod subscription_authorization;
mod time_limits;
mod view_sampling;
mod ws_liveness;

pub mod mcp;
pub mod peer_persister;
pub mod peer_registry;
pub mod postgres;
pub mod router;
pub mod server_ownership;
pub mod telemetry;
pub mod ws_handler;
pub mod ws_timing;

// Re-export all tokio-free server types from myko
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::StreamExt;
pub use gateway_access::GatewayAccess;
pub use myko::server::*;
use myko::{
    client::MykoClient,
    command::CommandContext,
    request::RequestContext,
    saga::SagaRegistration,
    search::SearchIndex,
    store::StoreRegistry,
    wire::{MEvent, MEventType},
};
pub use peer_persister::PeerPersister;
pub use server_ownership::ServerOwnershipManager;
use uuid::Uuid;

const CACHE_SWEEP_INTERVAL: Duration = Duration::from_mins(1);
/// How long the thread that shows the rows of other nodes waits for some
/// before it looks whether the server is still there.
const PEER_ROWS_WAIT: Duration = Duration::from_millis(200);

struct SagaChannel {
    tx: flume::Sender<MEvent>,
    entity_type: &'static str,
    change_type: myko::event::MEventType,
    peer_rows: bool,
}

use crate::postgres::{
    PostgresConfig, PostgresConsumer, PostgresHistoryReplayProvider, PostgresHistoryStore,
    PostgresProducer, PostgresProducerHandle, SagaCursorSetup, postgres_catch_up_timeout_from_env,
};

/// Cell-based Myko server configuration.
#[derive(Clone)]
pub struct MykoServerConfig {
    /// Address to bind the WebSocket server
    pub bind_addr: SocketAddr,
    /// Disable Nagle's algorithm (set `TCP_NODELAY`) on accepted connections.
    /// Myko's traffic is small, frequent, latency-sensitive messages (e.g.
    /// ~60Hz pulses); with Nagle on, TCP coalesces successive small writes
    /// into fewer segments that arrive together, so an even send cadence is
    /// delivered as bursts. Defaults to `true`.
    pub tcp_nodelay: bool,
    /// Optional Postgres configuration for event persistence/distribution
    pub postgres: Option<PostgresConfig>,
    /// Server host ID (auto-generated if not provided)
    pub host_id: Option<Uuid>,
    /// Optional peer registry configuration for federation
    pub peer_registry: Option<peer_registry::PeerRegistryConfig>,
    /// Default persister override
    pub default_persister: Option<Arc<dyn Persister>>,
    /// Per-entity persister overrides keyed by entity type name
    pub persister_overrides: HashMap<String, Arc<dyn Persister>>,
    /// Optional pre-constructed peer-client map. When provided, it will be
    /// used as-is (so any `PeerPersister` built against the same `Arc`
    /// shares the live map). If `None`, the server creates its own.
    pub peer_clients: Option<Arc<dashmap::DashMap<Arc<str>, Arc<MykoClient>>>>,
}

/// Builder for creating a `MykoServer`.
#[derive(Default)]
pub struct MykoServerBuilder {
    auth_provider: Option<Arc<myko_auth::MykoAuthProvider>>,
    bind_addr: Option<SocketAddr>,
    websocket_path: Option<String>,
    mcp_path: Option<String>,
    tcp_nodelay: Option<bool>,
    host_id: Option<Uuid>,
    postgres: Option<PostgresConfig>,
    peer_registry: Option<peer_registry::PeerRegistryConfig>,
    default_persister: Option<Arc<dyn Persister>>,
    persister_overrides: HashMap<String, Arc<dyn Persister>>,
    /// Optional pre-constructed peer-client map — useful when a
    /// `PeerPersister` must reference the same map the server will use.
    /// Defaults to a fresh empty map if not provided.
    peer_clients: Option<Arc<dashmap::DashMap<Arc<str>, Arc<MykoClient>>>>,
    after_init: Option<AfterInitCallback>,
    auth_start: Option<Box<dyn MykoServerAuth>>,
    /// Optional MCP `ServerInfo`. Defaults to `ServerInfo::default()` if not
    /// set; binaries override this to advertise their own name / version /
    /// instructions on the `/myko/mcp` endpoint.
    server_info: Option<mcp::dispatch::ServerInfo>,
    history_replay: Option<Arc<dyn myko::server::HistoryReplayProvider>>,
    partitions: Option<myko::server::PartitionSchema>,
    saga_cursor: Option<String>,
    store: Option<Arc<dyn DurableStore>>,
    network: Option<Box<dyn myko::server::Network>>,
    allowed_origins: AllowedOrigins,
}

type AfterInitCallback =
    Box<dyn FnOnce(&MykoServer) -> Result<(), Box<dyn std::error::Error + Send + Sync>> + Send>;

impl MykoServerBuilder {
    /// Create a new server builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply app-owned authentication and authorization to every external transport.
    /// Accepts a provider or an optional provider for conditional configuration.
    #[must_use]
    pub fn with_auth_provider(
        mut self,
        provider: impl Into<Option<Arc<myko_auth::MykoAuthProvider>>>,
    ) -> Self {
        self.auth_provider = provider.into();
        self
    }

    /// Apply `auth`'s provider to every external transport and start `auth`
    /// with the server; see [`MykoServerAuth`]. Replaces any provider set with
    /// [`with_auth_provider`](Self::with_auth_provider).
    #[must_use]
    pub fn with_auth(mut self, auth: impl MykoServerAuth) -> Self {
        self.auth_provider = auth.provider();
        self.auth_start = Some(Box::new(auth));
        self
    }

    /// Set the WebSocket bind address.
    #[must_use]
    pub const fn with_bind_addr(mut self, addr: SocketAddr) -> Self {
        self.bind_addr = Some(addr);
        self
    }

    /// Set the Myko WebSocket URL path, overriding `MYKO_WS_PATH`.
    /// Without either override, defaults to `/myko`.
    /// Paths must start with a single `/` and contain no query, fragment, or whitespace.
    /// Invalid or colliding paths return an error when starting the server.
    ///
    /// ```no_run
    /// let server = myko_server::MykoServer::builder()
    ///     .with_websocket_path("/control/ws")
    ///     .with_mcp_path("/control/mcp")
    ///     .build();
    /// ```
    #[must_use]
    pub fn with_websocket_path(mut self, path: impl Into<String>) -> Self {
        self.websocket_path = Some(path.into());
        self
    }

    /// Set the MCP URL path for POST, WebSocket, SSE, and status requests.
    /// Overrides `MYKO_MCP_PATH`. Without either override, defaults to `/myko/mcp`.
    /// Must differ from the Myko WebSocket path.
    #[must_use]
    pub fn with_mcp_path(mut self, path: impl Into<String>) -> Self {
        self.mcp_path = Some(path.into());
        self
    }

    /// Answer the web pages of these origins, besides the server's own and
    /// those an operator lists in `MYKO_ALLOWED_ORIGINS`.
    ///
    /// For a service that reads the list from its own configuration. A service
    /// that calls nothing here still gets the check and the operator's list.
    #[must_use]
    pub fn with_allowed_origins(mut self, origins: AllowedOrigins) -> Self {
        self.allowed_origins = origins;
        self
    }

    /// Set whether to disable Nagle's algorithm (`TCP_NODELAY`) on accepted
    /// connections. Defaults to `true` (Nagle off) — recommended for myko's
    /// small, frequent, latency-sensitive messages so an even send cadence
    /// isn't delivered as coalesced bursts.
    #[must_use]
    pub const fn with_tcp_nodelay(mut self, enabled: bool) -> Self {
        self.tcp_nodelay = Some(enabled);
        self
    }

    /// Set the server host ID (auto-generated if not set).
    ///
    /// Events this server writes carry the id, and tailing a shared log skips
    /// events under it as already applied. One is applied again when another
    /// host's row for the same item was read between writing it and reading it
    /// back, so the item ends in log order. A restart may reuse the id: startup
    /// loads the rows an earlier run wrote under it. Two servers running at
    /// once under one id skip each other's events.
    #[must_use]
    pub const fn with_host_id(mut self, id: Uuid) -> Self {
        self.host_id = Some(id);
        self
    }

    /// Resume this service's sagas where the service left off on the shared
    /// Postgres log. `service` names the service, not the process: keep it the
    /// same across restarts, and give every process of one service the same
    /// name. It is independent of the host ID, which stays unique per process.
    ///
    /// The server keeps a durable cursor for `service`: the highest log id
    /// its sagas have handled, plus the ids below it whose rows had not
    /// committed yet. It moves only once every saga has handled the events it
    /// covers and the server's own writes are committed. At startup, every
    /// row committed after the cursor is handed to the sagas, oldest id first,
    /// without being applied again, so a service reacts to writes made while
    /// it was down. The first start of a service begins at the log's current
    /// end and replays no history.
    ///
    /// Delivery stays at-least-once: rows after the last saved cursor reach
    /// the sagas again after a restart, and every process of the service
    /// reacts to other processes' writes (see [`myko::saga::SagaContext`]).
    /// A hand-built saga whose stream keeps an event's work in flight, or
    /// holds events back, while it waits for more input counts those events
    /// as handled, so a crash at that moment loses them.
    ///
    /// Needs Postgres. The cursors live in `<table>_saga_cursors`, which schema
    /// migration 11 creates; on a database not migrated that far, the server
    /// creates it. A server with partitions refuses to run with it: its tail
    /// does not hand events to sagas.
    #[must_use]
    pub fn with_saga_cursor(mut self, service: impl Into<String>) -> Self {
        self.saga_cursor = Some(service.into());
        self
    }

    /// Configure Postgres for event persistence/distribution.
    #[must_use]
    pub fn with_postgres(mut self, config: PostgresConfig) -> Self {
        self.postgres = Some(config);
        self
    }

    /// Start from `store`, with no Postgres. Every durable write leaves
    /// through the store's persister, the server takes the store's host id,
    /// and the rows the store holds are loaded before the server reports
    /// ready: by [`MykoServer::run`], or by [`MykoServer::load_store`] for a
    /// caller that uses the server before it runs.
    ///
    /// It replaces [`with_postgres`](Self::with_postgres),
    /// [`with_default_persister`](Self::with_default_persister) and
    /// [`with_host_id`](Self::with_host_id). A server given any of them as
    /// well refuses to load. Per-type persister overrides still apply.
    ///
    /// The server closes the store when it stops serving; see
    /// [`MykoServer::run`]. The builder's caller has nothing to do for it but
    /// let `run` end, or drop it, before the process exits.
    ///
    /// Undo, history and replay read what the store gives as its history,
    /// unless [`with_history_replay`](Self::with_history_replay) supplies
    /// another provider.
    ///
    /// Not on a store yet: the saga cursor.
    /// [`with_saga_cursor`](Self::with_saga_cursor) is refused at startup.
    #[must_use]
    pub fn with_store(mut self, store: Arc<dyn DurableStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// Joins the server's store to other servers, so that they share rows.
    ///
    /// `network` comes from a crate of its own, `myko-network`, which reads
    /// the settings and holds the transport. It needs
    /// [`with_store`](Self::with_store): the store is joined before its rows
    /// are loaded, and a server without one refuses to start. A network that
    /// its settings switch off joins nothing, so a program can always make
    /// this call.
    #[must_use]
    pub fn with_network(mut self, network: impl myko::server::Network) -> Self {
        self.network = Some(Box::new(network));
        self
    }

    /// Configure peer registry for federation.
    #[must_use]
    pub fn with_peer_registry(mut self, config: peer_registry::PeerRegistryConfig) -> Self {
        self.peer_registry = Some(config);
        self
    }

    /// Set the default persister used for all entity types without explicit overrides.
    #[must_use]
    pub fn with_default_persister(mut self, persister: Arc<dyn Persister>) -> Self {
        self.default_persister = Some(persister);
        self
    }

    /// Override persister for a specific entity type (e.g. "Pulse").
    #[must_use]
    pub fn with_persister_override(
        mut self,
        entity_type: impl Into<String>,
        persister: Arc<dyn Persister>,
    ) -> Self {
        self.persister_overrides
            .insert(entity_type.into(), persister);
        self
    }

    /// Provide a pre-constructed peer-client map. The server's peer
    /// registry will populate it as peers connect. Pass the same `Arc`
    /// into `PeerPersister::new(...)` when you register a
    /// `with_persister_override(..., PeerPersister)` so the persister
    /// shares the live map.
    #[must_use]
    pub fn with_peer_clients(
        mut self,
        peer_clients: Arc<dashmap::DashMap<Arc<str>, Arc<MykoClient>>>,
    ) -> Self {
        self.peer_clients = Some(peer_clients);
        self
    }

    /// Register a callback to run after initialization and relation establishment,
    /// but before the WebSocket accept loop starts. Use this for starting subsystems
    /// that need entity data (e.g., scene engine).
    #[must_use]
    pub fn after_init(mut self, f: impl FnOnce(&MykoServer) + Send + 'static) -> Self {
        self.after_init = Some(Box::new(move |server| {
            f(server);
            Ok(())
        }));
        self
    }

    /// Register initialization that must succeed before the listener opens.
    #[must_use]
    pub fn try_after_init(
        mut self,
        callback: impl FnOnce(&MykoServer) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
        + Send
        + 'static,
    ) -> Self {
        self.after_init = Some(Box::new(callback));
        self
    }

    /// Set the MCP `ServerInfo` advertised on the `/myko/mcp` `initialize`
    /// response. Defaults to `ServerInfo::default()` (`myko-mcp` /
    /// `CARGO_PKG_VERSION` / no instructions).
    #[must_use]
    pub fn with_server_info(mut self, info: mcp::dispatch::ServerInfo) -> Self {
        self.server_info = Some(info);
        self
    }

    /// Serve durable history (undo, transaction replay) from `provider`
    /// instead of Postgres, for example from fixtures in a test. It replaces
    /// the provider `with_postgres` would install.
    #[must_use]
    pub fn with_history_replay(
        mut self,
        provider: Arc<dyn myko::server::HistoryReplayProvider>,
    ) -> Self {
        self.history_replay = Some(provider);
        self
    }

    /// Partition the server's live state as `schema` declares. A client
    /// subscription over a partitioned type opens in the partition the
    /// schema's subscription hook names, and is delivered from there.
    #[must_use]
    pub fn with_partitions(mut self, schema: myko::server::PartitionSchema) -> Self {
        self.partitions = Some(schema);
        self
    }

    /// Build the server.
    #[must_use]
    pub fn build(self) -> MykoServer {
        myko::server::set_step_aside(blocking_work::step_aside);
        let bind_addr = self
            .bind_addr
            .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 5155)));

        let server_info = Arc::new(self.server_info.unwrap_or_default());

        let store_refusal = self.store.as_ref().and_then(|_| {
            let also: Vec<&str> = [
                (self.postgres.is_some(), "with_postgres"),
                (self.default_persister.is_some(), "with_default_persister"),
                (self.host_id.is_some(), "with_host_id"),
            ]
            .into_iter()
            .filter_map(|(set, name)| set.then_some(name))
            .collect();
            (!also.is_empty()).then(|| {
                format!(
                    "with_store replaces {}: the store is the server's only log, default \
                     persister and source of its host id. Remove the other call.",
                    also.join(" and ")
                )
            })
        });
        let mut server = MykoServer::assemble(MykoServerConfig {
            bind_addr,
            tcp_nodelay: self.tcp_nodelay.unwrap_or(true),
            postgres: self.postgres,
            host_id: self
                .host_id
                .or_else(|| self.store.as_ref().map(|store| store.host_id())),
            peer_registry: self.peer_registry,
            default_persister: self
                .default_persister
                .or_else(|| self.store.as_ref().map(|store| store.persister())),
            persister_overrides: self.persister_overrides,
            peer_clients: self.peer_clients,
        });
        server.network = std::sync::Mutex::new(self.network);
        if let Some(store) = self.store {
            server.history_replay = store.history();
            server.ready.store(false, Ordering::SeqCst);
            server.store = Some(StoreStart {
                store,
                refusal: store_refusal,
                loaded: std::sync::Mutex::new(false),
            });
        }
        server.after_init = std::sync::Mutex::new(self.after_init);
        server.auth_start = std::sync::Mutex::new(self.auth_start);
        server.server_info = server_info;
        server.allowed_origins = server.allowed_origins.and(&self.allowed_origins);
        server.websocket_path = self.websocket_path.unwrap_or(server.websocket_path);
        server.mcp_path = self.mcp_path.unwrap_or(server.mcp_path);
        // NOTE(ts): an invalid MCP path leaves the MCP resource underived; startup validation reports it.
        server.auth_provider = self.auth_provider.map(|provider| {
            (*provider)
                .clone()
                .resolve_mcp_path(&server.mcp_path)
                .map_or(provider, Arc::new)
        });
        if let Some(provider) = self.history_replay {
            server.history_replay = Some(provider);
        }
        server.partitioned = self.partitions.is_some();
        server.partitions = std::sync::Mutex::new(self.partitions);
        server.saga_cursor = self.saga_cursor;
        server.start_postgres_consumer();
        server
    }
}

/// Cell-based Myko server.
///
/// Uses hyphae cells for reactive queries and reports instead of actors.
pub struct MykoServer {
    auth_provider: Option<Arc<myko_auth::MykoAuthProvider>>,
    /// Central entity store registry
    pub registry: Arc<StoreRegistry>,
    /// Handler registry for items, queries, and reports
    pub handler_registry: Arc<HandlerRegistry>,
    /// Relationship manager for cascade operations
    pub relationship_manager: Arc<RelationshipManager>,
    /// Optional Postgres producer handle
    pub postgres_producer: Option<PostgresProducerHandle>,
    /// Full-text search index
    pub search_index: Arc<SearchIndex>,
    /// Persister routing (default + per-entity overrides)
    pub persisters: Arc<PersisterRouter>,
    /// Server host ID
    pub host_id: Uuid,
    /// Server configuration
    config: MykoServerConfig,
    websocket_path: String,
    mcp_path: String,
    allowed_origins: AllowedOrigins,
    /// Postgres producer (kept alive)
    _postgres_producer_owner: Option<PostgresProducer>,
    /// Postgres consumer (kept alive)
    postgres_consumer: Option<PostgresConsumer>,
    /// The history provider the consumer reports to, until it starts.
    consumer_history: Option<Arc<PostgresHistoryReplayProvider>>,
    history_replay: Option<Arc<dyn myko::server::HistoryReplayProvider>>,
    /// Whether the server is ready to accept connections
    ready: Arc<AtomicBool>,
    /// Peer registry for federation (initialized after catch-up)
    peer_registry_instance: RwLock<Option<peer_registry::PeerRegistry>>,
    /// Live peer clients shared with report context.
    peer_clients: Arc<dashmap::DashMap<Arc<str>, Arc<MykoClient>>>,
    /// Callback to run after init (catch-up + relations) but before WS loop
    after_init: std::sync::Mutex<Option<AfterInitCallback>>,
    /// Authentication to start before `after_init`, then the guard it returned.
    auth_start: std::sync::Mutex<Option<Box<dyn MykoServerAuth>>>,
    auth_guard: std::sync::Mutex<Option<Box<dyn std::any::Any + Send + Sync>>>,
    /// MCP `ServerInfo` advertised on the `/myko/mcp` `initialize` response.
    /// Set via [`MykoServerBuilder::with_server_info`]; defaults to
    /// `ServerInfo::default()`.
    server_info: Arc<mcp::dispatch::ServerInfo>,
    /// Sender for local+replicated event fan-out to saga runtime.
    saga_event_tx: flume::Sender<SagaEvent>,
    /// Receiver consumed when saga runtime starts.
    saga_event_rx: std::sync::Mutex<Option<flume::Receiver<SagaEvent>>>,
    /// Saga tasks kept alive for server lifetime.
    saga_tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Server ownership death-watch guard (kept alive for server lifetime).
    server_ownership_guard: std::sync::Mutex<Option<hyphae::SubscriptionGuard>>,
    /// Memoized server context. Built once on first `ctx()` and shared by
    /// every caller — the caches (`query_cache`/`view_cache`/`report_cache`/
    /// `compute_gates`/`ingest_buffers`) and the `peer_clients_tick` cell are
    /// then genuinely process-wide, so N connections subscribing to the same
    /// query share one reactive cell graph instead of N copies, cache sweeps
    /// actually reach live entries, and every peer-death watcher observes the
    /// same tick. Every `MykoServerContext` field is an `Arc`/`Cell`/`Uuid`, so a
    /// clone is a handful of refcount bumps that share the underlying state.
    ctx_cache: std::sync::OnceLock<MykoServerContext>,
    /// Taken by the first `ctx()`, which partitions the memoized context.
    partitions: std::sync::Mutex<Option<myko::server::PartitionSchema>>,
    /// Whether the server declared partitions.
    partitioned: bool,
    /// The service whose durable saga cursor this server resumes and advances.
    saga_cursor: Option<String>,
    /// How far the sagas have got, for the saga cursor.
    saga_progress: Arc<saga_progress::SagaProgress>,
    /// The store the server starts from, when it has one.
    store: Option<StoreStart>,
    /// What joins the store to other servers, until the store is loaded.
    network: std::sync::Mutex<Option<Box<dyn myko::server::Network>>>,
    /// The joined store, from then on.
    joined: std::sync::OnceLock<Arc<dyn myko::server::Joined>>,
}

/// Closes the server's store once the server stops serving, however it stops:
/// a stop signal, an error, or a caller that drops the serving future.
struct StoreStop(Option<Arc<dyn DurableStore>>);

impl StoreStop {
    fn close(&mut self) -> Result<(), String> {
        let Some(store) = self.0.take() else {
            return Ok(());
        };
        let closed = store.close();
        match &closed {
            Ok(()) => tracing::info!("the store is closed and holds every accepted write"),
            Err(error) => {
                tracing::error!(%error, "the server stopped, and its store did not close cleanly");
            }
        }
        closed
    }
}

impl Drop for StoreStop {
    fn drop(&mut self) {
        // Logged where it failed. There is nobody to return it to.
        drop(self.close());
    }
}

/// The signals that ask the process to stop.
struct StopSignal {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl StopSignal {
    /// Takes the signals over. The process no longer ends by itself on one.
    #[cfg(unix)]
    fn take() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    #[cfg(not(unix))]
    fn take() -> std::io::Result<Self> {
        Ok(Self {})
    }

    #[cfg(unix)]
    async fn asked(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }

    #[cfg(not(unix))]
    async fn asked(&mut self) {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

struct StoreStart {
    store: Arc<dyn DurableStore>,
    /// Why this server cannot start on its store, found when it was built.
    refusal: Option<String>,
    loaded: std::sync::Mutex<bool>,
}

impl MykoServer {
    /// Create a new server builder.
    #[must_use]
    pub fn builder() -> MykoServerBuilder {
        MykoServerBuilder::new()
    }

    /// Create a new cell-based server.
    #[must_use]
    pub fn new(config: MykoServerConfig) -> Self {
        let mut server = Self::assemble(config);
        server.start_postgres_consumer();
        server
    }

    /// Start tailing Postgres into this server, once it is configured. Every
    /// row read back lands through the server's context.
    fn start_postgres_consumer(&mut self) {
        let (Some(postgres_config), Some(history_replay)) =
            (self.config.postgres.clone(), self.consumer_history.take())
        else {
            return;
        };
        match PostgresConsumer::start_with_saga_cursor(
            &postgres_config,
            self.handler_registry.clone(),
            self.ctx(),
            history_replay,
            self.saga_cursor_setup(),
        ) {
            Ok(consumer) => self.postgres_consumer = Some(consumer),
            Err(e) => tracing::error!("Failed to start Postgres consumer: {}", e),
        }
        // Without a durable consumer the server is ready at once.
        self.ready
            .store(self.postgres_consumer.is_none(), Ordering::SeqCst);
    }

    /// What the consumer needs to keep this service's saga cursor, when it
    /// has one it can keep. `run` refuses the cases left out here.
    fn saga_cursor_setup(&self) -> Option<SagaCursorSetup> {
        let service = self.saga_cursor.clone()?;
        if service.is_empty() || self.partitioned {
            return None;
        }
        if inventory::iter::<SagaRegistration>().next().is_none() {
            tracing::info!(%service, "No sagas are registered; the saga cursor is not kept");
            return None;
        }
        Some(SagaCursorSetup {
            service,
            progress: self.saga_progress.clone(),
            producer: self.postgres_producer.clone(),
        })
    }

    fn assemble(config: MykoServerConfig) -> Self {
        let host_id = config.host_id.unwrap_or_else(Uuid::new_v4);
        let registry = Arc::new(StoreRegistry::new());
        let handler_registry = Arc::new(HandlerRegistry::new());
        let relationship_manager = Arc::new(RelationshipManager::new());

        // Initialize the client registry for WebSocket client message dispatch
        init_client_registry();

        let (saga_event_tx, saga_event_rx) = flume::unbounded::<SagaEvent>();
        let (history_replay, postgres_producer_owner, postgres_producer, consumer_history) =
            config.postgres.as_ref().map_or_else(
                || (None, None, None, None),
                |postgres_config| {
                    let history_replay =
                        Arc::new(PostgresHistoryReplayProvider::new(postgres_config.clone()));
                    match PostgresProducer::new(postgres_config, host_id) {
                        Ok(producer) => {
                            let handle = producer.handle();
                            (
                                Some(history_replay.clone()),
                                Some(producer),
                                Some(handle),
                                Some(history_replay),
                            )
                        }
                        Err(e) => {
                            tracing::error!("Failed to create Postgres producer: {}", e);
                            (Some(history_replay), None, None, None)
                        }
                    }
                },
            );

        let ready = Arc::new(AtomicBool::new(true));

        // Initialize full-text search index
        let search_index = Arc::new(SearchIndex::new());

        // Build persister routing:
        // - explicit default from config if provided
        // - otherwise Postgres producer handle when available
        // - explicit per-entity overrides always win
        let mut persister_router = PersisterRouter::default();
        if let Some(default_persister) = config.default_persister.clone() {
            persister_router.set_default(Some(default_persister));
        } else if let Some(handle) = postgres_producer.clone() {
            let persister: Arc<dyn Persister> = Arc::new(handle);
            persister_router.set_default(Some(persister));
        }
        for (entity_type, persister) in &config.persister_overrides {
            persister_router.set_override(entity_type.clone(), persister.clone());
        }
        let persisters = Arc::new(persister_router);

        let peer_clients = config
            .peer_clients
            .clone()
            .unwrap_or_else(|| Arc::new(dashmap::DashMap::new()));

        // `run` refuses a bad list. A service with a listener of its own never
        // calls that, so it is told here and serves no listed page.
        let allowed_origins = AllowedOrigins::from_env().unwrap_or_else(|reason| {
            tracing::error!("No listed origin is served: {reason}");
            AllowedOrigins::default()
        });

        Self {
            auth_provider: None,
            allowed_origins,
            registry,
            handler_registry,
            relationship_manager,
            postgres_producer,
            search_index,
            persisters,
            host_id,
            config,
            _postgres_producer_owner: postgres_producer_owner,
            postgres_consumer: None,
            consumer_history,
            history_replay: history_replay
                .map(|provider| -> Arc<dyn myko::server::HistoryReplayProvider> { provider }),
            ready,
            peer_registry_instance: RwLock::new(None),
            peer_clients,
            after_init: std::sync::Mutex::new(None),
            auth_start: std::sync::Mutex::new(None),
            auth_guard: std::sync::Mutex::new(None),
            server_info: Arc::new(mcp::dispatch::ServerInfo::default()),
            websocket_path: std::env::var("MYKO_WS_PATH").unwrap_or_else(|_| "/myko".into()),
            mcp_path: std::env::var("MYKO_MCP_PATH")
                .unwrap_or_else(|_| myko_auth::oauth::DEFAULT_MCP_PATH.into()),
            saga_event_tx,
            saga_event_rx: std::sync::Mutex::new(Some(saga_event_rx)),
            saga_tasks: std::sync::Mutex::new(Vec::new()),
            server_ownership_guard: std::sync::Mutex::new(None),
            ctx_cache: std::sync::OnceLock::new(),
            partitions: std::sync::Mutex::new(None),
            partitioned: false,
            saga_cursor: None,
            saga_progress: Arc::new(saga_progress::SagaProgress::new()),
            store: None,
            network: std::sync::Mutex::new(None),
            joined: std::sync::OnceLock::new(),
        }
    }

    /// Start the peer registry for federation.
    pub fn start_peer_registry(&self, config: Option<peer_registry::PeerRegistryConfig>) {
        let peer_config = config.or_else(|| self.config.peer_registry.clone());

        if let Some(peer_config) = peer_config {
            tracing::info!("Starting peer registry");
            let pr = peer_registry::PeerRegistry::new(self.ctx(), peer_config);
            *self
                .peer_registry_instance
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pr);
        }
    }

    /// Check if peer registry is running.
    pub fn has_peer_registry(&self) -> bool {
        self.peer_registry_instance
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Get the store registry.
    pub fn registry(&self) -> Arc<StoreRegistry> {
        self.registry.clone()
    }

    /// Get the handler registry.
    pub fn handler_registry(&self) -> Arc<HandlerRegistry> {
        self.handler_registry.clone()
    }

    /// Get the MCP `ServerInfo` advertised on the `/myko/mcp` `initialize`
    /// response.
    pub fn server_info(&self) -> Arc<mcp::dispatch::ServerInfo> {
        self.server_info.clone()
    }

    /// Get a server context for module use.
    ///
    /// Returns a clone of the one memoized [`MykoServerContext`] (see `ctx_cache`)
    /// so all callers share the same caches and peer-tick cell. Building a
    /// fresh context per call — the old behavior — gave every connection its
    /// own caches: no cross-client cache sharing (an N× reactive-graph
    /// memory multiplier), sweeps that never reached connection caches, and a
    /// `peer_clients_tick` that register/unregister bumped on one context
    /// while a watcher built on another never observed.
    pub fn ctx(&self) -> MykoServerContext {
        self.ctx_cache
            .get_or_init(|| {
                let history_replay = self.history_replay.clone();
                let ctx = MykoServerContext::new(
                    self.host_id,
                    self.registry.clone(),
                    self.handler_registry.clone(),
                    self.relationship_manager.clone(),
                    self.persisters.clone(),
                    self.search_index.clone(),
                    myko::server::MykoServerRuntime {
                        peer_clients: self.peer_clients.clone(),
                        event_sink: inventory::iter::<SagaRegistration>()
                            .next()
                            .map(|_| self.saga_event_tx.clone()),
                        history_replay,
                    },
                )
                .with_event_sink_filter(saga_event_matches)
                .with_allowed_origins(self.allowed_origins.clone());
                let schema = self
                    .partitions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                match schema {
                    Some(schema) => ctx.with_partitions(schema),
                    None => ctx,
                }
            })
            .clone()
    }

    #[allow(
        clippy::too_many_lines,
        reason = "saga startup keeps channel and task ownership together"
    )]
    fn start_saga_runtime(&self) {
        let registrations: Vec<_> = inventory::iter::<SagaRegistration>().collect();
        if registrations.is_empty() {
            return;
        }
        let Some(rx) = self
            .saga_event_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };

        tracing::info!("Starting saga runtime with {} saga(s)", registrations.len());

        // NOTE(ts): One unbounded flume channel per saga, with dispatch-side filtering
        // so sagas only receive events matching their entity type and change type.
        let mut saga_channels: Vec<SagaChannel> = Vec::new();
        let mut handled_counts = Vec::new();

        for registration in registrations {
            let saga = (registration.create)();
            let saga_name = saga.name().to_string();
            let (saga_tx, saga_rx) = flume::unbounded::<MEvent>();
            saga_channels.push(SagaChannel {
                tx: saga_tx,
                entity_type: registration.event_entity_type,
                change_type: registration.event_change_type,
                peer_rows: registration.peer_rows,
            });
            let pulled = Arc::new(AtomicU64::new(0));
            let waiting = Arc::new(AtomicBool::new(false));
            let handled = Arc::new(AtomicU64::new(0));
            handled_counts.push(handled.clone());
            let events: myko::saga::EventStream = Box::pin(saga_progress::CountedEvents::new(
                saga_rx,
                pulled.clone(),
                waiting.clone(),
            ));

            let saga_ctx = Arc::new(
                myko::saga::SagaContext::new(self.host_id, self.registry.clone())
                    .with_server(self.ctx()),
            );
            let mut command_stream = saga.build_boxed(events, saga_ctx);

            let host_id = self.host_id;
            // The server's own context: on a partitioned server a saga's
            // writes are routed like any other, and its reads see what root
            // sees.
            let server_ctx = Arc::new(self.ctx());

            let handle = tokio::spawn(async move {
                loop {
                    let next = std::future::poll_fn(|cx| {
                        let next_command = command_stream.poll_next_unpin(cx);
                        saga_progress::note_if_idle(
                            next_command.is_pending(),
                            &pulled,
                            &waiting,
                            &handled,
                        );
                        next_command
                    })
                    .await;
                    let Some(command) = next else { break };
                    let command_name = command.command_name();
                    tracing::debug!("Saga {} executing command {}", saga_name, command_name);
                    let req = Self::saga_request_context(command.as_ref(), host_id, &saga_name);

                    let cmd_ctx =
                        CommandContext::new(Arc::from(command_name), req, server_ctx.clone());

                    // Nobody waits for an answer. It is an operation all the
                    // same, so a store keeps what it writes together.
                    let (executed, _) = Operation::run(move || command.execute_boxed(cmd_ctx));
                    if let Err(err) = executed {
                        tracing::error!(
                            "Saga {} command {} failed: {}",
                            saga_name,
                            command_name,
                            err.message
                        );
                    }
                }
                // An ended saga takes no more events, so it holds no checkpoint back.
                handled.store(u64::MAX, Ordering::Release);
            });

            self.saga_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(handle);
        }

        // NOTE(ts): Dispatcher fans out events to saga channels, filtering by
        // entity type and change type so each saga only receives relevant events.
        let dispatch_context = myko::saga::SagaContext::new(self.host_id, self.registry.clone());
        self.saga_progress.track(handled_counts);
        let checkpoints = self.saga_progress.take_requests();
        let dispatcher = tokio::spawn(async move {
            let mut dispatched = vec![0_u64; saga_channels.len()];
            let dispatch = |event: &SagaEvent, dispatched: &mut [u64]| {
                for (ch, count) in saga_channels.iter().zip(dispatched.iter_mut()) {
                    if &*event.item_type == ch.entity_type
                        && event.change_type == ch.change_type
                        && (ch.peer_rows || !event.from_peer)
                    {
                        *count = count.saturating_add(1);
                        if ch.tx.send(event.event.clone()).is_err() {
                            drop(dispatch_context.begin_event(event));
                        }
                    }
                }
            };
            let Some(checkpoints) = checkpoints else {
                while let Ok(event) = rx.recv_async().await {
                    dispatch(&event, &mut dispatched);
                }
                return;
            };
            loop {
                tokio::select! {
                    biased;
                    event = rx.recv_async() => match event {
                        Ok(event) => dispatch(&event, &mut dispatched),
                        Err(_) => return,
                    },
                    Ok(checkpoint) = checkpoints.recv_async() => {
                        // The requester's sends returned before it asked, so they are
                        // all queued by now; pass them on before answering.
                        while let Ok(event) = rx.try_recv() {
                            dispatch(&event, &mut dispatched);
                        }
                        checkpoint.settle(&dispatched);
                    }
                }
            }
        });
        self.saga_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(dispatcher);
    }

    fn saga_request_context(
        command: &dyn myko::saga::SagaCommand,
        host_id: Uuid,
        saga_name: &str,
    ) -> Arc<RequestContext> {
        Arc::new(RequestContext::internal(
            command
                .originating_tx()
                .cloned()
                .unwrap_or_else(|| Arc::from(Uuid::new_v4().to_string())),
            host_id,
            &format!("saga:{saga_name}"),
        ))
    }

    /// Create a Postgres-backed history store for replay/windback operations.
    /// # Errors
    ///
    /// Returns an error when the `PostgreSQL` history store cannot be opened.
    pub fn postgres_history_store(&self) -> Result<Option<PostgresHistoryStore>, String> {
        self.config
            .postgres
            .clone()
            .map(PostgresHistoryStore::new)
            .transpose()
    }

    /// Initialize Postgres replay/listener and wait for catch-up.
    /// # Errors
    ///
    /// Returns an error when `PostgreSQL` initialization fails or times out.
    pub fn init_postgres_and_wait(&self, timeout: Duration) -> Result<(), String> {
        self.init_postgres_and_wait_configured(Some(timeout))
    }

    fn init_postgres_and_wait_configured(&self, timeout: Option<Duration>) -> Result<(), String> {
        if self.config.postgres.is_some() && self.postgres_consumer.is_none() {
            return Err(
                "Postgres is configured but the Postgres consumer is not running".to_string(),
            );
        }

        if let Some(ref consumer) = self.postgres_consumer {
            if let Some(timeout) = timeout {
                consumer.wait_until_caught_up(timeout)?;
            } else {
                consumer.wait_until_caught_up_without_timeout()?;
            }
            self.ready.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Load the rows the server's store holds, as [`run`](Self::run) does
    /// before it serves. It loads once: a second call, and a server with no
    /// store, do nothing. Relations and the search index are left to `run`.
    ///
    /// # Errors
    ///
    /// Returns an error when the server was also given what the store
    /// replaces, when the store cannot be read, or when a row is refused
    /// where it lands. The server stays not ready.
    pub fn load_store(&self) -> Result<(), String> {
        let Some(start) = &self.store else {
            let has_network = self
                .network
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            if has_network {
                return Err(
                    "with_network needs with_store: a network joins the store of a server"
                        .to_owned(),
                );
            }
            return Ok(());
        };
        if let Some(refusal) = &start.refusal {
            return Err(refusal.clone());
        }
        let mut loaded = start
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *loaded {
            return Ok(());
        }
        let mut entity_types: Vec<&str> = self
            .handler_registry
            .entity_types()
            .map(std::convert::AsRef::as_ref)
            .collect();
        entity_types.sort_unstable();
        self.persisters.check_types(&entity_types)?;
        self.persisters.check_one_journal()?;
        self.join_network(&start.store)?;
        let mut loading = self.ctx().load_log();
        start.store.load(&mut loading)?;
        let summary = loading.finish().map_err(|error| error.to_string())?;
        tracing::info!("loaded from the store: {summary}");
        *loaded = true;
        drop(loaded);
        self.show_peer_rows()?;
        self.ready.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Joins the store to the network that the builder was given, once.
    fn join_network(&self, store: &Arc<dyn DurableStore>) -> Result<(), String> {
        let network = self
            .network
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(network) = network {
            let joined = network
                .join(store)
                .map_err(|why| format!("joining the network failed: {why}"))?;
            self.ctx().set_network(&joined);
            drop(self.joined.set(joined));
        }
        Ok(())
    }

    /// Shows the rows that other nodes change, from now on and for as long as
    /// the server lives. It begins once the rows of the store are loaded.
    fn show_peer_rows(&self) -> Result<(), String> {
        let Some(joined) = self.joined.get() else {
            return Ok(());
        };
        if !joined.health().on {
            return Ok(());
        }
        let joined = Arc::downgrade(joined);
        let ctx = self.ctx();
        std::thread::Builder::new()
            .name("myko-peer-rows".to_owned())
            .spawn(move || {
                let rows = ctx.peer_rows();
                // The server holds the network. When it is gone, this ends.
                while let Some(joined) = joined.upgrade() {
                    let Some(batch) = joined.next_rows(PEER_ROWS_WAIT) else {
                        continue;
                    };
                    match rows.show(&batch, |ty, id| joined.newer_here(ty, id)) {
                        Ok(shown) => {
                            if !shown.passed_over.is_empty() {
                                joined.show_again(&shown.passed_over);
                            }
                        }
                        Err(error) => {
                            tracing::error!(%error, "rows of another node were not shown");
                        }
                    }
                }
            })
            .map(drop)
            .map_err(|error| format!("no thread for the rows of other nodes: {error}"))
    }

    /// What the server knows of the other nodes and of the roots it copies.
    /// `None` for a server that was given no network.
    #[must_use]
    pub fn network_health(&self) -> Option<myko::server::NetworkHealth> {
        self.joined.get().map(|joined| joined.health())
    }

    /// Load a snapshot the way startup loads one from Postgres.
    ///
    /// Each SET event's item goes straight into its store. The mutation
    /// pipeline does not run: nothing is validated, persisted, cascaded or
    /// sent to subscribers event by event. The search index is then built and
    /// relations are established once, as `run` does after catch-up. Events
    /// that are not SETs are skipped: a snapshot holds the latest state of
    /// each entity. Returns the number of events loaded.
    ///
    /// Use it to bring a server to a known state before it serves, for
    /// example from a fixture in a test.
    ///
    /// Every row lands where the server keeps it, as
    /// [`MykoServerContext::load_log`] places it: a row no partition takes
    /// yet is held, and a row that does not parse is counted and left out.
    ///
    /// # Errors
    ///
    /// Returns an error when a row is refused where it lands.
    pub fn hydrate_snapshot(
        &self,
        events: impl IntoIterator<Item = MEvent>,
    ) -> Result<myko::server::LoadSummary, String> {
        let mut loading = self.ctx().load_log();
        for event in events {
            loading.push(&event);
        }
        let summary = loading.finish().map_err(|error| error.to_string())?;
        tracing::info!("hydrated snapshot: {summary}");
        self.search_index.build_from_registry(&self.registry);
        self.establish_relations();
        Ok(summary)
    }

    /// Establish relationship invariants.
    pub fn establish_relations(&self) {
        if let Err(e) = self.relationship_manager.establish_relations(&self.ctx()) {
            tracing::error!("Failed to establish relations: {e}");
        }
    }

    /// Check if the server is ready to accept connections.
    pub fn is_ready(&self) -> bool {
        if let Some(ref consumer) = self.postgres_consumer {
            if consumer.is_caught_up() {
                self.ready.store(true, Ordering::SeqCst);
                return true;
            }
            return false;
        }
        self.ready.load(Ordering::SeqCst)
    }

    /// Deletes the clients the store still holds from this host's last run,
    /// and every row that belongs to them, as their disconnect would have.
    ///
    /// Their connections ended with that process. A store's host id outlives
    /// the process, so where a peer registry keeps the host's own `Server`
    /// row, such a client still has its parent and is no orphan.
    fn end_stored_connections(&self) -> Result<(), myko::server::PersistError> {
        if self.store.is_none() {
            return Ok(());
        }
        let ctx = self.ctx();
        let host = ctx.host_id.to_string();
        for client in ctx.query_snapshot(
            myko::entities::client::GetAllClients {},
            ctx.new_server_transaction(),
        ) {
            if *client.server_id.0 == *host {
                ctx.del(client.as_ref())?;
            }
        }
        Ok(())
    }

    fn validate_saga_cursor(&self) -> Result<(), String> {
        let Some(service) = &self.saga_cursor else {
            return Ok(());
        };
        if service.is_empty() {
            return Err("The saga cursor needs a non-empty service name".into());
        }
        if self.partitioned {
            return Err(format!(
                "Saga cursor `{service}` cannot run on a server with partitions: its tail does not \
                 hand events to sagas"
            ));
        }
        if self.store.is_some() {
            return Err(format!(
                "Saga cursor `{service}` needs the Postgres log, and this server starts from a \
                 store. A store keeps no saga cursor yet: remove with_saga_cursor, and sagas \
                 react only to writes made while the server runs."
            ));
        }
        if self.config.postgres.is_none() {
            tracing::warn!(%service, "The saga cursor needs Postgres; without it sagas start from nothing");
        }
        Ok(())
    }

    /// Run the server with full initialization.
    ///
    /// Without a store this returns only on an error. A server built with
    /// [`with_store`](MykoServerBuilder::with_store) also stops on SIGTERM or
    /// SIGINT (Ctrl-C elsewhere than on Unix): it closes the store, so every
    /// write a client was answered Ok for is durable, and returns. The caller
    /// then lets the process end. A second signal changes nothing: it is
    /// logged, and the close goes on until all is stored or the store gives
    /// up. The store is closed as well when serving
    /// ends on an error or the caller drops this future. Commands that arrive
    /// after the close began are answered with an error. Events a client sent
    /// into a buffered type's ingest window are never answered, and those
    /// still in the window are not stored.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot initialize or accept
    /// connections, or when its store did not close cleanly. A caller that
    /// returns it from `main` makes the process exit non-zero, so whoever
    /// runs it learns that writes were lost.
    pub async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use tokio::net::TcpListener;

        time_limits::validate()
            .map_err(|reason| format!("Invalid time limit configuration:\n{reason}"))?;

        AllowedOrigins::from_env()?;
        self.validate_endpoint_paths()?;
        myko::saga::check_no_sagas_in_shared_crates()?;
        self.validate_saga_cursor()?;

        // Persisters can veto startup via startup healthchecks.
        let entity_types: Vec<&str> = self
            .handler_registry
            .entity_types()
            .map(std::convert::AsRef::as_ref)
            .collect();
        self.persisters
            .startup_healthcheck(&entity_types)
            .map_err(|reason| format!("Persister startup healthcheck failed: {reason}"))?;

        if self.config.postgres.is_some() && self.postgres_consumer.is_none() {
            return Err("Postgres is configured but the Postgres consumer failed to start".into());
        }

        // Wait for Postgres catch-up if configured
        if self.postgres_consumer.is_some() {
            tracing::info!("Waiting for Postgres event consumer to catch up...");
            let timeout = postgres_catch_up_timeout_from_env()
                .map_err(|reason| format!("Invalid Postgres startup configuration: {reason}"))?;
            if let Some(timeout) = timeout {
                tracing::info!(
                    timeout_secs = timeout.as_secs(),
                    "Postgres startup catch-up timeout configured"
                );
            } else {
                tracing::info!("Postgres startup catch-up timeout disabled");
            }
            self.init_postgres_and_wait_configured(timeout)
                .map_err(|reason| format!("Postgres startup catch-up failed: {reason}"))?;
            tracing::info!("Postgres caught up, ready to accept connections");
        }

        self.load_store()
            .map_err(|reason| format!("Loading from the store failed: {reason}"))?;

        // Build search index from store data (after catch-up)
        tracing::info!("Building search index...");
        self.search_index.build_from_registry(&self.registry);

        // Establish relations (cleanup orphans, ensure required entities)
        tracing::info!("Establishing relations...");
        self.establish_relations();
        if let Err(error) = self.end_stored_connections() {
            tracing::error!("Failed to clear the clients of the last run: {error}");
        }

        // Claim orphaned server-owned items and start death watch
        tracing::info!("Checking server-owned item ownership...");
        if let Err(e) = ServerOwnershipManager::claim_orphaned(&self.ctx()) {
            tracing::error!("Failed to claim orphaned server-owned items: {}", e);
        }
        let ownership_guard = ServerOwnershipManager::watch_peer_deaths(&self.ctx());
        *self
            .server_ownership_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ownership_guard);

        // Run after_init hook (e.g., scene engine startup) BEFORE binding the
        // listener. This hook runs synchronously and can be slow (e.g.
        // rship's scene-editor-view warmup, which materializes a view per
        // scene) — binding first and accepting later left a window where the
        // OS would complete TCP handshakes and queue them in the accept
        // backlog while nothing in the process was reading them yet. A
        // client connecting in that window would see an established TCP
        // connection that never got a WebSocket-upgrade response: not
        // rejected (so no clean retry trigger), not served (so no response
        // ever arrives) — stuck rather than cleanly failing. Binding late
        // means a connection attempt during startup gets a prompt
        // ECONNREFUSED instead, which every client/proxy already retries.
        let auth = self
            .auth_start
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(auth) = auth {
            let guard = auth.start(self.ctx())?;
            *self
                .auth_guard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(guard);
        }
        let hook = self
            .after_init
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook(self)?;
        }

        self.start_saga_runtime();

        // WS message-throughput summary thread. Emits a single log line every
        // 250ms with inbound/outbound counts per message kind. Used for
        // diagnosing server-vs-client pacing during slow loads.
        crate::ws_timing::start_periodic_logger();

        // Report-cache hit/miss summary thread. Replaces the per-call debug
        // log spam that was dominating I/O during loads.
        myko::server::report_cache_stats::start_periodic_logger();

        // Entity-SET summary thread. Replaces the per-`set` "[entity] SET ..."
        // debug spam (Pulse SETs dominate under pulse-heavy workloads).
        myko::server::entity_set_stats::start_periodic_logger();

        // Per-search summary thread. One log line per window listing each
        // search that completed (entity_type, result count, elapsed).
        myko::search::search_stats::start_periodic_logger();

        // Live per-entity-type item-count gauge, sampled by the OTLP metrics
        // exporter's own periodic reader (see telemetry::init_from_env) —
        // no-op when telemetry isn't configured.
        crate::telemetry::register_item_count_gauge(self.registry.clone());

        // Opt-in malloc_trim probe (MYKO_MALLOC_TRIM_INTERVAL_SECS): logs RSS
        // before/after returning free glibc arena pages, to tell allocator
        // page retention apart from real memory retention in deployments.
        crate::telemetry::start_malloc_trim_probe();

        // Bind WebSocket listener last, once all synchronous startup work
        // (including after_init) is done, so peer publication only happens
        // once the gateway is actually available to serve requests, not just
        // listening.
        let listener = TcpListener::bind(&self.config.bind_addr).await?;
        // With port 0 the system picks one, which only the listener knows.
        let bound = listener.local_addr()?;
        tracing::info!("MykoServer listening on {bound}");
        tracing::info!(
            "Myko gateway: ws://{}{} | MCP: {} (POST + WS + SSE)",
            bound,
            self.websocket_path,
            self.mcp_path
        );

        // Start peer registry if configured
        if self.config.peer_registry.is_some() {
            self.start_peer_registry(None);
        }

        tracing::info!("Server started");
        self.run_ws_accept_loop(listener).await
    }

    /// Run just the accept loop (no Postgres / relations / saga startup).
    /// # Errors
    ///
    /// Returns an error when the WebSocket listener cannot accept connections.
    pub async fn run_ws_loop(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use tokio::net::TcpListener;

        AllowedOrigins::from_env()?;
        self.validate_endpoint_paths()?;
        let listener = TcpListener::bind(&self.config.bind_addr).await?;
        // With port 0 the system picks one, which only the listener knows.
        let bound = listener.local_addr()?;
        tracing::info!("MykoServer listening on {bound}");
        tracing::info!(
            "Myko gateway: ws://{}{} | MCP: {} (POST + WS + SSE)",
            bound,
            self.websocket_path,
            self.mcp_path
        );
        self.run_ws_accept_loop(listener).await
    }

    fn validate_endpoint_paths(&self) -> std::io::Result<()> {
        for path in [&self.websocket_path, &self.mcp_path] {
            if !path.starts_with('/')
                || path.starts_with("//")
                || path
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#'))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("invalid endpoint path: {path:?}"),
                ));
            }
        }
        if self.websocket_path == self.mcp_path {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "WebSocket and MCP paths must differ",
            ));
        }
        if let Some(provider) = &self.auth_provider {
            if provider.api_oauth().is_some() && provider.mcp_oauth().is_none() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "cannot derive the MCP OAuth resource for the MCP path {:?}",
                        self.mcp_path
                    ),
                ));
            }
            if let (Some(api), Some(mcp)) = (provider.api_oauth(), provider.mcp_oauth())
                && api.resource().trim_end_matches('/') == mcp.resource().trim_end_matches('/')
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "with_oauth was given the MCP endpoint's URL {:?}; give it the server's \
                         public URL, from which it derives the MCP endpoint's",
                        api.resource()
                    ),
                ));
            }
            let prefix = self.websocket_path.trim_end_matches('/');
            for name in provider.public_document_paths() {
                let path = format!("{prefix}/{name}");
                if path == self.mcp_path {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("public document {path:?} collides with an endpoint Myko serves"),
                    ));
                }
            }
        }
        Ok(())
    }

    /// An operator who lists nothing learns once what that means, where the
    /// server serves callers whom it does not know.
    fn say_which_pages_are_refused(&self) {
        let serves_anybody = self
            .auth_provider
            .as_ref()
            .is_none_or(|provider| provider.admits_anonymous());
        if serves_anybody && self.allowed_origins == AllowedOrigins::default() {
            tracing::warn!(
                "This server serves callers without sign-in and {} is empty. It refuses pages of \
                 any other origin. It also refuses a caller who has not signed in on a page that \
                 opened it by a name with a dot, except under .local. A proxy that signs people \
                 in does not change that. List the origins people open.",
                AllowedOrigins::ENV
            );
        }
    }

    async fn run_ws_accept_loop(
        &self,
        listener: tokio::net::TcpListener,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.say_which_pages_are_refused();
        let ready = self.ready.clone();
        let sweep_ctx = self.ctx();
        // A server with no store leaves the signals as they are: the process
        // ends on one at once.
        let mut store = StoreStop(self.store.as_ref().map(|start| start.store.clone()));
        let mut signal = self
            .store
            .as_ref()
            .map(|_| StopSignal::take())
            .transpose()?;
        // Bound tombstone retention even while the listener is otherwise idle.
        let mut cache_sweep = tokio::time::interval(CACHE_SWEEP_INTERVAL);
        cache_sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let accepted = tokio::select! {
                () = async {
                    match &mut signal {
                        Some(signal) => signal.asked().await,
                        None => std::future::pending().await,
                    }
                } => {
                    tracing::info!("asked to stop; closing the store");
                    // Off this thread, so connections still get their answers.
                    let mut closing = tokio::task::spawn_blocking(move || store.close());
                    loop {
                        tokio::select! {
                            closed = &mut closing => {
                                closed??;
                                return Ok(());
                            }
                            // NOTE(ts): a supervisor and a terminal can each
                            // send one, so a second signal must not drop
                            // writes that a working disk is taking in.
                            () = async {
                                match &mut signal {
                                    Some(signal) => signal.asked().await,
                                    None => std::future::pending().await,
                                }
                            } => tracing::warn!(
                                "asked again to stop; the store is still closing and goes on. \
                                 Kill the process to end it now and lose what is not stored"
                            ),
                        }
                    }
                }
                accepted = listener.accept() => Some(accepted),
                _ = cache_sweep.tick() => {
                    sweep_ctx.sweep_dead_cache_entries();
                    None
                }
            };
            let Some(accepted) = accepted else {
                continue;
            };
            let (stream, addr) = accepted?;

            // Disable Nagle (unless configured off): our writes are small,
            // frequent, latency-sensitive messages (e.g. ~60Hz pulses). With
            // Nagle on (tokio's default), TCP coalesces successive small writes
            // into fewer segments that land together, so an even 60Hz send
            // arrives at the client as ~15-20Hz bursts of 3-4 — which downstream
            // latest-wins consumers (e.g. the pulse-unreal transform apply) then
            // collapse to one update per burst, producing visibly choppy motion.
            // Ship each write promptly instead.
            if self.config.tcp_nodelay
                && let Err(e) = stream.set_nodelay(true)
            {
                tracing::warn!("failed to set TCP_NODELAY on connection from {addr}: {e}");
            }

            // Check if server is ready (durable backend caught up)
            if !ready.load(Ordering::SeqCst) {
                if self.is_ready() {
                    tracing::info!("Server is now ready to accept connections");
                } else {
                    tracing::warn!(
                        "Rejecting connection from {} - server not ready (durable backend catching up)",
                        addr
                    );
                    drop(stream);
                    continue;
                }
            }

            tracing::debug!("New connection from {}", addr);

            let ctx = Arc::new(self.ctx());
            let server_info = self.server_info.clone();
            let websocket_path = self.websocket_path.clone();
            let mcp_path = self.mcp_path.clone();
            let auth_provider = self.auth_provider.clone();

            tokio::spawn(async move {
                if let Err(e) = router::route_connection_with_paths_and_auth(
                    stream,
                    addr,
                    ctx,
                    server_info,
                    &websocket_path,
                    &mcp_path,
                    GatewayAccess::Full,
                    auth_provider,
                )
                .await
                {
                    tracing::error!("Connection error from {}: {}", addr, e);
                }
            });
        }
    }
}

// The dispatcher uses the same inventory metadata. Rejecting here avoids
// serializing entities that no saga consumes while preserving durable delivery.
fn saga_event_matches(entity_type: &str, change: MEventType) -> bool {
    static INTERESTS: std::sync::OnceLock<Vec<(&'static str, MEventType)>> =
        std::sync::OnceLock::new();
    INTERESTS
        .get_or_init(|| {
            inventory::iter::<SagaRegistration>()
                .map(|entry| (entry.event_entity_type, entry.event_change_type))
                .collect()
        })
        .iter()
        .any(|(ty, op)| *ty == entity_type && *op == change)
}

#[cfg(test)]
mod tests {
    use myko::entities::demo::{DemoStatus, DemoStatusId, GetDemoStatuses};

    use super::*;

    #[test]
    fn no_default_persister_and_no_sagas_do_not_retain_same_id_updates()
    -> Result<(), Box<dyn std::error::Error>> {
        if inventory::iter::<SagaRegistration>().next().is_some() {
            return Err("test binary unexpectedly registers a saga".into());
        }
        let server = MykoServer::builder().build();
        if server.persisters.resolve("DemoStatus").is_some() {
            return Err("default-none fixture unexpectedly has a persister".into());
        }
        server.start_saga_runtime();
        let ctx = server.ctx();
        let id = DemoStatusId::from("stable-live-status");
        let payload = "x".repeat(4096);
        for update in 0..1000 {
            ctx.set(&DemoStatus {
                id: id.clone(),
                name: update.to_string(),
                color: payload.clone(),
                emoji: String::new(),
            })?;
        }
        let latest = ctx.query_snapshot(
            GetDemoStatuses {},
            Arc::new(RequestContext::internal(
                "no-saga-retention-test".into(),
                server.host_id,
                "test",
            )),
        );
        if !matches!(latest.as_slice(), [status] if status.id == id && status.name == "999") {
            return Err(format!("expected one latest status 999, got {latest:?}").into());
        }
        let (queued, retained_payload_bytes) = {
            let receiver = server
                .saga_event_rx
                .lock()
                .map_err(|_| "saga queue lock poisoned")?;
            receiver.as_ref().map_or((0, 0), |receiver| {
                let queued = receiver.len();
                let retained_payload_bytes: usize = receiver
                    .try_iter()
                    .map(|event| {
                        event
                            .item
                            .get("color")
                            .and_then(serde_json::Value::as_str)
                            .map_or(0, str::len)
                    })
                    .sum();
                (queued, retained_payload_bytes)
            })
        };
        eprintln!(
            "latest_items={} queued_events={queued} retained_payload_bytes={retained_payload_bytes}",
            latest.len()
        );
        if queued != 0 {
            return Err(format!("default-none server with no sagas retained {queued} historical events containing {retained_payload_bytes} payload bytes").into());
        }
        Ok(())
    }

    #[test]
    fn no_sagas_do_not_retain_same_entity_updates() -> Result<(), Box<dyn std::error::Error>> {
        if inventory::iter::<SagaRegistration>().next().is_some() {
            return Err("test binary unexpectedly registers a saga".into());
        }
        let server = MykoServer::builder()
            .with_default_persister(Arc::new(NullPersister))
            .build();
        server.start_saga_runtime();
        let ctx = server.ctx();
        let id = DemoStatusId::from("stable-status");
        for update in 0..1000 {
            ctx.set(&DemoStatus {
                id: id.clone(),
                name: update.to_string(),
                color: String::new(),
                emoji: String::new(),
            })?;
        }
        let latest = ctx
            .entity_snapshot::<DemoStatus>(&id)
            .ok_or("status missing")?;
        if latest.name != "999" {
            return Err(format!("expected latest status 999, got {}", latest.name).into());
        }
        let queued = server
            .saga_event_rx
            .lock()
            .map_err(|_| "saga queue lock poisoned")?
            .as_ref()
            .map_or(0, flume::Receiver::len);
        if queued != 0 {
            return Err(format!("a server without sagas retained {queued} events").into());
        }
        Ok(())
    }

    #[test]
    fn transient_updates_do_not_enter_saga_queue() -> Result<(), Box<dyn std::error::Error>> {
        if inventory::iter::<SagaRegistration>().next().is_some() {
            return Err("test binary unexpectedly registers a saga".into());
        }
        let server = MykoServer::builder()
            .with_default_persister(Arc::new(NullPersister))
            .build();
        server.start_saga_runtime();
        let ctx = server.ctx();
        let id = DemoStatusId::from("transient-status");
        for update in 0..1000 {
            ctx.set_transient(&DemoStatus {
                id: id.clone(),
                name: update.to_string(),
                color: String::new(),
                emoji: String::new(),
            })?;
        }
        let latest = ctx
            .entity_snapshot::<DemoStatus>(&id)
            .ok_or("status missing")?;
        if latest.name != "999" {
            return Err(format!("expected latest status 999, got {}", latest.name).into());
        }
        let queued = server
            .saga_event_rx
            .lock()
            .map_err(|_| "saga queue lock poisoned")?
            .as_ref()
            .map_or(0, flume::Receiver::len);
        if queued != 0 {
            return Err(format!("transient updates retained {queued} saga events").into());
        }
        Ok(())
    }

    #[test]
    fn test_server_creation() {
        let config = MykoServerConfig {
            bind_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            tcp_nodelay: true,
            postgres: None,
            host_id: None,
            peer_registry: None,
            default_persister: None,
            persister_overrides: HashMap::new(),
            peer_clients: None,
        };
        let server = MykoServer::new(config);
        assert!(Arc::strong_count(&server.registry) >= 1);
    }

    #[test]
    fn test_server_with_host_id() {
        let host_id = Uuid::new_v4();
        let config = MykoServerConfig {
            bind_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            tcp_nodelay: true,
            postgres: None,
            host_id: Some(host_id),
            peer_registry: None,
            default_persister: None,
            persister_overrides: HashMap::new(),
            peer_clients: None,
        };
        let server = MykoServer::new(config);
        assert_eq!(server.host_id, host_id);
    }

    #[test]
    fn ctx_is_memoized_and_shares_caches() {
        // Regression for lv-38b7: every `ctx()` must return the SAME shared
        // context, so a query cached through one call is visible through the
        // next. Before the fix, each `ctx()` allocated its own caches, so a
        // second call reported an empty query cache (and per-connection
        // caches leaked, never swept).
        let config = MykoServerConfig {
            bind_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            tcp_nodelay: true,
            postgres: None,
            host_id: None,
            peer_registry: None,
            default_persister: None,
            persister_overrides: HashMap::new(),
            peer_clients: None,
        };
        let server = MykoServer::new(config);
        let ctx1 = server.ctx();
        let ctx2 = server.ctx();

        let req = Arc::new(RequestContext::internal(
            Arc::from("test"),
            server.host_id,
            "ctx_sharing_test",
        ));
        // Hold the map so its cache entry (weak-referenced) stays live.
        let _held = ctx1.query_map(myko::entities::client::GetAllClients {}, req);

        assert!(
            ctx1.query_cache_len() >= 1,
            "querying through ctx1 should populate the shared query cache"
        );
        assert_eq!(
            ctx2.query_cache_len(),
            ctx1.query_cache_len(),
            "both ctx() calls must share one query cache"
        );
    }
}
