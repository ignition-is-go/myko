//! Handler capabilities.
//!
//! Each handler context (report, view, query, command, saga) exposes a
//! *scoped* slice of the server's functionality. Rather than each context
//! hand-forwarding a curated set of methods to an internally-held
//! `Arc<MykoServerContext>`, that functionality lives here as a set of sealed
//! capability traits with default methods. A context opts into exactly the
//! capabilities its handler kind is allowed by implementing those traits
//! (the impls are empty — the bodies are the trait defaults), and the scope
//! is then a compile-time property: a `ReportContext` that does not
//! `impl EventPublishing` simply has no `emit_set`/`emit_del` in scope, so a
//! report cannot mutate state — that's an `E0599`, not a runtime check or a
//! review-time convention. (Dispatching nested commands is a second,
//! independent capability, `CommandSending`.)
//!
//! The accessor traits are sealed via a crate-private supertrait, so nothing
//! downstream can implement them, forge a capability, or reach the raw
//! `MykoServerContext` to escape its scope.
//!
//! ## wasm
//!
//! Handlers are authored once and compile for both native and wasm even
//! though they only *run* server-side. Every capability is available on both
//! targets, with one body — no `#[cfg]` on any capability trait, method, or
//! impl, and no per-target signature divergence.
//!
//! This is deliberate and it is the whole ergonomic contract: a consumer
//! writes a `ViewHandler`/`ReportHandler`/`CommandHandler` once and it
//! compiles everywhere. Entity crates DO compile to wasm32 (the leptos UI
//! cdylibs pull them in), so any capability missing on wasm forces every
//! downstream handler that touches it to carry a
//! `#[cfg(not(target_arch = "wasm32"))]` — boilerplate that scales with
//! handler count and breaks one crate at a time as each is pulled into a wasm
//! build. Do not reintroduce a `#[cfg]` here to "save" wasm binary size; the
//! cost lands on every consumer.
//!
//! What made the split necessary before was `crate::server` being native-only,
//! so `ServerScoped::__server_ctx` had nothing to return on wasm and every
//! capability reading through it had to be stubbed. `server` and `search` now
//! build for wasm32, which removed the reason. See `_capability_matrix` below
//! for why a regression here is invisible to myko's own CI.

use std::sync::Arc;

use uuid::Uuid;

use crate::{request::RequestContext, store::StoreRegistry};

pub(crate) mod sealed {
    /// Sealing supertrait: crate-private, so the accessor traits below can
    /// only be implemented inside this crate. Capability traits inherit the
    /// seal transitively, so downstream code can call capability methods but
    /// never implement one to grant itself a capability.
    pub trait Sealed {}
}

// ─────────────────────────────────────────────────────────────────────────
// Accessors — the ONLY path from a context to its underlying state. Hidden
// (`__`-prefixed, doc(hidden)); capability default methods read through them.
// ─────────────────────────────────────────────────────────────────────────

/// A context carrying the originating [`RequestContext`] (tx / client / host
/// / lineage).
pub trait RequestScoped: sealed::Sealed {
    #[doc(hidden)]
    fn __request(&self) -> &Arc<RequestContext>;

    /// The transaction ID.
    fn tx(&self) -> &str {
        &self.__request().tx
    }
    /// The client ID, if the request originated from a client.
    fn client_id(&self) -> Option<&str> {
        self.__request().client_id.as_deref()
    }
    /// The host ID of the server handling the request.
    fn host_id(&self) -> Uuid {
        self.__request().host_id
    }
    /// The call chain (lineage) that led to this handler.
    fn lineage(&self) -> &[Arc<str>] {
        &self.__request().lineage
    }
}

/// A context with access to the store registry for type-erased entity lookups.
pub trait RegistryScoped: sealed::Sealed {
    #[doc(hidden)]
    fn __registry(&self) -> &Arc<StoreRegistry>;

    /// The store registry, for traversing entities by runtime-determined type
    /// name (e.g. relationship-graph walks).
    ///
    /// The registry holds every row. Reads through it bypass the request's
    /// row filtering, so a handler serving a caller can return rows the
    /// caller may not read. Use the context's queries, reports and graph
    /// reads, which are gated.
    #[deprecated(
        since = "7.6.0",
        note = "bypasses row filtering; read through the context's queries, reports or graph reads"
    )]
    fn registry(&self) -> Arc<StoreRegistry> {
        self.__registry().clone()
    }
}

