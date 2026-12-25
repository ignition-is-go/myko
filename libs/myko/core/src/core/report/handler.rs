use std::sync::Arc;

use hyphae::{Definite, Materialize};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    common::to_value::ToValue,
    core::capability::{
        GraphQuerying, PeerAccess, Querying, RegistryScoped, Replaying, Reporting, RequestScoped,
        Searching, ServerScoped, Viewing,
    },
    request::{RequestCacheScope, RequestContext},
    server::MykoServerContext,
    store::StoreRegistry,
};

/// Context provided to report handlers for accessing dependencies.
///
/// `ReportContext` allows handlers to:
/// - Subscribe to queries and get reactive streams
/// - Access the report arguments directly via `&self` fields (e.g. `self.target_id`)
/// - Access request context (tx, `client_id`, lineage, `host_id`)
#[derive(Clone)]
pub struct ReportContext {
    /// Request context with tracing information (tx, `client_id`, lineage, `host_id`).
    pub req: Arc<RequestContext>,
    /// Store registry for reactive entity lookups (available on all targets).
    /// Named `store_registry` so it doesn't shadow the `registry()` method
    /// from [`RegistryScoped`].
    pub(crate) store_registry: Arc<StoreRegistry>,
    server_ctx: Arc<MykoServerContext>,
    /// The request reads are made for after [`ReportContext::as_system`].
    system_reader: Option<Arc<RequestContext>>,
}

impl ReportContext {
    #[doc(hidden)]
    #[must_use]
    pub fn entity_query_source(
        &self,
        entity_type: &str,
        query: &dyn std::any::Any,
    ) -> crate::query::FilteredCellMap {
        self.server_ctx
            .noting(|| self.entity_query_source_noted(entity_type, query))
    }

    fn entity_query_source_noted(
        &self,
        entity_type: &str,
        query: &dyn std::any::Any,
    ) -> crate::query::FilteredCellMap {
        let context = crate::query::QueryBuildContext::new(
            Arc::new(crate::query::QueryContext {
                req: self.__request().clone(),
            }),
            self.store_registry.clone(),
            Some(self.server_ctx.clone()),
        );
        let source = crate::query::registered_entity_source(&context, entity_type, query)
            .unwrap_or_else(|| {
                self.store_registry
                    .get_or_create(entity_type)
                    .as_ref()
                    .clone()
                    .lock()
            });
        crate::query::readable(
            source,
            entity_type,
            &self.__request().read_access(),
            &self.store_registry,
        )
    }

    /// As [`Self::entity_query_source`], for a report of the one row `id`.
    #[doc(hidden)]
    #[must_use]
    pub fn entity_row_source(
        &self,
        entity_type: &str,
        id: &Arc<str>,
        query: &dyn std::any::Any,
    ) -> crate::query::FilteredCellMap {
        if crate::query::has_entity_source(entity_type)
            || self
                .__request()
                .read_access()
                .filtering(entity_type)
                .is_some()
        {
            return self.entity_query_source(entity_type, query);
        }
        self.server_ctx
            .noting(|| crate::store::reads::note_row(entity_type, id));
        self.store_registry
            .store_of(entity_type)
            .as_ref()
            .clone()
            .lock()
    }

    #[must_use]
    pub fn new(req: Arc<RequestContext>, server_ctx: Arc<MykoServerContext>) -> Self {
        let store_registry = server_ctx.registry.clone();
        Self {
            req,
            store_registry,
            server_ctx,
            system_reader: None,
        }
    }

    /// This report, reading as the server rather than its caller. The row
    /// policy does not filter the queries, reports, views, graph reads or
    /// searches made through the returned context; `reason` names why the
    /// handler may make them, and is greppable. `req` still names the
    /// caller.
    ///
    /// The handler decides what of such a read it returns, so it must gate
    /// the output itself, for example on a secret its arguments carry.
    #[must_use]
    pub fn as_system(&self, reason: &'static str) -> Self {
        Self {
            system_reader: Some(Arc::new(RequestContext::internal(
                self.req.tx.clone(),
                self.req.host_id,
                reason,
            ))),
            ..self.clone()
        }
    }
}

