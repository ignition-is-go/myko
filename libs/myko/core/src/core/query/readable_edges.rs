//! The read gate for graph edges.
//!
//! An unreadable node is indistinguishable from a missing one, so an edge is
//! visible only when both of its endpoints are readable, and the edge row
//! itself too when its type is protected. Ids, counts, existence checks,
//! watches and traversals all see visible edges only.

use std::{collections::HashMap, sync::Arc};

use super::{
    FilteredCellMap, ReadAccess,
    readable::{ReadableRows, Verdict, Watched, gate, stored_and},
    readable_row,
};
use crate::{
    graph::{EdgeRegistration, EntityRef, requirement_names},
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
    /// Every protected type an endpoint may name.
    nodes: Vec<&'static str>,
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
        Some(Self(Arc::new(Inner {
            edge,
            read: read.clone(),
            registry: registry.clone(),
            nodes: node_types,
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
    /// as they become readable or unreadable. An edge is judged against the
    /// access that holds after the whole step that changed it.
    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn watch(&self, edges: FilteredCellMap) -> FilteredCellMap {
        let inner = self.0.clone();
        let rows = |entity_type: &str| ReadableRows::new(entity_type, &inner.read, &inner.registry);
        let own = rows(inner.edge.edge_type);
        let nodes: HashMap<&'static str, ReadableRows> = inner
            .nodes
            .iter()
            .filter_map(|name| Some((*name, rows(name)?)))
            .collect();
        let watched = own
            .iter()
            .map(|rows| (rows, true))
            .chain(nodes.values().map(|rows| (rows, false)))
            .map(|(rows, own)| Watched {
                index: rows.index.clone(),
                own,
            })
            .collect();
        let registry = inner.registry.clone();
        gate(&edges, &registry, watched, move |id, edge| {
            let own = own
                .as_ref()
                .map_or(Verdict::Shown, |rows| rows.judge(id, edge));
            if own == Verdict::Hidden {
                return own;
            }
            let Ok(ends) = (inner.edge.extract)(edge.as_ref()) else {
                return Verdict::Hidden;
            };
            let ends_readable = || {
                [&ends.a.entity, &ends.b.entity].into_iter().all(|node| {
                    inner.read.filtering(&node.entity_type).is_none()
                        || nodes
                            .get(node.entity_type.as_ref())
                            .is_some_and(|rows| rows.allows_id(&node.id))
                })
            };
            let edge_type = inner.edge.edge_type;
            match stored_and(&inner.registry, edge_type, id, edge, ends_readable) {
                Verdict::Shown => own,
                other => other,
            }
        })
    }
}