/// A context backed by the live server. The sealed accessor every server
/// capability reads through — native-only, since there is no server on wasm.
pub trait ServerScoped: RequestScoped {
    #[doc(hidden)]
    fn __server_ctx(&self) -> &Arc<crate::server::MykoServerContext>;
}

use hyphae::{Cell, CellImmutable, CellMap, CellValue};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    cache::CacheKey,
    command::{CommandContext, CommandError, CommandHandler},
    common::with_id::{WithId, WithTypedId},
    core::item::Eventable,
    query::{LiveFilterQuery, QueryParams},
    report::{ReportHandler, ReportId},
    wire::MEvent,
};

type QueryDiffCell<T> = Cell<Option<hyphae::MapDiff<Arc<str>, T>>, CellImmutable>;

/// Subscribe to reactive query dependencies.
pub trait Querying: ServerScoped {
    /// Subscribe to a query and get a typed reactive `CellMap` keyed by the
    /// item's typed id.
    fn query_map<Q>(
        &self,
        query: Q,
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
            + CellValue
            + 'static,
    {
        self.__server_ctx()
            .query_map(query, self.__request().clone())
    }

    /// Subscribe to a query keyed by canonical `Arc<str>` ids.
    fn query_map_by_str<Q>(&self, query: Q) -> CellMap<Arc<str>, Arc<Q::Item>, CellImmutable>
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
            + CellValue
            + 'static,
    {
        self.__server_ctx()
            .query_map_by_str(query, self.__request().clone())
    }

    /// Subscribe to a query and get an untyped (erased `AnyItem`) reactive map.
    fn query_map_untyped<Q>(&self, query: Q) -> crate::query::FilteredCellMap
    where
        Q: crate::query::QueryFactory
            + crate::query::QueryHandler
            + QueryParams
            + Clone
            + Send
            + Sync
            + 'static,
        Q::Item: DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        self.__server_ctx()
            .query_map_untyped(query, self.__request().clone())
    }

    /// Subscribe to a query and get its incremental `MapDiff` stream.
    fn query_diff<Q>(&self, query: Q) -> QueryDiffCell<Q::Item>
    where
        Q: crate::query::QueryFactory
            + crate::query::QueryHandler
            + QueryParams
            + Clone
            + Send
            + Sync
            + 'static,
        Q::Item: DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        use hyphae::{MapExt, Materialize};
        self.query_map_untyped(query)
            .diffs()
            .map(|diff| crate::item::downcast_any_item_map_diff::<Q::Item>(diff, "query_diff"))
            .materialize()
    }

    /// Reactive filter parameters: a live `Cell` filter instead of a value.
    fn query_live<F>(
        &self,
        filter_cell: impl hyphae::Watchable<F>,
    ) -> CellMap<<F::Item as WithTypedId>::Id, Arc<F::Item>, CellImmutable>
    where
        F: LiveFilterQuery,
        F::Item: WithTypedId,
    {
        self.__server_ctx()
            .query_live_with_request(filter_cell, self.__request().clone())
    }
}

/// Read-only graph access, granted exactly alongside canonical querying.
pub trait GraphQuerying: ServerScoped {
    /// Select a registered edge type for typed one-hop and reactive lookups.
    fn edges<E>(&self) -> crate::graph::EdgeQuery<'_, E>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
    {
        self.__server_ctx()
            .edges::<E>()
            .readable_by(&self.__request().read_access())
    }

    /// Start a bounded traversal over one registered edge type.
    fn traverse<E>(&self) -> crate::graph::TraversalBuilder<'_, E>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
    {
        self.__server_ctx()
            .traverse::<E>()
            .readable_by(&self.__request().read_access())
    }
}

