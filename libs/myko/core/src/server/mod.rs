//! Server-side types for the cell-based Myko server.
//!
//! This module contains the tokio-free server types:
//! - `MykoServerContext` — server context for queries, reports, and event publishing
//! - `HandlerRegistry` — registry of item/query/report handlers from inventory
//! - `ClientRegistry` — global WebSocket client writer registry
//! - `ClientSession` — per-connection subscription management
//! - `RelationshipManager` — cascade operations for entity relationships
//! - `Persister` trait — abstraction for event persistence
//! - Protocol serialization helpers
//!
//! The full server runtime (WebSocket accept loop, Postgres, peer registry) lives
//! in the `myko-server` crate.
//!
//! # wasm32
//!
//! This module *compiles* for wasm32 so that `core::capability` can be
//! target-independent — every handler capability reads through
//! `ServerScoped::__server_ctx()`, so a native-only `MykoServerContext` would
//! force a `#[cfg]` onto every capability and, transitively, onto every
//! hand-written handler in consumer entity crates (which do compile to wasm32
//! via the leptos UI cdylibs). Compiling here is what keeps that boilerplate
//! out of consumer apps.
//!
//! It is NOT expected to *run* there. A few call sites compile on wasm32 but
//! panic if executed — `thread::spawn`/`thread::sleep` in `context.rs`
//! (ingest-buffer flush window), `report_cache_stats.rs` and
//! `entity_set_stats.rs` (periodic stats windows), and `Instant::now()` in
//! `persister.rs` and `client_session.rs` (no monotonic clock on
//! wasm32-unknown-unknown). Nothing reaches them today, because constructing a
//! `MykoServerContext` needs a persister and handler registry that no wasm
//! build sets up. If server code ever genuinely runs on wasm, these are the
//! sites to fix first: the timers want a `spawn_after` shim and the clocks
//! want `web_time::Instant`.

mod allowed_origins;
pub use allowed_origins::{AllowedOrigins, OriginRefusal, SignIn};
mod auth_start;
pub use auth_start::MykoServerAuth;
pub mod client_registry;
mod client_session;
mod compute_gate;
mod context;
pub mod dispatch_metrics;
mod durable_store;
pub mod entity_set_stats;
mod handler_registry;
pub mod history_feed;
pub mod history_replay;
mod history_rights;
pub(crate) use history_rights::{EventsByRow, HistoryReader};
mod log_load;
pub use durable_store::DurableStore;
pub use log_load::{LoadSummary, LogLoad, NotLoaded};
pub mod partition;
pub mod peer_rows;
pub use peer_rows::{PeerRows, PeerRowsShown, SagaEvent};
mod pending_writes;
pub use pending_writes::PendingWrites;
pub mod persister;
mod provenance;
pub use provenance::{EventRecord, OperationProvenance};
mod aside;
mod protocol;
mod relationship_manager;
pub mod report_cache_stats;
pub(crate) use aside::aside;
pub use aside::{StepAside, set_step_aside};
mod stored_answer;
pub use stored_answer::{
    NotStored, Operation, OperationId, StoresOperations, Unstored, WhenStored,
};

pub use client_registry::{client_registry, init_client_registry, try_client_registry};
pub use client_session::{
    ClientSession, CommandValueKey, PendingQueryResponse, SubscriptionEpoch, WsWriter,
};
pub(crate) use context::Origin;
pub use context::{CausalDiagnostics, CausalLimits, MykoServerContext, MykoServerRuntime};
pub use handler_registry::HandlerRegistry;
pub use history_feed::{
    HistoryFeedRow, HistoryFilter, HistoryResetReason, HistorySubscription, HistoryUpdate,
};
pub use history_replay::{
    CommittedHistoryEvent, EntityHistory, EntityHistoryAliasRegistration, HistoryEntityKey,
    HistoryEvent, HistoryPage, HistoryReplayProvider, history_storage_types,
};
pub(crate) use partition::{LiveRows, Reads, Replacement, ReversalPlan, is_taken};
pub use partition::{
    MergedAcrossPartitions, MergedViewRegistration, PartitionError, PartitionKey,
    PartitionKeyField, PartitionKeyRegistration, PartitionRecovery, PartitionSchema,
    PartitionServices, QueryPlacement, RouteInput, SubscriptionWatch,
};
pub use persister::{
    BlackholePersister, CheckedPersistError, GroupedWrite, InterruptedCommand, InterruptedDelete,
    NullPersister, PersistError, PersistHealth, Persister, PersisterRouter, RevisionGuard,
};
pub use protocol::{message_to_cbor, message_to_json};
pub use relationship_manager::RelationshipManager;
pub(crate) use relationship_manager::{Link, OwnsManyLookup, Rows, named};

mod proposed_state;
mod transaction_history;
mod write_authority;
pub use proposed_state::{
    MutationReplacement, MutationRewriterRegistration, MutationValidatorRegistration, ProposedState,
};
pub use transaction_history::{
    EnsuredRow, GoneRow, Life, RowChange, RowLife, Stands, TransactionChange, TransactionHistory,
    UserTransaction,
};
pub(crate) use write_authority::{
    AdmittedRow, WriterScope, affects_access, authorize_rows, current_writer, reaches_access,
};
pub use write_authority::{WriteAuthority, WriteDenied};
