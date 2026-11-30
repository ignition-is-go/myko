//! Query trait definitions.

use std::{fmt::Debug, sync::Arc};

use hyphae::CellImmutable;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{super::item::Eventable, context::QueryContext, request::QueryRequest};
use crate::{
    cache::CacheKey,
    client::MykoClient,
    common::{with_id::WithId, with_transaction::WithTransaction},
    core::query::{QueryBuildContext, cell::FilteredCellMap},
    prelude::WithTypedId,
    wire::WrappedQuery,
};

// ─────────────────────────────────────────────────────────────────────────────
// Core Query Traits
// ─────────────────────────────────────────────────────────────────────────────

pub trait QueryId {
    fn query_id(&self) -> Arc<str>;
}

pub trait QueryIdStatic {
    /// Generated service owner, or `None` for a global query.
    const SERVICE_ID: Option<crate::ServiceTypeId> = None;

    fn query_id_static() -> Arc<str>;
}

pub trait QueryItemType {
    type Item: WithTypedId + std::fmt::Debug + PartialEq + Send + Sync;
    fn query_item_type(&self) -> Arc<str>;
    fn query_item_type_static() -> Arc<str>;
}

/// Implementing `QueryHandler` for a `MykoQuery` is required to define the logic for filtering entities based on the query.
///
/// It requires one function: `test_entity` which takes a `QueryHandlerContext<Self>` and returns a `bool`.
/// This answers the question of whether an entity should be included in the query results.
///
/// If `true`, updates to this query will be calculated, and the item will be added or updated as appropriate.
///
/// If `false`, updates to this query will be calculated, and the item will be removed if it exists.
///
/// Any deduplication of changes to this query are handled upstream in the handler logic.
pub trait QueryHandler: QueryItemType + Sized {
    #[cfg(not(target_arch = "wasm32"))]
    fn source_node(&self, local_node: myko_federation::NodeId) -> Option<myko_federation::NodeId> {
        Some(local_node)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn scope_id(&self, _local_node: myko_federation::NodeId) -> Option<myko_federation::ScopeId> {
        None
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn authority_claims(
        &self,
        _local_node: myko_federation::NodeId,
    ) -> Vec<myko_federation::ResourceClaim> {
        Vec::new()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn required_capabilities(&self) -> Vec<myko_federation::CapabilityId> {
        Vec::new()
    }

    /// Per-entity membership predicate.
    ///
    /// Return `true` when an item should be included in the query result.
    /// Hyphae executes this predicate as a `MapQuery` closure, so it must be
    /// deterministic, externally side-effect-free, and nonblocking. The
    /// runtime may repeat or concurrently invoke it; invocation order, count,
    /// and worker thread are not stable contracts.
    #[must_use]
    #[allow(clippy::unreachable)]
    fn test_entity(_ctx: QueryTestContext<Self>) -> bool
    where
        Self: Send + Sync + 'static,
    {
        unreachable!("query handlers execute on the server")
    }

    /// The index that bounds this query's result, for a one-shot read.
    ///
    /// `None` makes [`MykoServerContext::query_snapshot`] test every row of
    /// the store. A route must select a superset of the rows `test_entity`
    /// accepts, because the snapshot only tests the rows the route selects.
    ///
    /// [`MykoServerContext::query_snapshot`]: crate::server::MykoServerContext::query_snapshot
    #[must_use]
    fn snapshot_route(&self) -> Option<super::QueryRoute> {
        None
    }

    /// Optional set-wise reactive builder for complex many-to-many joins.
    ///
    /// This takes precedence over per-item `test_entity` evaluation. Local
    /// builders return a Hyphae map plan for materialization at registration.
    /// Durable builders return `RetainedQuery` or a composed `QueryValue` so
    /// dependency cursor and liveness stay attached to their rows.
    ///
    /// Keep recognized join/projection chains unmaterialized through this
    /// boundary. Hyphae specializes one- and two-join chains and can promote
    /// longer fluent chains to an adaptively parallel join region; rekeying,
    /// unsupported algebra, or intermediate materialization ends that region.
    /// Every closure captured by the returned plan must be deterministic,
    /// externally side-effect-free, and nonblocking because Hyphae may invoke
    /// it repeatedly or concurrently.
    ///
    /// # Errors
    /// Returns a dependency or resource setup error without opening the query.
    fn build_view(
        _ctx: QueryBuildArgs<Self>,
    ) -> Result<Option<impl super::QueryBuildOutput>, String>
    where
        Self: Send + Sync + 'static,
    {
        Ok(None::<FilteredCellMap>)
    }

    /// Optional pushed-down builder for a bounded query window.
    ///
    /// Implement this when the backing source can apply the requested window
    /// before materializing results (for example, an indexed store or SQL
    /// query). Returning `None` falls back to the ordinary reactive map and
    /// session-side windowing.
    ///
    /// # Errors
    ///
    /// Returns an error when the backing source cannot create the requested
    /// window.
    fn build_window(
        _ctx: QueryWindowBuildArgs<Self>,
    ) -> Result<Option<super::WindowedQuerySource>, String>
    where
        Self: Send + Sync + 'static,
    {
        Ok(None)
    }
}

pub struct QueryTestContext<TQuery: QueryItemType> {
    pub item: Arc<TQuery::Item>,
    pub query: Arc<TQuery>,
    pub query_context: Arc<QueryContext>,
}

impl<TQuery: QueryItemType> QueryTestContext<TQuery> {
    pub fn map_bool<F>(self, predicate: F) -> bool
    where
        F: Fn(Self) -> bool,
    {
        predicate(self)
    }
}

pub struct QueryBuildArgs<TQuery: QueryItemType> {
    pub query: Arc<TQuery>,
    pub query_context: QueryBuildContext,
    #[cfg(not(target_arch = "wasm32"))]
    pub federated: Option<crate::server::federated_source::FederatedRequest>,
}

impl<TQuery: QueryItemType> QueryBuildArgs<TQuery> {
    /// Open the request's durable item source through the retained map runtime.
    ///
    /// # Errors
    ///
    /// Returns an error when this is not a federated request or the source
    /// projection cannot be established.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn federated_items<T>(
        &self,
    ) -> Result<
        myko_federation::LiveSubscription<crate::server::federated_source::ItemSnapshot<T>>,
        String,
    >
    where
        T: crate::MykoItem + crate::item::Eventable + crate::item::AnyItem,
    {
        let request = self
            .federated
            .as_ref()
            .ok_or_else(|| "query was not opened from a federation request".to_owned())?;
        self.query_context
            .federated_items::<T>(request.source_node, request.scope_id.clone())
    }

    /// Open this query's scope across every authoritative source while
    /// retaining source identity and revision metadata.
    ///
    /// # Errors
    ///
    /// Returns an error when this is not a scoped federated query or the
    /// multi-source projection cannot be established.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn federated_items_across_sources<T>(
        &self,
    ) -> Result<crate::server::SourcedItemMap<T>, String>
    where
        T: crate::MykoItem + crate::item::Eventable + crate::item::AnyItem,
    {
        let request = self
            .federated
            .as_ref()
            .ok_or_else(|| "query was not opened from a federation request".to_owned())?;
        let scope_id = request
            .scope_id
            .clone()
            .ok_or_else(|| "multi-source query requires a concrete scope".to_owned())?;
        self.query_context
            .federated_items_across_sources_selected::<T>(myko_federation::ScopeSelection::Exact(
                scope_id,
            ))
    }
}

/// Inputs for a query-specific pushed-down window source.
pub struct QueryWindowBuildArgs<TQuery: QueryItemType> {
    pub query: Arc<TQuery>,
    pub query_context: QueryBuildContext,
    pub window: crate::wire::QueryWindow,
}

// ─────────────────────────────────────────────────────────────────────────────
// QueryParams - Marker trait for query parameter structs (inner type)
// ─────────────────────────────────────────────────────────────────────────────

/// Marker trait for query parameter structs.
///
/// This is implemented by the user-defined query struct (e.g., `GetServersByIds`).
/// It combines identity traits without requiring transaction metadata.
///
/// The full `Query` trait is implemented on `QueryRequest<Q>` where `Q: QueryParams`.
pub trait QueryParams:
    CacheKey
    + Serialize
    + DeserializeOwned
    + Clone
    + Send
    + Sync
    + QueryId
    + QueryIdStatic
    + QueryItemType
    + QueryHandler
    + std::fmt::Debug
    + 'static
{
}

// Blanket impl for any type that satisfies the bounds
impl<T> QueryParams for T where
    T: Serialize
        + CacheKey
        + DeserializeOwned
        + Clone
        + Send
        + Sync
        + QueryId
        + QueryIdStatic
        + QueryItemType
        + QueryHandler
        + std::fmt::Debug
        + 'static
{
}

// ─────────────────────────────────────────────────────────────────────────────
// Query - Full trait implemented on QueryRequest<Q>
// ─────────────────────────────────────────────────────────────────────────────

/// Full query trait implemented on `QueryRequest<Q>`.
///
/// This provides the `watch` method for client-side subscriptions.
/// For server-side registration, use `Q::register()` on the params type.
pub trait Query:
    Serialize
    + DeserializeOwned
    + Send
    + Sync
    + QueryId
    + QueryIdStatic
    + QueryItemType
    + QueryHandler
    + WithTransaction
    + AnyQuery
    + 'static
{
    /// The inner query params type
    type Params: QueryParams;

    fn watch(
        &self,
        client: &MykoClient,
    ) -> hyphae::Cell<Vec<Arc<<Self as QueryItemType>::Item>>, CellImmutable>;
}

// Blanket impl of Query for QueryRequest<Q>
impl<Q: QueryParams + Clone> Query for QueryRequest<Q>
where
    Q::Item:
        Eventable + WithId + DeserializeOwned + Clone + std::fmt::Debug + Send + Sync + 'static,
{
    type Params = Q;

    fn watch(
        &self,
        client: &MykoClient,
    ) -> hyphae::Cell<Vec<Arc<<Self as QueryItemType>::Item>>, CellImmutable> {
        client.watch_query::<Q>(self)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// AnyQuery - Type-erased query trait
// ─────────────────────────────────────────────────────────────────────────────

/// Type-erased query trait for dynamic dispatch.
/// All queries implement this via the `#[myko_query]` macro.
pub trait AnyQuery: WithTransaction + QueryId + Debug + Send + Sync + 'static {
    fn service_id(&self) -> Option<crate::ServiceTypeId>;
    /// Returns the item type this query targets (e.g., "Node", "`NodePresence`").
    fn query_item_type(&self) -> Arc<str>;

    /// Serialize this query to a JSON Value.
    fn to_value(&self) -> Value;
}

// Conversion from Arc<dyn AnyQuery> to WrappedQuery
impl From<&dyn AnyQuery> for WrappedQuery {
    fn from(query: &dyn AnyQuery) -> Self {
        Self {
            query: query.to_value(),
            service_id: query.service_id().map(Into::into),
            query_id: query.query_id(),
            query_item_type: query.query_item_type(),
            window: None,
        }
    }
}

impl From<Arc<dyn AnyQuery>> for WrappedQuery {
    fn from(query: Arc<dyn AnyQuery>) -> Self {
        Self::from(query.as_ref())
    }
}

impl From<&Arc<dyn AnyQuery>> for WrappedQuery {
    fn from(query: &Arc<dyn AnyQuery>) -> Self {
        Self::from(query.as_ref())
    }
}