/// Full-text search over `#[searchable]` fields.
pub trait Searching: ServerScoped {
    /// Matching entity ids (up to `limit`), backed by the per-type search
    /// index. Only rows the request may read are matched.
    fn search(&self, entity_type: &str, query: &str, limit: usize) -> Vec<Arc<str>> {
        let ctx = self.__server_ctx();
        let mut read = self.__request().read_access();
        if read.filtering(entity_type).is_none() {
            return ctx.search_index().search(entity_type, query, limit);
        }
        // Ranked best first, so the readable prefix is the readable top
        // `limit`. A hit whose row is not in this context fails closed.
        //
        // The index follows the delivered rows, so a hit can be for words
        // that a row no longer has. A hit counts when the row that the
        // caller may read, as the stores have it between steps, has the
        // words itself. Else a hit would tell of words in content that the
        // caller could never read.
        let index = ctx.search_index();
        index
            .search(entity_type, query, usize::MAX)
            .into_iter()
            .filter(|id| {
                crate::query::readable_id(entity_type, id, &mut read, &ctx.registry)
                    .is_some_and(|row| index.matches(row.as_ref(), query))
            })
            .take(limit)
            .collect()
    }

    /// What [`Self::search`] gives now, without the rows that the request may
    /// not read any more. It finds no new rows.
    fn search_answer(
        &self,
        entity_type: &str,
        query: &str,
        limit: usize,
    ) -> Cell<Arc<Vec<Arc<str>>>, CellImmutable> {
        let found = self.search(entity_type, query, limit);
        let read = self.__request().read_access();
        if read.filtering(entity_type).is_none() {
            return Cell::new(Arc::new(found)).lock();
        }
        let registry = self.__server_ctx().registry.clone();
        let rows = (registry.clone(), entity_type.to_owned());
        crate::report::live_answer(&registry, None, [entity_type], move || {
            let (registry, entity_type) = &rows;
            let mut read = read.clone();
            found
                .iter()
                .filter(|id| {
                    crate::query::readable_id(entity_type, id, &mut read, registry).is_some()
                })
                .cloned()
                .collect()
        })
    }
}

/// Compose sub-reports (reports depending on reports).
pub trait Reporting: ServerScoped {
    /// Subscribe to a sub-report; the framework memoizes the compute by cache
    /// key so concurrent requests share one computation.
    fn report<R>(&self, report: R) -> Cell<Arc<R::Output>, CellImmutable>
    where
        R: ReportHandler + ReportId + CacheKey + Clone + Serialize + 'static,
    {
        self.__server_ctx().report(report, self.__request().clone())
    }
}

/// Emit typed events — the write capability. Every method emits a SET/DEL of a
///
/// typed entity, applied immediately: command emits never route through the
/// WS-ingest time-window buffer (that buffer is for wire ingest only). A
/// report/view/query handler does not `impl EventPublishing`, so it has no
/// `emit_*` in scope and physically cannot mutate state — an `E0599`, not a
/// convention.
pub trait EventPublishing: ServerScoped {
    #[doc(hidden)]
    fn __operation_provenance(&self) -> Option<crate::server::OperationProvenance> {
        None
    }

    #[doc(hidden)]
    fn __command_id(&self) -> &Arc<str>;

    /// Who the emitted writes are made by, checked by the row policy at
    /// commit. The default writes as the system, as every implementation did
    /// before row access existed. Myko's own request contexts override it
    /// with the caller.
    #[doc(hidden)]
    fn __write_authority(&self) -> &crate::server::WriteAuthority {
        static SYSTEM: crate::server::WriteAuthority = crate::server::WriteAuthority::System {
            reason: "EventPublishing implementation without a writer",
        };
        &SYSTEM
    }

    #[doc(hidden)]
    fn __emit_err(&self, message: impl std::fmt::Display) -> CommandError {
        CommandError::new(
            self.__request().tx.to_string(),
            self.__command_id().to_string(),
            message.to_string(),
        )
    }

    /// Emit a SET event for an item.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn emit_set<T>(&self, item: impl std::ops::Deref<Target = T>) -> Result<(), CommandError>
    where
        T: Eventable + Serialize + Clone + 'static,
    {
        let _operation = self
            .__operation_provenance()
            .map(|p| self.__server_ctx().operation_scope(p));
        self.__server_ctx()
            .set_with_origin(
                self.__write_authority(),
                &*item,
                crate::server::Origin::Local,
            )
            .map_err(|e| self.__emit_err(e))
    }

