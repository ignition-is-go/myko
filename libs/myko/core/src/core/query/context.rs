//! Minimal server context for query handlers.

use std::sync::{Arc, Mutex, PoisonError};

use hyphae::{Cell, CellImmutable, CellMap};

use super::{
    cell::FilteredCellMap, readable::Marks, registration::QueryFactory, request::QueryRequest,
    traits::AnyQuery,
};
use crate::{
    core::report::{ReportFactory, ReportHandler, ReportOutputType},
    request::RequestContext,
    server::MykoServerContext,
    store::{EntityStore, StoreRegistry},
};

/// Minimal server context provided to query handlers.
///
/// This is a lightweight context that provides queries access to:
/// - Server identity (`host_id`)
/// - Entity stores (`registry`)
///
/// For more capabilities (publishing, relationships), use `MykoServerContext`.
#[derive(Clone, Debug)]
pub struct QueryContext {
    pub req: Arc<RequestContext>,
}

impl crate::core::capability::sealed::Sealed for QueryContext {}
impl crate::core::capability::RequestScoped for QueryContext {
    fn __request(&self) -> &Arc<RequestContext> {
        &self.req
    }
}

/// Server-only context for advanced query composition.
///
/// Use this from `QueryHandler::build_view` to compose query cells from other
/// queries while preserving request context (tx, `host_id`, lineage).
#[derive(Clone)]
pub struct QueryBuildContext {
    pub query_context: Arc<QueryContext>,
    registry: Arc<StoreRegistry>,
    server_ctx: Option<Arc<MykoServerContext>>,
    /// What the build was given that nobody judged for the caller. Shared by
    /// every clone.
    marks: Arc<Marks>,
    /// Whether the rows that come out of the build are judged row by row
    /// when it was given unjudged ones.
    output_judged: bool,
    /// The stores that this build was given. A build that watches single
    /// rows of one does not hold it, so its answer does.
    judged: Arc<Mutex<Vec<Arc<EntityStore>>>>,
    /// Whether what it builds is read once and dropped.
    once: bool,
}

/// The stores as the caller of one query sees them.
///
/// Each holds the rows that the caller may read, as the stores have them. So
/// a query may change these rows, or join them into others, and tells nothing
/// that its caller may not read.
pub struct QueryStores(QueryBuildContext);

impl QueryStores {
    /// The rows of `entity_type` that the caller may read.
    #[must_use]
    pub fn get_or_create(&self, entity_type: &str) -> Arc<EntityStore> {
        let Self(ctx) = self;
        let read = ctx.query_context.req.read_access();
        // What a build makes of unjudged rows is judged after it, if the type
        // of its rows is one that is judged.
        if (ctx.output_judged && ctx.marks.stored()) || read.filtering(entity_type).is_none() {
            return ctx.registry.get_or_create(entity_type);
        }
        let judged = if ctx.once {
            super::readable::readable_store_now(entity_type, &read, &ctx.registry)
        } else {
            super::readable::readable_store(entity_type, &read, &ctx.registry)
        };
        let judged = Arc::new(judged.unwrap_or_default());
        ctx.judged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(judged.clone());
        judged
    }
}

impl QueryBuildContext {
    #[must_use]
    pub fn new(
        query_context: Arc<QueryContext>,
        registry: Arc<StoreRegistry>,
        server_ctx: Option<Arc<MykoServerContext>>,
    ) -> Self {
        Self {
            query_context,
            registry,
            server_ctx,
            marks: Arc::default(),
            output_judged: false,
            judged: Arc::default(),
            once: false,
        }
    }

    /// This build, which is read once. Its stores are judged for it alone. One
    /// that open answers use has a change when that is delivered, which can be
    /// after the write returned.
    pub(super) const fn once(mut self) -> Self {
        self.once = true;
        self
    }

    /// This build, which gives rows of `entity_type`.
    pub(crate) fn giving(mut self, entity_type: &str) -> Self {
        self.output_judged = self
            .query_context
            .req
            .read_access()
            .filtering(entity_type)
            .is_some();
        self
    }