// The report handler's scope: reactive queries, sub-reports, views, search,
// federation, and history replay — but NOT command emission. A report cannot
// mutate state, and that is enforced structurally by not implementing
// `EventPublishing` (see `core::capability`): `ctx.emit_set(...)` in a report is a
// compile error, not a convention.
impl crate::core::capability::sealed::Sealed for ReportContext {}
impl RequestScoped for ReportContext {
    fn __request(&self) -> &Arc<RequestContext> {
        self.system_reader.as_ref().unwrap_or(&self.req)
    }
}
impl RegistryScoped for ReportContext {
    fn __registry(&self) -> &Arc<StoreRegistry> {
        &self.store_registry
    }
}
impl ServerScoped for ReportContext {
    fn __server_ctx(&self) -> &Arc<MykoServerContext> {
        &self.server_ctx
    }
}
// Cross-platform: authored once, compiled for wasm too (where the bodies are
// `unreachable!` — reports only run server-side).
impl Querying for ReportContext {}
impl GraphQuerying for ReportContext {}
impl Searching for ReportContext {}
impl Reporting for ReportContext {}

// Native-only (server-only return types).
impl Viewing for ReportContext {}
impl PeerAccess for ReportContext {}
impl crate::core::capability::HistoryReading for ReportContext {
    fn __history_replay(&self) -> Option<&Arc<dyn crate::server::HistoryReplayProvider>> {
        self.server_ctx.history_replay()
    }
}
impl Replaying for ReportContext {}

/// Trait for report handlers - defines how a report computes its output.
///
/// Unlike queries which filter existing items, reports can:
/// - Aggregate data from multiple queries
/// - Transform and combine data
/// - Depend on other reports
///
/// # Reactivity
///
/// The `compute` method returns a Cell, not a single value. This cell
/// automatically updates whenever any dependency changes.
///
/// # Argument Parsing
///
/// Report arguments are parsed by the framework before `compute` is called,
/// and passed as `&self`. Fields are directly accessible (e.g., `self.target_id`).
///
/// # Example
///
/// ```text
/// // Reports are for derived/read-model data.
/// // Pattern:
/// // 1) Define params (or an empty struct for no params)
/// // 2) Implement ReportHandler::compute
/// // 3) Use ctx.query(...) / ctx.report(...) to compose dependencies
///
/// #[myko_report_output]
/// pub struct ActiveTargetCount {
///   pub count: usize,
/// }
///
/// #[myko_report(ActiveTargetCount)]
/// pub struct GetActiveTargetCount;
///
/// impl ReportHandler for GetActiveTargetCount {
///   type Output = ActiveTargetCount;
///
///   fn compute(
///     &self,
///     ctx: ReportContext,
///   ) -> impl Materialize<Arc<Self::Output>, Definite> {
///     ctx.query(GetTargetsByQuery { active: Some(true), ..Default::default() })
///       .map(|items| Arc::new(ActiveTargetCount { count: items.len() }))
///   }
/// }
/// ```
pub trait ReportHandler: Sized {
    /// Select cache partitioning for this report.
    ///
    /// Override this with [`RequestCacheScope::PerClient`] when `compute`
    /// reads request-scoped caller identity. The default preserves shared
    /// materialization for context-free reports.
    #[must_use]
    fn request_cache_scope() -> RequestCacheScope {
        RequestCacheScope::Shared
    }

    type Output: Serialize
        + DeserializeOwned
        + Clone
        + std::fmt::Debug
        + PartialEq
        + Send
        + Sync
        + ToValue
        + 'static;

    /// Compute the report output as a reactive pipeline.
    ///
    /// This method is called once when the report is first subscribed to.
    /// The returned pipeline automatically updates whenever dependencies change.
    ///
    /// Report arguments are parsed by the framework and passed as `&self`,
    /// so fields are directly accessible (e.g., `self.target_id`).
    ///
    /// # Returning a `Materialize` pipeline (not a `Cell`)
    ///
    /// `compute` returns `impl Materialize<Arc<Output>, Definite>` rather than a
    /// concrete `Cell`, so reports can chain `.map(...)`, `.tap(...)`, etc. on
    /// hyphae's lazy operators without materializing an intermediate cell.
    /// `Definite` is the seedness for pipelines that have a known
    /// initial value (definite seedness) and can be compiled into a `Cell`
    /// via `.materialize()`. The framework type-erases the output and
    /// materializes once at the registration boundary, so each report
    /// incurs at most one cell allocation regardless of the chain depth of
    /// `ctx.report(...)` calls.
    ///
    /// Concrete `Cell<U>` values produced by `ctx.query_map()`, `switch_map`,
    /// `deduped`, etc. already implement `Materialize<U, Definite>`, so
    /// returning them directly is fine.
    #[allow(clippy::as_conversions, clippy::unreachable)]
    fn compute(&self, _ctx: ReportContext) -> impl Materialize<Arc<Self::Output>, Definite> {
        unreachable!("report handlers execute on the server")
            as hyphae::Cell<Arc<Self::Output>, hyphae::CellImmutable>
    }
}