    /// Emit a live-only SET for an in-progress interaction. The final value
    /// should be emitted with [`Self::emit_set`] when the interaction ends.
    ///
    /// # Errors
    ///
    /// Returns an error when the transient update cannot be applied.
    fn emit_set_transient<T>(
        &self,
        item: impl std::ops::Deref<Target = T>,
    ) -> Result<(), CommandError>
    where
        T: Eventable + Serialize + Clone + 'static,
    {
        let _operation = self
            .__operation_provenance()
            .map(|p| self.__server_ctx().operation_scope(p));
        self.__server_ctx()
            .set_with_origin(
                self.__write_authority(),
                &*item,
                crate::server::Origin::Transient,
            )
            .map_err(|e| self.__emit_err(e))
    }

    /// Emit a batch of typed SET events (applied immediately, in one bulk pass).
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn emit_set_batch<T: Eventable + Serialize + Clone + 'static>(
        &self,
        items: &[T],
    ) -> Result<(), CommandError> {
        let anys: Vec<_> = items
            .iter()
            .map(|item| -> Arc<dyn crate::item::AnyItem> { Arc::new(item.clone()) })
            .collect();
        let _operation = self
            .__operation_provenance()
            .map(|p| self.__server_ctx().operation_scope(p));
        self.__server_ctx()
            .batch_set_dyn_with_origin(
                self.__write_authority(),
                &anys,
                crate::server::Origin::Local,
            )
            .map_err(|e| self.__emit_err(e))
    }

    /// Emit a mixed batch of type-erased SET events (applied immediately).
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn emit_set_any_batch<I>(&self, items: I) -> Result<(), CommandError>
    where
        I: IntoIterator<Item = Arc<dyn crate::item::AnyItem>>,
    {
        let _operation = self
            .__operation_provenance()
            .map(|p| self.__server_ctx().operation_scope(p));
        let items: Vec<_> = items.into_iter().collect();
        self.__server_ctx()
            .batch_set_dyn_with_origin(
                self.__write_authority(),
                &items,
                crate::server::Origin::Local,
            )
            .map_err(|e| self.__emit_err(e))
    }

    /// Emit a DEL event for an item.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn emit_del<T>(&self, item: impl std::ops::Deref<Target = T>) -> Result<(), CommandError>
    where
        T: Eventable + Serialize + Clone + 'static,
    {
        let _operation = self
            .__operation_provenance()
            .map(|p| self.__server_ctx().operation_scope(p));
        self.__server_ctx()
            .del_with_origin(
                self.__write_authority(),
                &*item,
                crate::server::Origin::Local,
            )
            .map_err(|e| self.__emit_err(e))
    }

    /// Emit a batch of typed DEL events (applied immediately, in one bulk pass).
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn emit_del_batch<'a, T, I>(&self, items: I) -> Result<(), CommandError>
    where
        T: Eventable + Serialize + Clone + 'static,
        I: IntoIterator<Item = &'a T>,
        T: 'a,
    {
        let anys: Vec<_> = items
            .into_iter()
            .map(|item| -> Arc<dyn crate::item::AnyItem> { Arc::new(item.clone()) })
            .collect();
        let _operation = self
            .__operation_provenance()
            .map(|p| self.__server_ctx().operation_scope(p));
        self.__server_ctx()
            .batch_del_dyn_with_origin(
                self.__write_authority(),
                &anys,
                crate::server::Origin::Local,
            )
            .map_err(|e| self.__emit_err(e))
    }

    /// Atomically reconcile disjoint typed upserts and deletions as one
    /// final-state reactive batch.
    ///
    /// # Errors
    ///
    /// Returns an error when authoritative validation or persistence fails.
    fn emit_replace_batch<T>(&self, upserts: &[T], deletes: &[Arc<T>]) -> Result<(), CommandError>
    where
        T: Eventable + Serialize + Clone + 'static,
    {
        let upserts = upserts
            .iter()
            .map(|item| -> Arc<dyn crate::item::AnyItem> { Arc::new(item.clone()) });
        let deletes = deletes
            .iter()
            .cloned()
            .map(|item| -> Arc<dyn crate::item::AnyItem> { item });
        let _operation = self
            .__operation_provenance()
            .map(|p| self.__server_ctx().operation_scope(p));
        self.__server_ctx()
            .submit_replace_mutation(
                self.__write_authority(),
                upserts.into_iter().collect(),
                deletes.into_iter().collect(),
                crate::server::Origin::Local,
            )
            .map_err(|e| self.__emit_err(e))
    }

    /// Atomically reconcile mixed type-erased upserts and deletions as one
    /// final-state reactive batch.
    ///
    /// # Errors
    ///
    /// Returns an error when authoritative validation or persistence fails.
    fn emit_replace_any_batch<U, D>(&self, upserts: U, deletes: D) -> Result<(), CommandError>
    where
        U: IntoIterator<Item = Arc<dyn crate::item::AnyItem>>,
        D: IntoIterator<Item = Arc<dyn crate::item::AnyItem>>,
    {
        let _operation = self
            .__operation_provenance()
            .map(|p| self.__server_ctx().operation_scope(p));
        self.__server_ctx()
            .submit_replace_mutation(
                self.__write_authority(),
                upserts.into_iter().collect(),
                deletes.into_iter().collect(),
                crate::server::Origin::Local,
            )
            .map_err(|e| self.__emit_err(e))
    }

    /// Apply a batch of pre-built raw events (SET or DEL), applied immediately.
    ///
    /// The one raw-`MEvent` path — for type-erased imports where the caller
    /// already holds erased JSON + entity-type strings rather than typed
    /// entities. Returns the number of events applied.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn emit_event_batch(&self, events: Vec<MEvent>) -> Result<usize, CommandError> {
        let _operation = self
            .__operation_provenance()
            .map(|p| self.__server_ctx().operation_scope(p));
        self.__server_ctx()
            .apply_events_immediate_as(self.__write_authority(), events)
            .map_err(|e| self.__emit_err(e))
    }
}

