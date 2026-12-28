//! First-class graph metadata over ordinary Myko items.
//!
//! Graph edges do not introduce another storage or event model. An edge is an
//! [`Eventable`] item whose typed endpoint metadata is collected separately.

// Graph APIs intentionally return rich domain errors at many small typed
// boundaries, and coherent reads deliberately retain one shard guard through
// snapshot construction. Their shared module docs describe those contracts.
#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]
#![allow(clippy::significant_drop_tightening)]

use std::{
    any::type_name,
    cmp::Reverse,
    collections::{BTreeSet, BinaryHeap, HashMap, HashSet},
    fmt::Debug,
    hash::Hash,
    marker::PhantomData,
    sync::{
        Arc, Mutex, MutexGuard, RwLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::item::{AnyItem, Eventable};
use crate::{
    common::with_id::WithTypedId,
    store::order::{Kept, Ordered, Place},
};

/// A stable, serializable reference to any registered Myko item.
#[derive(Clone, Debug, Hash, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub struct EntityRef {
    pub entity_type: Arc<str>,
    pub id: Arc<str>,
}

impl EntityRef {
    #[must_use]
    pub fn new(entity_type: impl Into<Arc<str>>, id: impl Into<Arc<str>>) -> Self {
        Self {
            entity_type: entity_type.into(),
            id: id.into(),
        }
    }
}

impl<T> From<&T> for EntityRef
where
    T: Eventable + WithTypedId,
{
    fn from(item: &T) -> Self {
        Self::new(T::ENTITY_NAME_STATIC, item.id())
    }
}

crate::register_typegen_type!(EntityRef);
crate::mark_framework_typegen_type!(EntityRef);
crate::impl_filterable_eq!(EntityRef);

/// An open, downstream-defined family of eligible item types.
pub trait EntityCategory: Send + Sync + 'static {
    const ID: &'static str;
    const NAME: &'static str;
}

/// Compile-time proof that an item belongs to an entity category.
pub trait InCategory<C: EntityCategory>: Eventable {}

pub struct EntityCategoryRegistration {
    pub id: &'static str,
    pub name: &'static str,
    pub crate_path: &'static str,
}

inventory::collect!(EntityCategoryRegistration);

pub struct ItemCategoryRegistration {
    pub item_type: &'static str,
    pub entity_category_id: &'static str,
    pub crate_path: &'static str,
}

inventory::collect!(ItemCategoryRegistration);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub enum EdgeShapeKind {
    Directed,
    Undirected,
}

#[derive(
    Clone, Copy, Debug, Hash, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize, crate::TS,
)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub enum EndPosition {
    A,
    B,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub enum PairPolicy {
    Parallel,
    Unique,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub enum PairProjectionPolicy {
    IntersectAdjacency,
    Eager,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub enum AdjacencyPolicy {
    DemandDriven,
    Eager,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub enum SelfLoopPolicy {
    Allow,
    Reject,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub enum EndpointDeletePolicy {
    CascadeEdge,
    RestrictEndpointDelete,
    RetainDangling,
}

crate::register_typegen_type!(
    EdgeShapeKind,
    EndPosition,
    PairPolicy,
    PairProjectionPolicy,
    AdjacencyPolicy,
    SelfLoopPolicy,
    EndpointDeletePolicy,
);
crate::mark_framework_typegen_type!(
    EdgeShapeKind,
    EndPosition,
    PairPolicy,
    PairProjectionPolicy,
    AdjacencyPolicy,
    SelfLoopPolicy,
    EndpointDeletePolicy,
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndpointRequirement {
    Concrete(&'static str),
    OneOf(&'static [&'static str]),
    Category(&'static str),
    AnyRegisteredItem,
}

/// Canonical bytes used as an indexed qualifier or scope component.
#[derive(Clone, Debug, Hash, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct IndexValue(Arc<[u8]>);

impl IndexValue {
    /// Encode a typed value into stable CBOR index bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when the value cannot be encoded.
    pub fn from_serializable<T: Serialize>(value: &T) -> Result<Self> {
        let mut bytes = Vec::new();
        ciborium::into_writer(value, &mut bytes).context("encode graph index value")?;
        Ok(Self(bytes.into()))
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Typed scalar or composite address below an endpoint entity.
pub trait EndpointQualifier:
    Clone + Debug + Eq + Hash + Serialize + DeserializeOwned + Send + Sync + 'static
{
    /// Encode this qualifier for equality and hash indexing.
    ///
    /// # Errors
    ///
    /// Returns an error when canonical encoding fails.
    fn index_value(&self) -> Result<IndexValue> {
        IndexValue::from_serializable(self)
    }
}

impl<T> EndpointQualifier for T where
    T: Clone + Debug + Eq + Hash + Serialize + DeserializeOwned + Send + Sync + 'static
{
}

#[derive(Clone, Debug, Hash, Eq, Ord, PartialEq, PartialOrd)]
pub struct EndpointValue {
    pub entity: EntityRef,
    pub qualifier: Option<IndexValue>,
}

pub trait EndpointSpec: Send + Sync + 'static {
    type Value: Clone + Debug + Serialize + DeserializeOwned + Send + Sync + 'static;

    fn requirement() -> EndpointRequirement;
    #[must_use]
    fn qualifier_type() -> Option<&'static str> {
        None
    }
    fn erase(value: &Self::Value) -> Result<EndpointValue>;
}

/// Endpoint specification backed by one statically known entity type.
///
/// This is implemented by concrete and qualified endpoints. Heterogeneous
/// category, one-of, and any-item endpoints intentionally do not implement it:
/// their related result cannot be represented as one typed Myko query.
pub trait EntityEndpointSpec: EndpointSpec {
    type Entity: Eventable + WithTypedId;
}

pub struct ConcreteEndpoint<T>(PhantomData<T>);

impl<T> EndpointSpec for ConcreteEndpoint<T>
where
    T: Eventable + WithTypedId,
    T::Id: Clone + Debug + Serialize + DeserializeOwned + Send + Sync + Into<Arc<str>> + 'static,
{
    type Value = T::Id;

    fn requirement() -> EndpointRequirement {
        EndpointRequirement::Concrete(T::ENTITY_NAME_STATIC)
    }

    fn erase(value: &Self::Value) -> Result<EndpointValue> {
        Ok(EndpointValue {
            entity: EntityRef::new(T::ENTITY_NAME_STATIC, value.clone().into()),
            qualifier: None,
        })
    }
}

impl<T> EntityEndpointSpec for ConcreteEndpoint<T>
where
    T: Eventable + WithTypedId,
    T::Id: Clone + Debug + Serialize + DeserializeOwned + Send + Sync + Into<Arc<str>> + 'static,
{
    type Entity = T;
}

pub struct CategoryEndpoint<C>(PhantomData<C>);

impl<C: EntityCategory> EndpointSpec for CategoryEndpoint<C> {
    type Value = EntityRef;

    fn requirement() -> EndpointRequirement {
        EndpointRequirement::Category(C::ID)
    }

    fn erase(value: &Self::Value) -> Result<EndpointValue> {
        Ok(EndpointValue {
            entity: value.clone(),
            qualifier: None,
        })
    }
}

pub struct AnyItemEndpoint;

impl EndpointSpec for AnyItemEndpoint {
    type Value = EntityRef;

    fn requirement() -> EndpointRequirement {
        EndpointRequirement::AnyRegisteredItem
    }

    fn erase(value: &Self::Value) -> Result<EndpointValue> {
        Ok(EndpointValue {
            entity: value.clone(),
            qualifier: None,
        })
    }
}

pub trait EndpointTypeSet: Send + Sync + 'static {
    const TYPES: &'static [&'static str];
}

macro_rules! endpoint_type_set {
    ($($name:ident),+ $(,)?) => {
        impl<$($name),+> EndpointTypeSet for ($($name,)+)
        where
            $($name: Eventable,)+
        {
            const TYPES: &'static [&'static str] = &[$($name::ENTITY_NAME_STATIC),+];
        }
    };
}

endpoint_type_set!(A);
endpoint_type_set!(A, B);
endpoint_type_set!(A, B, C);
endpoint_type_set!(A, B, C, D);
endpoint_type_set!(A, B, C, D, E);
endpoint_type_set!(A, B, C, D, E, F);

pub struct OneOfEndpoint<S>(PhantomData<S>);

impl<S: EndpointTypeSet> EndpointSpec for OneOfEndpoint<S> {
    type Value = EntityRef;

    fn requirement() -> EndpointRequirement {
        EndpointRequirement::OneOf(S::TYPES)
    }

    fn erase(value: &Self::Value) -> Result<EndpointValue> {
        Ok(EndpointValue {
            entity: value.clone(),
            qualifier: None,
        })
    }
}

pub struct QualifiedEndpoint<T, Q>(PhantomData<(T, Q)>);

/// Strongly typed entity-plus-qualifier address used by qualified endpoints.
#[derive(Clone, Debug, Hash, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub struct QualifiedAddress<I, Q> {
    pub entity: I,
    pub qualifier: Q,
}

impl<T, Q> EndpointSpec for QualifiedEndpoint<T, Q>
where
    T: Eventable + WithTypedId,
    T::Id: Clone + Debug + Serialize + DeserializeOwned + Send + Sync + Into<Arc<str>> + 'static,
    Q: EndpointQualifier,
{
    type Value = QualifiedAddress<T::Id, Q>;

    fn requirement() -> EndpointRequirement {
        EndpointRequirement::Concrete(T::ENTITY_NAME_STATIC)
    }

    fn qualifier_type() -> Option<&'static str> {
        Some(type_name::<Q>())
    }

    fn erase(value: &Self::Value) -> Result<EndpointValue> {
        Ok(EndpointValue {
            entity: EntityRef::new(T::ENTITY_NAME_STATIC, value.entity.clone().into()),
            qualifier: Some(value.qualifier.index_value()?),
        })
    }
}

impl<T, Q> EntityEndpointSpec for QualifiedEndpoint<T, Q>
where
    T: Eventable + WithTypedId,
    T::Id: Clone + Debug + Serialize + DeserializeOwned + Send + Sync + Into<Arc<str>> + 'static,
    Q: EndpointQualifier,
{
    type Entity = T;
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
pub struct EdgeEndpoints {
    pub a: EndpointValue,
    pub b: EndpointValue,
}

pub struct EdgeEndpointRegistration {
    pub position: EndPosition,
    pub requirement: fn() -> EndpointRequirement,
    pub qualifier_type: fn() -> Option<&'static str>,
}

pub trait EdgeEnds: Send + Sync + 'static {
    type Values;
    const SHAPE: EdgeShapeKind;
    const ENDPOINTS: [EdgeEndpointRegistration; 2];

    fn erase(values: &Self::Values) -> Result<EdgeEndpoints>;
}

/// The typed A/B endpoint specifications shared by directed and undirected edges.
pub trait TypedEdgeEnds: EdgeEnds {
    type A: EndpointSpec;
    type B: EndpointSpec;
}

pub struct Directed<A, B>(PhantomData<(A, B)>);

impl<A: EndpointSpec, B: EndpointSpec> EdgeEnds for Directed<A, B> {
    type Values = (A::Value, B::Value);
    const SHAPE: EdgeShapeKind = EdgeShapeKind::Directed;
    const ENDPOINTS: [EdgeEndpointRegistration; 2] = [
        EdgeEndpointRegistration {
            position: EndPosition::A,
            requirement: A::requirement,
            qualifier_type: A::qualifier_type,
        },
        EdgeEndpointRegistration {
            position: EndPosition::B,
            requirement: B::requirement,
            qualifier_type: B::qualifier_type,
        },
    ];

    fn erase(values: &Self::Values) -> Result<EdgeEndpoints> {
        Ok(EdgeEndpoints {
            a: A::erase(&values.0)?,
            b: B::erase(&values.1)?,
        })
    }
}

impl<A: EndpointSpec, B: EndpointSpec> TypedEdgeEnds for Directed<A, B> {
    type A = A;
    type B = B;
}

pub struct Undirected<A, B>(PhantomData<(A, B)>);

impl<A: EndpointSpec, B: EndpointSpec> EdgeEnds for Undirected<A, B> {
    type Values = (A::Value, B::Value);
    const SHAPE: EdgeShapeKind = EdgeShapeKind::Undirected;
    const ENDPOINTS: [EdgeEndpointRegistration; 2] = [
        EdgeEndpointRegistration {
            position: EndPosition::A,
            requirement: A::requirement,
            qualifier_type: A::qualifier_type,
        },
        EdgeEndpointRegistration {
            position: EndPosition::B,
            requirement: B::requirement,
            qualifier_type: B::qualifier_type,
        },
    ];

    fn erase(values: &Self::Values) -> Result<EdgeEndpoints> {
        Ok(EdgeEndpoints {
            a: A::erase(&values.0)?,
            b: B::erase(&values.1)?,
        })
    }
}

impl<A: EndpointSpec, B: EndpointSpec> TypedEdgeEnds for Undirected<A, B> {
    type A = A;
    type B = B;
}

pub trait EdgeScope: Send + Sync + 'static {
    type Value;
    fn scope_type() -> Option<&'static str>;
    fn erase(value: &Self::Value) -> Result<IndexValue>;
}

pub struct NoScope;

impl EdgeScope for NoScope {
    type Value = ();

    fn scope_type() -> Option<&'static str> {
        None
    }

    fn erase(_value: &Self::Value) -> Result<IndexValue> {
        bail!("NoScope has no index value")
    }
}

pub struct ConcreteScope<T>(PhantomData<T>);

impl<T> EdgeScope for ConcreteScope<T>
where
    T: Eventable + WithTypedId,
    T::Id: Serialize,
{
    type Value = T::Id;

    fn scope_type() -> Option<&'static str> {
        Some(T::ENTITY_NAME_STATIC)
    }

    fn erase(value: &Self::Value) -> Result<IndexValue> {
        IndexValue::from_serializable(value)
    }
}

/// Read-only services exposed to edge validators.
pub struct EdgeValidationContext<'a> {
    exists: &'a dyn Fn(&EntityRef) -> bool,
}

impl<'a> EdgeValidationContext<'a> {
    #[must_use]
    pub fn new(exists: &'a dyn Fn(&EntityRef) -> bool) -> Self {
        Self { exists }
    }

    #[must_use]
    pub fn exists(&self, entity: &EntityRef) -> bool {
        (self.exists)(entity)
    }
}

pub trait EdgeValidator<E: GraphEdge>: Send + Sync + 'static {
    /// Validate one authoritative edge mutation.
    ///
    /// # Errors
    ///
    /// Returns an actionable domain validation error.
    fn validate(ctx: &EdgeValidationContext<'_>, edge: &E) -> Result<()>;
}

pub struct NoEdgeValidator;

impl<E: GraphEdge> EdgeValidator<E> for NoEdgeValidator {
    fn validate(_ctx: &EdgeValidationContext<'_>, _edge: &E) -> Result<()> {
        Ok(())
    }
}

pub trait GraphEdge: Eventable + Sized {
    type Ends: EdgeEnds;
    type Scope: EdgeScope;
    type Validator: EdgeValidator<Self>;

    fn ends(&self) -> <Self::Ends as EdgeEnds>::Values;

    fn scope(&self) -> Option<<Self::Scope as EdgeScope>::Value> {
        None
    }

    const PAIR_POLICY: PairPolicy = PairPolicy::Parallel;
    const PAIR_PROJECTION: PairProjectionPolicy = PairProjectionPolicy::IntersectAdjacency;
    /// Backward-compatible default projection policy for both endpoints.
    const ADJACENCY: AdjacencyPolicy = AdjacencyPolicy::DemandDriven;
    /// Endpoint-A projection policy. Override only this end for predominantly
    /// forward traversal workloads without allocating the B-side index.
    const A_ADJACENCY: AdjacencyPolicy = Self::ADJACENCY;
    /// Endpoint-B projection policy. Override only this end for predominantly
    /// reverse traversal workloads without allocating the A-side index.
    const B_ADJACENCY: AdjacencyPolicy = Self::ADJACENCY;
    const SELF_LOOPS: SelfLoopPolicy = SelfLoopPolicy::Allow;
    const A_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::CascadeEdge;
    const B_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::CascadeEdge;
}

pub type ErasedEdgeValidator = for<'a> fn(&EdgeValidationContext<'a>, &dyn AnyItem) -> Result<()>;
pub type EdgeExtractor = fn(&dyn AnyItem) -> Result<EdgeEndpoints>;
pub type EdgeScopeExtractor = fn(&dyn AnyItem) -> Result<Option<IndexValue>>;

pub struct EdgeRegistration {
    pub edge_type: &'static str,
    pub crate_path: &'static str,
    pub shape: EdgeShapeKind,
    pub pair_policy: PairPolicy,
    pub pair_projection: PairProjectionPolicy,
    pub endpoints: &'static [EdgeEndpointRegistration; 2],
    pub scope_type: fn() -> Option<&'static str>,
    pub adjacency: AdjacencyPolicy,
    pub self_loops: SelfLoopPolicy,
    pub a_delete: EndpointDeletePolicy,
    pub b_delete: EndpointDeletePolicy,
    pub extract: EdgeExtractor,
    pub extract_scope: EdgeScopeExtractor,
    pub validate: Option<ErasedEdgeValidator>,
}

/// What to say of an edge without an end that has to be there.
pub(crate) fn lacks_end(edge: &dyn AnyItem, position: EndPosition, end: &EntityRef) -> String {
    format!(
        "{}:{} endpoint {position:?} does not exist: {}:{}",
        edge.entity_type(),
        edge.id(),
        end.entity_type,
        end.id
    )
}

impl EdgeRegistration {
    /// The ends of `edge`, each with whether the edge outlives it.
    pub(crate) fn ends_of(
        &self,
        edge: &dyn AnyItem,
    ) -> Result<[(EndPosition, EntityRef, bool); 2]> {
        let ends = (self.extract)(edge)?;
        let outlives = |policy| policy == EndpointDeletePolicy::RetainDangling;
        Ok([
            (EndPosition::A, ends.a.entity, outlives(self.a_delete)),
            (EndPosition::B, ends.b.entity, outlives(self.b_delete)),
        ])
    }

    /// Whether an edge of this type can go with an entity of `entity_type`
    /// that is deleted, or keep it from being deleted.
    pub(crate) fn goes_with(&self, entity_type: &str) -> bool {
        [
            (&self.endpoints[0], self.a_delete),
            (&self.endpoints[1], self.b_delete),
        ]
        .into_iter()
        .any(|(endpoint, policy)| {
            policy != EndpointDeletePolicy::RetainDangling
                && requirement_names(&(endpoint.requirement)())
                    .is_none_or(|names| names.contains(&entity_type))
        })
    }
}

inventory::collect!(EdgeRegistration);

/// Ordinary query-protocol registration generated for graph edge operations.
///
/// Kept separate from [`crate::query::QueryRegistration`] so graph query
/// parameter types do not need to participate in the general binding catalog;
/// graph codegen renders its more ergonomic endpoint-aware helpers directly.
pub struct GraphQueryRegistration {
    pub query_id: &'static str,
    pub edge_type: &'static str,
    pub parse: crate::query::QueryParseFn,
    pub cell_factory: crate::query::QueryCellFactory,
    pub window_cell_factory: crate::query::QueryWindowCellFactory,
}

inventory::collect!(GraphQueryRegistration);

/// Server-side bounded source generated for graph query parameter types.
#[doc(hidden)]
pub trait GraphWindowQueryFactory: crate::query::QueryParams {
    fn window_cell_factory(
        query: std::sync::Arc<dyn crate::query::AnyQuery>,
        registry: std::sync::Arc<crate::store::StoreRegistry>,
        request: std::sync::Arc<crate::request::RequestContext>,
        server: std::sync::Arc<crate::server::MykoServerContext>,
        window: crate::wire::QueryWindow,
    ) -> Result<Option<crate::query::WindowedQuerySource>, String>;
}

/// Type-erased factory helper used by generated endpoint graph queries.
#[doc(hidden)]
pub fn graph_window_query_at<Q, E, F>(
    query: &std::sync::Arc<dyn crate::query::AnyQuery>,
    registry: std::sync::Arc<crate::store::StoreRegistry>,
    request: std::sync::Arc<crate::request::RequestContext>,
    server: std::sync::Arc<crate::server::MykoServerContext>,
    window: crate::wire::QueryWindow,
    position: EndPosition,
    endpoint: F,
) -> Result<Option<crate::query::WindowedQuerySource>, String>
where
    Q: crate::query::QueryParams + Clone,
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    F: FnOnce(&Q) -> Result<EndpointValue>,
{
    let any_ref: &dyn std::any::Any = query.as_ref();
    let query: crate::query::QueryRequest<Q> =
        crate::common::downcast::downcast_request(any_ref, "graph window query payload")?;
    let endpoint = endpoint(&query.query).map_err(|error| error.to_string())?;
    let query_context = std::sync::Arc::new(crate::query::QueryContext { req: request });
    crate::query::QueryBuildContext::new(query_context, registry, Some(server))
        .graph_window_at::<E>(position, &endpoint, window)
}

/// Type-erased factory helper used by generated many-endpoint graph queries.
#[doc(hidden)]
pub fn graph_window_query_many_at<Q, E, F>(
    query: &std::sync::Arc<dyn crate::query::AnyQuery>,
    registry: std::sync::Arc<crate::store::StoreRegistry>,
    request: std::sync::Arc<crate::request::RequestContext>,
    server: std::sync::Arc<crate::server::MykoServerContext>,
    window: crate::wire::QueryWindow,
    position: EndPosition,
    endpoints: F,
) -> Result<Option<crate::query::WindowedQuerySource>, String>
where
    Q: crate::query::QueryParams + Clone,
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    F: FnOnce(&Q) -> Result<Vec<EndpointValue>>,
{
    let any_ref: &dyn std::any::Any = query.as_ref();
    let query: crate::query::QueryRequest<Q> =
        crate::common::downcast::downcast_request(any_ref, "graph many window query payload")?;
    let endpoints = endpoints(&query.query).map_err(|error| error.to_string())?;
    let query_context = std::sync::Arc::new(crate::query::QueryContext { req: request });
    crate::query::QueryBuildContext::new(query_context, registry, Some(server))
        .graph_window_many_at::<E>(position, &endpoints, window)
}

/// Type-erased factory helper used by generated exact-pair graph queries.
#[doc(hidden)]
pub fn graph_window_query_between<Q, E, F>(
    query: &std::sync::Arc<dyn crate::query::AnyQuery>,
    registry: std::sync::Arc<crate::store::StoreRegistry>,
    request: std::sync::Arc<crate::request::RequestContext>,
    server: std::sync::Arc<crate::server::MykoServerContext>,
    window: crate::wire::QueryWindow,
    endpoints: F,
) -> Result<Option<crate::query::WindowedQuerySource>, String>
where
    Q: crate::query::QueryParams + Clone,
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    F: FnOnce(&Q) -> Result<(EndpointValue, EndpointValue)>,
{
    let any_ref: &dyn std::any::Any = query.as_ref();
    let query: crate::query::QueryRequest<Q> =
        crate::common::downcast::downcast_request(any_ref, "graph window query payload")?;
    let (a, b) = endpoints(&query.query).map_err(|error| error.to_string())?;
    let query_context = std::sync::Arc::new(crate::query::QueryContext { req: request });
    crate::query::QueryBuildContext::new(query_context, registry, Some(server))
        .graph_window_between::<E>(&a, &b, window)
}

/// Type-erased pushed-window helper used by generated related-entity queries.
#[doc(hidden)]
pub fn graph_related_window_query_at<Q, E, T, F>(
    query: &std::sync::Arc<dyn crate::query::AnyQuery>,
    registry: std::sync::Arc<crate::store::StoreRegistry>,
    request: std::sync::Arc<crate::request::RequestContext>,
    server: std::sync::Arc<crate::server::MykoServerContext>,
    window: crate::wire::QueryWindow,
    positions: (EndPosition, EndPosition),
    endpoint: F,
) -> Result<Option<crate::query::WindowedQuerySource>, String>
where
    Q: crate::query::QueryParams + Clone,
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    T: EntityEndpointSpec,
    F: FnOnce(&Q) -> Result<EndpointValue>,
{
    let any_ref: &dyn std::any::Any = query.as_ref();
    let query: crate::query::QueryRequest<Q> =
        crate::common::downcast::downcast_request(any_ref, "graph related window payload")?;
    let endpoint = endpoint(&query.query).map_err(|error| error.to_string())?;
    if request
        .read_access()
        .filtering(T::Entity::ENTITY_NAME_STATIC)
        .is_some()
    {
        // This page follows the edges and judges no row. So the page of a
        // restricted caller is taken from the whole answer, which is judged.
        return Ok(None);
    }
    let query_context = std::sync::Arc::new(crate::query::QueryContext { req: request });
    let related = crate::query::QueryBuildContext::new(query_context, registry, Some(server))
        .graph_related_at::<E, T>(positions.0, &endpoint, positions.1)?;
    Ok(Some(crate::query::WindowedQuerySource::from_map(
        &related, window,
    )))
}

/// Type-erased pushed-window helper used by generated undirected neighbor queries.
#[doc(hidden)]
pub fn graph_neighbor_window_query_at<Q, E, T, F>(
    query: &std::sync::Arc<dyn crate::query::AnyQuery>,
    registry: std::sync::Arc<crate::store::StoreRegistry>,
    request: std::sync::Arc<crate::request::RequestContext>,
    server: std::sync::Arc<crate::server::MykoServerContext>,
    window: crate::wire::QueryWindow,
    endpoint: F,
) -> Result<Option<crate::query::WindowedQuerySource>, String>
where
    Q: crate::query::QueryParams + Clone,
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    T: EntityEndpointSpec,
    F: FnOnce(&Q) -> Result<EndpointValue>,
{
    let any_ref: &dyn std::any::Any = query.as_ref();
    let query: crate::query::QueryRequest<Q> =
        crate::common::downcast::downcast_request(any_ref, "graph neighbor window payload")?;
    let endpoint = endpoint(&query.query).map_err(|error| error.to_string())?;
    if request
        .read_access()
        .filtering(T::Entity::ENTITY_NAME_STATIC)
        .is_some()
    {
        // This page follows the edges and judges no row. So the page of a
        // restricted caller is taken from the whole answer, which is judged.
        return Ok(None);
    }
    let query_context = std::sync::Arc::new(crate::query::QueryContext { req: request });
    let neighbors = crate::query::QueryBuildContext::new(query_context, registry, Some(server))
        .graph_neighbors_at::<E, T>(&endpoint)?;
    Ok(Some(crate::query::WindowedQuerySource::from_map(
        &neighbors, window,
    )))
}

