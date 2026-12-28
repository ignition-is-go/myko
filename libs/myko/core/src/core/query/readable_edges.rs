//! The read gate for graph edges.
//!
//! An unreadable node is indistinguishable from a missing one, so an edge is
//! visible only when both of its endpoints are readable, and the edge row
//! itself too when its type is protected. Ids, counts, existence checks,
//! watches and traversals all see visible edges only.

use std::sync::Arc;

use super::{
    FilteredCellMap, ReadAccess,
    readable::{Follows, Verdict, gate},
};
use myko_auth::Content;

use crate::{
    core::item::AnyItem,
    graph::{EdgeRegistration, EntityRef, requirement_names},
    relationship::{AccessTree, AncestryIndex, Placed, content_of, same},
    store::{StoreRegistry, Whole},
};
/// How often an edge is judged anew because one of its rows moved meanwhile.
const TRIES: usize = 4;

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

    /// The types whose rows decide what is visible.
    pub(crate) fn judged_types(&self) -> impl Iterator<Item = &'static str> {
        let inner = &self.0;
        let edge = inner.edge.edge_type;
        inner
            .nodes
            .iter()
            .copied()
            .chain(inner.read.filtering(edge).is_some().then_some(edge))
    }

    /// Edge `id` and its ends as the stores have them between the same
    /// steps. `None` when there is no such edge. With `ends` the edge is
    /// taken to join those, else the ends are read from its row.
    fn find(
        &self,
        whole: &Whole<'_>,
        read: &ReadAccess,
        id: &str,
        ends: Option<[&EntityRef; 2]>,
    ) -> Option<Found> {
        let edge = self.0.edge;
        let row = whole.row(edge.edge_type, id)?;
        let node = |node: &EntityRef| {
            if read.filtering(&node.entity_type).is_none() {
                return End::Open;
            }
            whole
                .placed(&node.entity_type, &node.id)
                .map_or(End::Missing, End::Placed)
        };
        let nodes = match ends {
            Some([a, b]) => Some([node(a), node(b)]),
            None => (edge.extract)(row.as_ref())
                .ok()
                .map(|ends| [node(&ends.a.entity), node(&ends.b.entity)]),
        };
        Some(Found {
            own: read
                .filtering(edge.edge_type)
                .is_some()
                .then(|| Arc::new(content_of(row.as_ref(), whole))),
            row,
            nodes,
        })
    }

    /// The stored edge `id`, if it is visible. For a one-shot read: the row
    /// that comes back is the one that was judged.
    #[must_use]
    pub fn stored(&self, id: &str) -> Option<Arc<dyn AnyItem>> {
        self.judged(id, None)
    }

    fn judged(&self, id: &str, ends: Option<[&EntityRef; 2]>) -> Option<Arc<dyn AnyItem>> {
        let mut read = self.0.read.clone();
        let found = read.read_whole(&self.0.registry, |whole, read| {
            self.find(whole, read, id, ends)
        })?;
        found.visible(&read).then_some(found.row)
    }

    /// As [`Self::allows_ends`], for an answer that is told of each of these
    /// rows that `places` finds somewhere else than before.
    ///
    /// An index finds that out against the place that it gave last. So a
    /// verdict counts only when that is the place that was judged. Else a row
    /// could go back to it, and nothing would tell of the verdict from
    /// between.
    pub(super) fn allows_ends_as_kept(
        &self,
        id: &Arc<str>,
        ends: [&EntityRef; 2],
        places: &dyn Fn(&str) -> Option<Arc<AncestryIndex>>,
    ) -> bool {
        let registry = &self.0.registry;
        let edge_type = self.0.edge.edge_type;
        let kept = |found: &Found| {
            let is_kept = |entity_type: &str, id: &Arc<str>, judged: Option<&Arc<Content>>| {
                places(entity_type).is_none_or(|index| {
                    index.current(registry, id).map(|now| now.content).as_ref() == judged
                })
            };
            let nodes = found.nodes.as_ref();
            nodes.is_none_or(|nodes| {
                nodes.iter().zip(ends).all(|(node, end)| match node {
                    End::Open => true,
                    End::Missing => is_kept(&end.entity_type, &end.id, None),
                    End::Placed(node) => is_kept(&end.entity_type, &end.id, Some(&node.content)),
                })
            }) && (found.own.is_none() || is_kept(edge_type, id, found.own.as_ref()))
        };
        let mut read = self.0.read.clone();
        for _ in 0..TRIES {
            let found = read.read_whole(registry, |whole, read| {
                self.find(whole, read, id, Some(ends))
            });
            match found {
                // The change that brings the edge names its ends.
                None => return false,
                Some(found) if kept(&found) => return found.visible(&read),
                Some(_) => {}
            }
        }
        // The rows keep moving. None moves while this runs.
        registry.whole_alone(|whole| {
            let read = self.0.read.again();
            self.find(whole, &read, id, Some(ends))
                .is_some_and(|found| kept(&found) && found.visible(&read))
        })
    }

    /// Whether the edge `id` joining `a` and `b` is visible.
    #[must_use]
    pub fn allows_ends(&self, id: &str, a: &EntityRef, b: &EntityRef) -> bool {
        self.judged(id, Some([a, b])).is_some()
    }

    /// Whether the stored edge `id` is visible. A missing edge is not.
    #[must_use]
    pub fn allows_id(&self, id: &str) -> bool {
        self.stored(id).is_some()
    }

    /// The visible ids of `ids`, order kept.
    #[must_use]
    pub fn retain(&self, mut ids: Vec<Arc<str>>) -> Vec<Arc<str>> {
        ids.retain(|id| self.allows_id(id));
        ids
    }

    /// `edges` restricted to visible edges, tracking endpoint and edge rows
    /// as they become readable or unreadable. An edge and both its ends are
    /// judged as the stores have them between the same steps.
    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn watch(&self, edges: FilteredCellMap) -> FilteredCellMap {
        let this = self.clone();
        let inner = &self.0;
        // An edge is judged from the stores at every look, and not from what
        // an index keeps. So each delivered change that can move the edge
        // row or one of its ends has every edge judged again.
        let indexes = std::iter::once(inner.edge.edge_type)
            .chain(inner.nodes.iter().copied())
            .filter(|entity_type| inner.read.filtering(entity_type).is_some())
            .filter_map(|entity_type| AncestryIndex::of(&inner.registry, entity_type))
            .collect();
        gate(&edges, Follows::Turns(indexes), move |id, edge| {
            let Inner { read, registry, .. } = this.0.as_ref();
            let verdict = match registry.whole(|whole| this.find(whole, read, id, None)) {
                Some(found) if found.visible(read) => {
                    if same(&found.row, edge) {
                        Verdict::Shown
                    } else {
                        Verdict::Later
                    }
                }
                _ => Verdict::Hidden,
            };
            // As for a row: asked after the edge and its ends were read.
            if read.is_current() {
                verdict
            } else {
                Verdict::Later
            }
        })
        .lock()
    }
}

/// An edge and what decides who sees it, read between the same steps.
struct Found {
    row: Arc<dyn AnyItem>,
    /// Where the edge row sits, when its type is protected.
    own: Option<Arc<Content>>,
    /// The ends. `None` is an edge row that names no ends.
    nodes: Option<[End; 2]>,
}

/// One end of an edge.
enum End {
    /// Its type is not protected.
    Open,
    /// Its type is protected and no row is stored.
    Missing,
    Placed(Placed),
}

impl Found {
    fn visible(&self, read: &ReadAccess) -> bool {
        self.own
            .as_ref()
            .is_none_or(|content| read.allows(self.row.as_ref(), content))
            && self.nodes.as_ref().is_some_and(|nodes| {
                nodes.iter().all(|node| match node {
                    End::Open => true,
                    End::Missing => false,
                    End::Placed(node) => read.allows(node.row.as_ref(), &node.content),
                })
            })
    }
}