/// Dispatch nested commands — compose handlers by executing another command in
///
/// the same transaction. Independent of [`EventPublishing`]: a context may be
/// allowed to emit events without being allowed to send commands, or vice
/// versa, since each is its own trait.
pub trait CommandSending: ServerScoped {
    #[doc(hidden)]
    fn __command_ctx(&self) -> CommandContext;

    /// Execute another command within this context. The nested command shares
    /// the same transaction and is consumed by execution.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn execute_command<C: CommandHandler>(&self, cmd: C) -> Result<C::Result, CommandError> {
        // Bounded-cardinality span (per command id, never per-invocation) so a
        // profiler shows which commands fire hot.
        let _span = tracing::trace_span!("myko.command", cmd = C::command_id_static()).entered();
        // "internal": composed in-process by another handler/saga, not a fresh
        // wire arrival — see `dispatch_metrics::record_command`.
        crate::server::dispatch_metrics::record_command(C::command_id_static(), "internal");
        cmd.execute(self.__command_ctx())
    }
}

/// Subscribe to view dependencies (reuse incremental map-native view logic).
pub trait Viewing: ServerScoped {
    /// Subscribe to a view and get a typed reactive `CellMap`.
    fn view<V>(&self, view: V) -> crate::core::view::TypedViewCellMap<V::Item>
    where
        V: crate::core::view::ViewFactory + Clone,
        V::Item: DeserializeOwned + Clone + std::fmt::Debug,
    {
        self.__server_ctx().view(view, self.__request().clone())
    }

    /// Subscribe to a view and get an untyped (erased) reactive map.
    fn view_map_untyped<V>(&self, view: V) -> crate::core::view::FilteredViewCellMap
    where
        V: crate::core::view::ViewFactory + Clone + Send + Sync + 'static,
        V::Item: DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        self.__server_ctx()
            .view_map_untyped(view, self.__request().clone())
    }
}

/// Reach live peer servers (federation).
pub trait PeerAccess: ServerScoped {
    /// The live peer client for a peer server id, if present.
    fn peer_client(&self, peer_id: &str) -> Option<Arc<crate::client::MykoClient>> {
        self.__server_ctx().peer_client(peer_id)
    }
    /// A reactive tick that updates when peer-client membership changes.
    fn peer_clients_tick(&self) -> Cell<u64, CellImmutable> {
        self.__server_ctx().peer_clients_tick()
    }
}

/// Read-only access to durable entity history.
///
/// This capability deliberately does not require [`ServerScoped`], so query
/// builders can read history without gaining access to command or event
/// publishing facilities on the full server context.
///
/// The history has rows as they were, and rows that are gone. A page is judged
/// once for the caller, and an answer that holds it does not follow the row
/// when the row moves. So a query build that reads it can pick stored
/// rows of a protected type, and it cannot change them or make up its own.
/// Such a row goes out only while the caller may read the stored row and the
/// two are equal. A build that has to give other rows reads through
/// [`QueryBuildContext::registry`](crate::query::QueryBuildContext::registry),
/// or gives rows of a type that nothing protects. Those go out as they are.
pub trait HistoryReading: sealed::Sealed {
    #[doc(hidden)]
    fn __history_replay(&self) -> Option<&Arc<dyn crate::server::HistoryReplayProvider>>;