/// Generated client-query types for one registered edge item.
///
/// The `#[myko_edge]` macro implements this trait, allowing generic Rust client
/// helpers to construct the same ordinary queries emitted by TypeScript graph
/// codegen without exposing query names at call sites.
pub trait GraphClientQueries: GraphEdge
where
    Self::Ends: TypedEdgeEnds,
{
    type FromQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;
    type ToQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;
    type BetweenQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;

    fn from_query(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Self::FromQuery;
    fn to_query(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Self::ToQuery;
    fn between_query(
        a: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Self::BetweenQuery;
}

/// Generated union queries for batches of endpoint addresses.
///
/// Kept separate from [`GraphClientQueries`] so existing third-party trait
/// implementations remain source-compatible.
pub trait GraphClientBatchQueries: GraphEdge
where
    Self::Ends: TypedEdgeEnds,
{
    type FromManyQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;
    type ToManyQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;

    fn from_many_query(
        endpoints: &[<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value],
    ) -> Self::FromManyQuery;
    fn to_many_query(
        endpoints: &[<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value],
    ) -> Self::ToManyQuery;
}

/// Generated direct-key queries for one edge inside an endpoint scope.
///
/// Kept separate from [`GraphClientQueries`] so existing third-party trait
/// implementations remain source-compatible.
pub trait GraphClientExactQueries: GraphEdge + crate::common::with_id::WithTypedId
where
    Self::Ends: TypedEdgeEnds,
{
    type FromIdQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;
    type ToIdQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;
    type BetweenIdQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;

    fn from_id_query(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        id: &Self::Id,
    ) -> Self::FromIdQuery;
    fn to_id_query(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
        id: &Self::Id,
    ) -> Self::ToIdQuery;
    fn between_id_query(
        a: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
        id: &Self::Id,
    ) -> Self::BetweenIdQuery;
}

/// Generated direct-key queries for selected edge IDs inside one endpoint
/// scope.
///
/// This is separate from the single-ID and endpoint-batch traits so
/// downstream manual implementations remain source-compatible.
pub trait GraphClientExactBatchQueries: GraphEdge + crate::common::with_id::WithTypedId
where
    Self::Ends: TypedEdgeEnds,
{
    type FromIdsQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;
    type ToIdsQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;
    type BetweenIdsQuery: crate::query::QueryParams + crate::query::QueryItemType<Item = Self>;

    fn from_ids_query(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        ids: &[Self::Id],
    ) -> Self::FromIdsQuery;
    fn to_ids_query(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
        ids: &[Self::Id],
    ) -> Self::ToIdsQuery;
    fn between_ids_query(
        a: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
        ids: &[Self::Id],
    ) -> Self::BetweenIdsQuery;
}

/// Generated query for typed entities reached from endpoint A.
pub trait GraphClientTargetsFrom: GraphEdge
where
    Self::Ends: TypedEdgeEnds,
    <Self::Ends as TypedEdgeEnds>::B: EntityEndpointSpec,
{
    type Query: crate::query::QueryParams
        + crate::query::QueryItemType<
            Item = <<Self::Ends as TypedEdgeEnds>::B as EntityEndpointSpec>::Entity,
        >;

    fn targets_from_query(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Self::Query;
}

/// Generated union query for typed entities reached from several A endpoints.
pub trait GraphClientTargetsFromMany: GraphEdge
where
    Self::Ends: TypedEdgeEnds,
    <Self::Ends as TypedEdgeEnds>::B: EntityEndpointSpec,
{
    type Query: crate::query::QueryParams
        + crate::query::QueryItemType<
            Item = <<Self::Ends as TypedEdgeEnds>::B as EntityEndpointSpec>::Entity,
        >;

    fn targets_from_many_query(
        endpoints: &[<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value],
    ) -> Self::Query;
}

/// Generated query for typed entities reaching endpoint B.
pub trait GraphClientSourcesTo: GraphEdge
where
    Self::Ends: TypedEdgeEnds,
    <Self::Ends as TypedEdgeEnds>::A: EntityEndpointSpec,
{
    type Query: crate::query::QueryParams
        + crate::query::QueryItemType<
            Item = <<Self::Ends as TypedEdgeEnds>::A as EntityEndpointSpec>::Entity,
        >;

    fn sources_to_query(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Self::Query;
}

/// Generated union query for typed entities reaching several B endpoints.
pub trait GraphClientSourcesToMany: GraphEdge
where
    Self::Ends: TypedEdgeEnds,
    <Self::Ends as TypedEdgeEnds>::A: EntityEndpointSpec,
{
    type Query: crate::query::QueryParams
        + crate::query::QueryItemType<
            Item = <<Self::Ends as TypedEdgeEnds>::A as EntityEndpointSpec>::Entity,
        >;

    fn sources_to_many_query(
        endpoints: &[<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value],
    ) -> Self::Query;
}

/// Generated query for distinct entities adjacent through an undirected edge.
pub trait GraphClientNeighbors: GraphEdge
where
    Self::Ends: TypedEdgeEnds<B = <Self::Ends as TypedEdgeEnds>::A>,
    <Self::Ends as TypedEdgeEnds>::A: EntityEndpointSpec,
{
    type Query: crate::query::QueryParams
        + crate::query::QueryItemType<
            Item = <<Self::Ends as TypedEdgeEnds>::A as EntityEndpointSpec>::Entity,
        >;

    fn neighbors_query(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Self::Query;
}

struct RelatedTargetSubscription {
    references: usize,
    generation: u64,
    guard: Option<hyphae::SubscriptionGuard>,
}

type RetiredRelatedTarget = (Arc<str>, Option<hyphae::SubscriptionGuard>);

#[derive(Default)]
struct RelatedEntityWatchState {
    edge_targets: HashMap<Arc<str>, Arc<str>>,
    targets: HashMap<Arc<str>, RelatedTargetSubscription>,
    next_generation: u64,
    bulk_target_guard: Option<hyphae::SubscriptionGuard>,
    bulk_targets: bool,
}

impl RelatedEntityWatchState {
    fn remove_edge(&mut self, edge_id: &Arc<str>) -> Option<RetiredRelatedTarget> {
        let target_id = self.edge_targets.remove(edge_id)?;
        let target = self.targets.get_mut(&target_id)?;
        if target.references > 1 {
            target.references = target.references.saturating_sub(1);
            return None;
        }
        self.targets
            .remove(&target_id)
            .map(|target| (target_id, target.guard))
    }

    fn upsert_edge(
        &mut self,
        edge_id: Arc<str>,
        target_id: Arc<str>,
        retired: &mut Vec<RetiredRelatedTarget>,
        added: &mut Vec<(Arc<str>, u64)>,
    ) {
        if self.edge_targets.get(&edge_id) == Some(&target_id) {
            return;
        }
        if let Some(target) = self.remove_edge(&edge_id) {
            retired.push(target);
        }
        self.edge_targets.insert(edge_id, target_id.clone());
        if let Some(target) = self.targets.get_mut(&target_id) {
            target.references = target.references.saturating_add(1);
            return;
        }
        self.next_generation = self.next_generation.saturating_add(1);
        let generation = self.next_generation;
        self.targets.insert(
            target_id.clone(),
            RelatedTargetSubscription {
                references: 1,
                generation,
                guard: None,
            },
        );
        added.push((target_id, generation));
    }
}

fn related_entity_id<E, T>(edge: &E, position: EndPosition) -> Option<Arc<str>>
where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    T: EntityEndpointSpec,
{
    let endpoints = E::Ends::erase(&edge.ends()).ok()?;
    let entity = match position {
        EndPosition::A => endpoints.a.entity,
        EndPosition::B => endpoints.b.entity,
    };
    if entity.entity_type.as_ref() != T::Entity::ENTITY_NAME_STATIC {
        tracing::error!(
            edge_type = E::ENTITY_NAME_STATIC,
            expected = T::Entity::ENTITY_NAME_STATIC,
            actual = %entity.entity_type,
            "typed graph related-entity endpoint mismatch"
        );
        return None;
    }
    Some(entity.id)
}

fn neighbor_entity_id<E, T>(edge: &E, endpoint: &EndpointValue) -> Option<Arc<str>>
where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    T: EntityEndpointSpec,
{
    let endpoints = E::Ends::erase(&edge.ends()).ok()?;
    let entity = if endpoints.a == *endpoint {
        endpoints.b.entity
    } else if endpoints.b == *endpoint {
        endpoints.a.entity
    } else {
        return None;
    };
    if entity.entity_type.as_ref() != T::Entity::ENTITY_NAME_STATIC {
        tracing::error!(
            edge_type = E::ENTITY_NAME_STATIC,
            expected = T::Entity::ENTITY_NAME_STATIC,
            actual = %entity.entity_type,
            "typed graph neighbor endpoint mismatch"
        );
        return None;
    }
    Some(entity.id)
}

fn apply_related_edge_diff<E, F>(
    diff: &hyphae::MapDiff<Arc<str>, Arc<E>>,
    state: &mut RelatedEntityWatchState,
    retired: &mut Vec<RetiredRelatedTarget>,
    added: &mut Vec<(Arc<str>, u64)>,
    related_id: &F,
) where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    F: Fn(&E) -> Option<Arc<str>>,
{
    match diff {
        hyphae::MapDiff::Initial { entries } => {
            retired.extend(
                state
                    .targets
                    .drain()
                    .map(|(target_id, target)| (target_id, target.guard)),
            );
            state.edge_targets.clear();
            for (edge_id, edge) in entries {
                if let Some(target_id) = related_id(edge) {
                    state.upsert_edge(edge_id.clone(), target_id, retired, added);
                }
            }
        }
        hyphae::MapDiff::Insert { key, value }
        | hyphae::MapDiff::Update {
            key,
            new_value: value,
            ..
        } => {
            if let Some(target_id) = related_id(value) {
                state.upsert_edge(key.clone(), target_id, retired, added);
            } else if let Some(target) = state.remove_edge(key) {
                retired.push(target);
            }
        }
        hyphae::MapDiff::Remove { key, .. } => {
            if let Some(target) = state.remove_edge(key) {
                retired.push(target);
            }
        }
        hyphae::MapDiff::Batch { changes } => {
            for change in changes {
                apply_related_edge_diff(change, state, retired, added, related_id);
            }
        }
    }
}

/// Runs `write` while no other callback of the same watch runs, and lets the
/// next one in before anything that `write` wrote is delivered.
///
/// The delivery can want the lock on another thread and wait for it: a batch
/// that closes hands a wave of many cells to a pool, and callbacks of this
/// watch can be among them, also for a write that another thread made. What
/// two callbacks write is still delivered in the order in which they ran,
/// since the output keeps the order of its rows from when they are stored.
///
/// Reentrant, as a new subscription calls back at once on this thread.
#[track_caller]
fn in_turn<T>(dispatch: &WatchTurn, write: impl FnOnce() -> T) -> T {
    let turn = dispatch.take(parking_lot::ReentrantMutex::lock);
    crate::store::order::batch(move || {
        let written = write();
        drop(turn);
        written
    })
}

fn install_related_target_subscription(
    state: &Arc<Mutex<RelatedEntityWatchState>>,
    dispatch: &Arc<WatchTurn>,
    output: hyphae::WeakCellMap<Arc<str>, Arc<dyn AnyItem>>,
    store: &crate::store::EntityStore,
    target_id: &Arc<str>,
    generation: u64,
) {
    use hyphae::{Materialize, Signal, Watchable};

    let cell = store.get(target_id).materialize();
    let state_weak: Weak<Mutex<RelatedEntityWatchState>> = Arc::downgrade(state);
    let dispatch_for_target = dispatch.clone();
    let output_for_target = output;
    let target_for_callback = target_id.clone();
    let guard = cell.subscribe(move |signal| {
        let Signal::Value(value) = signal else {
            return;
        };
        let (Some(state), Some(output)) = (state_weak.upgrade(), output_for_target.upgrade())
        else {
            return;
        };
        in_turn(&dispatch_for_target, || {
            let is_current = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .targets
                .get(&target_for_callback)
                .is_some_and(|target| target.generation == generation);
            if !is_current {
                return;
            }
            match value.as_ref() {
                Some(item) => {
                    output.insert(target_for_callback.clone(), item.clone());
                }
                None => {
                    output.remove(&target_for_callback);
                }
            }
        });
    });

    let mut guard = Some(guard);
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(target) = state.targets.get_mut(target_id)
        && target.generation == generation
        && target.guard.is_none()
    {
        target.guard = guard.take();
    }
    drop(state);
    drop(guard);
}

fn collect_bulk_target_actions(
    diff: &hyphae::MapDiff<Arc<str>, Arc<dyn AnyItem>>,
    state: &RelatedEntityWatchState,
    upserts: &mut Vec<(Arc<str>, Arc<dyn AnyItem>)>,
    removals: &mut Vec<Arc<str>>,
) {
    match diff {
        // The first one comes before the guard is held. Bulk installation
        // hydrates the referenced IDs directly after the subscription is
        // live. Scanning the entire store here made dense graph views pay for
        // every unrelated entity before doing that work.
        hyphae::MapDiff::Initial { .. } if state.bulk_target_guard.is_none() => {}
        // A later one replaces all rows of the store.
        hyphae::MapDiff::Initial { entries } => {
            let mut gone = state.targets.keys().cloned().collect::<HashSet<_>>();
            for (key, value) in entries {
                if gone.remove(key) {
                    upserts.push((key.clone(), value.clone()));
                }
            }
            removals.extend(gone);
        }
        hyphae::MapDiff::Insert { key, value }
        | hyphae::MapDiff::Update {
            key,
            new_value: value,
            ..
        } => {
            if state.targets.contains_key(key) {
                upserts.push((key.clone(), value.clone()));
            }
        }
        hyphae::MapDiff::Remove { key, .. } => {
            if state.targets.contains_key(key) {
                removals.push(key.clone());
            }
        }
        hyphae::MapDiff::Batch { changes } => {
            for change in changes {
                collect_bulk_target_actions(change, state, upserts, removals);
            }
        }
    }
}

/// Call it [`in_turn`].
fn apply_related_output_actions(
    output: &hyphae::CellMap<Arc<str>, Arc<dyn AnyItem>>,
    removals: Vec<Arc<str>>,
    upserts: Vec<(Arc<str>, Arc<dyn AnyItem>)>,
) {
    if let [key] = removals.as_slice() {
        output.remove(key);
    } else if !removals.is_empty() {
        output.remove_many(removals);
    }
    if upserts.len() == 1 {
        if let Some((key, value)) = upserts.into_iter().next() {
            output.insert(key, value);
        }
    } else if !upserts.is_empty() {
        output.insert_many(upserts);
    }
}

fn install_bulk_target_subscription(
    state: &Arc<Mutex<RelatedEntityWatchState>>,
    dispatch: &Arc<WatchTurn>,
    output: &hyphae::WeakCellMap<Arc<str>, Arc<dyn AnyItem>>,
    store: &crate::store::EntityStore,
) {
    let state_weak: Weak<Mutex<RelatedEntityWatchState>> = Arc::downgrade(state);
    let dispatch_for_store = dispatch.clone();
    let Some(output_for_hydration) = output.upgrade() else {
        return;
    };
    let output_for_diffs = output_for_hydration.downgrade();
    let guard = store.subscribe_diffs(move |diff| {
        let (Some(state), Some(output)) = (state_weak.upgrade(), output_for_diffs.upgrade()) else {
            return;
        };
        in_turn(&dispatch_for_store, || {
            let (upserts, removals) = {
                let state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !state.bulk_targets {
                    return;
                }
                let mut upserts = Vec::new();
                let mut removals = Vec::new();
                collect_bulk_target_actions(diff, &state, &mut upserts, &mut removals);
                (upserts, removals)
            };
            apply_related_output_actions(&output, removals, upserts);
        });
    });

    let mut guard = Some(guard);
    let target_ids = {
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.bulk_targets && state.bulk_target_guard.is_none() {
            state.bulk_target_guard = guard.take();
            state.targets.keys().cloned().collect::<Vec<_>>()
        } else {
            Vec::new()
        }
    };
    let mut entries = Vec::new();
    let mut gone = Vec::new();
    for target_id in target_ids {
        match store.get_value(&target_id) {
            Some(value) => entries.push((target_id, value)),
            None => gone.push(target_id),
        }
    }
    apply_related_output_actions(&output_for_hydration, gone, entries);
    drop(guard);
}

fn prefer_bulk_target_subscription(targets: usize, store: &crate::store::EntityStore) -> bool {
    use hyphae::{Gettable, Materialize};

    const MIN_BULK_TARGETS: usize = 1_024;
    const MIN_DENSITY_DENOMINATOR: usize = 4;

    if targets < MIN_BULK_TARGETS {
        return false;
    }
    let store_size = store.size().materialize().get();
    targets >= store_size.saturating_div(MIN_DENSITY_DENOMINATOR)
}

fn graph_related_entity_watch_by<E, T, F>(
    edges: &hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>,
    registry: &crate::store::StoreRegistry,
    related_id: F,
) -> crate::query::FilteredCellMap
where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    T: EntityEndpointSpec,
    F: Fn(&E) -> Option<Arc<str>> + Send + Sync + 'static,
{
    let output = hyphae::CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
    let state = Arc::new(Mutex::new(RelatedEntityWatchState::default()));
    let dispatch = Arc::new(WatchTurn::new(
        crate::store::order::Place::Watch,
        parking_lot::ReentrantMutex::new(()),
    ));
    let target_store = registry.get_or_create(T::Entity::ENTITY_NAME_STATIC);
    let state_for_edges = state;
    let output_for_edges = output.downgrade();
    let store_for_edges = target_store.clone();
    let dispatch_for_edges = dispatch;
    let edge_guard = edges.subscribe_diffs(move |diff| {
        let Some(output) = output_for_edges.upgrade() else {
            return;
        };
        let retired = in_turn(&dispatch_for_edges, || {
            let mut retired = Vec::new();
            let mut added = Vec::new();
            let mut bulk_guards = Vec::new();
            let (activate_bulk, bulk_targets) = {
                let mut state = state_for_edges
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                apply_related_edge_diff(diff, &mut state, &mut retired, &mut added, &related_id);
                let activate_bulk = !state.bulk_targets
                    && prefer_bulk_target_subscription(state.targets.len(), &store_for_edges);
                if activate_bulk {
                    state.bulk_targets = true;
                    bulk_guards.extend(
                        state
                            .targets
                            .values_mut()
                            .filter_map(|target| target.guard.take()),
                    );
                }
                (activate_bulk, state.bulk_targets)
            };
            let removals = retired
                .iter()
                .map(|(target_id, _)| target_id.clone())
                .collect::<Vec<_>>();
            if activate_bulk {
                apply_related_output_actions(&output, removals, Vec::new());
                install_bulk_target_subscription(
                    &state_for_edges,
                    &dispatch_for_edges,
                    &output.downgrade(),
                    store_for_edges.as_ref(),
                );
            } else if bulk_targets {
                let entries = added
                    .into_iter()
                    .filter_map(|(target_id, _)| {
                        store_for_edges
                            .get_value(&target_id)
                            .map(|value| (target_id, value))
                    })
                    .collect::<Vec<_>>();
                apply_related_output_actions(&output, removals, entries);
            } else {
                apply_related_output_actions(&output, removals, Vec::new());
                for (target_id, generation) in added {
                    install_related_target_subscription(
                        &state_for_edges,
                        &dispatch_for_edges,
                        output.downgrade(),
                        store_for_edges.as_ref(),
                        &target_id,
                        generation,
                    );
                }
            }
            (retired, bulk_guards)
        });
        drop(retired);
    });
    output.own(edge_guard);
    output.lock()
}

/// Join one routed edge watch to the distinct target IDs it currently references.
///
/// Sparse views install keyed subscriptions. High-density views switch to one
/// filtered store subscription to avoid paying per-key setup cost at hubs.
#[doc(hidden)]
#[must_use]
pub fn graph_related_entity_watch<E, T>(
    edges: &hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>,
    registry: &crate::store::StoreRegistry,
    position: EndPosition,
) -> crate::query::FilteredCellMap
where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    T: EntityEndpointSpec,
{
    graph_related_entity_watch_by::<E, T, _>(edges, registry, move |edge| {
        related_entity_id::<E, T>(edge, position)
    })
}

/// Join an incident undirected edge watch to its distinct neighboring entities.
#[doc(hidden)]
#[must_use]
pub fn graph_neighbor_entity_watch<E, T>(
    edges: &hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>,
    registry: &crate::store::StoreRegistry,
    endpoint: &EndpointValue,
) -> crate::query::FilteredCellMap
where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
    T: EntityEndpointSpec,
{
    let endpoint = endpoint.clone();
    graph_related_entity_watch_by::<E, T, _>(edges, registry, move |edge| {
        neighbor_entity_id::<E, T>(edge, &endpoint)
    })
}

/// Generated live aggregate reports for one registered edge item.
///
/// These reports keep graph cardinality checks on the server and send only a
/// scalar update to remote clients when the answer changes.
pub trait GraphClientAggregates: GraphEdge
where
    Self::Ends: TypedEdgeEnds,
{
    type CountFromReport: crate::report::ReportParams
        + crate::report::ReportOutputType<Output = usize>;
    type CountToReport: crate::report::ReportParams
        + crate::report::ReportOutputType<Output = usize>;
    type CountBetweenReport: crate::report::ReportParams
        + crate::report::ReportOutputType<Output = usize>;
    type ExistsBetweenReport: crate::report::ReportParams
        + crate::report::ReportOutputType<Output = bool>;

    fn count_from_report(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Self::CountFromReport;
    fn count_to_report(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Self::CountToReport;
    fn count_between_report(
        a: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Self::CountBetweenReport;
    fn exists_between_report(
        a: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Self::ExistsBetweenReport;
}

/// Bounds and projections for generated remote traversal reports.
///
/// Depth and node bounds are mandatory so a client cannot accidentally issue
/// an unbounded graph walk. `scope` accepts the scope ID's ordinary JSON form.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraversalReportOptions {
    pub direction: Direction,
    pub max_depth: usize,
    pub max_nodes: usize,
    pub max_edges: Option<usize>,
    pub include_edges: bool,
    pub scope: Option<serde_json::Value>,
}

/// Summary returned by an authoritative endpoint reconciliation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub struct GraphSyncResult {
    pub inserted: usize,
    pub updated: usize,
    pub deleted: usize,
    pub unchanged: usize,
}

crate::register_typegen_type!(GraphSyncResult);

/// Generated live bounded-traversal reports for one registered edge item.
///
/// Kept separate from [`GraphClientAggregates`] so downstream manual graph
/// implementations remain source-compatible.
pub trait GraphClientTraversals: GraphEdge
where
    Self::Ends: TypedEdgeEnds,
{
    type TraverseFromReport: crate::report::ReportParams
        + crate::report::ReportOutputType<Output = TraversalResult>;
    type TraverseToReport: crate::report::ReportParams
        + crate::report::ReportOutputType<Output = TraversalResult>;

    fn traverse_from_report(
        start: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        options: TraversalReportOptions,
    ) -> Self::TraverseFromReport;
    fn traverse_to_report(
        start: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
        options: TraversalReportOptions,
    ) -> Self::TraverseToReport;
}

/// Generated command types for authoritative graph mutations.
///
/// These commands use Myko's ordinary command protocol, so callers receive the
/// existing validation errors, reconnect queuing, transaction IDs, and command
/// completion state without a graph-specific mutation channel.
pub trait GraphClientMutations: GraphEdge + crate::common::with_id::WithTypedId {
    type ConnectCommand: crate::command::CommandParams<Result = ()>;
    type ConnectManyCommand: crate::command::CommandParams<Result = usize>;
    type EnsureResult: serde::de::DeserializeOwned
        + Clone
        + std::fmt::Debug
        + PartialEq
        + Send
        + Sync
        + 'static;
    type EnsureCommand: crate::command::CommandParams<Result = Self::EnsureResult>;
    type DisconnectResult: serde::de::DeserializeOwned
        + Clone
        + std::fmt::Debug
        + PartialEq
        + Send
        + Sync
        + 'static;
    type DisconnectCommand: crate::command::CommandParams<Result = Self::DisconnectResult>;
    type DisconnectManyResult: serde::de::DeserializeOwned
        + Clone
        + std::fmt::Debug
        + PartialEq
        + Send
        + Sync
        + 'static;
    type DisconnectManyCommand: crate::command::CommandParams<Result = Self::DisconnectManyResult>;

    fn connect_command(edge: &Self) -> Self::ConnectCommand;
    fn connect_many_command(edges: &[Self]) -> Self::ConnectManyCommand;
    fn ensure_command(edge: &Self) -> Self::EnsureCommand;
    fn disconnect_command(id: &Self::Id) -> Self::DisconnectCommand;
    fn disconnect_many_command(ids: &[Self::Id]) -> Self::DisconnectManyCommand;
}

/// Generated exact-set endpoint reconciliation commands.
///
/// Separate from [`GraphClientMutations`] so existing manual implementations
/// remain source-compatible.
pub trait GraphClientSync: GraphEdge {
    type SyncFromCommand: crate::command::CommandParams<Result = GraphSyncResult>;
    type SyncToCommand: crate::command::CommandParams<Result = GraphSyncResult>;

    fn sync_from_command(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        scope: Option<serde_json::Value>,
        edges: &[Self],
    ) -> Self::SyncFromCommand
    where
        Self::Ends: TypedEdgeEnds;

    fn sync_to_command(
        endpoint: &<<Self::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
        scope: Option<serde_json::Value>,
        edges: &[Self],
    ) -> Self::SyncToCommand
    where
        Self::Ends: TypedEdgeEnds;
}

/// Endpoint-specific projection policy emitted separately from the legacy
/// edge registration so existing manual `EdgeRegistration` literals remain
/// source-compatible.
pub struct EdgeAdjacencyRegistration {
    pub edge_type: &'static str,
    pub a: AdjacencyPolicy,
    pub b: AdjacencyPolicy,
}

inventory::collect!(EdgeAdjacencyRegistration);

/// Related-entity queries actually emitted by the edge macro.
///
/// This is separate from [`EdgeRegistration`] so existing manual registrations
/// remain source-compatible and code generators never advertise a query that
/// does not exist.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EdgeRelatedQueryAvailability {
    pub targets_from: bool,
    pub sources_to: bool,
}

pub struct EdgeRelatedQueryRegistration {
    pub edge_type: &'static str,
    pub availability: EdgeRelatedQueryAvailability,
}

inventory::collect!(EdgeRelatedQueryRegistration);

/// Marker emitted when the edge macro generated an undirected neighbor query.
pub struct EdgeNeighborQueryRegistration {
    pub edge_type: &'static str,
}

inventory::collect!(EdgeNeighborQueryRegistration);

impl EdgeRegistration {
    /// Effective per-end projection policies, falling back to the legacy
    /// whole-edge policy for manually submitted registrations.
    #[must_use]
    pub fn endpoint_adjacency(&self) -> [AdjacencyPolicy; 2] {
        inventory::iter::<EdgeAdjacencyRegistration>
            .into_iter()
            .find(|registration| registration.edge_type == self.edge_type)
            .map_or([self.adjacency; 2], |registration| {
                [registration.a, registration.b]
            })
    }

    /// Related-entity query directions emitted for this edge type.
    #[must_use]
    pub fn related_queries(&self) -> EdgeRelatedQueryAvailability {
        inventory::iter::<EdgeRelatedQueryRegistration>
            .into_iter()
            .find(|registration| registration.edge_type == self.edge_type)
            .map_or_else(EdgeRelatedQueryAvailability::default, |registration| {
                registration.availability
            })
    }

    /// Whether a generated undirected neighbor query exists for this edge.
    #[must_use]
    pub fn has_neighbor_query(&self) -> bool {
        inventory::iter::<EdgeNeighborQueryRegistration>
            .into_iter()
            .any(|registration| registration.edge_type == self.edge_type)
    }
}

pub fn extract_edge<E: GraphEdge>(item: &dyn AnyItem) -> Result<EdgeEndpoints> {
    let edge = item
        .as_any()
        .downcast_ref::<E>()
        .context("edge registration item type mismatch")?;
    E::Ends::erase(&edge.ends())
}

pub fn extract_edge_scope<E: GraphEdge>(item: &dyn AnyItem) -> Result<Option<IndexValue>> {
    let edge = item
        .as_any()
        .downcast_ref::<E>()
        .context("edge registration item type mismatch")?;
    edge.scope().as_ref().map(E::Scope::erase).transpose()
}

pub fn validate_edge<E: GraphEdge>(
    ctx: &EdgeValidationContext<'_>,
    item: &dyn AnyItem,
) -> Result<()> {
    let edge = item
        .as_any()
        .downcast_ref::<E>()
        .context("edge validator item type mismatch")?;
    E::Validator::validate(ctx, edge)
}

/// Backend-neutral graph registrations selected for generated bindings.
#[derive(Default)]
pub struct GraphSchemaCatalog {
    pub entity_categories: Vec<&'static EntityCategoryRegistration>,
    pub item_categories: Vec<&'static ItemCategoryRegistration>,
    pub edges: Vec<&'static EdgeRegistration>,
}

impl GraphSchemaCatalog {
    #[must_use]
    pub fn collect(crate_name: &str) -> Self {
        Self::collect_crates([crate_name])
    }

    #[must_use]
    pub fn collect_crates<I, S>(crate_names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let crate_names = crate_names
            .into_iter()
            .map(|name| name.as_ref().to_owned())
            .collect::<HashSet<_>>();
        Self::collect_matching(|path| {
            path.split("::")
                .next()
                .is_some_and(|name| crate_names.contains(name))
        })
    }

    fn collect_matching(selected: impl Fn(&str) -> bool) -> Self {
        Self {
            entity_categories: inventory::iter::<EntityCategoryRegistration>
                .into_iter()
                .filter(|entry| selected(entry.crate_path))
                .collect(),
            item_categories: inventory::iter::<ItemCategoryRegistration>
                .into_iter()
                .filter(|entry| selected(entry.crate_path))
                .collect(),
            edges: inventory::iter::<EdgeRegistration>
                .into_iter()
                .filter(|entry| selected(entry.crate_path))
                .collect(),
        }
    }
}

/// How graph validation treats a canonical item mutation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EdgeApplyMode {
    #[default]
    Authoritative,
    Replay,
    Import,
    Federated,
    Observe,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphReadiness {
    Building { watermark: u64 },
    Ready { generation: u64 },
    Failed,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GraphDiagnostics {
    pub generation: u64,
    pub edge_count: usize,
    pub adjacency_entries: usize,
    pub pair_entries: usize,
    pub invalid_mutations: u64,
    pub uniqueness_rejections: u64,
}

/// Observed endpoint-query work and an actionable projection recommendation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub struct GraphPlanTelemetry {
    pub edge_type: String,
    pub position: EndPosition,
    pub policy: AdjacencyPolicy,
    pub lookups: u64,
    pub scanned_edges: u64,
    pub returned_edges: u64,
    pub recommend_eager: bool,
    pub reason: String,
}
crate::register_typegen_type!(GraphPlanTelemetry);
crate::mark_framework_typegen_type!(GraphPlanTelemetry);

#[derive(Default)]
struct GraphPlanCounters {
    lookups: AtomicU64,
    scanned_edges: AtomicU64,
    returned_edges: AtomicU64,
}

/// Derived work required before an endpoint can be deleted.
#[derive(Default)]
pub struct EndpointDeletePlan {
    pub cascade_edges: Vec<Arc<dyn AnyItem>>,
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
struct EdgePairKey {
    scope: Option<IndexValue>,
    a: EndpointValue,
    b: EndpointValue,
}

#[derive(Clone, Debug)]
struct IndexedEdge {
    id: Arc<str>,
    endpoints: EdgeEndpoints,
    scope: Option<IndexValue>,
}

#[derive(Clone, Debug)]
enum EdgeIds {
    One(Arc<str>),
    Many(BTreeSet<Arc<str>>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum GraphWindowSelection {
    Offset(Option<crate::wire::QueryWindow>),
    Cursor(crate::wire::QueryCursorWindow),
}

impl GraphWindowSelection {
    const fn offset_window(&self) -> Option<&crate::wire::QueryWindow> {
        match self {
            Self::Offset(window) => window.as_ref(),
            Self::Cursor(_) => None,
        }
    }
}

impl EdgeIds {
    fn insert(&mut self, id: Arc<str>) {
        match self {
            Self::One(existing) if *existing == id => {}
            Self::One(existing) => {
                *self = Self::Many(BTreeSet::from([existing.clone(), id]));
            }
            Self::Many(ids) => {
                ids.insert(id);
            }
        }
    }

    /// Remove an ID, returning whether the containing map bucket is now empty.
    fn remove(&mut self, id: &Arc<str>) -> bool {
        match self {
            Self::One(existing) => existing == id,
            Self::Many(ids) => {
                ids.remove(id);
                let empty = ids.is_empty();
                let singleton = (ids.len() == 1).then(|| ids.first().cloned()).flatten();
                if let Some(remaining) = singleton {
                    *self = Self::One(remaining);
                }
                empty
            }
        }
    }

    fn ids(&self) -> Vec<Arc<str>> {
        match self {
            Self::One(id) => vec![id.clone()],
            Self::Many(ids) => ids.iter().cloned().collect(),
        }
    }

    fn window(&self, window: Option<&crate::wire::QueryWindow>) -> Vec<Arc<str>> {
        let (offset, limit) =
            window.map_or((0, usize::MAX), |window| (window.offset, window.limit));
        if limit == 0 {
            return Vec::new();
        }
        match self {
            Self::One(id) => (offset == 0).then(|| id.clone()).into_iter().collect(),
            Self::Many(ids) => ids.iter().skip(offset).take(limit).cloned().collect(),
        }
    }

    fn cursor_window(&self, window: &crate::wire::QueryCursorWindow) -> Vec<Arc<str>> {
        use std::ops::Bound::{Excluded, Unbounded};

        if window.limit == 0 {
            return Vec::new();
        }
        match self {
            Self::One(id) => {
                let after_matches = window.after.as_ref().is_none_or(|after| id > after);
                let before_matches = window.before.as_ref().is_none_or(|before| id < before);
                (after_matches && before_matches)
                    .then(|| id.clone())
                    .into_iter()
                    .collect()
            }
            Self::Many(ids) => window.after.as_ref().map_or_else(
                || {
                    window.before.as_ref().map_or_else(
                        || ids.iter().take(window.limit).cloned().collect(),
                        |before| {
                            let mut selected = ids
                                .range::<Arc<str>, _>(..before)
                                .rev()
                                .take(window.limit)
                                .cloned()
                                .collect::<Vec<_>>();
                            selected.reverse();
                            selected
                        },
                    )
                },
                |after| {
                    ids.range::<Arc<str>, _>((Excluded(after), Unbounded))
                        .take(window.limit)
                        .cloned()
                        .collect()
                },
            ),
        }
    }

    fn extend_cloned(&self, target: &mut BTreeSet<Arc<str>>) {
        match self {
            Self::One(id) => {
                target.insert(id.clone());
            }
            Self::Many(ids) => target.extend(ids.iter().cloned()),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Many(ids) => ids.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn contains(&self, candidate: &Arc<str>) -> bool {
        match self {
            Self::One(id) => id == candidate,
            Self::Many(ids) => ids.contains(candidate),
        }
    }

    fn conflicting_id_ignoring(
        &self,
        candidate: &str,
        ignored: &HashSet<Arc<str>>,
    ) -> Option<&Arc<str>> {
        match self {
            Self::One(id) => (id.as_ref() != candidate && !ignored.contains(id)).then_some(id),
            Self::Many(ids) => ids
                .iter()
                .find(|id| id.as_ref() != candidate && !ignored.contains(*id)),
        }
    }
}

#[derive(Default)]
struct EdgeTypeState {
    generation: u64,
    edges: HashMap<Arc<str>, IndexedEdge>,
    a: HashMap<EndpointValue, EdgeIds>,
    b: HashMap<EndpointValue, EdgeIds>,
    a_entities: HashMap<EntityRef, EdgeIds>,
    b_entities: HashMap<EntityRef, EdgeIds>,
    pairs: HashMap<EdgePairKey, EdgeIds>,
}

#[derive(Default)]
struct GraphState {
    generation: u64,
    edge_types: HashMap<&'static str, EdgeTypeState>,
    invalid_mutations: u64,
    uniqueness_rejections: u64,
    failed: bool,
}

/// What the writers of edges work out one after the other under the graph
/// authority, as a cell that ends on the value worked out last.
///
/// A writer lets the authority go before its batch closes, so two batches can
/// close in the other order than their values were worked out. A plain cell
/// keeps no order between batches and would end on the older value. A map
/// delivers the writes of a row in the order in which they were stored, so
/// the value is the one row of a map.
struct Latest<T: hyphae::CellValue>(hyphae::CellMap<(), T>);

impl<T: hyphae::CellValue> Clone for Latest<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: hyphae::CellValue> Latest<T> {
    fn new(first: T) -> Self {
        let rows = hyphae::CellMap::new();
        rows.insert((), first);
        Self(rows)
    }

    /// The value worked out last, also inside the batch that set it.
    fn newest(&self) -> Option<T> {
        self.0.get_value(&())
    }

    /// Called under the graph authority.
    fn set(&self, next: T) {
        self.0.insert((), next);
    }

    /// The cell that shows the value. `first` is what [`Self::new`] got.
    fn cell(&self, first: T) -> hyphae::Cell<T, hyphae::CellImmutable> {
        use hyphae::{MapExt, Materialize};

        self.0
            .get(&())
            .map(move |row| row.clone().unwrap_or_else(|| first.clone()))
            .materialize()
    }
}

type GraphWatchMap = hyphae::CellMap<Arc<str>, Arc<dyn AnyItem>>;
type GraphWatchDiff = hyphae::MapDiff<Arc<str>, Arc<dyn AnyItem>>;
type GraphWatchChange = (Option<Arc<dyn AnyItem>>, Option<Arc<dyn AnyItem>>);
type GraphWatchCallback = dyn Fn(&GraphWatchDiff) + Send + Sync;
/// The turn of the callbacks of one related watch.
type WatchTurn = crate::store::order::Ordered<parking_lot::ReentrantMutex<()>>;

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
enum GraphWatchRoute {
    Endpoint {
        edge_type: &'static str,
        position: EndPosition,
        endpoint: EndpointValue,
    },
    Pair {
        edge_type: &'static str,
        a: EndpointValue,
        b: EndpointValue,
    },
    Incident {
        edge_type: &'static str,
        endpoint: EndpointValue,
    },
}

#[derive(Default)]
struct GraphWatchRouter {
    next_id: std::sync::atomic::AtomicU64,
    routes: Mutex<HashMap<GraphWatchRoute, HashMap<u64, Arc<GraphWatchCallback>>>>,
    active_subscriptions: std::sync::atomic::AtomicU64,
    dispatched_callbacks: std::sync::atomic::AtomicU64,
}

impl GraphWatchRouter {
    fn subscribe(
        self: &Arc<Self>,
        route: GraphWatchRoute,
        callback: &Arc<GraphWatchCallback>,
    ) -> hyphae::SubscriptionGuard {
        self.subscribe_many([route], callback)
    }

    /// Register one logical subscription against several routing keys.
    ///
    /// Every route receives the same subscription ID, so a mutation that
    /// touches more than one selected endpoint still invokes the callback
    /// exactly once. The returned guard removes the subscription atomically
    /// from every route.
    fn subscribe_many(
        self: &Arc<Self>,
        routes: impl IntoIterator<Item = GraphWatchRoute>,
        callback: &Arc<GraphWatchCallback>,
    ) -> hyphae::SubscriptionGuard {
        let routes = routes.into_iter().collect::<HashSet<_>>();
        if routes.is_empty() {
            return hyphae::SubscriptionGuard::from_callback(|| {});
        }
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut route_map = self
                .routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for route in &routes {
                route_map
                    .entry(route.clone())
                    .or_default()
                    .insert(id, callback.clone());
            }
        }
        self.active_subscriptions
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        let weak_router = Arc::downgrade(self);
        hyphae::SubscriptionGuard::from_callback(move || {
            let Some(watch_router) = weak_router.upgrade() else {
                return;
            };
            let mut route_map = watch_router
                .routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for route in &routes {
                let remove_route = route_map.get_mut(route).is_some_and(|listeners| {
                    listeners.remove(&id);
                    listeners.is_empty()
                });
                if remove_route {
                    route_map.remove(route);
                }
            }
            watch_router
                .active_subscriptions
                .fetch_sub(1, std::sync::atomic::Ordering::Release);
        })
    }

    fn has_subscribers(&self) -> bool {
        self.active_subscriptions
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
    }

    fn dispatch(&self, routes: impl IntoIterator<Item = GraphWatchRoute>, diff: &GraphWatchDiff) {
        let callbacks = {
            let listeners = self
                .routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut callbacks = HashMap::new();
            for route in routes {
                if let Some(route_listeners) = listeners.get(&route) {
                    callbacks.extend(
                        route_listeners
                            .iter()
                            .map(|(id, callback)| (*id, callback.clone())),
                    );
                }
            }
            callbacks.into_values().collect::<Vec<_>>()
        };
        self.dispatched_callbacks.fetch_add(
            u64::try_from(callbacks.len()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        for callback in callbacks {
            callback(diff);
        }
    }

    #[cfg(any(test, feature = "bench"))]
    fn dispatched_callbacks(&self) -> u64 {
        self.dispatched_callbacks
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The entity types an endpoint requirement names, or `None` when it accepts
/// every registered item type.
pub(crate) fn requirement_names(requirement: &EndpointRequirement) -> Option<Vec<&'static str>> {
    match requirement {
        EndpointRequirement::Concrete(entity_type) => Some(vec![*entity_type]),
        EndpointRequirement::OneOf(entity_types) => Some(entity_types.to_vec()),
        EndpointRequirement::Category(category) => Some(
            inventory::iter::<ItemCategoryRegistration>
                .into_iter()
                .filter(|membership| membership.entity_category_id == *category)
                .map(|membership| membership.item_type)
                .collect(),
        ),
        EndpointRequirement::AnyRegisteredItem => None,
    }
}

/// Whether deleting an `entity_type` row deletes edges of a registered edge
/// type for which `to` holds.
pub(crate) fn cascades_into(entity_type: &str, to: &dyn Fn(&str) -> bool) -> bool {
    inventory::iter::<EdgeRegistration>
        .into_iter()
        .filter(|registration| to(registration.edge_type))
        .any(|registration| {
            [
                (&registration.endpoints[0], registration.a_delete),
                (&registration.endpoints[1], registration.b_delete),
            ]
            .into_iter()
            .any(|(endpoint, policy)| {
                policy == EndpointDeletePolicy::CascadeEdge
                    && requirement_names(&(endpoint.requirement)())
                        .is_none_or(|names| names.contains(&entity_type))
            })
        })
}

/// What a batch changes of the rows that its edges can end at.
#[derive(Default)]
pub(crate) struct Beside {
    set: HashSet<EntityRef>,
    gone: HashSet<EntityRef>,
}

impl Beside {
    pub(crate) fn after(upserts: &[Arc<dyn AnyItem>], deletes: &[Arc<dyn AnyItem>]) -> Self {
        let named = |items: &[Arc<dyn AnyItem>]| {
            let named = |item: &Arc<dyn AnyItem>| EntityRef::new(item.entity_type(), item.id());
            items.iter().map(named).collect()
        };
        Self {
            set: named(upserts),
            gone: named(deletes),
        }
    }
}

/// An edge at a deleted end that goes with it, or that refuses the deletion.
struct Incident {
    edge_type: &'static str,
    id: Arc<str>,
    position: EndPosition,
    restricts: bool,
}

/// Coherent in-memory projection over all registered edge item stores.
///
/// The runtime is only constructed when graph registrations exist, preserving
/// the pre-graph mutation fast path for applications that do not opt in.
pub struct GraphIndex {
    registrations: HashMap<&'static str, &'static EdgeRegistration>,
    apply_modes: RwLock<HashMap<&'static str, EdgeApplyMode>>,
    endpoint_adjacency: HashMap<&'static str, [AdjacencyPolicy; 2]>,
    categories: HashMap<&'static str, HashSet<&'static str>>,
    registry: Arc<crate::store::StoreRegistry>,
    state: RwLock<GraphState>,
    authority: Ordered<Mutex<()>>,
    watch_router: Arc<GraphWatchRouter>,
    plan_counters: HashMap<(&'static str, EndPosition), Arc<GraphPlanCounters>>,
}

impl GraphIndex {
    #[must_use]
    pub fn from_inventory(registry: Arc<crate::store::StoreRegistry>) -> Option<Self> {
        Self::from_inventory_where(registry, &|_| true)
    }

    /// The projection of the registered edge types for which `keep` holds.
    pub(crate) fn from_inventory_where(
        registry: Arc<crate::store::StoreRegistry>,
        keep: &dyn Fn(&str) -> bool,
    ) -> Option<Self> {
        let registrations = inventory::iter::<EdgeRegistration>
            .into_iter()
            .filter(|registration| keep(registration.edge_type))
            .map(|registration| (registration.edge_type, registration))
            .collect::<HashMap<_, _>>();
        let has_categories = inventory::iter::<EntityCategoryRegistration>
            .into_iter()
            .next()
            .is_some();
        if registrations.is_empty() && !has_categories {
            return None;
        }
        let overrides = inventory::iter::<EdgeAdjacencyRegistration>
            .into_iter()
            .map(|registration| (registration.edge_type, [registration.a, registration.b]))
            .collect::<HashMap<_, _>>();
        let endpoint_adjacency = registrations
            .values()
            .map(|registration| {
                (
                    registration.edge_type,
                    overrides
                        .get(registration.edge_type)
                        .copied()
                        .unwrap_or([registration.adjacency; 2]),
                )
            })
            .collect();
        for registration in registrations.values() {
            if registration.shape == EdgeShapeKind::Undirected {
                let a = &registration.endpoints[0];
                let b = &registration.endpoints[1];
                assert!(
                    (a.requirement)() == (b.requirement)()
                        && (a.qualifier_type)() == (b.qualifier_type)(),
                    "undirected edge {} has asymmetric endpoint schemas",
                    registration.edge_type
                );
            }
        }

        let mut categories: HashMap<&'static str, HashSet<&'static str>> = HashMap::new();
        for membership in inventory::iter::<ItemCategoryRegistration> {
            categories
                .entry(membership.entity_category_id)
                .or_default()
                .insert(membership.item_type);
        }
        let plan_counters = registrations
            .keys()
            .flat_map(|edge_type| {
                [EndPosition::A, EndPosition::B].map(|position| {
                    (
                        (*edge_type, position),
                        Arc::new(GraphPlanCounters::default()),
                    )
                })
            })
            .collect();
        let authority = if registry.is_of_partition() {
            Place::PartitionAuthority
        } else {
            Place::Authority
        };
        Some(Self {
            registrations,
            apply_modes: RwLock::new(HashMap::new()),
            endpoint_adjacency,
            categories,
            registry,
            state: RwLock::new(GraphState::default()),
            authority: Ordered::new(authority, Mutex::new(())),
            watch_router: Arc::new(GraphWatchRouter::default()),
            plan_counters,
        })
    }

    #[track_caller]
    pub(crate) fn lock_authority(&self) -> Kept<MutexGuard<'_, ()>> {
        self.authority.take(|authority| {
            authority
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }

    #[must_use]
    pub fn coordinates(&self, item: &dyn AnyItem, change: crate::wire::MEventType) -> bool {
        if self.registration(item.entity_type()).is_some() {
            return true;
        }
        if change != crate::wire::MEventType::DEL {
            return false;
        }
        self.registrations.values().any(|registration| {
            [
                (&registration.endpoints[0], registration.a_delete),
                (&registration.endpoints[1], registration.b_delete),
            ]
            .into_iter()
            .any(|(endpoint, policy)| {
                policy != EndpointDeletePolicy::RetainDangling
                    && self.requirement_accepts(&(endpoint.requirement)(), item.entity_type())
            })
        })
    }

    #[must_use]
    pub fn registration(&self, edge_type: &str) -> Option<&'static EdgeRegistration> {
        self.registrations.get(edge_type).copied()
    }

    /// Override authoritative validation for one registered edge type.
    ///
    /// Replay, import, and federated mutations retain their explicit modes.
    /// This override applies only to ordinary authoritative mutations, which
    /// lets an existing item type project and diagnose historical graph data
    /// before the application begins enforcing the edge schema.
    pub fn set_apply_mode<E: GraphEdge>(&self, mode: EdgeApplyMode) -> Result<()> {
        let edge_type = E::ENTITY_NAME_STATIC;
        anyhow::ensure!(
            self.registrations.contains_key(edge_type),
            "graph edge {edge_type} is not registered"
        );
        self.apply_modes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(edge_type, mode);
        Ok(())
    }

    fn effective_apply_mode(
        &self,
        edge_type: &'static str,
        requested: EdgeApplyMode,
    ) -> EdgeApplyMode {
        if requested != EdgeApplyMode::Authoritative {
            return requested;
        }
        self.apply_modes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(edge_type)
            .copied()
            .unwrap_or(requested)
    }

    fn projects_endpoint(&self, edge_type: &str, position: EndPosition) -> bool {
        self.endpoint_adjacency
            .get(edge_type)
            .is_some_and(|policies| {
                let [a, b] = *policies;
                (match position {
                    EndPosition::A => a,
                    EndPosition::B => b,
                }) == AdjacencyPolicy::Eager
            })
    }

    fn projects_any_endpoint(&self, edge_type: &str) -> bool {
        self.projects_endpoint(edge_type, EndPosition::A)
            || self.projects_endpoint(edge_type, EndPosition::B)
    }

    /// Rebuild the entire derived index from canonical edge stores.
    pub fn rebuild(&self) -> Result<u64> {
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *state = GraphState::default();
        }
        for edge_type in self.registrations.keys() {
            let Some(store) = self.registry.get(edge_type) else {
                continue;
            };
            for (_, item) in store.snapshot() {
                self.apply(None, Some(item.as_ref()))?;
            }
        }
        Ok(self.generation())
    }

    fn requirement_accepts(&self, requirement: &EndpointRequirement, entity_type: &str) -> bool {
        match requirement {
            EndpointRequirement::Concrete(expected) => *expected == entity_type,
            EndpointRequirement::OneOf(expected) => expected.contains(&entity_type),
            EndpointRequirement::Category(category) => self
                .categories
                .get(category)
                .is_some_and(|members| members.contains(entity_type)),
            EndpointRequirement::AnyRegisteredItem => {
                crate::item::lookup_item_registration(entity_type).is_some()
            }
        }
    }

    /// Whether the entity exists, also where this server did not load it.
    fn exists(&self, entity: &EntityRef) -> bool {
        self.registry
            .get(&entity.entity_type)
            .and_then(|store| store.get_value(&entity.id))
            .is_some()
            || self
                .registry
                .unloaded()
                .has(&entity.entity_type, &entity.id)
    }

    fn pair_key(
        registration: &EdgeRegistration,
        endpoints: &EdgeEndpoints,
        scope: Option<IndexValue>,
    ) -> EdgePairKey {
        Self::pair_key_from_values(registration, &endpoints.a, &endpoints.b, scope)
    }

    fn pair_key_from_values(
        registration: &EdgeRegistration,
        a: &EndpointValue,
        b: &EndpointValue,
        scope: Option<IndexValue>,
    ) -> EdgePairKey {
        let (a, b) = if registration.shape == EdgeShapeKind::Undirected && b < a {
            (b.clone(), a.clone())
        } else {
            (a.clone(), b.clone())
        };
        EdgePairKey { scope, a, b }
    }

    fn projects_pairs(registration: &EdgeRegistration) -> bool {
        registration.pair_policy == PairPolicy::Unique
            || registration.pair_projection == PairProjectionPolicy::Eager
    }

    fn uses_unscoped_pair_fast_path(registration: &EdgeRegistration) -> bool {
        Self::projects_pairs(registration) && (registration.scope_type)().is_none()
    }

    fn endpoints_match(
        registration: &EdgeRegistration,
        endpoints: &EdgeEndpoints,
        a: &EndpointValue,
        b: &EndpointValue,
    ) -> bool {
        (endpoints.a == *a && endpoints.b == *b)
            || (registration.shape == EdgeShapeKind::Undirected
                && endpoints.a == *b
                && endpoints.b == *a)
    }

    fn pair_watch_route(
        registration: &EdgeRegistration,
        a: &EndpointValue,
        b: &EndpointValue,
    ) -> GraphWatchRoute {
        let (a, b) = if registration.shape == EdgeShapeKind::Undirected && b < a {
            (b.clone(), a.clone())
        } else {
            (a.clone(), b.clone())
        };
        GraphWatchRoute::Pair {
            edge_type: registration.edge_type,
            a,
            b,
        }
    }

    fn add_watch_routes_for_item(
        registration: &EdgeRegistration,
        item: &Arc<dyn AnyItem>,
        visit: &mut impl FnMut(GraphWatchRoute),
    ) -> Result<()> {
        let endpoints = (registration.extract)(item.as_ref())?;
        for (position, endpoint) in [
            (EndPosition::A, endpoints.a.clone()),
            (EndPosition::B, endpoints.b.clone()),
        ] {
            visit(GraphWatchRoute::Endpoint {
                edge_type: registration.edge_type,
                position,
                endpoint: endpoint.clone(),
            });
            visit(GraphWatchRoute::Incident {
                edge_type: registration.edge_type,
                endpoint,
            });
        }
        visit(Self::pair_watch_route(
            registration,
            &endpoints.a,
            &endpoints.b,
        ));
        Ok(())
    }

    fn add_watch_routes_for_diff(
        &self,
        diff: &GraphWatchDiff,
        visit: &mut impl FnMut(GraphWatchRoute),
    ) -> Result<()> {
        match diff {
            GraphWatchDiff::Initial { entries } => {
                for (_, item) in entries {
                    if let Some(registration) = self.registration(item.entity_type()) {
                        Self::add_watch_routes_for_item(registration, item, visit)?;
                    }
                }
            }
            GraphWatchDiff::Insert { value, .. } => {
                if let Some(registration) = self.registration(value.entity_type()) {
                    Self::add_watch_routes_for_item(registration, value, visit)?;
                }
            }
            GraphWatchDiff::Remove { old_value, .. } => {
                if let Some(registration) = self.registration(old_value.entity_type()) {
                    Self::add_watch_routes_for_item(registration, old_value, visit)?;
                }
            }
            GraphWatchDiff::Update {
                old_value,
                new_value,
                ..
            } => {
                if let Some(registration) = self.registration(old_value.entity_type()) {
                    Self::add_watch_routes_for_item(registration, old_value, visit)?;
                }
                if let Some(registration) = self.registration(new_value.entity_type()) {
                    Self::add_watch_routes_for_item(registration, new_value, visit)?;
                }
            }
            GraphWatchDiff::Batch { changes } => {
                for change in changes {
                    self.add_watch_routes_for_diff(change, visit)?;
                }
            }
        }
        Ok(())
    }

    fn watch_diff_from_change(
        &self,
        old: Option<Arc<dyn AnyItem>>,
        new: Option<Arc<dyn AnyItem>>,
    ) -> Option<GraphWatchDiff> {
        let item = new.as_ref().or(old.as_ref())?;
        self.registration(item.entity_type())?;
        match (old, new) {
            (None, Some(value)) => Some(GraphWatchDiff::Insert {
                key: value.id(),
                value,
            }),
            (Some(old_value), None) => Some(GraphWatchDiff::Remove {
                key: old_value.id(),
                old_value,
            }),
            (Some(old_value), Some(new_value)) => Some(GraphWatchDiff::Update {
                key: new_value.id(),
                old_value,
                new_value,
            }),
            (None, None) => None,
        }
    }

    fn publish_watch_diff(&self, diff: &GraphWatchDiff) -> Result<()> {
        if matches!(diff, GraphWatchDiff::Batch { .. }) {
            let mut routes = HashSet::new();
            self.add_watch_routes_for_diff(diff, &mut |route| {
                routes.insert(route);
            })?;
            self.watch_router.dispatch(routes, diff);
        } else {
            let mut routes = smallvec::SmallVec::<[GraphWatchRoute; 10]>::new();
            self.add_watch_routes_for_diff(diff, &mut |route| routes.push(route))?;
            self.watch_router.dispatch(routes, diff);
        }
        Ok(())
    }

    /// Route one settled canonical change only to graph watches whose endpoint
    /// or pair could have changed.
    pub(crate) fn publish_watch_change(
        &self,
        old: Option<Arc<dyn AnyItem>>,
        new: Option<Arc<dyn AnyItem>>,
    ) -> Result<()> {
        if !self.watch_router.has_subscribers() {
            return Ok(());
        }
        self.watch_diff_from_change(old, new)
            .map_or(Ok(()), |diff| self.publish_watch_diff(&diff))
    }

    /// Route one settled canonical batch once per affected subscription.
    pub(crate) fn publish_watch_changes(&self, changes: Vec<GraphWatchChange>) -> Result<()> {
        if !self.watch_router.has_subscribers() {
            return Ok(());
        }
        let mut diffs = changes
            .into_iter()
            .filter_map(|(old, new)| self.watch_diff_from_change(old, new))
            .collect::<Vec<_>>();
        match diffs.len() {
            0 => Ok(()),
            1 => diffs
                .pop()
                .map_or(Ok(()), |diff| self.publish_watch_diff(&diff)),
            _ => self.publish_watch_diff(&GraphWatchDiff::Batch { changes: diffs }),
        }
    }

    #[cfg(any(test, feature = "bench"))]
    #[must_use]
    pub fn routed_watch_callbacks(&self) -> u64 {
        self.watch_router.dispatched_callbacks()
    }

    #[cfg(any(test, feature = "bench"))]
    #[must_use]
    pub fn routed_watch_subscriptions(&self) -> u64 {
        self.watch_router
            .active_subscriptions
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn has_watch_subscribers(&self) -> bool {
        self.watch_router.has_subscribers()
    }

    fn indexed_ids_between(
        &self,
        registration: &EdgeRegistration,
        edges: &EdgeTypeState,
        a: &EndpointValue,
        b: &EndpointValue,
        scope: Option<&IndexValue>,
    ) -> Vec<Arc<str>> {
        let a_eager = self.projects_endpoint(registration.edge_type, EndPosition::A);
        let b_eager = self.projects_endpoint(registration.edge_type, EndPosition::B);

        // Preserve the allocation-free hot path for ordinary directed edges
        // when both incidence indexes are present.
        if a_eager && b_eager && registration.shape == EdgeShapeKind::Directed {
            let (small, other) = match (edges.a.get(a), edges.b.get(b)) {
                (Some(a_ids), Some(b_ids)) if a_ids.len() <= b_ids.len() => (a_ids, b_ids),
                (Some(a_ids), Some(b_ids)) => (b_ids, a_ids),
                _ => return Vec::new(),
            };
            let accepted = |id: &Arc<str>| {
                other.contains(id)
                    && scope.is_none_or(|scope| {
                        edges
                            .edges
                            .get(id)
                            .is_some_and(|edge| edge.scope.as_ref() == Some(scope))
                    })
            };
            return match small {
                EdgeIds::One(id) => {
                    if accepted(id) {
                        vec![id.clone()]
                    } else {
                        Vec::new()
                    }
                }
                EdgeIds::Many(ids) => ids.iter().filter(|id| accepted(id)).cloned().collect(),
            };
        }

        // With one projected end, inspect only that endpoint's incident set
        // and validate the cold end from the retained indexed edge record.
        let mut candidates = BTreeSet::new();
        if a_eager {
            if let Some(ids) = edges.a.get(a) {
                ids.extend_cloned(&mut candidates);
            }
            if registration.shape == EdgeShapeKind::Undirected
                && let Some(ids) = edges.a.get(b)
            {
                ids.extend_cloned(&mut candidates);
            }
        }
        if b_eager {
            if let Some(ids) = edges.b.get(b) {
                ids.extend_cloned(&mut candidates);
            }
            if registration.shape == EdgeShapeKind::Undirected
                && let Some(ids) = edges.b.get(a)
            {
                ids.extend_cloned(&mut candidates);
            }
        }
        candidates
            .into_iter()
            .filter(|id| {
                edges.edges.get(id).is_some_and(|edge| {
                    Self::endpoints_match(registration, &edge.endpoints, a, b)
                        && scope.is_none_or(|scope| edge.scope.as_ref() == Some(scope))
                })
            })
            .collect()
    }

    /// Validate an edge mutation before canonical reduction.
    ///
    /// Replay-like modes retain invalid history and emit diagnostics; only an
    /// authoritative command is rejected.
    pub fn preflight(
        &self,
        old: Option<&dyn AnyItem>,
        new: Option<&dyn AnyItem>,
        mode: EdgeApplyMode,
    ) -> Result<()> {
        self.preflight_ignoring(old, new, mode, &HashSet::new(), &Beside::default())
    }

    /// The registration of `edge_type`, when a write of such an edge is refused
    /// for want of an end.
    fn enforced(&self, edge_type: &str) -> Option<&'static EdgeRegistration> {
        self.registration(edge_type).filter(|registration| {
            let mode = EdgeApplyMode::Authoritative;
            self.effective_apply_mode(registration.edge_type, mode) == mode
        })
    }

    /// The ends without which `edge` can not be here. An edge that outlives an
    /// end does without it.
    pub(crate) fn needed_ends(&self, edge: &dyn AnyItem) -> Vec<(EndPosition, EntityRef)> {
        let ends = self
            .enforced(edge.entity_type())
            .and_then(|registration| registration.ends_of(edge).ok());
        ends.into_iter()
            .flatten()
            .filter(|(_, _, outlives)| !outlives)
            .map(|(position, end, _)| (position, end))
            .collect()
    }

    /// The edges here that a deletion of `end` takes or that refuse it.
    pub(crate) fn edges_at(&self, end: &EntityRef) -> Result<Vec<Arc<dyn AnyItem>>> {
        let incident = self.incident(end)?.into_iter();
        let ids: BTreeSet<_> = incident.map(|edge| (edge.edge_type, edge.id)).collect();
        Ok(self.edges(ids))
    }

    fn edges(
        &self,
        ids: impl IntoIterator<Item = (&'static str, Arc<str>)>,
    ) -> Vec<Arc<dyn AnyItem>> {
        ids.into_iter()
            .filter_map(|(edge_type, id)| self.registry.get(edge_type)?.get_value(&id))
            .collect()
    }

    fn preflight_ignoring(
        &self,
        old: Option<&dyn AnyItem>,
        new: Option<&dyn AnyItem>,
        mode: EdgeApplyMode,
        ignored_pair_ids: &HashSet<Arc<str>>,
        beside: &Beside,
    ) -> Result<()> {
        let exists = |entity: &EntityRef| {
            beside.set.contains(entity) || !beside.gone.contains(entity) && self.exists(entity)
        };
        let item = new
            .or(old)
            .context("graph mutation has no canonical item")?;
        let Some(registration) = self.registration(item.entity_type()) else {
            return Ok(());
        };
        let mode = self.effective_apply_mode(registration.edge_type, mode);
        let validate = || -> Result<()> {
            let candidate = new.context("edge deletion has no new value")?;
            let endpoints = (registration.extract)(candidate)?;
            // An edge that outlives an end goes on without it. The end has to
            // be there only when the edge comes to name it.
            let goes_on_without = |end: &EntityRef, policy| {
                policy == EndpointDeletePolicy::RetainDangling
                    && self
                        .registry
                        .get(registration.edge_type)
                        .and_then(|store| store.get_value(&candidate.id()))
                        .and_then(|before| registration.ends_of(before.as_ref()).ok())
                        .is_some_and(|ends| ends.iter().any(|(_, named, _)| named == end))
            };
            for (endpoint, specification, policy) in [
                (
                    &endpoints.a,
                    &registration.endpoints[0],
                    registration.a_delete,
                ),
                (
                    &endpoints.b,
                    &registration.endpoints[1],
                    registration.b_delete,
                ),
            ] {
                let requirement = (specification.requirement)();
                if !self.requirement_accepts(&requirement, &endpoint.entity.entity_type) {
                    bail!(
                        "{} endpoint {:?} rejects entity type {}",
                        registration.edge_type,
                        specification.position,
                        endpoint.entity.entity_type
                    );
                }
                if !exists(&endpoint.entity) && !goes_on_without(&endpoint.entity, policy) {
                    bail!(lacks_end(
                        candidate,
                        specification.position,
                        &endpoint.entity
                    ));
                }
            }
            if registration.self_loops == SelfLoopPolicy::Reject && endpoints.a == endpoints.b {
                bail!("{} rejects self-loops", registration.edge_type);
            }
            if let Some(validate) = registration.validate {
                let context = EdgeValidationContext::new(&exists);
                validate(&context, candidate)?;
            }
            if registration.pair_policy == PairPolicy::Unique {
                let scope = (registration.extract_scope)(candidate)?;
                let key = Self::pair_key(registration, &endpoints, scope);
                let state = self
                    .state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(existing_ids) = state
                    .edge_types
                    .get(registration.edge_type)
                    .and_then(|edge_type| edge_type.pairs.get(&key))
                    && let Some(existing_id) = existing_ids
                        .conflicting_id_ignoring(candidate.id().as_ref(), ignored_pair_ids)
                {
                    // Whoever writes may not be allowed to read that edge.
                    tracing::debug!(
                        edge_type = registration.edge_type,
                        %existing_id,
                        "refused an edge whose pair is occupied"
                    );
                    bail!("{} pair is already occupied", registration.edge_type);
                }
            }
            Ok(())
        };

        if new.is_none() {
            return Ok(());
        }
        if let Err(error) = validate() {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.invalid_mutations = state.invalid_mutations.saturating_add(1);
            if error.to_string().contains("already occupied") {
                state.uniqueness_rejections = state.uniqueness_rejections.saturating_add(1);
            }
            if mode == EdgeApplyMode::Authoritative {
                return Err(error);
            }
            tracing::warn!(edge_type = item.entity_type(), %error, "retaining invalid graph history");
        }
        Ok(())
    }

    /// Validate an atomic replacement against the final pair occupancy rather
    /// than rejecting desired edges whose conflicting predecessor is deleted
    /// by the same batch. An endpoint that the batch makes is there for its
    /// edges, as when an undo brings a row back together with them. One that
    /// the batch deletes is not.
    pub fn preflight_replace_batch(
        &self,
        upserts: &[Arc<dyn AnyItem>],
        deletes: &[Arc<dyn AnyItem>],
        mode: EdgeApplyMode,
    ) -> Result<()> {
        let ignored_by_type = deletes.iter().fold(
            HashMap::<&'static str, HashSet<Arc<str>>>::new(),
            |mut ignored, item| {
                ignored
                    .entry(item.entity_type())
                    .or_default()
                    .insert(item.id());
                ignored
            },
        );
        self.preflight_batch(upserts, mode)?;
        let empty = HashSet::new();
        let has_edges = upserts
            .iter()
            .any(|item| self.registration(item.entity_type()).is_some());
        if !has_edges {
            return Ok(());
        }
        let beside = Beside::after(upserts, deletes);
        for item in upserts {
            let ignored = ignored_by_type.get(item.entity_type()).unwrap_or(&empty);
            self.preflight_ignoring(None, Some(item.as_ref()), mode, ignored, &beside)?;
        }
        Ok(())
    }

    /// [`preflight`](Self::preflight) of a row of a batch, whose other rows
    /// are there for it.
    pub(crate) fn preflight_beside(
        &self,
        old: Option<&dyn AnyItem>,
        new: Option<&dyn AnyItem>,
        mode: EdgeApplyMode,
        beside: &Beside,
    ) -> Result<()> {
        self.preflight_ignoring(old, new, mode, &HashSet::new(), beside)
    }

    /// The refusal to delete `endpoint` while `edge_id` joins it. It does not
    /// name the edge, since whoever deletes may not be allowed to read it.
    fn still_joined(
        endpoint: &EntityRef,
        edge_type: &str,
        edge_id: &str,
        position: EndPosition,
    ) -> anyhow::Error {
        tracing::debug!(
            edge_type,
            edge_id,
            "refused to delete an endpoint of an edge"
        );
        anyhow::anyhow!(
            "cannot delete {}:{}; a {edge_type} edge is incident at {position:?}",
            endpoint.entity_type,
            endpoint.id,
        )
    }

    /// Validate reservations that conflict only within one not-yet-reduced batch.
    pub fn preflight_batch(&self, items: &[Arc<dyn AnyItem>], mode: EdgeApplyMode) -> Result<()> {
        let mut reservations: HashMap<(&'static str, EdgePairKey), Arc<str>> = HashMap::new();
        for item in items {
            let Some(registration) = self.registration(item.entity_type()) else {
                continue;
            };
            let mode = self.effective_apply_mode(registration.edge_type, mode);
            if registration.pair_policy != PairPolicy::Unique {
                continue;
            }
            let endpoints = (registration.extract)(item.as_ref())?;
            let scope = (registration.extract_scope)(item.as_ref())?;
            let key = (
                registration.edge_type,
                Self::pair_key(registration, &endpoints, scope),
            );
            if let Some(existing) = reservations.insert(key, item.id())
                && existing != item.id()
            {
                let mut state = self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.invalid_mutations = state.invalid_mutations.saturating_add(1);
                state.uniqueness_rejections = state.uniqueness_rejections.saturating_add(1);
                let error = anyhow::anyhow!(
                    "{} batch contains duplicate pair reservations {} and {}",
                    registration.edge_type,
                    existing,
                    item.id()
                );
                if mode == EdgeApplyMode::Authoritative {
                    return Err(error);
                }
                tracing::warn!(edge_type = registration.edge_type, %error);
            }
        }
        Ok(())
    }

    fn remove_indexed(
        registration: &EdgeRegistration,
        state: &mut EdgeTypeState,
        edge: &IndexedEdge,
    ) {
        for (map, endpoint) in [
            (&mut state.a, &edge.endpoints.a),
            (&mut state.b, &edge.endpoints.b),
        ] {
            if let Some(ids) = map.get_mut(endpoint)
                && ids.remove(&edge.id)
            {
                map.remove(endpoint);
            }
        }
        for (map, endpoint) in [
            (&mut state.a_entities, &edge.endpoints.a.entity),
            (&mut state.b_entities, &edge.endpoints.b.entity),
        ] {
            if let Some(ids) = map.get_mut(endpoint)
                && ids.remove(&edge.id)
            {
                map.remove(endpoint);
            }
        }
        if Self::projects_pairs(registration) {
            let key = Self::pair_key(registration, &edge.endpoints, edge.scope.clone());
            if let Some(ids) = state.pairs.get_mut(&key)
                && ids.remove(&edge.id)
            {
                state.pairs.remove(&key);
            }
        }
    }

    fn insert_incidence<K>(map: &mut HashMap<K, EdgeIds>, key: K, id: Arc<str>)
    where
        K: Eq + std::hash::Hash,
    {
        match map.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut entry) => entry.get_mut().insert(id),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(EdgeIds::One(id));
            }
        }
    }

    fn insert_indexed(
        &self,
        registration: &EdgeRegistration,
        state: &mut EdgeTypeState,
        edge: IndexedEdge,
    ) {
        if self.projects_endpoint(registration.edge_type, EndPosition::A) {
            Self::insert_incidence(&mut state.a, edge.endpoints.a.clone(), edge.id.clone());
            Self::insert_incidence(
                &mut state.a_entities,
                edge.endpoints.a.entity.clone(),
                edge.id.clone(),
            );
        }
        if self.projects_endpoint(registration.edge_type, EndPosition::B) {
            Self::insert_incidence(&mut state.b, edge.endpoints.b.clone(), edge.id.clone());
            Self::insert_incidence(
                &mut state.b_entities,
                edge.endpoints.b.entity.clone(),
                edge.id.clone(),
            );
        }
        if Self::projects_pairs(registration) {
            match state.pairs.entry(Self::pair_key(
                registration,
                &edge.endpoints,
                edge.scope.clone(),
            )) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().insert(edge.id.clone());
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(EdgeIds::One(edge.id.clone()));
                }
            }
        }
        if self.projects_any_endpoint(registration.edge_type) {
            state.edges.insert(edge.id.clone(), edge);
        }
    }

    /// Atomically update all adjacency projections after canonical reduction.
    pub fn apply(&self, old: Option<&dyn AnyItem>, new: Option<&dyn AnyItem>) -> Result<u64> {
        let item = new
            .or(old)
            .context("graph mutation has no canonical item")?;
        let Some(registration) = self.registration(item.entity_type()) else {
            return Ok(self.generation());
        };
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let edge_type = state.edge_types.entry(registration.edge_type).or_default();
        if let Some(old) = old {
            let indexed = IndexedEdge {
                id: old.id(),
                endpoints: (registration.extract)(old)?,
                scope: (registration.extract_scope)(old)?,
            };
            edge_type.edges.remove(&old.id());
            Self::remove_indexed(registration, edge_type, &indexed);
        }
        if let Some(new) = new {
            let indexed = IndexedEdge {
                id: new.id(),
                endpoints: (registration.extract)(new)?,
                scope: (registration.extract_scope)(new)?,
            };
            self.insert_indexed(registration, edge_type, indexed);
        }
        edge_type.generation = edge_type.generation.saturating_add(1);
        state.generation = state.generation.saturating_add(1);
        Ok(state.generation)
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    #[must_use]
    pub fn readiness(&self) -> GraphReadiness {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.failed {
            GraphReadiness::Failed
        } else {
            GraphReadiness::Ready {
                generation: state.generation,
            }
        }
    }

    #[must_use]
    pub fn diagnostics(&self) -> GraphDiagnostics {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        GraphDiagnostics {
            generation: state.generation,
            edge_count: state
                .edge_types
                .values()
                .map(|edges| edges.edges.len())
                .sum(),
            adjacency_entries: state
                .edge_types
                .values()
                .map(|edges| {
                    edges
                        .a_entities
                        .len()
                        .saturating_add(edges.b_entities.len())
                })
                .sum(),
            pair_entries: state
                .edge_types
                .values()
                .map(|edges| edges.pairs.len())
                .sum(),
            invalid_mutations: state.invalid_mutations,
            uniqueness_rejections: state.uniqueness_rejections,
        }
    }

    fn record_plan_observation(
        &self,
        edge_type: &str,
        position: EndPosition,
        scanned_edges: usize,
        returned_edges: usize,
    ) {
        let Some(counters) = self.plan_counters.get(&(edge_type, position)) else {
            return;
        };
        counters.lookups.fetch_add(1, Ordering::Relaxed);
        counters.scanned_edges.fetch_add(
            u64::try_from(scanned_edges).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        counters.returned_edges.fetch_add(
            u64::try_from(returned_edges).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Snapshot observed query-plan work without changing graph policy.
    #[must_use]
    pub fn plan_telemetry(&self) -> Vec<GraphPlanTelemetry> {
        let mut telemetry = self
            .plan_counters
            .iter()
            .map(|((edge_type, position), counters)| {
                let policies = self
                    .endpoint_adjacency
                    .get(edge_type)
                    .copied()
                    .unwrap_or([AdjacencyPolicy::DemandDriven; 2]);
                let [a_policy, b_policy] = policies;
                let policy = match position {
                    EndPosition::A => a_policy,
                    EndPosition::B => b_policy,
                };
                let lookups = counters.lookups.load(Ordering::Relaxed);
                let scanned_edges = counters.scanned_edges.load(Ordering::Relaxed);
                let returned_edges = counters.returned_edges.load(Ordering::Relaxed);
                let recommend_eager = policy == AdjacencyPolicy::DemandDriven
                    && lookups >= 8
                    && scanned_edges >= 10_000;
                let reason = if recommend_eager {
                    format!(
                        "{lookups} endpoint lookups scanned {scanned_edges} edges to return {returned_edges}; eager adjacency would replace repeated scans with bucket lookups"
                    )
                } else if policy == AdjacencyPolicy::Eager {
                    "eager adjacency already avoids canonical scans; counters stay disabled on this hot path"
                        .to_string()
                } else {
                    format!(
                        "{lookups} endpoint lookups scanned {scanned_edges} edges; recommendation threshold is 8 lookups and 10000 scanned edges"
                    )
                };
                GraphPlanTelemetry {
                    edge_type: (*edge_type).to_string(),
                    position: *position,
                    policy,
                    lookups,
                    scanned_edges,
                    returned_edges,
                    recommend_eager,
                    reason,
                }
            })
            .collect::<Vec<_>>();
        telemetry.sort_unstable_by(|left, right| {
            left.edge_type
                .cmp(&right.edge_type)
                .then_with(|| left.position.cmp(&right.position))
        });
        telemetry
    }

    /// The edges that a deletion of `endpoint` takes or that refuse it.
    fn incident(&self, endpoint: &EntityRef) -> Result<Vec<Incident>> {
        let ends = |registration: &EdgeRegistration| {
            [
                (EndPosition::B, registration.b_delete),
                (EndPosition::A, registration.a_delete),
            ]
            .into_iter()
            .filter(|(_, policy)| *policy != EndpointDeletePolicy::RetainDangling)
        };
        let mut found = Vec::new();
        let mut add = |edge_type, id: &Arc<str>, position, policy| {
            found.push(Incident {
                edge_type,
                id: Arc::clone(id),
                position,
                restricts: policy == EndpointDeletePolicy::RestrictEndpointDelete,
            });
        };
        // Eager projections already retain entity-level incidence. All of them
        // are read from one coherent look at the graph.
        {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (edge_type, registration) in &self.registrations {
                let Some(edges) = state.edge_types.get(edge_type) else {
                    continue;
                };
                for (position, policy) in ends(registration) {
                    let entities = match position {
                        _ if !self.projects_endpoint(edge_type, position) => continue,
                        EndPosition::A => &edges.a_entities,
                        EndPosition::B => &edges.b_entities,
                    };
                    match entities.get(endpoint) {
                        None => {}
                        Some(EdgeIds::One(id)) => add(*edge_type, id, position, policy),
                        Some(EdgeIds::Many(ids)) => {
                            for id in ids {
                                add(*edge_type, id, position, policy);
                            }
                        }
                    }
                }
            }
        }

        // Demand-driven edge types intentionally retain no incidence map. They
        // pay the canonical scan only when endpoint deletion needs a policy
        // decision; types that retain dangling edges at both roles need no work.
        for (edge_type, registration) in &self.registrations {
            let scanned: Vec<_> = ends(registration)
                .filter(|(position, _)| !self.projects_endpoint(edge_type, *position))
                .collect();
            let store = self.registry.get(edge_type);
            let Some(store) = store.filter(|_| !scanned.is_empty()) else {
                continue;
            };
            for (_, item) in store.snapshot() {
                let named = registration.ends_of(item.as_ref())?;
                for (position, policy) in &scanned {
                    let is_at = |(at, end, _): &(EndPosition, EntityRef, bool)| {
                        at == position && end == endpoint
                    };
                    if named.iter().any(is_at) {
                        add(*edge_type, &item.id(), *position, *policy);
                    }
                }
            }
        }
        Ok(found)
    }

    /// Enforce restrict/cascade policies for an authoritative endpoint DEL.
    pub fn endpoint_delete_plan(&self, endpoint: &EntityRef) -> Result<EndpointDeletePlan> {
        let incident = self.incident(endpoint)?;
        // Both roles are looked at before the cascade is returned. For a
        // self-loop, Restrict must win over Cascade regardless of role.
        if let Some(edge) = incident.iter().find(|edge| edge.restricts) {
            return Err(Self::still_joined(
                endpoint,
                edge.edge_type,
                &edge.id,
                edge.position,
            ));
        }
        let cascade: HashSet<_> = incident
            .into_iter()
            .map(|edge| (edge.edge_type, edge.id))
            .collect();
        Ok(EndpointDeletePlan {
            cascade_edges: self.edges(cascade),
        })
    }

    #[must_use]
    pub fn edge_ids_at(
        &self,
        edge_type: &str,
        position: EndPosition,
        endpoint: &EndpointValue,
    ) -> Vec<Arc<str>> {
        let Some(registration) = self.registration(edge_type) else {
            return Vec::new();
        };
        if !self.projects_endpoint(edge_type, position) {
            let result = self.registry.get(edge_type).map_or_else(Vec::new, |store| {
                let snapshot = store.snapshot();
                let scanned = snapshot.len();
                let result = snapshot
                    .into_iter()
                    .filter_map(|(_, item)| {
                        let endpoints = (registration.extract)(item.as_ref()).ok()?;
                        let candidate = match position {
                            EndPosition::A => endpoints.a,
                            EndPosition::B => endpoints.b,
                        };
                        (candidate == *endpoint).then(|| item.id())
                    })
                    .collect::<Vec<_>>();
                self.record_plan_observation(edge_type, position, scanned, result.len());
                result
            });
            return result;
        }
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(edges) = state.edge_types.get(edge_type) else {
            return Vec::new();
        };
        let map = match position {
            EndPosition::A => &edges.a,
            EndPosition::B => &edges.b,
        };
        map.get(endpoint).map_or_else(Vec::new, EdgeIds::ids)
    }

    fn edge_ids_many_at(
        &self,
        edge_type: &str,
        position: EndPosition,
        endpoints: &HashSet<EndpointValue>,
    ) -> Vec<Arc<str>> {
        if endpoints.is_empty() {
            return Vec::new();
        }
        let Some(registration) = self.registration(edge_type) else {
            return Vec::new();
        };
        if !self.projects_endpoint(edge_type, position) {
            // The demand-driven end deliberately has no adjacency buckets.
            // Scan the canonical store once for the whole endpoint set rather
            // than repeating the scan once per requested endpoint.
            return self.registry.get(edge_type).map_or_else(Vec::new, |store| {
                let snapshot = store.snapshot();
                let scanned = snapshot.len();
                let result = snapshot
                    .into_iter()
                    .filter_map(|(_, item)| {
                        let edge_endpoints = (registration.extract)(item.as_ref()).ok()?;
                        let candidate = match position {
                            EndPosition::A => edge_endpoints.a,
                            EndPosition::B => edge_endpoints.b,
                        };
                        endpoints.contains(&candidate).then(|| item.id())
                    })
                    .collect::<Vec<_>>();
                self.record_plan_observation(edge_type, position, scanned, result.len());
                result
            });
        }
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(edges) = state.edge_types.get(edge_type) else {
            return Vec::new();
        };
        let map = match position {
            EndPosition::A => &edges.a,
            EndPosition::B => &edges.b,
        };
        let mut ids = BTreeSet::new();
        for endpoint in endpoints {
            if let Some(bucket) = map.get(endpoint) {
                bucket.extend_cloned(&mut ids);
            }
        }
        ids.into_iter().collect()
    }

    fn watch_diff_matching(
        registration: &EdgeRegistration,
        matches_endpoints: &impl Fn(&EdgeEndpoints) -> bool,
        diff: &GraphWatchDiff,
    ) -> Option<GraphWatchDiff> {
        let matches = |item: &Arc<dyn AnyItem>| {
            (registration.extract)(item.as_ref())
                .is_ok_and(|endpoints| matches_endpoints(&endpoints))
        };
        match diff {
            GraphWatchDiff::Initial { entries } => Some(GraphWatchDiff::Initial {
                entries: entries
                    .iter()
                    .filter(|(_, item)| matches(item))
                    .cloned()
                    .collect(),
            }),
            GraphWatchDiff::Insert { key, value } => {
                matches(value).then(|| GraphWatchDiff::Insert {
                    key: key.clone(),
                    value: value.clone(),
                })
            }
            GraphWatchDiff::Remove { key, old_value } => {
                matches(old_value).then(|| GraphWatchDiff::Remove {
                    key: key.clone(),
                    old_value: old_value.clone(),
                })
            }
            GraphWatchDiff::Update {
                key,
                old_value,
                new_value,
            } => match (matches(old_value), matches(new_value)) {
                (true, true) => Some(GraphWatchDiff::Update {
                    key: key.clone(),
                    old_value: old_value.clone(),
                    new_value: new_value.clone(),
                }),
                (true, false) => Some(GraphWatchDiff::Remove {
                    key: key.clone(),
                    old_value: old_value.clone(),
                }),
                (false, true) => Some(GraphWatchDiff::Insert {
                    key: key.clone(),
                    value: new_value.clone(),
                }),
                (false, false) => None,
            },
            GraphWatchDiff::Batch { changes } => {
                let changes = changes
                    .iter()
                    .filter_map(|change| {
                        Self::watch_diff_matching(registration, matches_endpoints, change)
                    })
                    .collect::<Vec<_>>();
                (!changes.is_empty()).then_some(GraphWatchDiff::Batch { changes })
            }
        }
    }

    fn watch_diff_affects_window(
        registration: &EdgeRegistration,
        matches_endpoints: &impl Fn(&EdgeEndpoints) -> bool,
        diff: &GraphWatchDiff,
        visible_entries: &[(Arc<str>, Arc<dyn AnyItem>)],
    ) -> bool {
        let matches = |item: &Arc<dyn AnyItem>| {
            (registration.extract)(item.as_ref())
                .is_ok_and(|endpoints| matches_endpoints(&endpoints))
        };
        match diff {
            GraphWatchDiff::Initial { .. } => true,
            GraphWatchDiff::Insert { value, .. } => matches(value),
            GraphWatchDiff::Remove { old_value, .. } => matches(old_value),
            GraphWatchDiff::Update {
                key,
                old_value,
                new_value,
            } => match (matches(old_value), matches(new_value)) {
                (false, false) => false,
                (true, false) | (false, true) => true,
                (true, true) => visible_entries.iter().any(|(id, _)| id == key),
            },
            GraphWatchDiff::Batch { changes } => changes.iter().any(|change| {
                Self::watch_diff_affects_window(
                    registration,
                    matches_endpoints,
                    change,
                    visible_entries,
                )
            }),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn watch_window_matching<F, M>(
        self: &Arc<Self>,
        edge_type: &'static str,
        routes: impl IntoIterator<Item = GraphWatchRoute>,
        initial_window: crate::wire::QueryWindow,
        select: F,
        matches_endpoints: M,
    ) -> Result<crate::query::WindowedQuerySource>
    where
        F: Fn(&Self, &GraphWindowSelection) -> crate::query::WindowedQuerySnapshot
            + Send
            + Sync
            + 'static,
        M: Fn(&EdgeEndpoints) -> bool + Send + Sync + 'static,
    {
        let registration = self
            .registration(edge_type)
            .context("edge type is not registered")?;
        let _authority = self.lock_authority();
        let selection = Arc::new(Mutex::new(GraphWindowSelection::Offset(Some(
            initial_window,
        ))));
        let select = Arc::new(select);
        let initial = {
            let current = selection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            select(self, &current)
        };
        let initial = Arc::new(initial);
        let latest = Latest::new(Arc::clone(&initial));
        let snapshots = latest.cell(initial);

        let graph_weak = Arc::downgrade(self);
        let selection_for_diffs = selection.clone();
        let select_for_diffs = select.clone();
        let latest_for_diffs = latest.clone();
        // The writer of the edge holds the authority, in its open batch. So
        // the snapshots are taken in one order, here and where the window
        // moves, and `Latest` delivers them in that order.
        let callback: Arc<GraphWatchCallback> = Arc::new(move |diff| {
            let Some(graph) = graph_weak.upgrade() else {
                return;
            };
            let Some(current) = latest_for_diffs.newest() else {
                return;
            };
            if !Self::watch_diff_affects_window(
                registration,
                &matches_endpoints,
                diff,
                &current.entries,
            ) {
                return;
            }
            let next = {
                let selection = selection_for_diffs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                select_for_diffs(&graph, &selection)
            };
            latest_for_diffs.set(Arc::new(next));
        });
        let guard = self.watch_router.subscribe_many(routes, &callback);
        snapshots.own(guard);

        let graph_weak = Arc::downgrade(self);
        let move_to = Arc::new(move |next: GraphWindowSelection| {
            let Some(graph) = graph_weak.upgrade() else {
                return;
            };
            let authority = graph.lock_authority();
            crate::store::order::batch(|| {
                let mut current = selection
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *current != next {
                    *current = next;
                    latest.set(Arc::new(select(&graph, &current)));
                }
                drop(current);
                // Before the batch closes: a subscriber can write an edge.
                drop(authority);
            });
        });
        let move_cursor_to = Arc::clone(&move_to);
        let set_window = move |next: Option<crate::wire::QueryWindow>| {
            move_to(GraphWindowSelection::Offset(next));
        };
        let set_cursor_window = move |next: crate::wire::QueryCursorWindow| {
            if next.validate().is_ok() {
                move_cursor_to(GraphWindowSelection::Cursor(next));
            }
        };

        Ok(crate::query::WindowedQuerySource::new_with_cursor(
            snapshots,
            set_window,
            set_cursor_window,
        ))
    }

    fn window_snapshot_at(
        &self,
        edge_type: &str,
        position: EndPosition,
        endpoint: &EndpointValue,
        selection: &GraphWindowSelection,
    ) -> crate::query::WindowedQuerySnapshot {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ids = state
            .edge_types
            .get(edge_type)
            .and_then(|edges| match position {
                EndPosition::A => edges.a.get(endpoint),
                EndPosition::B => edges.b.get(endpoint),
            });
        let total_count = ids.map_or(0, EdgeIds::len);
        let selected = ids.map_or_else(Vec::new, |ids| match selection {
            GraphWindowSelection::Offset(window) => ids.window(window.as_ref()),
            GraphWindowSelection::Cursor(window) => ids.cursor_window(window),
        });
        drop(state);
        let store = self.registry.get_or_create(edge_type);
        let entries = selected
            .into_iter()
            .filter_map(|id| store.get_value(&id).map(|item| (id, item)))
            .collect();
        crate::query::WindowedQuerySnapshot {
            entries,
            total_count,
            window: selection.offset_window().cloned(),
        }
    }

    fn window_snapshot_many_at(
        &self,
        edge_type: &str,
        position: EndPosition,
        endpoints: &HashSet<EndpointValue>,
        selection: &GraphWindowSelection,
    ) -> crate::query::WindowedQuerySnapshot {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let map = state.edge_types.get(edge_type).map(|edges| match position {
            EndPosition::A => &edges.a,
            EndPosition::B => &edges.b,
        });
        let buckets = map.map_or_else(Vec::new, |map| {
            endpoints
                .iter()
                .filter_map(|endpoint| map.get(endpoint))
                .collect::<Vec<_>>()
        });
        let (offset, limit) = match selection {
            GraphWindowSelection::Offset(window) => window
                .as_ref()
                .map_or((0, usize::MAX), |window| (window.offset, window.limit)),
            GraphWindowSelection::Cursor(window) => (0, window.limit),
        };
        // Merge the already-sorted endpoint buckets. Only the requested page
        // is retained, while traversing the merge also yields an exact distinct
        // total and defensively deduplicates IDs across buckets. Memory is
        // O(endpoint count + page size), not O(total union size).
        let mut iterators = buckets
            .iter()
            .map(|ids| -> Box<dyn Iterator<Item = &Arc<str>>> {
                match ids {
                    EdgeIds::One(id) => Box::new(std::iter::once(id)),
                    EdgeIds::Many(ids) => Box::new(ids.iter()),
                }
            })
            .collect::<Vec<_>>();
        let mut pending = BinaryHeap::new();
        for (index, iterator) in iterators.iter_mut().enumerate() {
            if let Some(id) = iterator.next() {
                pending.push(Reverse((id.clone(), index)));
            }
        }
        let mut total_count = 0_usize;
        let mut previous: Option<Arc<str>> = None;
        let mut selected = Vec::with_capacity(limit.min(4_096));
        let mut before_selected = std::collections::VecDeque::with_capacity(limit.min(4_096));
        while let Some(Reverse((id, index))) = pending.pop() {
            if previous.as_ref() != Some(&id) {
                match selection {
                    GraphWindowSelection::Offset(_) => {
                        if total_count >= offset && selected.len() < limit {
                            selected.push(id.clone());
                        }
                    }
                    GraphWindowSelection::Cursor(window) => {
                        if let Some(before) = &window.before {
                            if limit > 0 && &id < before {
                                if before_selected.len() == limit {
                                    before_selected.pop_front();
                                }
                                before_selected.push_back(id.clone());
                            }
                        } else if window.after.as_ref().is_none_or(|after| &id > after)
                            && selected.len() < limit
                        {
                            selected.push(id.clone());
                        }
                    }
                }
                total_count = total_count.saturating_add(1);
                previous = Some(id);
            }
            if let Some(next) = iterators.get_mut(index).and_then(Iterator::next) {
                pending.push(Reverse((next.clone(), index)));
            }
        }
        if matches!(selection, GraphWindowSelection::Cursor(window) if window.before.is_some()) {
            selected = before_selected.into_iter().collect();
        }
        drop(iterators);
        drop(buckets);
        drop(state);
        let store = self.registry.get_or_create(edge_type);
        let entries = selected
            .into_iter()
            .filter_map(|id| store.get_value(&id).map(|item| (id, item)))
            .collect();
        crate::query::WindowedQuerySnapshot {
            entries,
            total_count,
            window: selection.offset_window().cloned(),
        }
    }

    fn window_snapshot_between(
        &self,
        edge_type: &str,
        a: &EndpointValue,
        b: &EndpointValue,
        selection: &GraphWindowSelection,
    ) -> crate::query::WindowedQuerySnapshot {
        let Some(registration) = self.registration(edge_type) else {
            return crate::query::WindowedQuerySnapshot {
                entries: Vec::new(),
                total_count: 0,
                window: selection.offset_window().cloned(),
            };
        };
        let key = Self::pair_key_from_values(registration, a, b, None);
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ids = state
            .edge_types
            .get(edge_type)
            .and_then(|edges| edges.pairs.get(&key));
        let total_count = ids.map_or(0, EdgeIds::len);
        let selected = ids.map_or_else(Vec::new, |ids| match selection {
            GraphWindowSelection::Offset(window) => ids.window(window.as_ref()),
            GraphWindowSelection::Cursor(window) => ids.cursor_window(window),
        });
        drop(state);
        let store = self.registry.get_or_create(edge_type);
        let entries = selected
            .into_iter()
            .filter_map(|id| store.get_value(&id).map(|item| (id, item)))
            .collect();
        crate::query::WindowedQuerySnapshot {
            entries,
            total_count,
            window: selection.offset_window().cloned(),
        }
    }

    /// Build a live canonical edge map with an index-seeded initial snapshot.
    ///
    /// The authority barrier closes the subscribe/snapshot race with the
    /// canonical mutation pipeline. Eager endpoints seed in O(bucket) time;
    /// demand-driven endpoints retain scan-equivalent behavior. Subsequent
    /// canonical diffs are routed by their old/new endpoints without rescanning.
    fn watch_matching<F>(
        &self,
        edge_type: &'static str,
        routes: impl IntoIterator<Item = GraphWatchRoute>,
        initial_ids: impl FnOnce(&Self) -> Vec<Arc<str>>,
        matches_endpoints: F,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<dyn AnyItem>, hyphae::CellImmutable>>
    where
        F: Fn(&EdgeEndpoints) -> bool + Send + Sync + 'static,
    {
        let registration = self
            .registration(edge_type)
            .context("edge type is not registered")?;
        let store = self.registry.get_or_create(edge_type);
        let _authority = self.lock_authority();
        let initial_ids = initial_ids(self);
        let result = GraphWatchMap::new();
        let entries = initial_ids
            .into_iter()
            .filter_map(|id| store.get_value(&id).map(|item| (id, item)))
            .collect();
        result.apply_diff_owned(GraphWatchDiff::Initial { entries });
        let result_weak = result.downgrade();
        let callback: Arc<GraphWatchCallback> = Arc::new(move |diff| {
            let Some(result) = result_weak.upgrade() else {
                return;
            };
            if let Some(diff) = Self::watch_diff_matching(registration, &matches_endpoints, diff) {
                result.apply_diff_owned(diff);
            }
        });
        let guard = self.watch_router.subscribe_many(routes, &callback);
        result.own(guard);
        Ok(result.lock())
    }

    fn apply_watch_count_diff(
        registration: &EdgeRegistration,
        matches_endpoints: &impl Fn(&EdgeEndpoints) -> bool,
        diff: &GraphWatchDiff,
        count: &mut usize,
    ) {
        let matches = |item: &Arc<dyn AnyItem>| {
            (registration.extract)(item.as_ref())
                .is_ok_and(|endpoints| matches_endpoints(&endpoints))
        };
        match diff {
            GraphWatchDiff::Initial { entries } => {
                *count = entries.iter().filter(|(_, item)| matches(item)).count();
            }
            GraphWatchDiff::Insert { value, .. } => {
                if matches(value) {
                    *count = count.saturating_add(1);
                }
            }
            GraphWatchDiff::Remove { old_value, .. } => {
                if matches(old_value) {
                    *count = count.saturating_sub(1);
                }
            }
            GraphWatchDiff::Update {
                old_value,
                new_value,
                ..
            } => match (matches(old_value), matches(new_value)) {
                (true, false) => *count = count.saturating_sub(1),
                (false, true) => *count = count.saturating_add(1),
                (true, true) | (false, false) => {}
            },
            GraphWatchDiff::Batch { changes } => {
                for change in changes {
                    Self::apply_watch_count_diff(registration, matches_endpoints, change, count);
                }
            }
        }
    }

    /// Build a live scalar cardinality with an index-seeded initial value.
    ///
    /// Unlike [`Self::watch_matching`], this never loads matching edge items
    /// merely to count them. Canonical diffs adjust the scalar incrementally.
    fn watch_count_matching<F>(
        &self,
        edge_type: &'static str,
        route: GraphWatchRoute,
        initial_count: impl FnOnce(&Self) -> usize,
        matches_endpoints: F,
    ) -> Result<hyphae::Cell<usize, hyphae::CellImmutable>>
    where
        F: Fn(&EdgeEndpoints) -> bool + Send + Sync + 'static,
    {
        let registration = self
            .registration(edge_type)
            .context("edge type is not registered")?;
        let _authority = self.lock_authority();
        let initial_count = initial_count(self);
        let latest = Latest::new(initial_count);
        let result = latest.cell(initial_count);
        let count = Arc::new(Mutex::new(initial_count));
        let callback: Arc<GraphWatchCallback> = Arc::new(move |diff| {
            let next = {
                let mut count = count
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let previous = *count;
                Self::apply_watch_count_diff(registration, &matches_endpoints, diff, &mut count);
                (*count != previous).then_some(*count)
            };
            if let Some(next) = next {
                latest.set(next);
            }
        });
        let guard = self.watch_router.subscribe(route, &callback);
        result.own(guard);
        Ok(result)
    }

    /// Build a live canonical edge map at one endpoint.
    pub(crate) fn watch_at(
        &self,
        edge_type: &'static str,
        position: EndPosition,
        endpoint: &EndpointValue,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<dyn AnyItem>, hyphae::CellImmutable>> {
        let endpoint_for_seed = endpoint.clone();
        let endpoint_for_diffs = endpoint.clone();
        self.watch_matching(
            edge_type,
            [GraphWatchRoute::Endpoint {
                edge_type,
                position,
                endpoint: endpoint.clone(),
            }],
            move |graph| graph.edge_ids_at(edge_type, position, &endpoint_for_seed),
            move |endpoints| {
                let candidate = match position {
                    EndPosition::A => &endpoints.a,
                    EndPosition::B => &endpoints.b,
                };
                *candidate == endpoint_for_diffs
            },
        )
    }

    /// Build one live canonical edge map for the union of several endpoints.
    ///
    /// This is one logical subscription even though the router indexes it
    /// under every selected endpoint. Initial hydration unions projected edge
    /// IDs before touching the entity store, and each mutation callback is
    /// deduplicated by subscription ID across all matching routes.
    pub(crate) fn watch_many_at(
        &self,
        edge_type: &'static str,
        position: EndPosition,
        endpoints: &[EndpointValue],
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<dyn AnyItem>, hyphae::CellImmutable>> {
        let endpoints = endpoints.iter().cloned().collect::<HashSet<_>>();
        let routes = endpoints
            .iter()
            .cloned()
            .map(|endpoint| GraphWatchRoute::Endpoint {
                edge_type,
                position,
                endpoint,
            })
            .collect::<Vec<_>>();
        let endpoints_for_seed = endpoints.clone();
        let endpoints_for_diffs = endpoints;
        self.watch_matching(
            edge_type,
            routes,
            move |graph| graph.edge_ids_many_at(edge_type, position, &endpoints_for_seed),
            move |edge_endpoints| {
                let candidate = match position {
                    EndPosition::A => &edge_endpoints.a,
                    EndPosition::B => &edge_endpoints.b,
                };
                endpoints_for_diffs.contains(candidate)
            },
        )
    }

    pub(crate) fn watch_count_at(
        &self,
        edge_type: &'static str,
        position: EndPosition,
        endpoint: &EndpointValue,
    ) -> Result<hyphae::Cell<usize, hyphae::CellImmutable>> {
        let endpoint_for_seed = endpoint.clone();
        let endpoint_for_diffs = endpoint.clone();
        self.watch_count_matching(
            edge_type,
            GraphWatchRoute::Endpoint {
                edge_type,
                position,
                endpoint: endpoint.clone(),
            },
            move |graph| graph.edge_count_at(edge_type, position, &endpoint_for_seed),
            move |endpoints| {
                let candidate = match position {
                    EndPosition::A => &endpoints.a,
                    EndPosition::B => &endpoints.b,
                };
                *candidate == endpoint_for_diffs
            },
        )
    }

    pub(crate) fn watch_window_at(
        self: &Arc<Self>,
        edge_type: &'static str,
        position: EndPosition,
        endpoint: &EndpointValue,
        window: crate::wire::QueryWindow,
    ) -> Result<Option<crate::query::WindowedQuerySource>> {
        if !self.projects_endpoint(edge_type, position) {
            return Ok(None);
        }
        let endpoint_for_select = endpoint.clone();
        let endpoint_for_diffs = endpoint.clone();
        self.watch_window_matching(
            edge_type,
            [GraphWatchRoute::Endpoint {
                edge_type,
                position,
                endpoint: endpoint.clone(),
            }],
            window,
            move |graph, window| {
                graph.window_snapshot_at(edge_type, position, &endpoint_for_select, window)
            },
            move |endpoints| {
                let candidate = match position {
                    EndPosition::A => &endpoints.a,
                    EndPosition::B => &endpoints.b,
                };
                *candidate == endpoint_for_diffs
            },
        )
        .map(Some)
    }

    pub(crate) fn watch_window_many_at(
        self: &Arc<Self>,
        edge_type: &'static str,
        position: EndPosition,
        endpoints: &[EndpointValue],
        window: crate::wire::QueryWindow,
    ) -> Result<Option<crate::query::WindowedQuerySource>> {
        if !self.projects_endpoint(edge_type, position) {
            return Ok(None);
        }
        let endpoints = endpoints.iter().cloned().collect::<HashSet<_>>();
        let routes = endpoints
            .iter()
            .cloned()
            .map(|endpoint| GraphWatchRoute::Endpoint {
                edge_type,
                position,
                endpoint,
            })
            .collect::<Vec<_>>();
        let endpoints_for_select = endpoints.clone();
        let endpoints_for_diffs = endpoints;
        self.watch_window_matching(
            edge_type,
            routes,
            window,
            move |graph, window| {
                graph.window_snapshot_many_at(edge_type, position, &endpoints_for_select, window)
            },
            move |edge_endpoints| {
                let candidate = match position {
                    EndPosition::A => &edge_endpoints.a,
                    EndPosition::B => &edge_endpoints.b,
                };
                endpoints_for_diffs.contains(candidate)
            },
        )
        .map(Some)
    }

    /// Build a live canonical edge map for one exact endpoint pair.
    pub(crate) fn watch_between(
        &self,
        edge_type: &'static str,
        a: &EndpointValue,
        b: &EndpointValue,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<dyn AnyItem>, hyphae::CellImmutable>> {
        let a_for_seed = a.clone();
        let b_for_seed = b.clone();
        let a_for_diffs = a.clone();
        let b_for_diffs = b.clone();
        let registration = self
            .registration(edge_type)
            .context("edge type is not registered")?;
        self.watch_matching(
            edge_type,
            [Self::pair_watch_route(registration, a, b)],
            move |graph| graph.edge_ids_between(edge_type, &a_for_seed, &b_for_seed),
            move |endpoints| {
                Self::endpoints_match(registration, endpoints, &a_for_diffs, &b_for_diffs)
            },
        )
    }

    pub(crate) fn watch_count_between(
        &self,
        edge_type: &'static str,
        a: &EndpointValue,
        b: &EndpointValue,
    ) -> Result<hyphae::Cell<usize, hyphae::CellImmutable>> {
        let a_for_seed = a.clone();
        let b_for_seed = b.clone();
        let a_for_diffs = a.clone();
        let b_for_diffs = b.clone();
        let registration = self
            .registration(edge_type)
            .context("edge type is not registered")?;
        self.watch_count_matching(
            edge_type,
            Self::pair_watch_route(registration, a, b),
            move |graph| graph.edge_count_between(edge_type, &a_for_seed, &b_for_seed),
            move |endpoints| {
                Self::endpoints_match(registration, endpoints, &a_for_diffs, &b_for_diffs)
            },
        )
    }

    pub(crate) fn watch_window_between(
        self: &Arc<Self>,
        edge_type: &'static str,
        a: &EndpointValue,
        b: &EndpointValue,
        window: crate::wire::QueryWindow,
    ) -> Result<Option<crate::query::WindowedQuerySource>> {
        let registration = self
            .registration(edge_type)
            .context("edge type is not registered")?;
        if !Self::projects_pairs(registration) {
            return Ok(None);
        }
        let a_for_select = a.clone();
        let b_for_select = b.clone();
        let a_for_diffs = a.clone();
        let b_for_diffs = b.clone();
        self.watch_window_matching(
            edge_type,
            [Self::pair_watch_route(registration, a, b)],
            window,
            move |graph, window| {
                graph.window_snapshot_between(edge_type, &a_for_select, &b_for_select, window)
            },
            move |endpoints| {
                Self::endpoints_match(registration, endpoints, &a_for_diffs, &b_for_diffs)
            },
        )
        .map(Some)
    }

    /// Build a live canonical edge map incident to an endpoint on either side.
    pub(crate) fn watch_incident(
        &self,
        edge_type: &'static str,
        endpoint: &EndpointValue,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<dyn AnyItem>, hyphae::CellImmutable>> {
        let endpoint_for_seed = endpoint.clone();
        let endpoint_for_diffs = endpoint.clone();
        self.watch_matching(
            edge_type,
            [GraphWatchRoute::Incident {
                edge_type,
                endpoint: endpoint.clone(),
            }],
            move |graph| {
                let mut ids = graph.edge_ids_at(edge_type, EndPosition::A, &endpoint_for_seed);
                ids.extend(graph.edge_ids_at(edge_type, EndPosition::B, &endpoint_for_seed));
                ids.sort();
                ids.dedup();
                ids
            },
            move |endpoints| endpoints.a == endpoint_for_diffs || endpoints.b == endpoint_for_diffs,
        )
    }

    #[must_use]
    pub fn edge_ids_between(
        &self,
        edge_type: &str,
        a: &EndpointValue,
        b: &EndpointValue,
    ) -> Vec<Arc<str>> {
        let Some(registration) = self.registration(edge_type) else {
            return Vec::new();
        };
        if Self::uses_unscoped_pair_fast_path(registration) {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = Self::pair_key_from_values(registration, a, b, None);
            return state
                .edge_types
                .get(edge_type)
                .and_then(|edges| edges.pairs.get(&key))
                .map_or_else(Vec::new, EdgeIds::ids);
        }
        if !self.projects_any_endpoint(edge_type) {
            return self.registry.get(edge_type).map_or_else(Vec::new, |store| {
                store
                    .snapshot()
                    .into_iter()
                    .filter_map(|(_, item)| {
                        let endpoints = (registration.extract)(item.as_ref()).ok()?;
                        Self::endpoints_match(registration, &endpoints, a, b).then(|| item.id())
                    })
                    .collect()
            });
        }
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(edges) = state.edge_types.get(edge_type) else {
            return Vec::new();
        };
        self.indexed_ids_between(registration, edges, a, b, None)
    }

    #[must_use]
    pub fn edge_count_at(
        &self,
        edge_type: &str,
        position: EndPosition,
        endpoint: &EndpointValue,
    ) -> usize {
        let Some(registration) = self.registration(edge_type) else {
            return 0;
        };
        if !self.projects_endpoint(edge_type, position) {
            return self.registry.get(edge_type).map_or(0, |store| {
                store
                    .snapshot()
                    .into_iter()
                    .filter(|(_, item)| {
                        (registration.extract)(item.as_ref()).is_ok_and(|endpoints| {
                            let candidate = match position {
                                EndPosition::A => endpoints.a,
                                EndPosition::B => endpoints.b,
                            };
                            candidate == *endpoint
                        })
                    })
                    .count()
            });
        }
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(edges) = state.edge_types.get(edge_type) else {
            return 0;
        };
        let map = match position {
            EndPosition::A => &edges.a,
            EndPosition::B => &edges.b,
        };
        map.get(endpoint).map_or(0, EdgeIds::len)
    }

    #[must_use]
    pub fn has_edge_at(
        &self,
        edge_type: &str,
        position: EndPosition,
        endpoint: &EndpointValue,
    ) -> bool {
        let Some(registration) = self.registration(edge_type) else {
            return false;
        };
        if !self.projects_endpoint(edge_type, position) {
            return self.registry.get(edge_type).is_some_and(|store| {
                store.snapshot().into_iter().any(|(_, item)| {
                    (registration.extract)(item.as_ref()).is_ok_and(|endpoints| {
                        let candidate = match position {
                            EndPosition::A => endpoints.a,
                            EndPosition::B => endpoints.b,
                        };
                        candidate == *endpoint
                    })
                })
            });
        }
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.edge_types.get(edge_type).is_some_and(|edges| {
            let map = match position {
                EndPosition::A => &edges.a,
                EndPosition::B => &edges.b,
            };
            map.get(endpoint).is_some_and(|ids| !ids.is_empty())
        })
    }

    #[must_use]
    pub fn edge_count_between(
        &self,
        edge_type: &str,
        a: &EndpointValue,
        b: &EndpointValue,
    ) -> usize {
        let Some(registration) = self.registration(edge_type) else {
            return 0;
        };
        if Self::uses_unscoped_pair_fast_path(registration) {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = Self::pair_key_from_values(registration, a, b, None);
            return state
                .edge_types
                .get(edge_type)
                .and_then(|edges| edges.pairs.get(&key))
                .map_or(0, EdgeIds::len);
        }
        self.edge_ids_between(edge_type, a, b).len()
    }

    #[must_use]
    pub fn has_edge_between(&self, edge_type: &str, a: &EndpointValue, b: &EndpointValue) -> bool {
        let Some(registration) = self.registration(edge_type) else {
            return false;
        };
        if Self::uses_unscoped_pair_fast_path(registration) {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = Self::pair_key_from_values(registration, a, b, None);
            return state
                .edge_types
                .get(edge_type)
                .and_then(|edges| edges.pairs.get(&key))
                .is_some_and(|ids| !ids.is_empty());
        }
        !self.edge_ids_between(edge_type, a, b).is_empty()
    }

    #[must_use]
    pub fn edge_ids_between_in_scope(
        &self,
        edge_type: &str,
        a: &EndpointValue,
        b: &EndpointValue,
        scope: &IndexValue,
    ) -> Vec<Arc<str>> {
        let Some(registration) = self.registration(edge_type) else {
            return Vec::new();
        };
        if Self::projects_pairs(registration) {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = Self::pair_key_from_values(registration, a, b, Some(scope.clone()));
            return state
                .edge_types
                .get(edge_type)
                .and_then(|edges| edges.pairs.get(&key))
                .map_or_else(Vec::new, EdgeIds::ids);
        }
        if !self.projects_any_endpoint(edge_type) {
            return self.registry.get(edge_type).map_or_else(Vec::new, |store| {
                store
                    .snapshot()
                    .into_iter()
                    .filter_map(|(_, item)| {
                        let endpoints = (registration.extract)(item.as_ref()).ok()?;
                        let item_scope = (registration.extract_scope)(item.as_ref()).ok()?;
                        (item_scope.as_ref() == Some(scope)
                            && Self::endpoints_match(registration, &endpoints, a, b))
                        .then(|| item.id())
                    })
                    .collect()
            });
        }
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(edges) = state.edge_types.get(edge_type) else {
            return Vec::new();
        };
        self.indexed_ids_between(registration, edges, a, b, Some(scope))
    }

    #[must_use]
    pub fn edge_count_between_in_scope(
        &self,
        edge_type: &str,
        a: &EndpointValue,
        b: &EndpointValue,
        scope: &IndexValue,
    ) -> usize {
        let Some(registration) = self.registration(edge_type) else {
            return 0;
        };
        if Self::projects_pairs(registration) {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = Self::pair_key_from_values(registration, a, b, Some(scope.clone()));
            return state
                .edge_types
                .get(edge_type)
                .and_then(|edges| edges.pairs.get(&key))
                .map_or(0, EdgeIds::len);
        }
        self.edge_ids_between_in_scope(edge_type, a, b, scope).len()
    }

    #[must_use]
    pub fn has_edge_between_in_scope(
        &self,
        edge_type: &str,
        a: &EndpointValue,
        b: &EndpointValue,
        scope: &IndexValue,
    ) -> bool {
        let Some(registration) = self.registration(edge_type) else {
            return false;
        };
        if Self::projects_pairs(registration) {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = Self::pair_key_from_values(registration, a, b, Some(scope.clone()));
            return state
                .edge_types
                .get(edge_type)
                .and_then(|edges| edges.pairs.get(&key))
                .is_some_and(|ids| !ids.is_empty());
        }
        !self
            .edge_ids_between_in_scope(edge_type, a, b, scope)
            .is_empty()
    }

    fn traversal_uses_projection(
        &self,
        edge_type: &str,
        registration: &EdgeRegistration,
        direction: Direction,
    ) -> bool {
        let undirected = registration.shape == EdgeShapeKind::Undirected;
        let needs_a = direction != Direction::Reverse || undirected;
        let needs_b = direction != Direction::Forward || undirected;
        (!needs_a || self.projects_endpoint(edge_type, EndPosition::A))
            && (!needs_b || self.projects_endpoint(edge_type, EndPosition::B))
    }

    fn projected_traversal_neighbors(
        registration: &EdgeRegistration,
        edges: &EdgeTypeState,
        node: &EntityRef,
        direction: Direction,
        scope: Option<&IndexValue>,
        output: &mut Vec<(Arc<str>, EntityRef)>,
    ) {
        let undirected = registration.shape == EdgeShapeKind::Undirected;
        let mut candidates = BTreeSet::new();
        if (direction != Direction::Reverse || undirected)
            && let Some(ids) = edges.a_entities.get(node)
        {
            ids.extend_cloned(&mut candidates);
        }
        if (direction != Direction::Forward || undirected)
            && let Some(ids) = edges.b_entities.get(node)
        {
            ids.extend_cloned(&mut candidates);
        }
        output.extend(candidates.into_iter().filter_map(|id| {
            let edge = edges.edges.get(&id)?;
            if scope.is_some() && edge.scope.as_ref() != scope {
                return None;
            }
            let neighbor = if edge.endpoints.a.entity == *node
                && (direction != Direction::Reverse || undirected)
            {
                edge.endpoints.b.entity.clone()
            } else if edge.endpoints.b.entity == *node
                && (direction != Direction::Forward || undirected)
            {
                edge.endpoints.a.entity.clone()
            } else {
                return None;
            };
            Some((id, neighbor))
        }));
        // The traversal loop pops from the reusable scratch buffer. Reverse
        // here so its observable tie order remains ascending by edge ID.
        output.reverse();
    }

    fn demand_traversal_adjacency(
        &self,
        registration: &EdgeRegistration,
        direction: Direction,
        scope: Option<&IndexValue>,
    ) -> HashMap<EntityRef, Vec<(Arc<str>, EntityRef)>> {
        let mut adjacency: HashMap<EntityRef, Vec<(Arc<str>, EntityRef)>> = HashMap::new();
        let Some(store) = self.registry.get(registration.edge_type) else {
            return adjacency;
        };
        let undirected = registration.shape == EdgeShapeKind::Undirected;
        for (_, item) in store.snapshot() {
            let Ok(endpoints) = (registration.extract)(item.as_ref()) else {
                continue;
            };
            let Ok(edge_scope) = (registration.extract_scope)(item.as_ref()) else {
                continue;
            };
            if scope.is_some() && edge_scope.as_ref() != scope {
                continue;
            }
            let id = item.id();
            if direction != Direction::Reverse || undirected {
                adjacency
                    .entry(endpoints.a.entity.clone())
                    .or_default()
                    .push((id.clone(), endpoints.b.entity.clone()));
            }
            if (direction != Direction::Forward || undirected)
                && endpoints.a.entity != endpoints.b.entity
            {
                adjacency
                    .entry(endpoints.b.entity)
                    .or_default()
                    .push((id, endpoints.a.entity));
            }
        }
        for neighbors in adjacency.values_mut() {
            neighbors.sort_unstable_by(|a, b| b.cmp(a));
        }
        adjacency
    }

    fn traverse_bounded(
        &self,
        edge_type: &str,
        request: &TraversalRequest,
        gate: Option<&crate::query::EdgeGate>,
    ) -> TraversalRun {
        let Some(registration) = self.registration(edge_type) else {
            return TraversalRun::empty_at(&request.start, request.target.as_ref());
        };
        if self.traversal_uses_projection(edge_type, registration, request.direction) {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(edges) = state.edge_types.get(edge_type) else {
                return TraversalRun::empty_at(&request.start, request.target.as_ref());
            };
            return run_bounded_traversal(request, gate, |node, output| {
                Self::projected_traversal_neighbors(
                    registration,
                    edges,
                    node,
                    request.direction,
                    request.scope.as_ref(),
                    output,
                );
            });
        }

        // Demand-driven edges intentionally retain no adjacency. Build one
        // request-local map from one canonical snapshot instead of rescanning
        // the entire edge store once for every visited node.
        let adjacency = self.demand_traversal_adjacency(
            registration,
            request.direction,
            request.scope.as_ref(),
        );
        run_bounded_traversal(request, gate, |node, output| {
            if let Some(neighbors) = adjacency.get(node) {
                output.extend(neighbors.iter().cloned());
            }
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub enum Direction {
    #[default]
    Forward,
    Reverse,
    Both,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub struct TraversalPath {
    /// Ordered nodes from the traversal start through the matched target.
    pub nodes: Vec<EntityRef>,
    /// Ordered edge IDs connecting consecutive entries in [`Self::nodes`].
    pub edge_ids: Vec<Arc<str>>,
}

impl TraversalPath {
    #[must_use]
    pub const fn depth(&self) -> usize {
        self.edge_ids.len()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, crate::TS)]
#[serde(rename_all = "camelCase")]
#[ts(crate = "crate::ts_rs")]
pub struct TraversalResult {
    pub nodes: Vec<EntityRef>,
    pub edge_ids: Vec<Arc<str>>,
    pub truncated: bool,
}

crate::register_typegen_type!(Direction, TraversalPath, TraversalResult);

/// What `walk` finds, now and after each change of the edges `E`. For a
/// caller that does not see every edge also after each change that can move
/// an edge or a node into or out of its reach.
#[doc(hidden)]
pub fn live_traversal<E: GraphEdge>(
    ctx: crate::report::ReportContext,
    walk: impl Fn(&crate::report::ReportContext) -> TraversalResult + Send + Sync + 'static,
) -> hyphae::Cell<Arc<TraversalResult>, hyphae::CellImmutable> {
    use crate::core::capability::{RegistryScoped as _, RequestScoped as _};
    use hyphae::{MapExt as _, Materialize as _};

    let registry = ctx.__registry().clone();
    let edges = registry.get_or_create(E::ENTITY_NAME_STATIC);
    let read = ctx.__request().read_access();
    match crate::query::EdgeGate::new(E::ENTITY_NAME_STATIC, &read, &registry) {
        None => edges
            .diffs()
            .map(move |_| Arc::new(walk(&ctx)))
            .materialize(),
        Some(gate) => crate::report::live_answer(
            &registry,
            Some(edges.as_ref()),
            gate.judged_types(),
            move || walk(&ctx),
        ),
    }
}

impl TraversalResult {
    #[must_use]
    pub fn contains(&self, node: &EntityRef) -> bool {
        self.nodes.contains(node)
    }

    #[must_use]
    pub const fn node_count(&self) -> usize {
        self.nodes.len()
    }

    #[must_use]
    pub const fn edge_count(&self) -> usize {
        self.edge_ids.len()
    }
}

#[derive(Default)]
struct TraversalRun {
    result: TraversalResult,
    path: Option<TraversalPath>,
    matched: bool,
}

impl TraversalRun {
    fn empty_at(start: &EntityRef, target: Option<&EntityRef>) -> Self {
        Self {
            matched: target.is_some_and(|target| target == start),
            path: target
                .filter(|target| *target == start)
                .map(|_| TraversalPath {
                    nodes: vec![start.clone()],
                    edge_ids: Vec::new(),
                }),
            ..Self::default()
        }
    }
}

struct TraversalRequest {
    start: EntityRef,
    direction: Direction,
    scope: Option<IndexValue>,
    max_depth: usize,
    max_nodes: usize,
    max_edges: usize,
    collect_edges: bool,
    target: Option<EntityRef>,
    record_path: bool,
}

fn traversal_path(
    start: &EntityRef,
    target: &EntityRef,
    predecessors: &HashMap<EntityRef, (EntityRef, Arc<str>)>,
) -> TraversalPath {
    let mut nodes = vec![target.clone()];
    let mut edge_ids = Vec::new();
    let mut cursor = target;
    while cursor != start {
        let Some((previous, edge_id)) = predecessors.get(cursor) else {
            break;
        };
        edge_ids.push(edge_id.clone());
        nodes.push(previous.clone());
        cursor = previous;
    }
    nodes.reverse();
    edge_ids.reverse();
    TraversalPath { nodes, edge_ids }
}

fn run_bounded_traversal(
    request: &TraversalRequest,
    gate: Option<&crate::query::EdgeGate>,
    mut neighbors: impl FnMut(&EntityRef, &mut Vec<(Arc<str>, EntityRef)>),
) -> TraversalRun {
    if request
        .target
        .as_ref()
        .is_some_and(|target| target == &request.start)
    {
        return TraversalRun::empty_at(&request.start, request.target.as_ref());
    }

    let mut visited = HashSet::from([request.start.clone()]);
    let mut queue = std::collections::VecDeque::from([(request.start.clone(), 0_usize)]);
    let mut result_edges = BTreeSet::new();
    let mut predecessors = request.record_path.then(HashMap::new);
    let mut scratch = Vec::new();
    let mut traversed_edges = 0_usize;
    let mut truncated = false;
    let mut matched = None;

    'search: while let Some((node, depth)) = queue.pop_front() {
        if depth >= request.max_depth {
            continue;
        }
        scratch.clear();
        neighbors(&node, &mut scratch);
        if let Some(gate) = gate {
            scratch.retain(|(edge_id, neighbor)| gate.allows_ends(edge_id, &node, neighbor));
        }
        while let Some((edge_id, neighbor)) = scratch.pop() {
            if traversed_edges >= request.max_edges {
                truncated = true;
                break 'search;
            }
            traversed_edges = traversed_edges.saturating_add(1);
            if request.collect_edges {
                result_edges.insert(edge_id.clone());
            }
            if visited.contains(&neighbor) {
                continue;
            }
            if visited.len().saturating_sub(1) >= request.max_nodes {
                truncated = true;
                break 'search;
            }
            visited.insert(neighbor.clone());
            if let Some(predecessors) = predecessors.as_mut() {
                predecessors.insert(neighbor.clone(), (node.clone(), edge_id));
            }
            if request.target.as_ref() == Some(&neighbor) {
                matched = Some(neighbor);
                break 'search;
            }
            queue.push_back((neighbor, depth.saturating_add(1)));
        }
    }

    let path = matched.as_ref().and_then(|target| {
        predecessors
            .as_ref()
            .map(|predecessors| traversal_path(&request.start, target, predecessors))
    });
    visited.remove(&request.start);
    let mut nodes = visited.into_iter().collect::<Vec<_>>();
    nodes.sort_unstable();
    TraversalRun {
        result: TraversalResult {
            nodes,
            edge_ids: result_edges.into_iter().collect(),
            truncated,
        },
        path,
        matched: matched.is_some(),
    }
}

pub struct TraversalBuilder<'a, E>
where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
{
    context: &'a crate::server::MykoServerContext,
    start: Option<EntityRef>,
    direction: Direction,
    scope: Option<IndexValue>,
    max_depth: Option<usize>,
    max_nodes: Option<usize>,
    max_edges: Option<usize>,
    collect_edges: bool,
    gate: Option<crate::query::EdgeGate>,
    marker: PhantomData<E>,
}

impl<'a, E> TraversalBuilder<'a, E>
where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
{
    pub(crate) const fn new(context: &'a crate::server::MykoServerContext) -> Self {
        Self {
            context,
            start: None,
            direction: Direction::Forward,
            scope: None,
            max_depth: None,
            max_nodes: None,
            max_edges: None,
            collect_edges: true,
            gate: None,
            marker: PhantomData,
        }
    }

    /// Restrict the walk to edges `read` may see.
    #[must_use]
    pub(crate) fn readable_by(mut self, read: &crate::query::ReadAccess) -> Self {
        self.gate =
            crate::query::EdgeGate::new(E::ENTITY_NAME_STATIC, read, &self.context.registry);
        self
    }

    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn start(mut self, value: <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value) -> Self {
        self.start = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(&value)
            .ok()
            .map(|endpoint| endpoint.entity);
        self
    }

    /// Explicit endpoint-A spelling for forward-oriented traversals.
    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn start_from(self, value: <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value) -> Self {
        self.start(value)
    }

    /// Start from a typed endpoint-B value, typically with reverse traversal.
    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn start_to(
        mut self,
        value: <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Self {
        self.start = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(&value)
            .ok()
            .map(|endpoint| endpoint.entity);
        self
    }

    #[must_use]
    pub const fn direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }

    /// Restrict traversal to one typed scope value.
    pub fn within_scope<T: Serialize>(mut self, scope: T) -> Result<Self> {
        self.scope = Some(IndexValue::from_serializable(&scope)?);
        Ok(self)
    }

    #[must_use]
    pub const fn max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = Some(max_depth);
        self
    }

    #[must_use]
    pub const fn max_nodes(mut self, max_nodes: usize) -> Self {
        self.max_nodes = Some(max_nodes);
        self
    }

    /// Bound examined edge incidences, protecting traversal across dense hubs.
    #[must_use]
    pub const fn max_edges(mut self, max_edges: usize) -> Self {
        self.max_edges = Some(max_edges);
        self
    }

    /// Return reached nodes without retaining every examined edge ID.
    #[must_use]
    pub const fn nodes_only(mut self) -> Self {
        self.collect_edges = false;
        self
    }

    fn execute_internal(
        self,
        target: Option<EntityRef>,
        record_path: bool,
    ) -> Result<TraversalRun> {
        let start = self.start.context("traversal start endpoint is invalid")?;
        let max_depth = self.max_depth.context("traversal max_depth is required")?;
        let max_nodes = self.max_nodes.context("traversal max_nodes is required")?;
        if max_nodes == 0 {
            bail!("traversal max_nodes must be greater than zero");
        }
        let max_edges = self.max_edges.unwrap_or(usize::MAX);
        if max_edges == 0 {
            bail!("traversal max_edges must be greater than zero");
        }
        let graph = self
            .context
            .graph_index()
            .map(AsRef::as_ref)
            .context("application has no graph registrations")?;
        Ok(graph.traverse_bounded(
            E::ENTITY_NAME_STATIC,
            &TraversalRequest {
                start,
                direction: self.direction,
                scope: self.scope,
                max_depth,
                max_nodes,
                max_edges,
                collect_edges: self.collect_edges,
                target,
                record_path,
            },
            self.gate.as_ref(),
        ))
    }

    /// Execute a bounded breadth-first traversal.
    pub fn execute(self) -> Result<TraversalResult> {
        Ok(self.execute_internal(None, false)?.result)
    }

    /// Test reachability to an erased endpoint and stop at the first match.
    pub fn is_reachable(mut self, target: &EntityRef) -> Result<bool> {
        self.collect_edges = false;
        Ok(self.execute_internal(Some(target.clone()), false)?.matched)
    }

    /// Return the shortest path to an erased endpoint, if one is within bounds.
    pub fn path(mut self, target: &EntityRef) -> Result<Option<TraversalPath>> {
        self.collect_edges = false;
        self.execute_internal(Some(target.clone()), true)
            .map(|run| run.path)
    }

    /// Typed reachability helper for endpoint B.
    pub fn is_reachable_to(
        self,
        target: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<bool> {
        let target = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(target)?.entity;
        self.is_reachable(&target)
    }

    /// Typed shortest-path helper for endpoint B.
    pub fn path_to(
        self,
        target: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Option<TraversalPath>> {
        let target = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(target)?.entity;
        self.path(&target)
    }

    /// Typed reachability helper for endpoint A, useful in reverse traversal.
    pub fn is_reachable_from(
        self,
        target: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<bool> {
        let target = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(target)?.entity;
        self.is_reachable(&target)
    }

    /// Typed shortest-path helper for endpoint A, useful in reverse traversal.
    pub fn path_from(
        self,
        target: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<Option<TraversalPath>> {
        let target = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(target)?.entity;
        self.path(&target)
    }
}

/// Typed one-hop access to one registered edge item type.
pub struct EdgeQuery<'a, E> {
    context: &'a crate::server::MykoServerContext,
    gate: Option<crate::query::EdgeGate>,
    marker: PhantomData<E>,
}

impl<'a, E> EdgeQuery<'a, E>
where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds,
{
    pub(crate) const fn new(context: &'a crate::server::MykoServerContext) -> Self {
        Self {
            context,
            gate: None,
            marker: PhantomData,
        }
    }

    /// Restrict every lookup to edges `read` may see.
    #[must_use]
    pub(crate) fn readable_by(mut self, read: &crate::query::ReadAccess) -> Self {
        self.gate =
            crate::query::EdgeGate::new(E::ENTITY_NAME_STATIC, read, &self.context.registry);
        self
    }

    fn visible(&self, ids: Vec<Arc<str>>) -> Vec<Arc<str>> {
        match &self.gate {
            Some(gate) => gate.retain(ids),
            None => ids,
        }
    }

    fn visible_watch(
        &self,
        selected: crate::query::FilteredCellMap,
    ) -> crate::query::FilteredCellMap {
        match &self.gate {
            Some(gate) => gate.watch(selected),
            None => selected,
        }
    }

    fn ids_at(&self, position: EndPosition, endpoint: &EndpointValue) -> Result<Vec<Arc<str>>> {
        Ok(self.visible(
            self.graph()?
                .edge_ids_at(E::ENTITY_NAME_STATIC, position, endpoint),
        ))
    }

    fn count_at(&self, position: EndPosition, endpoint: &EndpointValue) -> Result<usize> {
        if self.gate.is_some() {
            return Ok(self.ids_at(position, endpoint)?.len());
        }
        Ok(self
            .graph()?
            .edge_count_at(E::ENTITY_NAME_STATIC, position, endpoint))
    }

    fn exists_at(&self, position: EndPosition, endpoint: &EndpointValue) -> Result<bool> {
        if self.gate.is_some() {
            return Ok(!self.ids_at(position, endpoint)?.is_empty());
        }
        Ok(self
            .graph()?
            .has_edge_at(E::ENTITY_NAME_STATIC, position, endpoint))
    }

    fn gated_count(
        &self,
        selected: crate::query::FilteredCellMap,
    ) -> hyphae::Cell<usize, hyphae::CellImmutable> {
        use hyphae::Materialize;
        self.visible_watch(selected).len().materialize()
    }

    fn graph(&self) -> Result<&GraphIndex> {
        self.context
            .graph_index()
            .map(AsRef::as_ref)
            .context("application has no graph registrations")
    }

    fn materialize(&self, ids: &[Arc<str>]) -> Vec<Arc<E>> {
        ids.iter()
            .filter_map(|id| self.materialize_one(id))
            .collect()
    }

    /// The row of edge `id`. For a restricted caller it is the row that was
    /// judged visible, and not one read at another moment.
    fn materialize_one(&self, id: &Arc<str>) -> Option<Arc<E>> {
        let item = self.gate.as_ref().map_or_else(
            || {
                self.context
                    .registry
                    .get(E::ENTITY_NAME_STATIC)
                    .and_then(|store| store.get_value(id))
            },
            |gate| gate.stored(id),
        )?;
        crate::item::downcast_any_item_arc::<E>(&item, "EdgeQuery")
    }

    /// Edge IDs at endpoint A without loading or downcasting edge items.
    pub fn from_ids(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<str>>> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(value)?;
        self.ids_at(EndPosition::A, &endpoint)
    }

    /// Number of edges at endpoint A without materializing edge items.
    pub fn count_from(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<usize> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(value)?;
        self.count_at(EndPosition::A, &endpoint)
    }

    /// Whether any edge exists at endpoint A without materializing edge items.
    pub fn exists_from(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<bool> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(value)?;
        self.exists_at(EndPosition::A, &endpoint)
    }

    /// Directed-style lookup at endpoint A (`from`).
    pub fn from(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<E>>> {
        Ok(self.materialize(&self.from_ids(value)?))
    }

    /// Qualified-address spelling for [`Self::from`].
    pub fn from_at(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<E>>> {
        self.from(value)
    }

    /// Directed-style lookup at endpoint B (`to`).
    pub fn to(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<E>>> {
        Ok(self.materialize(&self.to_ids(value)?))
    }

    /// Edge IDs at endpoint B without loading or downcasting edge items.
    pub fn to_ids(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<str>>> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(value)?;
        self.ids_at(EndPosition::B, &endpoint)
    }

    /// Number of edges at endpoint B without materializing edge items.
    pub fn count_to(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<usize> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(value)?;
        self.count_at(EndPosition::B, &endpoint)
    }

    /// Whether any edge exists at endpoint B without materializing edge items.
    pub fn exists_to(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<bool> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(value)?;
        self.exists_at(EndPosition::B, &endpoint)
    }

    /// Qualified-address spelling for [`Self::to`].
    pub fn to_at(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<E>>> {
        self.to(value)
    }

    /// Exact A/B lookup, using the pair projection when one is configured.
    pub fn between(
        &self,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<E>>> {
        Ok(self.materialize(&self.between_ids(a, b)?))
    }

    /// Exact A/B edge IDs without loading or downcasting edge items.
    pub fn between_ids(
        &self,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<str>>> {
        let a = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(a)?;
        let b = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(b)?;
        Ok(self.visible(
            self.graph()?
                .edge_ids_between(E::ENTITY_NAME_STATIC, &a, &b),
        ))
    }

    /// Number of exact A/B edges without materializing edge items.
    pub fn count_between(
        &self,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<usize> {
        let a = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(a)?;
        let b = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(b)?;
        if self.gate.is_some() {
            let ids = self
                .graph()?
                .edge_ids_between(E::ENTITY_NAME_STATIC, &a, &b);
            return Ok(self.visible(ids).len());
        }
        Ok(self
            .graph()?
            .edge_count_between(E::ENTITY_NAME_STATIC, &a, &b))
    }

    /// Whether an exact A/B edge exists without materializing edge items.
    pub fn exists_between(
        &self,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<bool> {
        let a = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(a)?;
        let b = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(b)?;
        if self.gate.is_some() {
            let ids = self
                .graph()?
                .edge_ids_between(E::ENTITY_NAME_STATIC, &a, &b);
            return Ok(!self.visible(ids).is_empty());
        }
        Ok(self
            .graph()?
            .has_edge_between(E::ENTITY_NAME_STATIC, &a, &b))
    }

    /// The edge ID for a unique exact pair.
    pub fn between_id(
        &self,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Option<Arc<str>>> {
        if E::PAIR_POLICY != PairPolicy::Unique {
            bail!("{} does not declare unique pairs", E::ENTITY_NAME_STATIC);
        }
        Ok(self.between_ids(a, b)?.into_iter().next())
    }

    /// The materialized edge for a unique exact pair.
    pub fn one_between(
        &self,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Option<Arc<E>>> {
        Ok(self
            .between_id(a, b)?
            .as_ref()
            .and_then(|id| self.materialize_one(id)))
    }

    /// Exact A/B lookup within one typed edge scope.
    pub fn between_in_scope(
        &self,
        scope: &<E::Scope as EdgeScope>::Value,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<E>>> {
        Ok(self.materialize(&self.between_ids_in_scope(scope, a, b)?))
    }

    /// Exact scoped A/B edge IDs without loading or downcasting edge items.
    pub fn between_ids_in_scope(
        &self,
        scope: &<E::Scope as EdgeScope>::Value,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<str>>> {
        let scope = E::Scope::erase(scope)?;
        let a = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(a)?;
        let b = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(b)?;
        Ok(self.visible(self.graph()?.edge_ids_between_in_scope(
            E::ENTITY_NAME_STATIC,
            &a,
            &b,
            &scope,
        )))
    }

    /// Number of exact scoped A/B edges without materializing edge items.
    pub fn count_between_in_scope(
        &self,
        scope: &<E::Scope as EdgeScope>::Value,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<usize> {
        let scope = E::Scope::erase(scope)?;
        let a = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(a)?;
        let b = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(b)?;
        if self.gate.is_some() {
            let ids =
                self.graph()?
                    .edge_ids_between_in_scope(E::ENTITY_NAME_STATIC, &a, &b, &scope);
            return Ok(self.visible(ids).len());
        }
        Ok(self
            .graph()?
            .edge_count_between_in_scope(E::ENTITY_NAME_STATIC, &a, &b, &scope))
    }

    /// Whether an exact scoped A/B edge exists without materializing edge items.
    pub fn exists_between_in_scope(
        &self,
        scope: &<E::Scope as EdgeScope>::Value,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<bool> {
        let scope = E::Scope::erase(scope)?;
        let a = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(a)?;
        let b = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(b)?;
        if self.gate.is_some() {
            let ids =
                self.graph()?
                    .edge_ids_between_in_scope(E::ENTITY_NAME_STATIC, &a, &b, &scope);
            return Ok(!self.visible(ids).is_empty());
        }
        Ok(self
            .graph()?
            .has_edge_between_in_scope(E::ENTITY_NAME_STATIC, &a, &b, &scope))
    }

    /// The edge ID for a unique exact pair within one typed scope.
    pub fn between_id_in_scope(
        &self,
        scope: &<E::Scope as EdgeScope>::Value,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Option<Arc<str>>> {
        if E::PAIR_POLICY != PairPolicy::Unique {
            bail!("{} does not declare unique pairs", E::ENTITY_NAME_STATIC);
        }
        Ok(self.between_ids_in_scope(scope, a, b)?.into_iter().next())
    }

    /// The materialized edge for a unique exact pair within one typed scope.
    pub fn one_between_in_scope(
        &self,
        scope: &<E::Scope as EdgeScope>::Value,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<Option<Arc<E>>> {
        Ok(self
            .between_id_in_scope(scope, a, b)?
            .as_ref()
            .and_then(|id| self.materialize_one(id)))
    }

    fn watch_at(
        &self,
        position: EndPosition,
        endpoint: &EndpointValue,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>> {
        let selected = self
            .graph()?
            .watch_at(E::ENTITY_NAME_STATIC, position, endpoint)?;
        Ok(crate::item::typed_map_arc_from_any_item(
            self.visible_watch(selected),
            "EdgeQuery::watch_at",
        ))
    }

    /// Reactive counterpart of [`Self::from`].
    pub fn watch_from(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(value)?;
        self.watch_at(EndPosition::A, &endpoint)
    }

    /// Reactive union of edges whose A endpoint matches any supplied value.
    pub fn watch_from_many(
        &self,
        values: &[<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value],
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>> {
        let endpoints = values
            .iter()
            .map(<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase)
            .collect::<Result<Vec<_>>>()?;
        let selected =
            self.graph()?
                .watch_many_at(E::ENTITY_NAME_STATIC, EndPosition::A, &endpoints)?;
        Ok(crate::item::typed_map_arc_from_any_item(
            self.visible_watch(selected),
            "EdgeQuery::watch_from_many",
        ))
    }

    /// Reactive cardinality counterpart of [`Self::count_from`].
    pub fn watch_count_from(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<hyphae::Cell<usize, hyphae::CellImmutable>> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(value)?;
        if self.gate.is_some() {
            let selected =
                self.graph()?
                    .watch_at(E::ENTITY_NAME_STATIC, EndPosition::A, &endpoint)?;
            return Ok(self.gated_count(selected));
        }
        self.graph()?
            .watch_count_at(E::ENTITY_NAME_STATIC, EndPosition::A, &endpoint)
    }

    /// Reactive counterpart of [`Self::to`].
    pub fn watch_to(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(value)?;
        self.watch_at(EndPosition::B, &endpoint)
    }

    /// Reactive union of edges whose B endpoint matches any supplied value.
    pub fn watch_to_many(
        &self,
        values: &[<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value],
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>> {
        let endpoints = values
            .iter()
            .map(<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase)
            .collect::<Result<Vec<_>>>()?;
        let selected =
            self.graph()?
                .watch_many_at(E::ENTITY_NAME_STATIC, EndPosition::B, &endpoints)?;
        Ok(crate::item::typed_map_arc_from_any_item(
            self.visible_watch(selected),
            "EdgeQuery::watch_to_many",
        ))
    }

    /// Reactive cardinality counterpart of [`Self::count_to`].
    pub fn watch_count_to(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<hyphae::Cell<usize, hyphae::CellImmutable>> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(value)?;
        if self.gate.is_some() {
            let selected =
                self.graph()?
                    .watch_at(E::ENTITY_NAME_STATIC, EndPosition::B, &endpoint)?;
            return Ok(self.gated_count(selected));
        }
        self.graph()?
            .watch_count_at(E::ENTITY_NAME_STATIC, EndPosition::B, &endpoint)
    }

    /// Reactive counterpart of [`Self::between`].
    pub fn watch_between(
        &self,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>> {
        let a = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(a)?;
        let b = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(b)?;
        let selected = self.graph()?.watch_between(E::ENTITY_NAME_STATIC, &a, &b)?;
        Ok(crate::item::typed_map_arc_from_any_item(
            self.visible_watch(selected),
            "EdgeQuery::watch_between",
        ))
    }

    /// Reactive cardinality counterpart of [`Self::count_between`].
    pub fn watch_count_between(
        &self,
        a: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
        b: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<hyphae::Cell<usize, hyphae::CellImmutable>> {
        let a = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(a)?;
        let b = <<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::erase(b)?;
        if self.gate.is_some() {
            let selected = self.graph()?.watch_between(E::ENTITY_NAME_STATIC, &a, &b)?;
            return Ok(self.gated_count(selected));
        }
        self.graph()?
            .watch_count_between(E::ENTITY_NAME_STATIC, &a, &b)
    }

    /// Qualified-address spelling for [`Self::watch_from`].
    pub fn watch_from_at(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>> {
        self.watch_from(value)
    }

    /// Qualified-address spelling for [`Self::watch_to`].
    pub fn watch_to_at(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::B as EndpointSpec>::Value,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>> {
        self.watch_to(value)
    }
}

impl<E> EdgeQuery<'_, E>
where
    E: GraphEdge,
    E::Ends: TypedEdgeEnds<B = <E::Ends as TypedEdgeEnds>::A>,
{
    /// Undirected-style lookup across both endpoint positions.
    pub fn incident(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<Vec<Arc<E>>> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(value)?;
        let graph = self.graph()?;
        let mut ids = graph.edge_ids_at(E::ENTITY_NAME_STATIC, EndPosition::A, &endpoint);
        ids.extend(graph.edge_ids_at(E::ENTITY_NAME_STATIC, EndPosition::B, &endpoint));
        ids.sort();
        ids.dedup();
        Ok(self.materialize(&self.visible(ids)))
    }

    /// Reactive undirected-style lookup across both endpoint positions.
    pub fn watch_incident(
        &self,
        value: &<<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::Value,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<E>, hyphae::CellImmutable>> {
        let endpoint = <<E::Ends as TypedEdgeEnds>::A as EndpointSpec>::erase(value)?;
        let selected = self
            .graph()?
            .watch_incident(E::ENTITY_NAME_STATIC, &endpoint)?;
        Ok(crate::item::typed_map_arc_from_any_item(
            self.visible_watch(selected),
            "EdgeQuery::watch_incident",
        ))
    }
}

impl crate::server::MykoServerContext {
    /// Select a registered graph edge type for typed one-hop operations.
    #[must_use]
    pub const fn edges<E>(&self) -> EdgeQuery<'_, E>
    where
        E: GraphEdge,
        E::Ends: TypedEdgeEnds,
    {
        EdgeQuery::new(self)
    }

    /// Start a bounded traversal over one registered edge type.
    #[must_use]
    pub const fn traverse<E>(&self) -> TraversalBuilder<'_, E>
    where
        E: GraphEdge,
        E::Ends: TypedEdgeEnds,
    {
        TraversalBuilder::new(self)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::redundant_clone,
        clippy::too_many_lines
    )]
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use super::{EdgeIds, GraphSyncResult};
    use crate::prelude::*;
    use crate::{
        search::SearchIndex,
        server::{HandlerRegistry, MykoServerRuntime, PersisterRouter, RelationshipManager},
        store::StoreRegistry,
    };

    #[myko_category]
    pub struct TagTarget;

    mod article {
        use std::sync::Arc;

        use super::TagTarget;
        use crate::prelude::*;

        #[myko_in(TagTarget)]
        #[myko_item]
        pub struct Article {
            pub title: Arc<str>,
        }
    }
    use article::{Article, ArticleId};

    mod tag {
        use std::sync::Arc;

        use crate::prelude::*;

        #[myko_item]
        pub struct Tag {
            pub name: Arc<str>,
        }
    }
    use tag::{Tag, TagId};

    mod graph_scope {
        use crate::prelude::*;

        #[myko_item]
        pub struct GraphScope {
            pub name: String,
        }
    }
    use graph_scope::{GraphScope, GraphScopeId};

    mod assignment {
        use super::{Tag, TagId, TagTarget};
        use crate::prelude::*;

        #[myko_item]
        pub struct TagAssignment {
            #[belongs_to(Tag)]
            pub tag_id: TagId,
            pub target: EntityRef,
        }

        #[myko_edge]
        impl GraphEdge for TagAssignment {
            type Ends = Directed<ConcreteEndpoint<Tag>, CategoryEndpoint<TagTarget>>;

            fn ends(&self) -> (TagId, EntityRef) {
                (self.tag_id.clone(), self.target.clone())
            }

            const PAIR_POLICY: PairPolicy = PairPolicy::Unique;
        }
    }
    use assignment::{
        ConnectTagAssignment, EnsureTagAssignment, SyncTagAssignmentsFrom, TagAssignment,
        TagAssignmentId,
    };

    mod scoped_assignment {
        use super::{Article, ArticleId, GraphScope, GraphScopeId, Tag, TagId};
        use crate::prelude::*;

        #[myko_item]
        pub struct ScopedTagAssignment {
            pub scope_id: GraphScopeId,
            pub tag_id: TagId,
            pub article_id: ArticleId,
        }

        #[myko_edge]
        impl GraphEdge for ScopedTagAssignment {
            type Ends = Directed<ConcreteEndpoint<Tag>, ConcreteEndpoint<Article>>;
            type Scope = ConcreteScope<GraphScope>;

            fn ends(&self) -> (TagId, ArticleId) {
                (self.tag_id.clone(), self.article_id.clone())
            }

            fn scope(&self) -> Option<GraphScopeId> {
                Some(self.scope_id.clone())
            }

            const PAIR_POLICY: PairPolicy = PairPolicy::Unique;
        }
    }
    use scoped_assignment::{
        EnsureScopedTagAssignment, ScopedTagAssignment, ScopedTagAssignmentGraphTraverseFrom,
        ScopedTagAssignmentId, SyncScopedTagAssignmentsFrom,
    };

    mod restricted_edge {
        use super::{Tag, TagId, TagTarget};
        use crate::prelude::*;

        #[myko_item]
        pub struct RestrictedTagAssignment {
            pub tag_id: TagId,
            pub target: EntityRef,
        }

        #[myko_edge]
        impl GraphEdge for RestrictedTagAssignment {
            type Ends = Directed<ConcreteEndpoint<Tag>, CategoryEndpoint<TagTarget>>;

            fn ends(&self) -> (TagId, EntityRef) {
                (self.tag_id.clone(), self.target.clone())
            }

            const ADJACENCY: AdjacencyPolicy = AdjacencyPolicy::Eager;
            const A_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::RestrictEndpointDelete;
        }
    }

    mod retained_edge {
        use super::{Tag, TagId, TagTarget};
        use crate::prelude::*;

        #[myko_item]
        pub struct RetainedTagAssignment {
            pub tag_id: TagId,
            pub target: EntityRef,
        }

        #[myko_edge]
        impl GraphEdge for RetainedTagAssignment {
            type Ends = Directed<ConcreteEndpoint<Tag>, CategoryEndpoint<TagTarget>>;

            fn ends(&self) -> (TagId, EntityRef) {
                (self.tag_id.clone(), self.target.clone())
            }

            const A_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::RetainDangling;
        }
    }
    mod forward_indexed_edge {
        use super::{Article, ArticleId, Tag, TagId};
        use crate::prelude::*;

        #[myko_item]
        pub struct ForwardIndexedAssignment {
            pub tag_id: TagId,
            pub article_id: ArticleId,
        }

        #[myko_edge]
        impl GraphEdge for ForwardIndexedAssignment {
            type Ends = Directed<ConcreteEndpoint<Tag>, ConcreteEndpoint<Article>>;

            fn ends(&self) -> (TagId, ArticleId) {
                (self.tag_id.clone(), self.article_id.clone())
            }

            const A_ADJACENCY: AdjacencyPolicy = AdjacencyPolicy::Eager;
        }
    }
    use forward_indexed_edge::{
        ForwardIndexedAssignment, ForwardIndexedAssignmentGraphBetween,
        ForwardIndexedAssignmentGraphBetweenId, ForwardIndexedAssignmentGraphCountBetween,
        ForwardIndexedAssignmentGraphCountFrom, ForwardIndexedAssignmentGraphCountTo,
        ForwardIndexedAssignmentGraphExistsBetween, ForwardIndexedAssignmentGraphFrom,
        ForwardIndexedAssignmentGraphSourcesTo, ForwardIndexedAssignmentGraphTargetsFrom,
        ForwardIndexedAssignmentGraphTargetsFromMany, ForwardIndexedAssignmentGraphTo,
        ForwardIndexedAssignmentGraphToId, ForwardIndexedAssignmentGraphTraverseFrom,
        ForwardIndexedAssignmentGraphTraverseTo, ForwardIndexedAssignmentId,
    };

    mod article_link {
        use super::{Article, ArticleId};
        use crate::prelude::*;

        #[myko_item]
        pub struct ArticleLink {
            pub article_a_id: ArticleId,
            pub article_b_id: ArticleId,
        }

        #[myko_edge]
        impl GraphEdge for ArticleLink {
            type Ends = Undirected<ConcreteEndpoint<Article>, ConcreteEndpoint<Article>>;

            fn ends(&self) -> (ArticleId, ArticleId) {
                (self.article_a_id.clone(), self.article_b_id.clone())
            }
        }
    }
    use article_link::{ArticleLink, ArticleLinkGraphNeighbors, ArticleLinkId};

    mod aliased_endpoint_edge {
        use super::{Article, ArticleId, Tag, TagId};
        use crate::prelude::*;

        type ArticleEndpoint = ConcreteEndpoint<Article>;

        #[myko_item]
        pub struct AliasedEndpointAssignment {
            pub tag_id: TagId,
            pub article_id: ArticleId,
        }

        #[myko_edge]
        impl GraphEdge for AliasedEndpointAssignment {
            type Ends = Directed<ConcreteEndpoint<Tag>, ArticleEndpoint>;

            fn ends(&self) -> (TagId, ArticleId) {
                (self.tag_id.clone(), self.article_id.clone())
            }
        }
    }
    use restricted_edge::{RestrictedTagAssignment, RestrictedTagAssignmentId};
    use retained_edge::{RetainedTagAssignment, RetainedTagAssignmentId};

    #[test]
    fn generated_graph_operations_publish_scope_requirements_without_weakening_endpoint_reads() {
        use myko_auth::{EntityAction, OperationKind, PermissionCatalog};
        let catalog = PermissionCatalog::registered();
        let scopes = |kind, operation| {
            catalog.requirements(kind, operation).map(|requirements| {
                requirements
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            scopes(OperationKind::Command, "ConnectTagAssignment"),
            Some(vec!["TagAssignment:write".into()])
        );
        assert_eq!(
            scopes(OperationKind::Command, "SyncTagAssignmentsFrom"),
            Some(vec![
                "TagAssignment:write".into(),
                "TagAssignment:delete".into()
            ])
        );
        assert_eq!(
            scopes(OperationKind::Command, "DeleteTagAssignment"),
            Some(vec!["TagAssignment:delete".into()])
        );
        assert_eq!(
            scopes(OperationKind::Query, "TagAssignmentGraphFrom"),
            Some(vec!["TagAssignment:read".into()])
        );
        assert_eq!(
            scopes(OperationKind::Report, "TagAssignmentGraphCountFrom"),
            Some(vec!["TagAssignment:read".into()])
        );
        assert_eq!(
            scopes(OperationKind::Query, "ScopedTagAssignmentGraphTargetsFrom"),
            Some(vec![
                "Article:read".into(),
                "ScopedTagAssignment:read".into()
            ])
        );
        assert_eq!(
            scopes(
                OperationKind::Report,
                "ScopedTagAssignmentGraphTraverseFrom"
            ),
            Some(vec![
                "Article:read".into(),
                "ScopedTagAssignment:read".into(),
                "Tag:read".into()
            ])
        );
        assert_eq!(
            scopes(OperationKind::Report, "TagAssignmentGraphTraverseFrom"),
            None
        );
        assert!(
            catalog
                .entity_scope("TagAssignment", EntityAction::Read)
                .is_some()
        );
    }

    fn context() -> crate::server::MykoServerContext {
        crate::server::MykoServerContext::new(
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

    fn command_context(
        context: &crate::server::MykoServerContext,
        command_id: &str,
    ) -> CommandContext {
        let request = Arc::new(crate::request::RequestContext::from_client(
            Uuid::new_v4().to_string().into(),
            "graph-command-test".into(),
            context.host_id,
        ));
        CommandContext::new(command_id.into(), request, Arc::new(context.clone()))
    }

    fn erased<T: AnyItem + 'static>(item: T) -> Arc<dyn AnyItem> {
        Arc::new(item)
    }

    #[test]
    fn macros_emit_separate_graph_registrations() {
        fn accepts_target<T: InCategory<TagTarget>>() {}
        accepts_target::<Article>();

        let catalog = GraphSchemaCatalog::collect("myko");
        assert!(
            catalog
                .entity_categories
                .iter()
                .any(|entry| entry.name == "TagTarget")
        );
        assert!(catalog.item_categories.iter().any(|entry| {
            entry.item_type == "Article" && entry.entity_category_id.ends_with("::TagTarget")
        }));

        let edge = catalog
            .edges
            .iter()
            .find(|entry| entry.edge_type == "TagAssignment")
            .copied()
            .expect("TagAssignment graph registration");
        assert_eq!(edge.shape, EdgeShapeKind::Directed);
        assert_eq!(edge.pair_policy, PairPolicy::Unique);
        assert_eq!(edge.adjacency, AdjacencyPolicy::DemandDriven);
        assert_eq!(
            edge.endpoint_adjacency(),
            [AdjacencyPolicy::DemandDriven; 2]
        );
        assert!(edge.validate.is_none());

        let forward = catalog
            .edges
            .iter()
            .find(|entry| entry.edge_type == "ForwardIndexedAssignment")
            .copied()
            .expect("forward-indexed graph registration");
        assert_eq!(forward.adjacency, AdjacencyPolicy::DemandDriven);
        assert_eq!(
            forward.endpoint_adjacency(),
            [AdjacencyPolicy::Eager, AdjacencyPolicy::DemandDriven]
        );

        let handlers = HandlerRegistry::new();
        assert!(
            handlers
                .query("ForwardIndexedAssignmentGraphFrom")
                .is_some_and(|query| query.window_cell_factory.is_some())
        );
        assert!(handlers.query("ForwardIndexedAssignmentGraphTo").is_some());
        assert!(
            handlers
                .query("ForwardIndexedAssignmentGraphFromId")
                .is_some()
        );
        assert!(
            handlers
                .query("ForwardIndexedAssignmentGraphFromIds")
                .is_some()
        );
        assert!(
            handlers
                .query("ForwardIndexedAssignmentGraphToId")
                .is_some()
        );
        assert!(
            handlers
                .query("ForwardIndexedAssignmentGraphBetween")
                .is_some()
        );
        assert!(
            handlers
                .query("ForwardIndexedAssignmentGraphBetweenId")
                .is_some()
        );
        assert!(
            handlers
                .query("ForwardIndexedAssignmentGraphBetweenIds")
                .is_some()
        );
        assert!(
            handlers
                .report("ForwardIndexedAssignmentGraphCountFrom")
                .is_some()
        );
        assert!(
            handlers
                .report("ForwardIndexedAssignmentGraphExistsBetween")
                .is_some()
        );
    }

    #[test]
    fn one_sided_adjacency_indexes_only_the_hot_end() {
        let context = context();
        let tag = Tag {
            name: "forward".into(),
            id: TagId::from("tag-forward"),
        };
        let article = Article {
            title: "One-sided projection".into(),
            id: ArticleId::from("article-forward"),
        };
        let edge = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: article.id.clone(),
            id: ForwardIndexedAssignmentId::from("forward-edge"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article).is_ok());
        assert!(context.set(&edge).is_ok());

        let graph = context.graph_index().expect("graph index");
        {
            let state = graph
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let projected = state
                .edge_types
                .get("ForwardIndexedAssignment")
                .expect("projected edge state");
            assert_eq!(projected.a.len(), 1);
            assert_eq!(projected.a_entities.len(), 1);
            assert!(matches!(projected.a.values().next(), Some(EdgeIds::One(_))));
            assert!(matches!(
                projected.a_entities.values().next(),
                Some(EdgeIds::One(_))
            ));
            assert!(projected.b.is_empty());
            assert!(projected.b_entities.is_empty());
            assert_eq!(projected.edges.len(), 1);
        }

        let query = context.edges::<ForwardIndexedAssignment>();
        assert_eq!(
            query.from_ids(&tag.id).expect("eager A lookup"),
            vec![edge.id()]
        );
        assert_eq!(
            query.to_ids(&article.id).expect("demand B lookup"),
            vec![edge.id()]
        );
        assert_eq!(
            query
                .between_ids(&tag.id, &article.id)
                .expect("one-sided pair lookup"),
            vec![edge.id()]
        );
        assert_eq!(
            context
                .traverse::<ForwardIndexedAssignment>()
                .start(tag.id.clone())
                .max_depth(1)
                .max_nodes(10)
                .execute()
                .expect("projected forward traversal")
                .nodes,
            vec![EntityRef::from(&article)]
        );
        assert_eq!(
            context
                .traverse::<ForwardIndexedAssignment>()
                .start_to(article.id.clone())
                .direction(Direction::Reverse)
                .max_depth(1)
                .max_nodes(10)
                .execute()
                .expect("demand reverse traversal")
                .nodes,
            vec![EntityRef::from(&tag)]
        );
        assert_eq!(
            graph
                .endpoint_delete_plan(&EntityRef::from(&tag))
                .expect("indexed A delete plan")
                .cascade_edges
                .len(),
            1
        );
        assert_eq!(
            graph
                .endpoint_delete_plan(&EntityRef::from(&article))
                .expect("demand B delete plan")
                .cascade_edges
                .len(),
            1
        );

        assert!(context.del(&edge).is_ok());
        let state = graph
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let projected = state
            .edge_types
            .get("ForwardIndexedAssignment")
            .expect("projected edge state after delete");
        assert!(projected.a.is_empty());
        assert!(projected.a_entities.is_empty());
        assert!(projected.edges.is_empty());
    }

    #[test]
    fn bounded_traversal_finds_paths_and_enforces_work_limits() {
        let context = context();
        let articles = (0..6)
            .map(|ordinal| Article {
                title: format!("article {ordinal}").into(),
                id: ArticleId::from(format!("article-path-{ordinal}")),
            })
            .collect::<Vec<_>>();
        let links = (0..5)
            .map(|ordinal| ArticleLink {
                article_a_id: articles[ordinal].id.clone(),
                article_b_id: articles[ordinal + 1].id.clone(),
                id: ArticleLinkId::from(format!("article-link-{ordinal}")),
            })
            .collect::<Vec<_>>();
        assert!(context.batch_set(&articles).is_ok());
        assert!(context.batch_set(&links).is_ok());

        let path = context
            .traverse::<ArticleLink>()
            .start(articles[0].id.clone())
            .max_depth(5)
            .max_nodes(5)
            .max_edges(20)
            .path_to(&articles[4].id)
            .expect("demand-driven shortest path")
            .expect("target is reachable");
        assert_eq!(path.depth(), 4);
        assert_eq!(
            path.nodes,
            articles[..=4]
                .iter()
                .map(EntityRef::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            path.edge_ids,
            links[..4].iter().map(WithId::id).collect::<Vec<_>>()
        );

        assert!(
            context
                .traverse::<ArticleLink>()
                .start(articles[0].id.clone())
                .max_depth(4)
                .max_nodes(5)
                .is_reachable_to(&articles[4].id)
                .expect("bounded reachability")
        );
        assert!(
            !context
                .traverse::<ArticleLink>()
                .start(articles[0].id.clone())
                .max_depth(3)
                .max_nodes(5)
                .is_reachable_to(&articles[4].id)
                .expect("depth-limited reachability")
        );
        assert_eq!(
            context
                .traverse::<ArticleLink>()
                .start(articles[0].id.clone())
                .max_depth(1)
                .max_nodes(1)
                .path_to(&articles[0].id)
                .expect("zero-hop path")
                .expect("start reaches itself")
                .nodes,
            vec![EntityRef::from(&articles[0])]
        );

        let nodes_only = context
            .traverse::<ArticleLink>()
            .start(articles[0].id.clone())
            .max_depth(5)
            .max_nodes(2)
            .nodes_only()
            .execute()
            .expect("node-limited traversal");
        assert_eq!(nodes_only.node_count(), 2);
        assert_eq!(nodes_only.edge_count(), 0);
        assert!(nodes_only.contains(&EntityRef::from(&articles[2])));
        assert!(nodes_only.truncated);

        let edge_limited = context
            .traverse::<ArticleLink>()
            .start(articles[0].id.clone())
            .max_depth(5)
            .max_nodes(5)
            .max_edges(1)
            .execute()
            .expect("edge-limited traversal");
        assert_eq!(edge_limited.edge_count(), 1);
        assert!(edge_limited.truncated);
    }

    #[test]
    fn bounded_traversal_filters_one_canonical_snapshot_by_scope() {
        let context = context();
        let tag = Tag {
            name: "scoped traversal".into(),
            id: TagId::from("tag-scoped-traversal"),
        };
        let articles = [
            Article {
                title: "included".into(),
                id: ArticleId::from("article-scoped-included"),
            },
            Article {
                title: "excluded".into(),
                id: ArticleId::from("article-scoped-excluded"),
            },
        ];
        let scopes = [
            GraphScope {
                name: "selected".to_string(),
                id: GraphScopeId::from("scope-selected"),
            },
            GraphScope {
                name: "other".to_string(),
                id: GraphScopeId::from("scope-other"),
            },
        ];
        let edges = [
            ScopedTagAssignment {
                scope_id: scopes[0].id.clone(),
                tag_id: tag.id.clone(),
                article_id: articles[0].id.clone(),
                id: ScopedTagAssignmentId::from("scoped-edge-included"),
            },
            ScopedTagAssignment {
                scope_id: scopes[1].id.clone(),
                tag_id: tag.id.clone(),
                article_id: articles[1].id.clone(),
                id: ScopedTagAssignmentId::from("scoped-edge-excluded"),
            },
        ];
        assert!(context.set(&tag).is_ok());
        assert!(context.batch_set(&articles).is_ok());
        assert!(context.batch_set(&scopes).is_ok());
        assert!(context.batch_set(&edges).is_ok());

        let result = context
            .traverse::<ScopedTagAssignment>()
            .start(tag.id.clone())
            .within_scope(scopes[0].id.clone())
            .expect("typed traversal scope")
            .max_depth(1)
            .max_nodes(10)
            .execute()
            .expect("scoped demand traversal");
        assert_eq!(result.nodes, vec![EntityRef::from(&articles[0])]);
        assert_eq!(result.edge_ids, vec![edges[0].id()]);
    }

    #[test]
    fn eager_watch_is_seeded_and_tracks_edges_moving_in_and_out() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let watched_tag = Tag {
            name: "watched".into(),
            id: TagId::from("tag-watched"),
        };
        let other_tag = Tag {
            name: "other".into(),
            id: TagId::from("tag-other"),
        };
        let article = Article {
            title: "Reactive adjacency".into(),
            id: ArticleId::from("article-watched"),
        };
        let edge = ForwardIndexedAssignment {
            tag_id: watched_tag.id.clone(),
            article_id: article.id.clone(),
            id: ForwardIndexedAssignmentId::from("forward-watch-edge"),
        };
        assert!(context.set(&watched_tag).is_ok());
        assert!(context.set(&other_tag).is_ok());
        assert!(context.set(&article).is_ok());
        assert!(context.set(&edge).is_ok());

        let watched = context
            .edges::<ForwardIndexedAssignment>()
            .watch_from(&watched_tag.id)
            .expect("index-seeded watch");
        assert_eq!(
            watched.snapshot(),
            vec![(edge.id(), Arc::new(edge.clone()))]
        );

        let unrelated_article = Article {
            title: "Unrelated route".into(),
            id: ArticleId::from("article-unrelated-route"),
        };
        let unrelated_edge = ForwardIndexedAssignment {
            tag_id: other_tag.id.clone(),
            article_id: unrelated_article.id.clone(),
            id: ForwardIndexedAssignmentId::from("unrelated-route-edge"),
        };
        assert!(context.set(&unrelated_article).is_ok());
        let graph = context.graph_index().expect("graph index");
        let callbacks_before = graph.routed_watch_callbacks();
        assert!(context.set(&unrelated_edge).is_ok());
        assert_eq!(graph.routed_watch_callbacks(), callbacks_before);

        let moved_away = ForwardIndexedAssignment {
            tag_id: other_tag.id.clone(),
            ..edge.clone()
        };
        assert!(context.set(&moved_away).is_ok());
        assert_eq!(graph.routed_watch_callbacks(), callbacks_before + 1);
        assert!(watched.snapshot().is_empty());

        assert!(context.set(&edge).is_ok());
        assert_eq!(
            watched.snapshot(),
            vec![(edge.id(), Arc::new(edge.clone()))]
        );

        assert!(context.del(&edge).is_ok());
        assert!(watched.snapshot().is_empty());
    }

    #[test]
    fn routed_graph_watch_receives_one_batch_callback_and_unsubscribes_on_drop() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "routed-batch".into(),
            id: TagId::from("tag-routed-batch"),
        };
        let articles = [
            Article {
                title: "one".into(),
                id: ArticleId::from("article-routed-one"),
            },
            Article {
                title: "two".into(),
                id: ArticleId::from("article-routed-two"),
            },
            Article {
                title: "three".into(),
                id: ArticleId::from("article-routed-three"),
            },
        ];
        assert!(context.set(&tag).is_ok());
        assert!(context.batch_set(&articles).is_ok());
        let watched = context
            .edges::<ForwardIndexedAssignment>()
            .watch_from(&tag.id)
            .expect("routed watch");
        let graph = context.graph_index().expect("graph index");
        let callbacks_before = graph.routed_watch_callbacks();
        let first_batch = [
            ForwardIndexedAssignment {
                tag_id: tag.id.clone(),
                article_id: articles[0].id.clone(),
                id: ForwardIndexedAssignmentId::from("routed-edge-one"),
            },
            ForwardIndexedAssignment {
                tag_id: tag.id.clone(),
                article_id: articles[1].id.clone(),
                id: ForwardIndexedAssignmentId::from("routed-edge-two"),
            },
        ];
        assert!(context.batch_set(&first_batch).is_ok());
        assert_eq!(graph.routed_watch_callbacks(), callbacks_before + 1);
        assert_eq!(watched.snapshot().len(), 2);

        drop(watched);
        let callbacks_before_drop_check = graph.routed_watch_callbacks();
        assert!(
            context
                .set(&ForwardIndexedAssignment {
                    tag_id: tag.id,
                    article_id: articles[2].id.clone(),
                    id: ForwardIndexedAssignmentId::from("routed-edge-three"),
                })
                .is_ok()
        );
        assert_eq!(graph.routed_watch_callbacks(), callbacks_before_drop_check);
    }

    #[test]
    fn eager_window_watch_selects_only_the_page_and_tracks_page_shifts() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "windowed".into(),
            id: TagId::from("tag-windowed"),
        };
        assert!(context.set(&tag).is_ok());
        for id in ["b", "c", "d"] {
            let article = Article {
                title: id.into(),
                id: ArticleId::from(format!("article-{id}")),
            };
            let edge = ForwardIndexedAssignment {
                tag_id: tag.id.clone(),
                article_id: article.id.clone(),
                id: ForwardIndexedAssignmentId::from(id),
            };
            assert!(context.set(&article).is_ok());
            assert!(context.set(&edge).is_ok());
        }

        let endpoint =
            <ConcreteEndpoint<Tag> as EndpointSpec>::erase(&tag.id).expect("erase tag endpoint");
        let graph = context.graph_index().expect("graph index");
        let source = graph
            .watch_window_at(
                ForwardIndexedAssignment::ENTITY_NAME_STATIC,
                EndPosition::A,
                &endpoint,
                crate::wire::QueryWindow {
                    offset: 1,
                    limit: 1,
                },
            )
            .expect("window watch")
            .expect("eager endpoint pushdown");
        let initial = source.snapshots().get();
        assert_eq!(initial.total_count, 3);
        assert_eq!(initial.entries.len(), 1);
        assert_eq!(initial.entries[0].0.as_ref(), "c");

        let first_article = Article {
            title: "a".into(),
            id: ArticleId::from("article-a"),
        };
        let first_edge = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: first_article.id.clone(),
            id: ForwardIndexedAssignmentId::from("a"),
        };
        assert!(context.set(&first_article).is_ok());
        assert!(context.set(&first_edge).is_ok());
        let shifted = source.snapshots().get();
        assert_eq!(shifted.total_count, 4);
        assert_eq!(shifted.entries.len(), 1);
        assert_eq!(shifted.entries[0].0.as_ref(), "b");

        source.set_window(Some(crate::wire::QueryWindow {
            offset: 2,
            limit: 1,
        }));
        let moved = source.snapshots().get();
        assert_eq!(moved.entries.len(), 1);
        assert_eq!(moved.entries[0].0.as_ref(), "c");

        source.set_cursor_window(crate::wire::QueryCursorWindow::after("b", 2));
        let cursor_page = source.snapshots().get();
        assert!(cursor_page.window.is_none());
        assert_eq!(
            cursor_page
                .entries
                .iter()
                .map(|(id, _)| id.as_ref())
                .collect::<Vec<_>>(),
            vec!["c", "d"]
        );

        source.set_cursor_window(crate::wire::QueryCursorWindow::before("c", 2));
        let previous_cursor_page = source.snapshots().get();
        assert_eq!(
            previous_cursor_page
                .entries
                .iter()
                .map(|(id, _)| id.as_ref())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        source.set_window(Some(crate::wire::QueryWindow {
            offset: 2,
            limit: 1,
        }));

        let replacement_article = Article {
            title: "replacement".into(),
            id: ArticleId::from("article-replacement"),
        };
        assert!(context.set(&replacement_article).is_ok());
        let outside_update = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: replacement_article.id.clone(),
            id: ForwardIndexedAssignmentId::from("d"),
        };
        let before_outside_update = source.snapshots().get();
        assert!(context.set(&outside_update).is_ok());
        assert!(Arc::ptr_eq(
            &before_outside_update,
            &source.snapshots().get()
        ));

        let visible_update = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: replacement_article.id.clone(),
            id: ForwardIndexedAssignmentId::from("c"),
        };
        assert!(context.set(&visible_update).is_ok());
        let updated = source.snapshots().get();
        let updated_edge = crate::item::downcast_any_item_arc::<ForwardIndexedAssignment>(
            &updated.entries[0].1,
            "windowed graph test",
        )
        .expect("visible edge payload");
        assert_eq!(updated_edge.article_id, replacement_article.id);

        let demand = graph
            .watch_window_at(
                ForwardIndexedAssignment::ENTITY_NAME_STATIC,
                EndPosition::B,
                &<ConcreteEndpoint<Article> as EndpointSpec>::erase(&first_article.id)
                    .expect("erase article endpoint"),
                crate::wire::QueryWindow {
                    offset: 0,
                    limit: 1,
                },
            )
            .expect("demand-driven fallback");
        assert!(demand.is_none());
    }

    #[test]
    fn graph_window_change_cannot_be_overwritten_by_an_older_diff() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "window-race".into(),
            id: TagId::from("tag-window-race"),
        };
        assert!(context.set(&tag).is_ok());
        for id in ["b", "c", "d"] {
            let article = Article {
                title: id.into(),
                id: ArticleId::from(format!("article-window-race-{id}")),
            };
            assert!(context.set(&article).is_ok());
            assert!(
                context
                    .set(&ForwardIndexedAssignment {
                        tag_id: tag.id.clone(),
                        article_id: article.id,
                        id: ForwardIndexedAssignmentId::from(id),
                    })
                    .is_ok()
            );
        }

        let endpoint =
            <ConcreteEndpoint<Tag> as EndpointSpec>::erase(&tag.id).expect("erase tag endpoint");
        let graph = context.graph_index().expect("graph index");
        let selection_count = Arc::new(AtomicUsize::new(0));
        let diff_entered = Arc::new(std::sync::Barrier::new(2));
        let release_diff = Arc::new(std::sync::Barrier::new(2));
        let endpoint_for_select = endpoint.clone();
        let selection_count_for_select = selection_count.clone();
        let diff_entered_for_select = diff_entered.clone();
        let release_diff_for_select = release_diff.clone();
        let endpoint_for_diffs = endpoint.clone();
        let source = graph
            .watch_window_matching(
                ForwardIndexedAssignment::ENTITY_NAME_STATIC,
                [super::GraphWatchRoute::Endpoint {
                    edge_type: ForwardIndexedAssignment::ENTITY_NAME_STATIC,
                    position: EndPosition::A,
                    endpoint,
                }],
                crate::wire::QueryWindow {
                    offset: 1,
                    limit: 1,
                },
                move |graph, window| {
                    let selection = selection_count_for_select.fetch_add(1, Ordering::SeqCst);
                    if selection == 1 {
                        diff_entered_for_select.wait();
                        release_diff_for_select.wait();
                    }
                    graph.window_snapshot_at(
                        ForwardIndexedAssignment::ENTITY_NAME_STATIC,
                        EndPosition::A,
                        &endpoint_for_select,
                        window,
                    )
                },
                move |endpoints| endpoints.a == endpoint_for_diffs,
            )
            .expect("window race source");

        let context_for_diff = context.clone();
        let tag_for_diff = tag.clone();
        let diff_thread = std::thread::spawn(move || {
            let article = Article {
                title: "a".into(),
                id: ArticleId::from("article-window-race-a"),
            };
            assert!(context_for_diff.set(&article).is_ok());
            assert!(
                context_for_diff
                    .set(&ForwardIndexedAssignment {
                        tag_id: tag_for_diff.id,
                        article_id: article.id,
                        id: ForwardIndexedAssignmentId::from("a"),
                    })
                    .is_ok()
            );
        });
        diff_entered.wait();

        let source_for_window = source.clone();
        let (window_done_tx, window_done_rx) = std::sync::mpsc::channel();
        let window_thread = std::thread::spawn(move || {
            source_for_window.set_window(Some(crate::wire::QueryWindow {
                offset: 2,
                limit: 1,
            }));
            let _ = window_done_tx.send(());
        });
        assert!(
            window_done_rx
                .recv_timeout(std::time::Duration::from_millis(25))
                .is_err(),
            "window publication must wait for the older diff publication"
        );
        release_diff.wait();
        assert!(diff_thread.join().is_ok());
        assert!(window_thread.join().is_ok());
        assert!(window_done_rx.try_recv().is_ok());

        let final_snapshot = source.snapshots().get();
        assert_eq!(final_snapshot.entries.len(), 1);
        assert_eq!(final_snapshot.entries[0].0.as_ref(), "c");
    }

    #[test]
    fn generated_graph_queries_use_the_live_indexed_path() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "query".into(),
            id: TagId::from("tag-query"),
        };
        let other_tag = Tag {
            name: "other".into(),
            id: TagId::from("tag-query-other"),
        };
        let article = Article {
            title: "Generated query".into(),
            id: ArticleId::from("article-query"),
        };
        let other_article = Article {
            title: "Other generated query".into(),
            id: ArticleId::from("article-query-other"),
        };
        let edge = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: article.id.clone(),
            id: ForwardIndexedAssignmentId::from("generated-query-edge"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&other_tag).is_ok());
        assert!(context.set(&article).is_ok());
        assert!(context.set(&other_article).is_ok());
        assert!(context.set(&edge).is_ok());

        let request = || {
            Arc::new(crate::request::RequestContext::from_client(
                Uuid::new_v4().to_string().into(),
                "graph-test".into(),
                context.host_id,
            ))
        };
        let from_request = request();
        let handlers = HandlerRegistry::new();
        let from_handler = handlers
            .query("ForwardIndexedAssignmentGraphFrom")
            .expect("generated graph query handler");
        let encoded = serde_json::to_value(crate::query::QueryRequest::with_tx(
            ForwardIndexedAssignmentGraphFrom::new(tag.id.clone()),
            from_request.tx.clone(),
        ))
        .expect("serialize generated graph query");
        let parsed = (from_handler.parse)(encoded).expect("parse generated graph query");
        let from = (from_handler.cell_factory)(
            parsed,
            context.registry.clone(),
            from_request,
            Some(Arc::new(context.clone())),
        )
        .expect("dispatch generated graph query");
        let to = context.query_map_by_str(
            ForwardIndexedAssignmentGraphTo::new(article.id.clone()),
            request(),
        );
        let between = context.query_map_by_str(
            ForwardIndexedAssignmentGraphBetween::new(tag.id.clone(), article.id.clone()),
            request(),
        );
        let from_id = context.query_map_by_str(
            ForwardIndexedAssignment::from_id_query(&tag.id, &edge.id),
            request(),
        );
        let to_id = context.query_map_by_str(
            ForwardIndexedAssignmentGraphToId::new(article.id.clone(), edge.id.clone()),
            request(),
        );
        let between_id = context.query_map_by_str(
            ForwardIndexedAssignmentGraphBetweenId::new(
                tag.id.clone(),
                article.id.clone(),
                edge.id.clone(),
            ),
            request(),
        );
        let wrong_scope_id = context.query_map_by_str(
            ForwardIndexedAssignment::from_id_query(&other_tag.id, &edge.id),
            request(),
        );
        let selected_ids = [
            edge.id.clone(),
            ForwardIndexedAssignmentId::from("missing-edge"),
            edge.id.clone(),
        ];
        let canonical_from_ids = ForwardIndexedAssignment::from_ids_query(&tag.id, &selected_ids);
        assert_eq!(canonical_from_ids.ids.len(), 2);
        let from_ids = context.query_map_by_str(canonical_from_ids, request());
        let to_ids = context.query_map_by_str(
            ForwardIndexedAssignment::to_ids_query(&article.id, &selected_ids),
            request(),
        );
        let between_ids = context.query_map_by_str(
            ForwardIndexedAssignment::between_ids_query(&tag.id, &article.id, &selected_ids),
            request(),
        );
        let wrong_scope_ids = context.query_map_by_str(
            ForwardIndexedAssignment::from_ids_query(&other_tag.id, &selected_ids),
            request(),
        );
        assert_eq!(from.snapshot().len(), 1);
        assert_eq!(to.snapshot().len(), 1);
        assert_eq!(between.snapshot().len(), 1);
        assert_eq!(from_id.snapshot().len(), 1);
        assert_eq!(to_id.snapshot().len(), 1);
        assert_eq!(between_id.snapshot().len(), 1);
        assert!(wrong_scope_id.snapshot().is_empty());
        assert_eq!(from_ids.snapshot().len(), 1);
        assert_eq!(to_ids.snapshot().len(), 1);
        assert_eq!(between_ids.snapshot().len(), 1);
        assert!(wrong_scope_ids.snapshot().is_empty());

        let later_selected = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: other_article.id.clone(),
            id: ForwardIndexedAssignmentId::from("missing-edge"),
        };
        assert!(context.set(&later_selected).is_ok());
        assert_eq!(from_ids.snapshot().len(), 2);
        assert_eq!(to_ids.snapshot().len(), 1);
        assert_eq!(between_ids.snapshot().len(), 1);
        assert!(context.del(&later_selected).is_ok());
        assert_eq!(from_ids.snapshot().len(), 1);

        let moved = ForwardIndexedAssignment {
            tag_id: other_tag.id.clone(),
            ..edge.clone()
        };
        assert!(context.set(&moved).is_ok());
        assert!(from.snapshot().is_empty());
        assert_eq!(to.snapshot().len(), 1);
        assert!(between.snapshot().is_empty());
        assert!(from_id.snapshot().is_empty());
        assert_eq!(to_id.snapshot().len(), 1);
        assert!(between_id.snapshot().is_empty());
        assert_eq!(wrong_scope_id.snapshot().len(), 1);
        assert!(from_ids.snapshot().is_empty());
        assert_eq!(to_ids.snapshot().len(), 1);
        assert!(between_ids.snapshot().is_empty());
        assert_eq!(wrong_scope_ids.snapshot().len(), 1);
    }

    #[test]
    fn generated_related_entity_queries_are_keyed_live_and_deduplicated() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "related".into(),
            id: TagId::from("tag-related"),
        };
        let article_a = Article {
            title: "A".into(),
            id: ArticleId::from("article-related-a"),
        };
        let article_b = Article {
            title: "B".into(),
            id: ArticleId::from("article-related-b"),
        };
        let unrelated = Article {
            title: "unrelated".into(),
            id: ArticleId::from("article-related-unrelated"),
        };
        let first = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: article_a.id.clone(),
            id: ForwardIndexedAssignmentId::from("related-edge-first"),
        };
        let parallel = ForwardIndexedAssignment {
            id: ForwardIndexedAssignmentId::from("related-edge-parallel"),
            ..first.clone()
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article_a).is_ok());
        assert!(context.set(&article_b).is_ok());
        assert!(context.set(&unrelated).is_ok());
        assert!(context.set(&first).is_ok());
        assert!(context.set(&parallel).is_ok());

        let request = || {
            Arc::new(crate::request::RequestContext::from_client(
                Uuid::new_v4().to_string().into(),
                "graph-related-test".into(),
                context.host_id,
            ))
        };
        let targets = context.query_map_by_str(
            ForwardIndexedAssignmentGraphTargetsFrom::new(tag.id.clone()),
            request(),
        );
        assert_eq!(targets.snapshot().len(), 1);
        assert!(targets.get_value(&article_a.id()).is_some());

        let diffs = Arc::new(AtomicUsize::new(0));
        let diffs_for_watch = diffs.clone();
        let _guard = targets.subscribe_diffs(move |_| {
            diffs_for_watch.fetch_add(1, Ordering::SeqCst);
        });
        diffs.store(0, Ordering::SeqCst);
        let unrelated_update = Article {
            title: "still unrelated".into(),
            ..unrelated.clone()
        };
        assert!(context.set(&unrelated_update).is_ok());
        assert_eq!(diffs.load(Ordering::SeqCst), 0);

        let article_a_update = Article {
            title: "A updated".into(),
            ..article_a.clone()
        };
        assert!(context.set(&article_a_update).is_ok());
        assert_eq!(diffs.load(Ordering::SeqCst), 1);
        assert!(targets.get_value(&article_a.id()).is_some_and(|item| {
            item.as_any()
                .downcast_ref::<Article>()
                .is_some_and(|article| article.title.as_ref() == "A updated")
        }));

        assert!(context.del(&first).is_ok());
        assert_eq!(targets.snapshot().len(), 1);
        assert!(context.del(&parallel).is_ok());
        assert!(targets.snapshot().is_empty());

        let moved = ForwardIndexedAssignment {
            article_id: article_b.id.clone(),
            ..first
        };
        assert!(context.set(&moved).is_ok());
        assert!(targets.get_value(&article_b.id()).is_some());
        let sources = context.query_map_by_str(
            ForwardIndexedAssignmentGraphSourcesTo::new(article_b.id.clone()),
            request(),
        );
        assert_eq!(sources.snapshot().len(), 1);
        assert!(sources.get_value(&tag.id()).is_some());
    }

    #[test]
    fn generated_undirected_neighbors_are_routed_live_and_deduplicated() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let article_a = Article {
            title: "A".into(),
            id: ArticleId::from("neighbor-a"),
        };
        let article_b = Article {
            title: "B".into(),
            id: ArticleId::from("neighbor-b"),
        };
        let article_c = Article {
            title: "C".into(),
            id: ArticleId::from("neighbor-c"),
        };
        let unrelated = Article {
            title: "unrelated".into(),
            id: ArticleId::from("neighbor-unrelated"),
        };
        assert!(
            context
                .batch_set(&[
                    article_a.clone(),
                    article_b.clone(),
                    article_c.clone(),
                    unrelated.clone(),
                ])
                .is_ok()
        );

        let first = ArticleLink {
            article_a_id: article_a.id.clone(),
            article_b_id: article_b.id.clone(),
            id: ArticleLinkId::from("neighbor-edge-first"),
        };
        let parallel = ArticleLink {
            article_a_id: article_b.id.clone(),
            article_b_id: article_a.id.clone(),
            id: ArticleLinkId::from("neighbor-edge-parallel"),
        };
        let self_loop = ArticleLink {
            article_a_id: article_a.id.clone(),
            article_b_id: article_a.id.clone(),
            id: ArticleLinkId::from("neighbor-edge-self"),
        };
        let third = ArticleLink {
            article_a_id: article_a.id.clone(),
            article_b_id: article_c.id.clone(),
            id: ArticleLinkId::from("neighbor-edge-third"),
        };
        assert!(
            context
                .batch_set(&[first.clone(), parallel.clone(), self_loop.clone(), third,])
                .is_ok()
        );

        let request = || {
            Arc::new(crate::request::RequestContext::from_client(
                Uuid::new_v4().to_string().into(),
                "graph-neighbor-test".into(),
                context.host_id,
            ))
        };
        let neighbors = context.query_map_by_str(
            ArticleLinkGraphNeighbors::new(article_a.id.clone()),
            request(),
        );
        assert_eq!(neighbors.snapshot().len(), 3);
        assert!(neighbors.get_value(&article_a.id()).is_some());
        assert!(neighbors.get_value(&article_b.id()).is_some());
        assert!(neighbors.get_value(&article_c.id()).is_some());

        let reverse = context.query_map_by_str(
            ArticleLinkGraphNeighbors::new(article_b.id.clone()),
            request(),
        );
        assert_eq!(reverse.snapshot().len(), 1);
        assert!(reverse.get_value(&article_a.id()).is_some());
        let reverse_exact = context.query_map_by_str(
            ArticleLink::between_id_query(&article_b.id, &article_a.id, &first.id),
            request(),
        );
        assert_eq!(reverse_exact.snapshot().len(), 1);
        let reverse_exact_batch = context.query_map_by_str(
            ArticleLink::between_ids_query(
                &article_b.id,
                &article_a.id,
                &[first.id.clone(), ArticleLinkId::from("missing-link")],
            ),
            request(),
        );
        assert_eq!(reverse_exact_batch.snapshot().len(), 1);

        let window_request = request();
        let window_query: Arc<dyn crate::query::AnyQuery> =
            Arc::new(crate::query::QueryRequest::with_tx(
                ArticleLinkGraphNeighbors::new(article_a.id.clone()),
                window_request.tx.clone(),
            ));
        let window =
            <ArticleLinkGraphNeighbors as super::GraphWindowQueryFactory>::window_cell_factory(
                window_query,
                context.registry.clone(),
                window_request,
                Arc::new(context.clone()),
                crate::wire::QueryWindow {
                    offset: 0,
                    limit: 1,
                },
            )
            .expect("neighbor window factory")
            .expect("neighbor window pushdown");
        assert_eq!(window.snapshots().get().total_count, 3);
        assert_eq!(window.snapshots().get().entries.len(), 1);

        let diffs = Arc::new(AtomicUsize::new(0));
        let diffs_for_watch = diffs.clone();
        let _guard = neighbors.subscribe_diffs(move |_| {
            diffs_for_watch.fetch_add(1, Ordering::SeqCst);
        });
        diffs.store(0, Ordering::SeqCst);
        assert!(
            context
                .set(&Article {
                    title: "still unrelated".into(),
                    ..unrelated
                })
                .is_ok()
        );
        assert_eq!(diffs.load(Ordering::SeqCst), 0);

        assert!(
            context
                .set(&Article {
                    title: "B updated".into(),
                    ..article_b.clone()
                })
                .is_ok()
        );
        assert_eq!(diffs.load(Ordering::SeqCst), 1);

        assert!(context.del(&first).is_ok());
        assert!(neighbors.get_value(&article_b.id()).is_some());
        assert!(context.del(&parallel).is_ok());
        assert!(neighbors.get_value(&article_b.id()).is_none());
        assert!(context.del(&self_loop).is_ok());
        assert!(neighbors.get_value(&article_a.id()).is_none());
    }

    #[test]
    fn dense_undirected_neighbors_switch_to_bulk_target_updates() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let center = Article {
            title: "center".into(),
            id: ArticleId::from("dense-neighbor-center"),
        };
        assert!(context.set(&center).is_ok());

        let neighbors = (0..1_024)
            .map(|ordinal| Article {
                title: format!("neighbor-{ordinal}").into(),
                id: ArticleId::from(format!("dense-neighbor-{ordinal}")),
            })
            .collect::<Vec<_>>();
        let edges = neighbors
            .iter()
            .enumerate()
            .map(|(ordinal, neighbor)| ArticleLink {
                article_a_id: if ordinal % 2 == 0 {
                    center.id.clone()
                } else {
                    neighbor.id.clone()
                },
                article_b_id: if ordinal % 2 == 0 {
                    neighbor.id.clone()
                } else {
                    center.id.clone()
                },
                id: ArticleLinkId::from(format!("dense-neighbor-edge-{ordinal}")),
            })
            .collect::<Vec<_>>();
        assert!(context.batch_set(&neighbors).is_ok());
        assert!(context.batch_set(&edges).is_ok());
        let article_store = context.registry.get_or_create(Article::ENTITY_NAME_STATIC);
        assert!(super::prefer_bulk_target_subscription(
            neighbors.len(),
            article_store.as_ref()
        ));

        let request = Arc::new(crate::request::RequestContext::from_client(
            "dense-neighbor-query".into(),
            "dense-neighbor-client".into(),
            context.host_id,
        ));
        let query = ArticleLinkGraphNeighbors::new(center.id.clone());
        let untyped = context.query_map_untyped(query.clone(), request.clone());
        let view = context.query_map_by_str(query, request);
        assert_eq!(view.snapshot().len(), neighbors.len());

        let diffs = Arc::new(AtomicUsize::new(0));
        let diffs_for_watch = diffs.clone();
        let _guard = untyped.subscribe_diffs(move |_| {
            diffs_for_watch.fetch_add(1, Ordering::SeqCst);
        });
        diffs.store(0, Ordering::SeqCst);
        assert!(
            context
                .set(&Article {
                    title: "center updated".into(),
                    ..center
                })
                .is_ok()
        );
        assert_eq!(diffs.load(Ordering::SeqCst), 0);

        let first_neighbor = Article {
            title: "first updated".into(),
            ..neighbors[0].clone()
        };
        assert!(context.set(&first_neighbor).is_ok());
        assert_eq!(diffs.load(Ordering::SeqCst), 1);

        assert!(context.del(&neighbors[1]).is_ok());
        assert_eq!(diffs.load(Ordering::SeqCst), 2);
        assert!(view.get_value(&neighbors[1].id()).is_none());
        assert!(context.set(&neighbors[1]).is_ok());
        assert_eq!(diffs.load(Ordering::SeqCst), 2);
        assert!(view.get_value(&neighbors[1].id()).is_none());

        assert!(context.del(&edges[0]).is_ok());
        assert_eq!(view.snapshot().len(), neighbors.len().saturating_sub(2));

        // A store can lose all its rows in one change, which names none.
        article_store.apply_diff_owned(hyphae::MapDiff::Initial {
            entries: vec![(neighbors[2].id(), Arc::new(neighbors[2].clone()))],
        });
        let left: Vec<_> = view.snapshot().into_iter().map(|(id, _)| id).collect();
        assert_eq!(left, [neighbors[2].id()]);
        article_store.apply_diff_owned(hyphae::MapDiff::Initial {
            entries: Vec::new(),
        });
        assert!(view.snapshot().is_empty());
    }

    #[test]
    fn related_entity_output_can_reenter_graph_mutation() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "reentrant".into(),
            id: TagId::from("tag-related-reentrant"),
        };
        let article = Article {
            title: "reentrant".into(),
            id: ArticleId::from("article-related-reentrant"),
        };
        let edge = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: article.id.clone(),
            id: ForwardIndexedAssignmentId::from("related-edge-reentrant"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article).is_ok());

        let targets = context.query_map_by_str(
            ForwardIndexedAssignmentGraphTargetsFrom::new(tag.id.clone()),
            Arc::new(crate::request::RequestContext::from_client(
                Uuid::new_v4().to_string().into(),
                "graph-related-reentrant-test".into(),
                context.host_id,
            )),
        );
        let fired = Arc::new(AtomicBool::new(false));
        let deleted = Arc::new(AtomicBool::new(false));
        let fired_for_callback = fired.clone();
        let deleted_for_callback = deleted.clone();
        let context_for_callback = context.clone();
        let edge_for_callback = edge.clone();
        let _guard = targets.subscribe_diffs(move |diff| {
            if !matches!(diff, hyphae::MapDiff::Initial { .. })
                && !fired_for_callback.swap(true, Ordering::SeqCst)
            {
                deleted_for_callback.store(
                    context_for_callback.del(&edge_for_callback).is_ok(),
                    Ordering::SeqCst,
                );
            }
        });

        assert!(context.set(&edge).is_ok());
        assert!(fired.load(Ordering::SeqCst));
        assert!(deleted.load(Ordering::SeqCst));
        assert!(targets.snapshot().is_empty());
        assert!(
            context
                .edges::<ForwardIndexedAssignment>()
                .from(&tag.id)
                .is_ok_and(|edges| edges.is_empty())
        );
    }

    #[test]
    fn related_entity_windows_suppress_off_page_updates() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "windowed-related".into(),
            id: TagId::from("tag-windowed-related"),
        };
        let article_a = Article {
            title: "A".into(),
            id: ArticleId::from("article-windowed-a"),
        };
        let article_b = Article {
            title: "B".into(),
            id: ArticleId::from("article-windowed-b"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article_a).is_ok());
        assert!(context.set(&article_b).is_ok());
        assert!(
            context
                .batch_set(&[
                    ForwardIndexedAssignment {
                        tag_id: tag.id.clone(),
                        article_id: article_a.id.clone(),
                        id: ForwardIndexedAssignmentId::from("windowed-related-a"),
                    },
                    ForwardIndexedAssignment {
                        tag_id: tag.id.clone(),
                        article_id: article_b.id.clone(),
                        id: ForwardIndexedAssignmentId::from("windowed-related-b"),
                    },
                ])
                .is_ok()
        );

        let request = Arc::new(crate::request::RequestContext::from_client(
            "related-window-query".into(),
            "related-window-client".into(),
            context.host_id,
        ));
        let query: Arc<dyn crate::query::AnyQuery> = Arc::new(crate::query::QueryRequest::with_tx(
            ForwardIndexedAssignmentGraphTargetsFrom::new(tag.id.clone()),
            request.tx.clone(),
        ));
        let source = <ForwardIndexedAssignmentGraphTargetsFrom as super::GraphWindowQueryFactory>::window_cell_factory(
            query,
            context.registry.clone(),
            request,
            Arc::new(context.clone()),
            crate::wire::QueryWindow { offset: 0, limit: 1 },
        )
        .expect("related window factory")
        .expect("related window pushdown");
        let initial = source.snapshots().get();
        assert_eq!(initial.total_count, 2);
        assert_eq!(initial.entries.len(), 1);
        assert_eq!(initial.entries[0].0, article_a.id());

        let off_page_update = Article {
            title: "B updated".into(),
            ..article_b.clone()
        };
        assert!(context.set(&off_page_update).is_ok());
        assert!(Arc::ptr_eq(&initial, &source.snapshots().get()));

        let visible_article_update = Article {
            title: "A updated".into(),
            ..article_a
        };
        assert!(context.set(&visible_article_update).is_ok());
        let visible_update = source.snapshots().get();
        assert!(!Arc::ptr_eq(&initial, &visible_update));

        let article_first = Article {
            title: "first".into(),
            id: ArticleId::from("article-windowed-0"),
        };
        let edge_first = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: article_first.id.clone(),
            id: ForwardIndexedAssignmentId::from("windowed-related-first"),
        };
        assert!(context.set(&article_first).is_ok());
        assert!(context.set(&edge_first).is_ok());
        let shifted = source.snapshots().get();
        assert_eq!(shifted.total_count, 3);
        assert_eq!(shifted.entries[0].0, article_first.id());
        assert!(context.del(&edge_first).is_ok());
        let restored = source.snapshots().get();
        assert_eq!(restored.total_count, 2);
        assert_eq!(restored.entries[0].0, visible_article_update.id());

        source.set_window(Some(crate::wire::QueryWindow {
            offset: 1,
            limit: 1,
        }));
        let second_page = source.snapshots().get();
        assert_eq!(second_page.entries.len(), 1);
        assert_eq!(second_page.entries[0].0, article_b.id());
        assert!(
            second_page.entries[0]
                .1
                .as_any()
                .downcast_ref::<Article>()
                .is_some_and(|article| article.title.as_ref() == "B updated")
        );
    }

    #[test]
    fn generated_many_endpoint_queries_share_one_live_routed_watch() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tags = [
            Tag {
                name: "many-a".into(),
                id: TagId::from("tag-many-a"),
            },
            Tag {
                name: "many-b".into(),
                id: TagId::from("tag-many-b"),
            },
            Tag {
                name: "many-other".into(),
                id: TagId::from("tag-many-other"),
            },
        ];
        let articles = [
            Article {
                title: "many-a".into(),
                id: ArticleId::from("article-many-a"),
            },
            Article {
                title: "many-b".into(),
                id: ArticleId::from("article-many-b"),
            },
            Article {
                title: "many-c".into(),
                id: ArticleId::from("article-many-c"),
            },
        ];
        assert!(context.batch_set(&tags).is_ok());
        assert!(context.batch_set(&articles).is_ok());
        let edges = [
            ForwardIndexedAssignment {
                tag_id: tags[0].id.clone(),
                article_id: articles[0].id.clone(),
                id: ForwardIndexedAssignmentId::from("edge-many-a"),
            },
            ForwardIndexedAssignment {
                tag_id: tags[1].id.clone(),
                article_id: articles[1].id.clone(),
                id: ForwardIndexedAssignmentId::from("edge-many-b"),
            },
            ForwardIndexedAssignment {
                tag_id: tags[2].id.clone(),
                article_id: articles[2].id.clone(),
                id: ForwardIndexedAssignmentId::from("edge-many-other"),
            },
        ];
        assert!(context.batch_set(&edges).is_ok());

        let watched = context
            .edges::<ForwardIndexedAssignment>()
            .watch_from_many(&[tags[0].id.clone(), tags[1].id.clone(), tags[0].id.clone()])
            .expect("many-endpoint watch");
        let graph = context.graph_index().expect("graph index");
        assert_eq!(watched.snapshot().len(), 2);
        assert_eq!(graph.routed_watch_subscriptions(), 1);

        // Moving one edge between two selected endpoints routes through both
        // keys, but one logical subscription receives the batch only once.
        let callbacks = graph.routed_watch_callbacks();
        assert!(
            context
                .set(&ForwardIndexedAssignment {
                    tag_id: tags[1].id.clone(),
                    ..edges[0].clone()
                })
                .is_ok()
        );
        assert_eq!(graph.routed_watch_callbacks(), callbacks + 1);
        assert_eq!(watched.snapshot().len(), 2);

        let demand_watched = context
            .edges::<ForwardIndexedAssignment>()
            .watch_to_many(&[articles[0].id.clone(), articles[1].id.clone()])
            .expect("many demand-endpoint watch");
        assert_eq!(demand_watched.snapshot().len(), 2);

        let window_request = Arc::new(crate::request::RequestContext::from_client(
            "graph-many-window-query".into(),
            "graph-many-window-client".into(),
            context.host_id,
        ));
        let window_query: Arc<dyn crate::query::AnyQuery> =
            Arc::new(crate::query::QueryRequest::with_tx(
                forward_indexed_edge::ForwardIndexedAssignmentGraphFromMany::new(vec![
                    tags[0].id.clone(),
                    tags[1].id.clone(),
                    tags[0].id.clone(),
                ]),
                window_request.tx.clone(),
            ));
        let windowed = <forward_indexed_edge::ForwardIndexedAssignmentGraphFromMany as super::GraphWindowQueryFactory>::window_cell_factory(
            window_query,
            context.registry.clone(),
            window_request,
            Arc::new(context.clone()),
            crate::wire::QueryWindow { offset: 1, limit: 1 },
        )
        .expect("many window factory")
        .expect("eager many window pushdown");
        let page = windowed.snapshots().get();
        assert_eq!(page.total_count, 2);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].0.as_ref(), "edge-many-b");
        windowed.set_window(Some(crate::wire::QueryWindow {
            offset: 0,
            limit: 1,
        }));
        assert_eq!(
            windowed.snapshots().get().entries[0].0.as_ref(),
            "edge-many-a"
        );

        let demand_window_request = Arc::new(crate::request::RequestContext::from_client(
            "graph-many-demand-window-query".into(),
            "graph-many-demand-window-client".into(),
            context.host_id,
        ));
        let demand_window_query: Arc<dyn crate::query::AnyQuery> =
            Arc::new(crate::query::QueryRequest::with_tx(
                forward_indexed_edge::ForwardIndexedAssignmentGraphToMany::new(vec![
                    articles[0].id.clone(),
                ]),
                demand_window_request.tx.clone(),
            ));
        let demand_windowed = <forward_indexed_edge::ForwardIndexedAssignmentGraphToMany as super::GraphWindowQueryFactory>::window_cell_factory(
            demand_window_query,
            context.registry.clone(),
            demand_window_request,
            Arc::new(context.clone()),
            crate::wire::QueryWindow { offset: 0, limit: 1 },
        )
        .expect("many demand window fallback");
        assert!(demand_windowed.is_none());

        let related = context.query_map_by_str(
            ForwardIndexedAssignmentGraphTargetsFromMany::new(vec![
                tags[0].id.clone(),
                tags[1].id.clone(),
            ]),
            Arc::new(crate::request::RequestContext::from_client(
                Uuid::new_v4().to_string().into(),
                "graph-many-related-test".into(),
                context.host_id,
            )),
        );
        assert_eq!(related.snapshot().len(), 2);
        assert!(related.get_value(&articles[0].id()).is_some());
        assert!(related.get_value(&articles[1].id()).is_some());
        assert!(related.get_value(&articles[2].id()).is_none());

        let sources = context.query_map_by_str(
            forward_indexed_edge::ForwardIndexedAssignmentGraphSourcesToMany::new(vec![
                articles[0].id.clone(),
                articles[1].id.clone(),
            ]),
            Arc::new(crate::request::RequestContext::from_client(
                Uuid::new_v4().to_string().into(),
                "graph-many-sources-test".into(),
                context.host_id,
            )),
        );
        assert_eq!(sources.snapshot().len(), 1);
        assert!(sources.get_value(&tags[1].id()).is_some());
    }

    #[test]
    fn generated_graph_client_helpers_preserve_endpoint_and_item_types() {
        let from: fn(&MykoClient, &TagId) -> QueryMapWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_from::<ForwardIndexedAssignment>;
        let from_many: fn(&MykoClient, &[TagId]) -> QueryMapWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_from_many::<ForwardIndexedAssignment>;
        let to: fn(&MykoClient, &ArticleId) -> QueryMapWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_to::<ForwardIndexedAssignment>;
        let to_many: fn(&MykoClient, &[ArticleId]) -> QueryMapWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_to_many::<ForwardIndexedAssignment>;
        let targets_from: fn(&MykoClient, &TagId) -> QueryMapWatch<Article> =
            MykoClient::watch_graph_targets_from::<ForwardIndexedAssignment>;
        let targets_from_many: fn(&MykoClient, &[TagId]) -> QueryMapWatch<Article> =
            MykoClient::watch_graph_targets_from_many::<ForwardIndexedAssignment>;
        let sources_to: fn(&MykoClient, &ArticleId) -> QueryMapWatch<Tag> =
            MykoClient::watch_graph_sources_to::<ForwardIndexedAssignment>;
        let sources_to_many: fn(&MykoClient, &[ArticleId]) -> QueryMapWatch<Tag> =
            MykoClient::watch_graph_sources_to_many::<ForwardIndexedAssignment>;
        let neighbors: fn(&MykoClient, &ArticleId) -> QueryMapWatch<Article> =
            MykoClient::watch_graph_neighbors::<ArticleLink>;
        let between: fn(
            &MykoClient,
            &TagId,
            &ArticleId,
        ) -> QueryMapWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_between::<ForwardIndexedAssignment>;
        let from_windowed: fn(
            &MykoClient,
            &TagId,
            crate::wire::QueryWindow,
        )
            -> crate::client::WindowedQueryWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_from_windowed::<ForwardIndexedAssignment>;
        let from_many_windowed: fn(
            &MykoClient,
            &[TagId],
            crate::wire::QueryWindow,
        )
            -> crate::client::WindowedQueryWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_from_many_windowed::<ForwardIndexedAssignment>;
        let to_windowed: fn(
            &MykoClient,
            &ArticleId,
            crate::wire::QueryWindow,
        )
            -> crate::client::WindowedQueryWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_to_windowed::<ForwardIndexedAssignment>;
        let to_many_windowed: fn(
            &MykoClient,
            &[ArticleId],
            crate::wire::QueryWindow,
        )
            -> crate::client::WindowedQueryWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_to_many_windowed::<ForwardIndexedAssignment>;
        let between_windowed: fn(
            &MykoClient,
            &TagId,
            &ArticleId,
            crate::wire::QueryWindow,
        )
            -> crate::client::WindowedQueryWatch<ForwardIndexedAssignment> =
            MykoClient::watch_graph_between_windowed::<ForwardIndexedAssignment>;
        let targets_from_windowed: fn(
            &MykoClient,
            &TagId,
            crate::wire::QueryWindow,
        ) -> crate::client::WindowedQueryWatch<Article> =
            MykoClient::watch_graph_targets_from_windowed::<ForwardIndexedAssignment>;
        let sources_to_windowed: fn(
            &MykoClient,
            &ArticleId,
            crate::wire::QueryWindow,
        ) -> crate::client::WindowedQueryWatch<Tag> =
            MykoClient::watch_graph_sources_to_windowed::<ForwardIndexedAssignment>;
        let neighbors_windowed: fn(
            &MykoClient,
            &ArticleId,
            crate::wire::QueryWindow,
        ) -> crate::client::WindowedQueryWatch<Article> =
            MykoClient::watch_graph_neighbors_windowed::<ArticleLink>;
        let count_from: fn(
            &MykoClient,
            &TagId,
        ) -> hyphae::Cell<Option<usize>, hyphae::CellImmutable> =
            MykoClient::watch_graph_count_from::<ForwardIndexedAssignment>;
        let count_to: fn(
            &MykoClient,
            &ArticleId,
        ) -> hyphae::Cell<Option<usize>, hyphae::CellImmutable> =
            MykoClient::watch_graph_count_to::<ForwardIndexedAssignment>;
        let count_between: fn(
            &MykoClient,
            &TagId,
            &ArticleId,
        ) -> hyphae::Cell<Option<usize>, hyphae::CellImmutable> =
            MykoClient::watch_graph_count_between::<ForwardIndexedAssignment>;
        let exists_between: fn(
            &MykoClient,
            &TagId,
            &ArticleId,
        ) -> hyphae::Cell<Option<bool>, hyphae::CellImmutable> =
            MykoClient::watch_graph_exists_between::<ForwardIndexedAssignment>;
        let traverse_from: fn(
            &MykoClient,
            &TagId,
            TraversalReportOptions,
        )
            -> hyphae::Cell<Option<TraversalResult>, hyphae::CellImmutable> =
            MykoClient::watch_graph_traverse_from::<ForwardIndexedAssignment>;
        let traverse_to: fn(
            &MykoClient,
            &ArticleId,
            TraversalReportOptions,
        )
            -> hyphae::Cell<Option<TraversalResult>, hyphae::CellImmutable> =
            MykoClient::watch_graph_traverse_to::<ForwardIndexedAssignment>;
        let generated_from: ForwardIndexedAssignmentGraphTraverseFrom =
            <ForwardIndexedAssignment as GraphClientTraversals>::traverse_from_report(
                &TagId::from("tag"),
                TraversalReportOptions {
                    direction: Direction::Forward,
                    max_depth: 2,
                    max_nodes: 64,
                    max_edges: Some(256),
                    include_edges: false,
                    scope: None,
                },
            );
        let generated_to: ForwardIndexedAssignmentGraphTraverseTo =
            <ForwardIndexedAssignment as GraphClientTraversals>::traverse_to_report(
                &ArticleId::from("article"),
                TraversalReportOptions {
                    direction: Direction::Reverse,
                    max_depth: 2,
                    max_nodes: 64,
                    max_edges: None,
                    include_edges: true,
                    scope: None,
                },
            );
        std::hint::black_box((
            from,
            from_many,
            to,
            to_many,
            targets_from,
            targets_from_many,
            sources_to,
            sources_to_many,
            neighbors,
            between,
            traverse_from,
            traverse_to,
            generated_from,
            generated_to,
            from_windowed,
            from_many_windowed,
            to_windowed,
            to_many_windowed,
            between_windowed,
            targets_from_windowed,
            sources_to_windowed,
            neighbors_windowed,
            count_from,
            count_to,
            count_between,
            exists_between,
        ));
    }

    #[test]
    fn generated_graph_aggregates_track_canonical_endpoint_changes() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "aggregate".into(),
            id: TagId::from("tag-aggregate"),
        };
        let other_tag = Tag {
            name: "aggregate-other".into(),
            id: TagId::from("tag-aggregate-other"),
        };
        let article = Article {
            title: "Aggregate report".into(),
            id: ArticleId::from("article-aggregate"),
        };
        let edge = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: article.id.clone(),
            id: ForwardIndexedAssignmentId::from("aggregate-edge"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&other_tag).is_ok());
        assert!(context.set(&article).is_ok());
        assert!(context.set(&edge).is_ok());

        let request = || {
            Arc::new(crate::request::RequestContext::from_client(
                Uuid::new_v4().to_string().into(),
                "graph-aggregate-test".into(),
                context.host_id,
            ))
        };
        let count_from = context.report(
            ForwardIndexedAssignmentGraphCountFrom {
                endpoint: tag.id.clone(),
            },
            request(),
        );
        let count_to = context.report(
            ForwardIndexedAssignmentGraphCountTo {
                endpoint: article.id.clone(),
            },
            request(),
        );
        let count_between = context.report(
            ForwardIndexedAssignmentGraphCountBetween {
                a: tag.id.clone(),
                b: article.id.clone(),
            },
            request(),
        );
        let exists_between = context.report(
            ForwardIndexedAssignmentGraphExistsBetween {
                a: tag.id.clone(),
                b: article.id.clone(),
            },
            request(),
        );
        assert_eq!(*count_from.get(), 1);
        assert_eq!(*count_to.get(), 1);
        assert_eq!(*count_between.get(), 1);
        assert!(*exists_between.get());

        let moved = ForwardIndexedAssignment {
            tag_id: other_tag.id.clone(),
            ..edge.clone()
        };
        assert!(context.set(&moved).is_ok());
        assert_eq!(*count_from.get(), 0);
        assert_eq!(*count_to.get(), 1);
        assert_eq!(*count_between.get(), 0);
        assert!(!*exists_between.get());

        assert!(context.del(&moved).is_ok());
        assert_eq!(*count_to.get(), 0);
    }

    #[test]
    fn generated_graph_traversal_reports_are_bounded_and_live() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "traversal-report".into(),
            id: TagId::from("tag-traversal-report"),
        };
        let article = Article {
            title: "Traversal report".into(),
            id: ArticleId::from("article-traversal-report"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article).is_ok());

        let request = Arc::new(crate::request::RequestContext::from_client(
            Uuid::new_v4().to_string().into(),
            "graph-traversal-report-test".into(),
            context.host_id,
        ));
        let report = context.report(
            ForwardIndexedAssignmentGraphTraverseFrom {
                start: tag.id.clone(),
                direction: Direction::Forward,
                max_depth: 1,
                max_nodes: 8,
                max_edges: Some(8),
                include_edges: false,
                scope: None,
            },
            request,
        );
        assert!(report.get().nodes.is_empty());

        let edge = ForwardIndexedAssignment {
            tag_id: tag.id.clone(),
            article_id: article.id.clone(),
            id: ForwardIndexedAssignmentId::from("traversal-report-edge"),
        };
        assert!(context.set(&edge).is_ok());
        assert_eq!(report.get().nodes, vec![EntityRef::from(&article)]);
        assert!(report.get().edge_ids.is_empty());
        assert!(!report.get().truncated);

        assert!(context.del(&edge).is_ok());
        assert!(report.get().nodes.is_empty());
    }

    #[test]
    fn generated_graph_traversal_reports_preserve_typed_scope_values() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let scope = GraphScope {
            name: "included".to_string(),
            id: GraphScopeId::from("scope-included"),
        };
        let other_scope = GraphScope {
            name: "excluded".to_string(),
            id: GraphScopeId::from("scope-excluded"),
        };
        let tag = Tag {
            name: "scoped-traversal-report".into(),
            id: TagId::from("tag-scoped-traversal-report"),
        };
        let included = Article {
            title: "Included".into(),
            id: ArticleId::from("article-scoped-included"),
        };
        let excluded = Article {
            title: "Excluded".into(),
            id: ArticleId::from("article-scoped-excluded"),
        };
        assert!(context.set(&scope).is_ok());
        assert!(context.set(&other_scope).is_ok());
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&included).is_ok());
        assert!(context.set(&excluded).is_ok());
        assert!(
            context
                .set(&ScopedTagAssignment {
                    scope_id: scope.id.clone(),
                    tag_id: tag.id.clone(),
                    article_id: included.id.clone(),
                    id: ScopedTagAssignmentId::from("scoped-included-edge"),
                })
                .is_ok()
        );
        assert!(
            context
                .set(&ScopedTagAssignment {
                    scope_id: other_scope.id.clone(),
                    tag_id: tag.id.clone(),
                    article_id: excluded.id.clone(),
                    id: ScopedTagAssignmentId::from("scoped-excluded-edge"),
                })
                .is_ok()
        );

        let request = Arc::new(crate::request::RequestContext::from_client(
            Uuid::new_v4().to_string().into(),
            "graph-scoped-traversal-report-test".into(),
            context.host_id,
        ));
        let report = context.report(
            ScopedTagAssignmentGraphTraverseFrom {
                start: tag.id,
                direction: Direction::Forward,
                max_depth: 1,
                max_nodes: 8,
                max_edges: Some(8),
                include_edges: false,
                scope: Some(serde_json::json!(scope.id)),
            },
            request,
        );
        assert_eq!(report.get().nodes, vec![EntityRef::from(&included)]);
    }

    #[test]
    fn generated_graph_mutations_are_authoritative_and_idempotent() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "mutations".into(),
            id: TagId::from("tag-mutations"),
        };
        let article = Article {
            title: "Mutation helpers".into(),
            id: ArticleId::from("article-mutations"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article).is_ok());

        let command_context = |command_id: &str| {
            let request = Arc::new(crate::request::RequestContext::from_client(
                Uuid::new_v4().to_string().into(),
                "graph-mutation-test".into(),
                context.host_id,
            ));
            CommandContext::new(command_id.into(), request, Arc::new(context.clone()))
        };
        let edge = TagAssignment {
            tag_id: tag.id.clone(),
            target: EntityRef::from(&article),
            id: TagAssignmentId::from("edge-mutations"),
        };
        ConnectTagAssignment { edge: edge.clone() }
            .execute(command_context("ConnectTagAssignment"))
            .expect("connect edge");

        let competing = TagAssignment {
            id: TagAssignmentId::from("edge-competing"),
            ..edge.clone()
        };
        let ensured = EnsureTagAssignment { edge: competing }
            .execute(command_context("EnsureTagAssignment"))
            .expect("ensure existing edge");
        assert_eq!(ensured.id, edge.id);
        assert!(!ensured.created);
        assert_eq!(
            context
                .edges::<TagAssignment>()
                .count_between(&tag.id, &EntityRef::from(&article))
                .expect("count unique pair"),
            1
        );

        let concurrent_tag = Tag {
            name: "concurrent mutations".into(),
            id: TagId::from("tag-mutations-concurrent"),
        };
        let concurrent_article = Article {
            title: "Concurrent mutation helpers".into(),
            id: ArticleId::from("article-mutations-concurrent"),
        };
        assert!(context.set(&concurrent_tag).is_ok());
        assert!(context.set(&concurrent_article).is_ok());
        let context = Arc::new(context);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        // Both workers must reach the barrier before either handle is joined.
        #[allow(clippy::needless_collect)]
        let joins = (0..2)
            .map(|writer| {
                let context = context.clone();
                let barrier = barrier.clone();
                let tag_id = concurrent_tag.id.clone();
                let target = EntityRef::from(&concurrent_article);
                std::thread::spawn(move || {
                    let request = Arc::new(crate::request::RequestContext::from_client(
                        Uuid::new_v4().to_string().into(),
                        format!("graph-ensure-writer-{writer}").into(),
                        context.host_id,
                    ));
                    let command_context =
                        CommandContext::new("EnsureTagAssignment".into(), request, context.clone());
                    barrier.wait();
                    EnsureTagAssignment {
                        edge: TagAssignment {
                            tag_id,
                            target,
                            id: TagAssignmentId::from(format!("ensure-winner-{writer}")),
                        },
                    }
                    .execute(command_context)
                    .expect("concurrent ensure")
                })
            })
            .collect::<Vec<_>>();
        let results = joins
            .into_iter()
            .map(|join| join.join().expect("ensure writer"))
            .collect::<Vec<_>>();
        assert_eq!(results[0].id, results[1].id);
        assert_eq!(results.iter().filter(|result| result.created).count(), 1);
        assert_eq!(
            context
                .edges::<TagAssignment>()
                .count_between(&concurrent_tag.id, &EntityRef::from(&concurrent_article))
                .expect("count concurrently ensured pair"),
            1
        );
    }

    #[test]
    fn generated_endpoint_sync_is_atomic_minimal_and_allows_unique_replacement() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "sync".into(),
            id: TagId::from("tag-sync"),
        };
        let articles = (0..3)
            .map(|index| Article {
                title: format!("Sync {index}").into(),
                id: ArticleId::from(format!("article-sync-{index}")),
            })
            .collect::<Vec<_>>();
        assert!(context.set(&tag).is_ok());
        for article in &articles {
            assert!(context.set(article).is_ok());
        }
        let retained = TagAssignment {
            tag_id: tag.id.clone(),
            target: EntityRef::from(&articles[0]),
            id: TagAssignmentId::from("edge-sync-retained"),
        };
        let replaced = TagAssignment {
            tag_id: tag.id.clone(),
            target: EntityRef::from(&articles[1]),
            id: TagAssignmentId::from("edge-sync-old"),
        };
        assert!(
            context
                .batch_set(&[retained.clone(), replaced.clone()])
                .is_ok()
        );

        let watched = context
            .edges::<TagAssignment>()
            .watch_from(&tag.id)
            .expect("watch endpoint");
        let diffs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = diffs.clone();
        let _guard = watched.subscribe_diffs(move |diff| {
            captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(diff.clone());
        });
        diffs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        let replacement = TagAssignment {
            id: TagAssignmentId::from("edge-sync-new"),
            ..replaced
        };
        let inserted = TagAssignment {
            tag_id: tag.id.clone(),
            target: EntityRef::from(&articles[2]),
            id: TagAssignmentId::from("edge-sync-inserted"),
        };
        let request = Arc::new(crate::request::RequestContext::from_client(
            Uuid::new_v4().to_string().into(),
            "graph-sync-test".into(),
            context.host_id,
        ));
        let result = SyncTagAssignmentsFrom {
            endpoint: tag.id.clone(),
            scope: None,
            edges: vec![retained.clone(), replacement.clone(), inserted.clone()],
        }
        .execute(CommandContext::new(
            "SyncTagAssignmentsFrom".into(),
            request,
            Arc::new(context.clone()),
        ))
        .expect("sync endpoint");
        assert_eq!(
            result,
            GraphSyncResult {
                inserted: 2,
                updated: 0,
                deleted: 1,
                unchanged: 1,
            }
        );
        assert_eq!(watched.snapshot().len(), 3);
        let diffs = diffs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(diffs.len(), 1, "one final-state reactive notification");
        assert!(matches!(
            diffs.first(),
            Some(hyphae::MapDiff::Batch { changes }) if changes.len() == 3
        ));
    }

    #[test]
    fn command_context_mixed_replace_emits_one_final_state_batch_per_entity_type() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let old_article = Article {
            title: "Old article".into(),
            id: ArticleId::from("mixed-replace-article-update"),
        };
        let removed_article = Article {
            title: "Removed article".into(),
            id: ArticleId::from("mixed-replace-article-remove"),
        };
        let old_tag = Tag {
            name: "old tag".into(),
            id: TagId::from("mixed-replace-tag-update"),
        };
        let removed_tag = Tag {
            name: "removed tag".into(),
            id: TagId::from("mixed-replace-tag-remove"),
        };
        for article in [&old_article, &removed_article] {
            assert!(context.set(article).is_ok());
        }
        for tag in [&old_tag, &removed_tag] {
            assert!(context.set(tag).is_ok());
        }

        let article_store = context.registry.get_or_create(Article::ENTITY_NAME_STATIC);
        let article_batches = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_article_batches = article_batches.clone();
        let _article_guard = article_store.subscribe_diffs(move |diff| {
            captured_article_batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(match diff {
                    hyphae::MapDiff::Batch { changes } => Some(changes.len()),
                    _ => None,
                });
        });
        article_batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        let tag_store = context.registry.get_or_create(Tag::ENTITY_NAME_STATIC);
        let tag_batches = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_tag_batches = tag_batches.clone();
        let _tag_guard = tag_store.subscribe_diffs(move |diff| {
            captured_tag_batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(match diff {
                    hyphae::MapDiff::Batch { changes } => Some(changes.len()),
                    _ => None,
                });
        });
        tag_batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        let updated_article = Article {
            title: "Updated article".into(),
            ..old_article.clone()
        };
        let updated_tag = Tag {
            name: "updated tag".into(),
            ..old_tag.clone()
        };
        command_context(&context, "MixedReplace")
            .emit_replace_any_batch(
                vec![erased(updated_article.clone()), erased(updated_tag.clone())],
                vec![erased(removed_article.clone()), erased(removed_tag.clone())],
            )
            .expect("mixed replacement");

        assert!(
            article_store
                .get_value(&updated_article.id())
                .is_some_and(|item| item.equals(&updated_article))
        );
        assert!(article_store.get_value(&removed_article.id()).is_none());
        assert!(
            tag_store
                .get_value(&updated_tag.id())
                .is_some_and(|item| item.equals(&updated_tag))
        );
        assert!(tag_store.get_value(&removed_tag.id()).is_none());
        assert_eq!(
            *article_batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![Some(2)]
        );
        assert_eq!(
            *tag_batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![Some(2)]
        );
    }

    #[test]
    fn command_context_mixed_replace_rejects_overlapping_entity() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let article = Article {
            title: "Original".into(),
            id: ArticleId::from("mixed-replace-overlap"),
        };
        assert!(context.set(&article).is_ok());
        let article_store = context.registry.get_or_create(Article::ENTITY_NAME_STATIC);
        let diffs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_diffs = diffs.clone();
        let _guard = article_store.subscribe_diffs(move |diff| {
            captured_diffs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("{diff:?}"));
        });
        diffs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let updated = Article {
            title: "Updated".into(),
            ..article.clone()
        };

        let error = command_context(&context, "OverlappingMixedReplace")
            .emit_replace_any_batch(vec![erased(updated)], vec![erased(article.clone())])
            .expect_err("overlapping replacement rejected");

        assert!(error.message.contains("same entity ID more than once"));
        assert!(
            article_store
                .get_value(&article.id())
                .is_some_and(|item| item.equals(&article))
        );
        assert!(
            diffs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn command_context_mixed_replace_preserves_state_on_validation_error() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "existing tag".into(),
            id: TagId::from("mixed-replace-validation-source"),
        };
        let article = Article {
            title: "Keep after validation error".into(),
            id: ArticleId::from("mixed-replace-validation-article"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article).is_ok());
        let inserted_tag = Tag {
            name: "must not be inserted".into(),
            id: TagId::from("mixed-replace-validation-insert"),
        };
        let invalid_edge = TagAssignment {
            tag_id: tag.id.clone(),
            target: EntityRef::from(&tag),
            id: TagAssignmentId::from("mixed-replace-validation-edge"),
        };

        let error = command_context(&context, "InvalidMixedReplace")
            .emit_replace_any_batch(
                vec![erased(inserted_tag.clone()), erased(invalid_edge.clone())],
                vec![erased(article.clone())],
            )
            .expect_err("invalid graph replacement rejected");

        assert!(error.message.contains("rejects entity type Tag"));
        assert!(
            context
                .registry
                .get(Article::ENTITY_NAME_STATIC)
                .is_some_and(|store| store.get_value(&article.id()).is_some())
        );
        assert!(
            context
                .registry
                .get(Tag::ENTITY_NAME_STATIC)
                .is_some_and(|store| store.get_value(&inserted_tag.id()).is_none())
        );
        assert!(
            context
                .registry
                .get(TagAssignment::ENTITY_NAME_STATIC)
                .is_none_or(|store| store.get_value(&invalid_edge.id()).is_none())
        );
    }

    #[test]
    fn generated_endpoint_sync_isolated_by_scope() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "scoped sync".into(),
            id: TagId::from("tag-scoped-sync"),
        };
        let article = Article {
            title: "Scoped sync".into(),
            id: ArticleId::from("article-scoped-sync"),
        };
        let scopes = [
            GraphScope {
                name: "a".into(),
                id: GraphScopeId::from("scope-sync-a"),
            },
            GraphScope {
                name: "b".into(),
                id: GraphScopeId::from("scope-sync-b"),
            },
        ];
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article).is_ok());
        for scope in &scopes {
            assert!(context.set(scope).is_ok());
        }
        let edges = scopes
            .iter()
            .enumerate()
            .map(|(index, scope)| ScopedTagAssignment {
                scope_id: scope.id.clone(),
                tag_id: tag.id.clone(),
                article_id: article.id.clone(),
                id: ScopedTagAssignmentId::from(format!("scoped-sync-edge-{index}")),
            })
            .collect::<Vec<_>>();
        assert!(context.batch_set(&edges).is_ok());
        let request = Arc::new(crate::request::RequestContext::from_client(
            Uuid::new_v4().to_string().into(),
            "graph-scoped-sync-test".into(),
            context.host_id,
        ));
        let result = SyncScopedTagAssignmentsFrom {
            endpoint: tag.id.clone(),
            scope: Some(serde_json::json!(scopes[0].id)),
            edges: Vec::new(),
        }
        .execute(CommandContext::new(
            "SyncScopedTagAssignmentsFrom".into(),
            request,
            Arc::new(context.clone()),
        ))
        .expect("sync one scope");
        assert_eq!(result.deleted, 1);
        assert_eq!(
            context
                .edges::<ScopedTagAssignment>()
                .from(&tag.id)
                .expect("remaining scoped edge"),
            vec![Arc::new(edges[1].clone())]
        );
    }

    #[test]
    fn edge_extraction_preserves_the_ordinary_item_shape() {
        let edge_item = TagAssignment {
            tag_id: TagId::from("tag-1"),
            target: EntityRef::new("Article", "article-1"),
            id: TagAssignmentId::from("assignment-1"),
        };
        let registration = GraphSchemaCatalog::collect("myko")
            .edges
            .into_iter()
            .find(|entry| entry.edge_type == "TagAssignment")
            .expect("TagAssignment graph registration");

        let endpoints = (registration.extract)(&edge_item).expect("typed endpoint extraction");
        assert_eq!(endpoints.a.entity, EntityRef::new("Tag", "tag-1"));
        assert_eq!(endpoints.b.entity, EntityRef::new("Article", "article-1"));
        assert!(endpoints.a.qualifier.is_none());
        assert!(endpoints.b.qualifier.is_none());

        let value = serde_json::to_value(&edge_item).expect("serialize ordinary edge item");
        assert_eq!(value["id"], "assignment-1");
        assert_eq!(value["tagId"], "tag-1");
        assert_eq!(value["target"]["entityType"], "Article");
    }

    #[test]
    fn edge_ids_stay_inline_until_parallel_history_requires_a_set() {
        let first: Arc<str> = "edge-1".into();
        let second: Arc<str> = "edge-2".into();
        let mut ids = EdgeIds::One(first.clone());

        ids.insert(first.clone());
        assert_eq!(ids.ids(), vec![first.clone()]);
        ids.insert(second.clone());
        assert_eq!(ids.ids(), vec![first.clone(), second.clone()]);
        assert!(!ids.remove(&first));
        assert_eq!(ids.ids(), vec![second.clone()]);
        assert!(ids.remove(&second));
    }

    #[test]
    fn plan_telemetry_recommends_eager_after_repeated_large_scans() {
        let context = context();
        let graph = context.graph_index().expect("graph index");
        let counters = graph
            .plan_counters
            .get(&(TagAssignment::ENTITY_NAME_STATIC, EndPosition::A))
            .expect("demand-driven counters");
        counters.lookups.store(8, Ordering::Relaxed);
        counters.scanned_edges.store(10_000, Ordering::Relaxed);
        counters.returned_edges.store(80, Ordering::Relaxed);

        let telemetry = graph
            .plan_telemetry()
            .into_iter()
            .find(|entry| {
                entry.edge_type == TagAssignment::ENTITY_NAME_STATIC
                    && entry.position == EndPosition::A
            })
            .expect("telemetry entry");
        assert_eq!(telemetry.policy, AdjacencyPolicy::DemandDriven);
        assert!(telemetry.recommend_eager);
        assert!(telemetry.reason.contains("10000 edges"));
    }

    #[test]
    fn scoped_pair_projection_distinguishes_identical_endpoints() {
        let context = context();
        let tag = Tag {
            name: "scoped".into(),
            id: TagId::from("tag-scoped"),
        };
        let article = Article {
            title: "Scoped graph".into(),
            id: ArticleId::from("article-scoped"),
        };
        let scopes = [
            GraphScope {
                name: "one".to_string(),
                id: GraphScopeId::from("scope-1"),
            },
            GraphScope {
                name: "two".to_string(),
                id: GraphScopeId::from("scope-2"),
            },
        ];
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article).is_ok());
        assert!(context.batch_set(&scopes).is_ok());
        let assignments = [
            ScopedTagAssignment {
                scope_id: scopes[0].id.clone(),
                tag_id: tag.id.clone(),
                article_id: article.id.clone(),
                id: ScopedTagAssignmentId::from("scoped-edge-1"),
            },
            ScopedTagAssignment {
                scope_id: scopes[1].id.clone(),
                tag_id: tag.id.clone(),
                article_id: article.id.clone(),
                id: ScopedTagAssignmentId::from("scoped-edge-2"),
            },
        ];
        assert!(context.batch_set(&assignments).is_ok());

        let ensure_context = CommandContext::new(
            "EnsureScopedTagAssignment".into(),
            Arc::new(crate::request::RequestContext::from_client(
                Uuid::new_v4().to_string().into(),
                "scoped-graph-mutation-test".into(),
                context.host_id,
            )),
            Arc::new(context.clone()),
        );
        let ensured = EnsureScopedTagAssignment {
            edge: ScopedTagAssignment {
                id: ScopedTagAssignmentId::from("scoped-edge-competing"),
                ..assignments[0].clone()
            },
        }
        .execute(ensure_context)
        .expect("ensure within candidate scope");
        assert_eq!(ensured.id, assignments[0].id);
        assert!(!ensured.created);

        let query = context.edges::<ScopedTagAssignment>();
        assert_eq!(
            query
                .between(&tag.id, &article.id)
                .expect("all scopes")
                .len(),
            2
        );
        assert_eq!(
            query
                .between_id_in_scope(&scopes[0].id, &tag.id, &article.id)
                .expect("first scoped pair"),
            Some(assignments[0].id())
        );
        assert_eq!(
            query
                .count_between_in_scope(&scopes[1].id, &tag.id, &article.id)
                .expect("second scoped count"),
            1
        );
        assert!(
            query
                .exists_between_in_scope(&scopes[1].id, &tag.id, &article.id)
                .expect("second scoped existence")
        );
        assert!(
            !query
                .exists_between_in_scope(
                    &GraphScopeId::from("scope-missing"),
                    &tag.id,
                    &article.id,
                )
                .expect("missing scoped pair")
        );
    }

    #[test]
    fn graph_runtime_enforces_and_queries_registered_edges() {
        let _serial = crate::test_util::scheduler_test_serial();
        let context = context();
        let tag = Tag {
            name: "rust".into(),
            id: TagId::from("tag-1"),
        };
        let article = Article {
            title: "Graph design".into(),
            id: ArticleId::from("article-1"),
        };
        let moved_article = Article {
            title: "Moved edge".into(),
            id: ArticleId::from("article-2"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article).is_ok());
        assert!(context.set(&moved_article).is_ok());

        let assignment = TagAssignment {
            tag_id: tag.id.clone(),
            target: EntityRef::from(&article),
            id: TagAssignmentId::from("assignment-1"),
        };
        assert!(context.set(&assignment).is_ok());

        let query = context.edges::<TagAssignment>();
        assert_eq!(
            query.from_ids(&tag.id).expect("from IDs"),
            vec![assignment.id()]
        );
        assert_eq!(query.count_from(&tag.id).expect("from count"), 1);
        assert!(query.exists_from(&tag.id).expect("from existence"));
        assert_eq!(
            query
                .count_to(&EntityRef::from(&article))
                .expect("to count"),
            1
        );
        assert!(
            query
                .exists_to(&EntityRef::from(&article))
                .expect("to existence")
        );
        assert_eq!(
            query
                .between_ids(&tag.id, &EntityRef::from(&article))
                .expect("between IDs"),
            vec![assignment.id()]
        );
        assert_eq!(
            query
                .between_id(&tag.id, &EntityRef::from(&article))
                .expect("unique pair ID"),
            Some(assignment.id())
        );
        assert_eq!(
            query
                .count_between(&tag.id, &EntityRef::from(&article))
                .expect("between count"),
            1
        );
        assert!(
            query
                .exists_between(&tag.id, &EntityRef::from(&article))
                .expect("between existence")
        );
        assert_eq!(
            query
                .one_between(&tag.id, &EntityRef::from(&article))
                .expect("unique pair item"),
            Some(Arc::new(assignment.clone()))
        );

        let from = context
            .edges::<TagAssignment>()
            .from(&tag.id)
            .expect("from lookup");
        assert_eq!(from.as_slice(), &[Arc::new(assignment.clone())]);
        assert_eq!(
            context
                .edges::<TagAssignment>()
                .between(&tag.id, &EntityRef::from(&article))
                .expect("between lookup")
                .len(),
            1
        );

        let watched = context
            .edges::<TagAssignment>()
            .watch_to(&EntityRef::from(&article))
            .expect("watch target");
        assert_eq!(watched.snapshot().len(), 1);
        let watched_pair = query
            .watch_between(&tag.id, &EntityRef::from(&article))
            .expect("watch exact pair");
        let watched_pair_count = query
            .watch_count_between(&tag.id, &EntityRef::from(&article))
            .expect("watch exact pair count");
        let watched_moved_pair = query
            .watch_between(&tag.id, &EntityRef::from(&moved_article))
            .expect("watch destination pair");
        let watched_incident = context
            .graph_index()
            .expect("graph index")
            .watch_incident(
                TagAssignment::ENTITY_NAME_STATIC,
                &<ConcreteEndpoint<Tag> as EndpointSpec>::erase(&tag.id)
                    .expect("erase incident endpoint"),
            )
            .expect("watch incidence");
        assert_eq!(watched_pair.snapshot().len(), 1);
        assert_eq!(watched_pair_count.get(), 1);
        assert!(watched_moved_pair.snapshot().is_empty());
        assert_eq!(watched_incident.snapshot().len(), 1);
        let traversal = context
            .traverse::<TagAssignment>()
            .start(tag.id.clone())
            .max_depth(2)
            .max_nodes(10)
            .execute()
            .expect("bounded traversal");
        assert_eq!(traversal.nodes, vec![EntityRef::from(&article)]);
        assert_eq!(traversal.edge_ids, vec![assignment.id()]);
        assert_eq!(
            context
                .graph_index()
                .expect("graph index")
                .diagnostics()
                .adjacency_entries,
            0,
            "demand-driven edges do not allocate adjacency buckets"
        );
        assert_eq!(
            context
                .graph_index()
                .expect("graph index")
                .diagnostics()
                .pair_entries,
            1
        );

        let moved = TagAssignment {
            target: EntityRef::from(&moved_article),
            ..assignment.clone()
        };
        assert!(context.set(&moved).is_ok());
        assert!(watched.snapshot().is_empty());
        assert!(watched_pair.snapshot().is_empty());
        assert_eq!(watched_pair_count.get(), 0);
        assert_eq!(
            watched_moved_pair.snapshot(),
            vec![(moved.id(), Arc::new(moved.clone()))]
        );
        assert_eq!(watched_incident.snapshot().len(), 1);
        assert!(
            context
                .edges::<TagAssignment>()
                .between(&tag.id, &EntityRef::from(&article))
                .expect("old pair removed")
                .is_empty()
        );
        assert!(
            !context
                .edges::<TagAssignment>()
                .exists_between(&tag.id, &EntityRef::from(&article))
                .expect("old pair absence")
        );
        assert_eq!(
            context
                .edges::<TagAssignment>()
                .between(&tag.id, &EntityRef::from(&moved_article))
                .expect("new pair installed"),
            vec![Arc::new(moved.clone())]
        );

        let duplicate = TagAssignment {
            id: TagAssignmentId::from("assignment-2"),
            ..moved.clone()
        };
        let error = context.set(&duplicate).expect_err("unique pair rejected");
        assert!(error.message.contains("already occupied"));
        assert_eq!(
            context
                .graph_index()
                .expect("graph index")
                .diagnostics()
                .uniqueness_rejections,
            1
        );

        assert!(context.del(&tag).is_ok());
        assert!(
            context
                .edges::<TagAssignment>()
                .from(&tag.id)
                .expect("empty after delete")
                .is_empty()
        );
        assert!(watched.snapshot().is_empty());
        assert!(watched_moved_pair.snapshot().is_empty());
        assert!(watched_incident.snapshot().is_empty());
        assert!(
            context
                .registry
                .get("TagAssignment")
                .is_some_and(|store| store.snapshot().is_empty()),
            "endpoint deletion cascades the canonical edge item"
        );
        assert!(
            context
                .causal_diagnostics()
                .duplicate_transitions_suppressed
                >= 1,
            "belongs_to and graph cascades converge through exact-transition suppression"
        );
    }

    #[test]
    fn authoritative_edges_reject_missing_or_wrong_category_endpoints() {
        let context = context();
        let tag = Tag {
            name: "rust".into(),
            id: TagId::from("tag-1"),
        };
        assert!(context.set(&tag).is_ok());
        let missing = TagAssignment {
            tag_id: tag.id,
            target: EntityRef::new("Tag", "tag-1"),
            id: TagAssignmentId::from("assignment-invalid"),
        };
        let error = context
            .set(&missing)
            .expect_err("category mismatch rejected");
        assert!(error.message.contains("rejects entity type Tag"));
        assert!(
            context
                .registry
                .get("TagAssignment")
                .is_none_or(|store| store.snapshot().is_empty())
        );
    }

    #[test]
    fn observational_edge_mode_retains_invalid_authoritative_mutations() {
        let context = context();
        context
            .set_edge_apply_mode::<TagAssignment>(EdgeApplyMode::Observe)
            .expect("configure observational edge");
        let tag = Tag {
            name: "rust".into(),
            id: TagId::from("tag-observe"),
        };
        assert!(context.set(&tag).is_ok());
        let invalid = TagAssignment {
            tag_id: tag.id,
            target: EntityRef::new("Tag", "tag-observe"),
            id: TagAssignmentId::from("assignment-observe-invalid"),
        };

        assert!(context.set(&invalid).is_ok());
        assert_eq!(
            context
                .registry
                .get("TagAssignment")
                .map_or(0, |store| store.snapshot().len()),
            1
        );
        assert_eq!(
            context
                .graph_index()
                .expect("graph index")
                .diagnostics()
                .invalid_mutations,
            1
        );
    }

    #[test]
    fn unique_pairs_are_reserved_across_batches_and_concurrent_writers() {
        let context = Arc::new(context());
        let tag = Tag {
            name: "rust".into(),
            id: TagId::from("tag-concurrent"),
        };
        let article = Article {
            title: "Concurrency".into(),
            id: ArticleId::from("article-concurrent"),
        };
        assert!(context.set(&tag).is_ok());
        assert!(context.set(&article).is_ok());
        let first = TagAssignment {
            tag_id: tag.id.clone(),
            target: EntityRef::from(&article),
            id: TagAssignmentId::from("assignment-batch-a"),
        };
        let second = TagAssignment {
            id: TagAssignmentId::from("assignment-batch-b"),
            ..first.clone()
        };
        assert!(context.batch_set(&[first.clone(), second.clone()]).is_err());
        assert!(
            context
                .registry
                .get("TagAssignment")
                .is_none_or(|store| store.snapshot().is_empty())
        );

        let barrier = Arc::new(std::sync::Barrier::new(3));
        let mut joins = Vec::new();
        for edge in [first, second] {
            let context = context.clone();
            let barrier = barrier.clone();
            joins.push(std::thread::spawn(move || {
                barrier.wait();
                context.set(&edge).is_ok()
            }));
        }
        barrier.wait();
        let accepted = joins
            .into_iter()
            .map(|join| join.join().expect("writer thread"))
            .filter(|accepted| *accepted)
            .count();
        assert_eq!(accepted, 1);
        assert_eq!(
            context
                .registry
                .get("TagAssignment")
                .map_or(0, |store| store.snapshot().len()),
            1
        );
    }

    #[test]
    fn import_mode_retains_dangling_canonical_history_with_diagnostics() {
        let context = context();
        let applied = context
            .apply_events_immediate(vec![crate::wire::MEvent {
                item: serde_json::json!({
                    "id": "imported-dangling",
                    "tagId": "missing-tag",
                    "target": { "entityType": "Article", "id": "missing-article" }
                }),
                change_type: crate::wire::MEventType::SET,
                item_type: "TagAssignment".into(),
                created_at: "2026-08-14T00:00:00Z".into(),
                tx: "import-tx".into(),
                source_id: Some("history".into()),
            }])
            .expect("import retains canonical edge");
        assert_eq!(applied, 1);
        assert_eq!(
            context
                .registry
                .get("TagAssignment")
                .map_or(0, |store| store.snapshot().len()),
            1
        );
        assert_eq!(
            context
                .graph_index()
                .expect("graph index")
                .diagnostics()
                .invalid_mutations,
            1
        );
    }

    #[test]
    fn endpoint_delete_policies_restrict_or_retain_canonical_edges() {
        let restricted_context = context();
        let tag = Tag {
            name: "restricted".into(),
            id: TagId::from("tag-restricted"),
        };
        let article = Article {
            title: "Restricted".into(),
            id: ArticleId::from("article-restricted"),
        };
        assert!(restricted_context.set(&tag).is_ok());
        assert!(restricted_context.set(&article).is_ok());
        assert!(
            restricted_context
                .set(&RestrictedTagAssignment {
                    tag_id: tag.id.clone(),
                    target: EntityRef::from(&article),
                    id: RestrictedTagAssignmentId::from("restricted-edge"),
                })
                .is_ok()
        );
        let error = restricted_context
            .del(&tag)
            .expect_err("incident restrict edge blocks endpoint deletion");
        assert!(error.message.contains("cannot delete"));
        assert!(
            restricted_context
                .registry
                .get("Tag")
                .is_some_and(|store| store.get_value(&tag.id()).is_some())
        );
        assert!(restricted_context.del(&article).is_ok());
        assert!(
            restricted_context
                .registry
                .get("RestrictedTagAssignment")
                .is_some_and(|store| store.snapshot().is_empty()),
            "the eager B-role incidence cascades without scanning"
        );

        let retained_context = context();
        let retained_tag = Tag {
            name: "retained".into(),
            id: TagId::from("tag-retained"),
        };
        let retained_article = Article {
            title: "Retained".into(),
            id: ArticleId::from("article-retained"),
        };
        assert!(retained_context.set(&retained_tag).is_ok());
        assert!(retained_context.set(&retained_article).is_ok());
        let retained = RetainedTagAssignment {
            tag_id: retained_tag.id.clone(),
            target: EntityRef::from(&retained_article),
            id: RetainedTagAssignmentId::from("retained-edge"),
        };
        assert!(retained_context.set(&retained).is_ok());
        assert!(retained_context.del(&retained_tag).is_ok());
        assert_eq!(
            retained_context
                .edges::<RetainedTagAssignment>()
                .from(&retained_tag.id)
                .expect("dangling edge remains queryable"),
            vec![Arc::new(retained)]
        );
        assert!(retained_context.del(&retained_article).is_ok());
        assert!(
            retained_context
                .registry
                .get("RetainedTagAssignment")
                .is_some_and(|store| store.snapshot().is_empty()),
            "the demand-driven B-role policy retains its canonical scan fallback"
        );
    }
}
