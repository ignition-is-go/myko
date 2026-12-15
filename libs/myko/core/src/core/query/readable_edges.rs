//! The read gate for graph edges.
//!
//! An unreadable node is indistinguishable from a missing one, so an edge is
//! visible only when both of its endpoints are readable, and the edge row
//! itself too when its type is protected. Ids, counts, existence checks,
//! watches and traversals all see visible edges only.

use std::{collections::HashMap, sync::Arc};

use hyphae::{CellImmutable, CellMap, MapExt, MapQuery, Materialize, SelectCellExt, join_vec};

use super::{FilteredCellMap, ReadAccess, readable, readable_row};
use crate::{
    graph::{EdgeRegistration, EntityRef, requirement_names},
    item::AnyItem,
    relationship::{AccessTree, RowLookup},
    store::StoreRegistry,
};

/// Which edges of one type a restricted caller sees.
#[derive(Clone)]
pub struct EdgeGate(Arc<Inner>);

struct Inner {
    edge: &'static EdgeRegistration,
    read: ReadAccess,
    registry: Arc<StoreRegistry>,
    /// Readable edge rows; the whole store when the edge type is not
    /// protected, so every live watch row has at least one gate part.
    edges: FilteredCellMap,
    /// Readable rows of every protected type an endpoint may name.
    nodes: HashMap<&'static str, FilteredCellMap>,
    none: FilteredCellMap,
}

impl EdgeGate {
    /// `None` when `read` sees every edge of `edge_type`: an unrestricted
    /// caller, or an edge type whose row and endpoints are never protected.
    #[must_use]
    pub fn new(edge_type: &str, read: &ReadAccess, registry: &Arc<StoreRegistry>) -> Option<Self> {
        read.partition()?;
        let edge = inventory::iter::<EdgeRegistration>
            .into_iter()
            .find(|registration| registration.edge_type == edge_type)?;
        let mut node_types = Vec::new();
        for endpoint in edge.endpoints {
            match requirement_names(&(endpoint.requirement)()) {
                Some(names) => node_types.extend(names),
                None => node_types.extend(AccessTree::registered().protected_types()),
            }
        }
        node_types.retain(|entity_type| read.filtering(entity_type).is_some());
        node_types.sort_unstable();
        node_types.dedup();
        if node_types.is_empty() && read.filtering(edge.edge_type).is_none() {
            return None;
        }
        let source =
            |entity_type: &str| registry.get_or_create(entity_type).as_ref().clone().lock();
        let nodes = node_types
            .into_iter()
            .map(|entity_type| {
                (
                    entity_type,
                    readable(source(entity_type), entity_type, read, registry),
                )
            })
            .collect();
        Some(Self(Arc::new(Inner {
            edge,
            read: read.clone(),
            registry: registry.clone(),
            edges: readable(source(edge.edge_type), edge.edge_type, read, registry),
            nodes,
            none: CellMap::new().lock(),
        })))
    }

    fn node_readable(&self, node: &EntityRef) -> bool {
        let Inner { read, registry, .. } = self.0.as_ref();
        read.filtering(&node.entity_type).is_none()
            || registry
                .row(&node.entity_type, &node.id)
                .is_some_and(|row| readable_row(row.as_ref(), read, registry.as_ref()))
    }

    /// Whether the edge `id` joining `a` and `b` is visible.
    #[must_use]
    pub fn allows_ends(&self, id: &str, a: &EntityRef, b: &EntityRef) -> bool {
        let Inner {
            edge,
            read,
            registry,
            ..
        } = self.0.as_ref();
        let row_readable = read.filtering(edge.edge_type).is_none()
            || registry
                .row(edge.edge_type, id)
                .is_some_and(|row| readable_row(row.as_ref(), read, registry.as_ref()));
        row_readable && self.node_readable(a) && self.node_readable(b)
    }

    /// Whether the stored edge `id` is visible. A missing edge is not.
    #[must_use]
    pub fn allows_id(&self, id: &str) -> bool {
        let Inner {
            edge,
            read,
            registry,
            ..
        } = self.0.as_ref();
        registry.row(edge.edge_type, id).is_some_and(|row| {
            readable_row(row.as_ref(), read, registry.as_ref())
                && (edge.extract)(row.as_ref()).is_ok_and(|ends| {
                    self.node_readable(&ends.a.entity) && self.node_readable(&ends.b.entity)
                })
        })
    }

    /// The visible ids of `ids`, order kept.
    #[must_use]
    pub fn retain(&self, mut ids: Vec<Arc<str>>) -> Vec<Arc<str>> {
        ids.retain(|id| self.allows_id(id));
        ids
    }

    /// `edges` restricted to visible edges, tracking endpoint and edge rows
    /// as they become readable or unreadable.
    #[must_use]
    pub fn watch(&self, edges: FilteredCellMap) -> FilteredCellMap {
        let gate = self.clone();
        edges
            .select_cell(move |id, edge| gate.visible(id, edge.as_ref()))
            .materialize()
    }

    fn visible(&self, id: &Arc<str>, edge: &dyn AnyItem) -> hyphae::Cell<bool, CellImmutable> {
        let inner = self.0.as_ref();
        let mut parts = vec![inner.edges.get(id).materialize()];
        match (inner.edge.extract)(edge) {
            Ok(ends) => {
                for node in [ends.a.entity, ends.b.entity] {
                    if inner.read.filtering(&node.entity_type).is_some() {
                        let rows = inner
                            .nodes
                            .get(node.entity_type.as_ref())
                            .unwrap_or(&inner.none);
                        parts.push(rows.get(&node.id).materialize());
                    }
                }
            }
            Err(_) => parts.push(inner.none.get(id).materialize()),
        }
        join_vec(parts)
            .map(|rows: &Vec<Option<Arc<dyn AnyItem>>>| rows.iter().all(Option::is_some))
            .materialize()
    }
}
