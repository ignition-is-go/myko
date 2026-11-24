use std::sync::Arc;

use hyphae::MapQuery;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::context::ViewBuildContext;
use crate::{
    cache::CacheKey, common::with_transaction::WithTransaction, request::RequestCacheScope,
    wire::WrappedView,
};

pub trait ViewId {
    fn view_id(&self) -> Arc<str>;
}

pub trait ViewIdStatic {
    fn view_id_static() -> Arc<str>;
}

pub trait ViewItemType {
    type Item: hyphae::traits::CellValue;
    fn view_item_type(&self) -> Arc<str>;
    fn view_item_type_static() -> Arc<str>;
}

pub struct ViewBuildArgs<TView: ViewItemType> {
    pub view: Arc<TView>,
    pub view_context: ViewBuildContext,
}

/// Build the reactive `CellMap` for a view.
///
/// # Ordering
///
/// Views are **sorted by their `CellMap` key** (the `id` field on each view item).
/// The wire protocol sorts items lexicographically by key before sending them
/// to clients. To control sort order, use a compound key like
/// `format!("{sort_field}\x1F{unique_id}")` where `\x1F` (Unit Separator) sorts
/// before all printable characters.
pub trait ViewHandler: ViewItemType + Sized {
    /// Select what `build_cell` may learn about its caller when another
    /// handler reads this view through the shared cache.
    ///
    /// The default shares one graph between all callers and withholds the
    /// caller, so reading the caller's session or client ID there is denied.
    /// Declare [`RequestCacheScope::PerPrincipal`] when the rows depend on the
    /// caller's identity or permissions, and [`RequestCacheScope::PerClient`]
    /// when they depend on the connection. A direct subscription is built per
    /// subscription and always receives the subscriber's own request.
    #[must_use]
    fn request_cache_scope() -> RequestCacheScope {
        RequestCacheScope::Shared
    }

    /// Build a reactive map plan for this view.
    ///
    /// Returns `impl MapQuery<Key = Arc<str>, Value = Arc<Self::Item>>` so impls can chain
    /// `inner_join`, `filter_map_entries`, `select_cell`, etc. without materializing
    /// intermediate `CellMap`s. The framework materializes once at the
    /// registration boundary. Concrete `TypedViewCellMap`/`CellMap` values
    /// still satisfy the bound via the blanket impl on `ReactiveMap`.
    ///
    /// Keep recognized join/projection chains unmaterialized through this
    /// boundary so Hyphae can retain its specialized and adaptive join-region
    /// runtimes. Closures in the returned plan must be deterministic,
    /// externally side-effect-free, and nonblocking; Hyphae may invoke them
    /// repeatedly or concurrently, with no stable order, count, or thread.
    #[must_use]
    #[allow(clippy::as_conversions, clippy::unreachable)]
    fn build_cell(
        _ctx: ViewBuildArgs<Self>,
    ) -> impl MapQuery<Key = Arc<str>, Value = Arc<Self::Item>>
    where
        Self: Send + Sync + 'static,
    {
        unreachable!("view handlers execute on the server")
            as super::cell::TypedViewCellMap<Self::Item>
    }

    /// Answer a live subscription from maps that already exist.
    ///
    /// Return `Some` to serve a websocket subscription with a read of shared
    /// maps, typically [`ErasedViewMap::switched`](super::cell::ErasedViewMap::switched)
    /// over a view read through `ctx.view_map_untyped`, so a subscriber costs
    /// no scheduled write per changed row. It must deliver the same rows that
    /// [`build_cell`](Self::build_cell) would. The default, `None`, materializes
    /// `build_cell` for the subscription. One-shot reads and `ctx.view` always
    /// use `build_cell`.
    #[must_use]
    fn subscribe(_ctx: &ViewBuildArgs<Self>) -> Option<super::cell::ErasedViewMap>
    where
        Self: Send + Sync + 'static,
    {
        None
    }
}

pub trait AnyView: WithTransaction + ViewId + std::fmt::Debug + Send + Sync + 'static {
    fn view_item_type(&self) -> Arc<str>;
    fn to_value(&self) -> Value;
}

impl From<&dyn AnyView> for WrappedView {
    fn from(view: &dyn AnyView) -> Self {
        Self {
            view: view.to_value(),
            view_id: view.view_id(),
            view_item_type: view.view_item_type(),
            window: None,
            sample_rate: None,
        }
    }
}

impl From<Arc<dyn AnyView>> for WrappedView {
    fn from(view: Arc<dyn AnyView>) -> Self {
        Self::from(view.as_ref())
    }
}

impl From<&Arc<dyn AnyView>> for WrappedView {
    fn from(view: &Arc<dyn AnyView>) -> Self {
        Self::from(view.as_ref())
    }
}

/// Trait bound bundle for view parameter types.
pub trait ViewParams:
    CacheKey
    + serde::Serialize
    + DeserializeOwned
    + Clone
    + Send
    + Sync
    + ViewId
    + ViewIdStatic
    + ViewItemType
    + ViewHandler
    + std::fmt::Debug
    + 'static
{
}

impl<T> ViewParams for T where
    T: serde::Serialize
        + CacheKey
        + DeserializeOwned
        + Clone
        + Send
        + Sync
        + ViewId
        + ViewIdStatic
        + ViewItemType
        + ViewHandler
        + std::fmt::Debug
        + 'static
{
}