    /// The judged stores that this build was given so far. Whoever keeps what
    /// it built keeps them too.
    pub(super) fn take_stores(&self) -> Vec<Arc<EntityStore>> {
        std::mem::take(&mut *self.judged.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// `built`, which lives with the judged stores that its build was given.
    pub(crate) fn with_its_stores(&self, built: FilteredCellMap) -> FilteredCellMap {
        let stores = self.take_stores();
        if stores.is_empty() {
            return built;
        }
        let out = CellMap::new();
        let to = out.downgrade();
        out.own(built.subscribe_diffs(move |diff| {
            let _held = &stores;
            if let Some(out) = to.upgrade() {
                out.apply_diff_owned(diff.clone());
            }
        }));
        out.lock()
    }

    pub(super) const fn marks(&self) -> &Arc<Marks> {
        &self.marks
    }

    /// This build as a registered source of rows sees it. The rows of such a
    /// source are judged by their own content, whatever it made them of, so
    /// what it is told does not mark the build that asks it.
    pub(super) fn for_source(&self) -> Self {
        let marks = Arc::<Marks>::default();
        marks.give_stored();
        Self {
            marks,
            ..self.clone()
        }
    }

    /// Build a reactive `CellMap` for another query using the same request context.
    ///
    /// Delegates to `MykoServerContext::query_map_untyped`, which is the canonical
    /// cached path. A previous local `subquery_cache` was removed so that
    /// dedupe lives in exactly one place (the server context).
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn query<Q>(&self, query: Q) -> Result<FilteredCellMap, String>
    where
        Q: QueryFactory + Clone,
        Q::Item: crate::core::item::Eventable
            + crate::common::with_id::WithId
            + serde::de::DeserializeOwned
            + Clone
            + std::fmt::Debug
            + Send
            + Sync
            + 'static,
    {
        if let Some(server_ctx) = self.server_ctx.clone() {
            return Ok(server_ctx.query_map_untyped(query, self.query_context.req.clone()));
        }

        // Fallback for test/wasm contexts that don't carry a MykoServerContext.
        // Builds the cell directly via the type's cell factory.
        let wrapped = QueryRequest::with_tx(query, self.query_context.req.tx.clone());
        let any_query: Arc<dyn AnyQuery> = Arc::new(wrapped);
        Q::cell_factory(
            any_query,
            self.registry.clone(),
            self.query_context.req.clone(),
            self.server_ctx.clone(),
        )
    }

    /// Build a reactive cell for a report using the same request context.
    ///
    /// A report can read [as the system](crate::report::ReportContext::as_system),
    /// and nothing here tells whether it did. So a build that asks for a
    /// report can pick stored rows of a protected type, and it cannot change
    /// them or make up its own. Such a row goes out only while the caller may
    /// read the stored row and the two are equal.
    ///
    /// A build that has to give other rows reads through [`Self::registry`],
    /// or gives rows of a type that nothing protects. Those go out as they
    /// are, with whatever the report told. Who writes the report and the
    /// query decides that.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn report<R>(
        &self,
        report: R,
    ) -> Result<Cell<Arc<<R as ReportOutputType>::Output>, CellImmutable>, String>
    where
        R: ReportFactory + ReportHandler<Output = <R as ReportOutputType>::Output> + Clone,
        <R as ReportOutputType>::Output:
            crate::common::to_value::ToValue + std::fmt::Debug + Send + Sync + 'static,
    {
        let Some(server_ctx) = self.server_ctx.clone() else {
            return Err("QueryBuildContext.report requires server context".to_string());
        };

        self.marks.tell();
        Ok(server_ctx.report(report, self.query_context.req.clone()))
    }

    /// The rows that the caller may read, by entity type.
    #[must_use]
    pub fn registry(&self) -> QueryStores {
        QueryStores(self.clone())
    }

    /// Every row, for a generated query that gives rows as they are stored.
    /// What it gives is judged row by row against the stores, so a row that
    /// it changed is not shown.
    #[doc(hidden)]
    #[must_use]
    pub fn __stored(&self) -> Arc<StoreRegistry> {
        self.marks.give_stored();
        self.registry.clone()
    }

    /// The caller's gate for edge type `E`, `None` when it sees every edge.
    fn edge_gate<E: crate::graph::GraphEdge>(&self) -> Option<crate::query::EdgeGate> {
        crate::query::EdgeGate::new(
            E::ENTITY_NAME_STATIC,
            &self.query_context.req.read_access(),
            &self.registry,
        )
    }

    fn gate_edges<E: crate::graph::GraphEdge>(
        &self,
        edges: Result<FilteredCellMap, String>,
    ) -> Result<FilteredCellMap, String> {
        match self.edge_gate::<E>() {
            Some(gate) => edges.map(|edges| gate.watch(edges)),
            None => edges,
        }
    }

    /// Build an index-seeded graph watch for generated edge queries.
    #[doc(hidden)]
    pub fn graph_watch_at<E>(
        &self,
        position: crate::graph::EndPosition,
        endpoint: &crate::graph::EndpointValue,
    ) -> Result<FilteredCellMap, String>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
    {
        let server = self
            .server_ctx
            .as_ref()
            .ok_or_else(|| "graph query requires server context".to_string())?;
        let graph = server
            .graph_index()
            .ok_or_else(|| "application has no graph registrations".to_string())?;
        self.gate_edges::<E>(
            graph
                .watch_at(E::ENTITY_NAME_STATIC, position, endpoint)
                .map_err(|error| error.to_string()),
        )
    }

    /// Build one index-seeded graph watch for a union of endpoint addresses.
    #[doc(hidden)]
    pub fn graph_watch_many_at<E>(
        &self,
        position: crate::graph::EndPosition,
        endpoints: &[crate::graph::EndpointValue],
    ) -> Result<FilteredCellMap, String>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
    {
        let server = self
            .server_ctx
            .as_ref()
            .ok_or_else(|| "graph query requires server context".to_string())?;
        let graph = server
            .graph_index()
            .ok_or_else(|| "application has no graph registrations".to_string())?;
        self.gate_edges::<E>(
            graph
                .watch_many_at(E::ENTITY_NAME_STATIC, position, endpoints)
                .map_err(|error| error.to_string()),
        )
    }

    /// Build a routed live view of one concrete entity type reached through
    /// matching graph edges.
    #[doc(hidden)]
    pub fn graph_related_at<E, T>(
        &self,
        edge_position: crate::graph::EndPosition,
        endpoint: &crate::graph::EndpointValue,
        related_position: crate::graph::EndPosition,
    ) -> Result<FilteredCellMap, String>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
        T: crate::graph::EntityEndpointSpec,
    {
        let edges = self.graph_watch_at::<E>(edge_position, endpoint)?;
        let edges = crate::item::typed_map_arc_from_any_item::<E>(
            edges,
            "QueryBuildContext::graph_related_at",
        );
        Ok(crate::graph::graph_related_entity_watch::<E, T>(
            &edges,
            self.__stored().as_ref(),
            related_position,
        ))
    }

    /// Build a routed live union of one concrete entity type reached through
    /// any of several endpoint addresses.
    #[doc(hidden)]
    pub fn graph_related_many_at<E, T>(
        &self,
        edge_position: crate::graph::EndPosition,
        endpoints: &[crate::graph::EndpointValue],
        related_position: crate::graph::EndPosition,
    ) -> Result<FilteredCellMap, String>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
        T: crate::graph::EntityEndpointSpec,
    {
        let edges = self.graph_watch_many_at::<E>(edge_position, endpoints)?;
        let edges = crate::item::typed_map_arc_from_any_item::<E>(
            edges,
            "QueryBuildContext::graph_related_many_at",
        );
        Ok(crate::graph::graph_related_entity_watch::<E, T>(
            &edges,
            self.__stored().as_ref(),
            related_position,
        ))
    }

    /// Build a routed live view of the distinct entities adjacent through an
    /// undirected edge type.
    #[doc(hidden)]
    pub fn graph_neighbors_at<E, T>(
        &self,
        endpoint: &crate::graph::EndpointValue,
    ) -> Result<FilteredCellMap, String>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
        T: crate::graph::EntityEndpointSpec,
    {
        let server = self
            .server_ctx
            .as_ref()
            .ok_or_else(|| "graph query requires server context".to_string())?;
        let graph = server
            .graph_index()
            .ok_or_else(|| "application has no graph registrations".to_string())?;
        let edges = self.gate_edges::<E>(
            graph
                .watch_incident(E::ENTITY_NAME_STATIC, endpoint)
                .map_err(|error| error.to_string()),
        )?;
        let edges = crate::item::typed_map_arc_from_any_item::<E>(
            edges,
            "QueryBuildContext::graph_neighbors_at",
        );
        Ok(crate::graph::graph_neighbor_entity_watch::<E, T>(
            &edges,
            self.__stored().as_ref(),
            endpoint,
        ))
    }

    /// Build an index-seeded exact-pair graph watch for generated edge queries.
    #[doc(hidden)]
    pub fn graph_watch_between<E>(
        &self,
        a: &crate::graph::EndpointValue,
        b: &crate::graph::EndpointValue,
    ) -> Result<FilteredCellMap, String>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
    {
        let server = self
            .server_ctx
            .as_ref()
            .ok_or_else(|| "graph query requires server context".to_string())?;
        let graph = server
            .graph_index()
            .ok_or_else(|| "application has no graph registrations".to_string())?;
        self.gate_edges::<E>(
            graph
                .watch_between(E::ENTITY_NAME_STATIC, a, b)
                .map_err(|error| error.to_string()),
        )
    }

    /// Build a bounded, index-backed graph watch without materializing the
    /// complete matching edge set in the WebSocket session.
    #[doc(hidden)]
    pub fn graph_window_at<E>(
        &self,
        position: crate::graph::EndPosition,
        endpoint: &crate::graph::EndpointValue,
        window: crate::wire::QueryWindow,
    ) -> Result<Option<super::WindowedQuerySource>, String>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
    {
        // A pushed-down window pages edges before the gate could drop
        // any, so a restricted caller's window is taken over the gated map.
        if self.edge_gate::<E>().is_some() {
            return Ok(None);
        }
        let server = self
            .server_ctx
            .as_ref()
            .ok_or_else(|| "graph query requires server context".to_string())?;
        let graph = server
            .graph_index()
            .ok_or_else(|| "application has no graph registrations".to_string())?;
        graph
            .watch_window_at(E::ENTITY_NAME_STATIC, position, endpoint, window)
            .map_err(|error| error.to_string())
    }

    /// Build one bounded, index-backed union watch for several endpoints.
    #[doc(hidden)]
    pub fn graph_window_many_at<E>(
        &self,
        position: crate::graph::EndPosition,
        endpoints: &[crate::graph::EndpointValue],
        window: crate::wire::QueryWindow,
    ) -> Result<Option<super::WindowedQuerySource>, String>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
    {
        // A pushed-down window pages edges before the gate could drop
        // any, so a restricted caller's window is taken over the gated map.
        if self.edge_gate::<E>().is_some() {
            return Ok(None);
        }
        let server = self
            .server_ctx
            .as_ref()
            .ok_or_else(|| "graph query requires server context".to_string())?;
        let graph = server
            .graph_index()
            .ok_or_else(|| "application has no graph registrations".to_string())?;
        graph
            .watch_window_many_at(E::ENTITY_NAME_STATIC, position, endpoints, window)
            .map_err(|error| error.to_string())
    }

    /// Build a bounded, index-backed exact-pair graph watch.
    #[doc(hidden)]
    pub fn graph_window_between<E>(
        &self,
        a: &crate::graph::EndpointValue,
        b: &crate::graph::EndpointValue,
        window: crate::wire::QueryWindow,
    ) -> Result<Option<super::WindowedQuerySource>, String>
    where
        E: crate::graph::GraphEdge,
        E::Ends: crate::graph::TypedEdgeEnds,
    {
        // A pushed-down window pages edges before the gate could drop
        // any, so a restricted caller's window is taken over the gated map.
        if self.edge_gate::<E>().is_some() {
            return Ok(None);
        }
        let server = self
            .server_ctx
            .as_ref()
            .ok_or_else(|| "graph query requires server context".to_string())?;
        let graph = server
            .graph_index()
            .ok_or_else(|| "application has no graph registrations".to_string())?;
        graph
            .watch_window_between(E::ENTITY_NAME_STATIC, a, b, window)
            .map_err(|error| error.to_string())
    }
}

// Query build keeps its own `query`/`report` (fallible over an optional
// server context) and `registry` inherent — they don't fit the infallible
// capability traits — but adopts RequestScoped for tx/host_id/lineage.
impl crate::core::capability::sealed::Sealed for QueryBuildContext {}
impl crate::core::capability::RequestScoped for QueryBuildContext {
    fn __request(&self) -> &Arc<RequestContext> {
        &self.query_context.req
    }
}
impl crate::core::capability::HistoryReading for QueryBuildContext {
    /// The history has rows as they were and rows that are gone. It marks the
    /// build as [`QueryBuildContext::report`] does.
    fn __history_replay(&self) -> Option<&Arc<dyn crate::server::HistoryReplayProvider>> {
        self.marks.tell();
        self.server_ctx
            .as_ref()
            .and_then(|server| server.history_replay())
    }

    fn __history_reader(
        &self,
        key: crate::server::HistoryEntityKey,
    ) -> Result<(crate::server::HistoryReader, crate::query::ReadAccess), String> {
        self.marks.tell();
        let read = self.query_context.req.read_access();
        let (server, registry) = (self.server_ctx.as_deref(), self.registry.clone());
        crate::server::HistoryReader::new(server, registry, key, &read).map(|reader| (reader, read))
    }
}