    #[doc(hidden)]
    fn __history_reader(
        &self,
        key: crate::server::HistoryEntityKey,
    ) -> Result<(crate::server::HistoryReader, crate::query::ReadAccess), String>;

    /// Read one durable-history window for an entity, newest first. A request
    /// that may not read the row gets the page of a row that never was, as
    /// [`EntityHistory`](crate::query::EntityHistory) gives it.
    ///
    /// # Errors
    ///
    /// Returns an error when no history provider is configured or the page
    /// cannot be read.
    fn entity_history_page(
        &self,
        key: &crate::server::HistoryEntityKey,
        window: &crate::wire::QueryWindow,
    ) -> Result<crate::server::HistoryPage, String> {
        let (reader, mut read) = self.__history_reader(key.clone())?;
        reader.page(window, &mut read)
    }

    /// Stream cell for committed history rows observed by the backend.
    fn committed_history_event(
        &self,
    ) -> Cell<Option<Arc<crate::server::CommittedHistoryEvent>>, CellImmutable> {
        self.__history_replay().map_or_else(
            || Cell::new(None).lock(),
            |provider| provider.committed_history_event(),
        )
    }
}

/// Point-in-time history replay and persistence health.
pub trait Replaying: ServerScoped + HistoryReading {
    /// Live persist-health counters (queued, errors, throughput).
    fn persist_health(&self) -> Arc<crate::server::PersistHealth> {
        self.__server_ctx().persist_health()
    }
    /// Replay historical events into a temporary `StoreRegistry`. Errs if no
    /// history-replay provider is configured.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    fn replay_store(&self, until: &str) -> Result<Arc<StoreRegistry>, String> {
        let ctx = self.__server_ctx();
        let provider = ctx
            .history_replay()
            .ok_or_else(|| "No history replay provider configured".to_string())?;
        crate::server::aside(|| provider.replay_to_store(until, &ctx.handler_registry))
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Capability matrix — compile-time guard.
//
// Which capabilities each context carries is public API, and on wasm it has
// *no in-crate callers*: the only code that calls `view_ctx.query_map(..)` on
// a wasm build lives in consumer entity crates, which compile to wasm32
// because the leptos UI cdylibs pull them in. So re-gating a capability here
// passes myko's own `check-wasm` silently and breaks only downstream, one
// crate at a time as each gets pulled into a wasm build (that is exactly how
// `ViewBuildContext::query_map` went missing). These assertions give every
// capability an in-crate caller on both targets, so `check-wasm` fails here
// first.
//
// Never called — an un-called fn body is still fully type-checked.
// ─────────────────────────────────────────────────────────────────────────
const fn capability_matrix() {
    const fn querying<T: Querying>() {}
    const fn searching<T: Searching>() {}
    const fn reporting<T: Reporting>() {}
    const fn event_publishing<T: EventPublishing>() {}
    const fn command_sending<T: CommandSending>() {}
    const fn viewing<T: Viewing>() {}
    const fn peer_access<T: PeerAccess>() {}
    const fn replaying<T: Replaying>() {}
    const fn history_reading<T: HistoryReading>() {}

    use crate::core::{
        query::QueryBuildContext,
        report::ReportContext,
        view::{ViewBuildContext, ViewContext},
    };

    querying::<ReportContext>();
    searching::<ReportContext>();
    reporting::<ReportContext>();

    querying::<ViewContext>();
    searching::<ViewContext>();
    reporting::<ViewContext>();

    querying::<ViewBuildContext>();
    searching::<ViewBuildContext>();
    reporting::<ViewBuildContext>();

    event_publishing::<CommandContext>();
    command_sending::<CommandContext>();

    viewing::<ReportContext>();
    peer_access::<ReportContext>();
    replaying::<ReportContext>();
    history_reading::<ReportContext>();
    history_reading::<QueryBuildContext>();
    viewing::<ViewContext>();
    viewing::<ViewBuildContext>();
}

const _: () = capability_matrix();
