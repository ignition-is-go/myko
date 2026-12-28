//! A traversal that is open.
//!
//! What a walk finds rests on the edges at the nodes that it left through
//! them, and on who may read those edges and the nodes at their ends. The
//! last walk of an open traversal names both, see [`Walking`]. A change of an
//! edge is told to the traversals that left a node through its ends, and a
//! change of a row to those that judged the row. Only they walk again.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use hyphae::{Cell, CellImmutable, CellMutable, MapDiff, Mutable, SubscriptionGuard};

use super::{
    EdgeGate,
    watchers::{Answer, AnswerId, Told, Watchers, each_apart},
};
use crate::{
    core::item::AnyItem,
    graph::{EntityRef, TraversalResult, ends_of},
    store::StoreRegistry,
};

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The open traversals over the edges of one type.
struct Walks {
    edge_type: &'static str,
    open: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    /// The traversals that left this node, by their last walk.
    left: HashMap<EntityRef, BTreeSet<u64>, ahash::RandomState>,
    /// Those that walk now. Until a walk ends nobody knows where it goes, so
    /// they are told of every edge.
    walking: BTreeSet<u64>,
    walks: HashMap<u64, Weak<dyn Answer>, ahash::RandomState>,
    last: u64,
}

impl Walks {
    /// Those of `registry`. The first one of a type stays subscribed to its
    /// edges, at the cost of a lookup for each edge that is written.
    fn of(registry: &Arc<StoreRegistry>, edge_type: &'static str) -> Arc<Self> {
        let made = registry.index(edge_type, format!("walks:{edge_type}"), |_| {
            Arc::new(Followed::new(registry, edge_type))
        });
        made.walks.clone()
    }

    fn tell(&self, diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>) {
        let told: Vec<_> = {
            let open = lock(&self.open);
            if open.walks.is_empty() {
                return;
            }
            let mut ids = open.walking.clone();
            if !self.at_ends(diff, &mut |node| {
                ids.extend(open.left.get(node).into_iter().flatten());
            }) {
                ids.extend(open.walks.keys());
            }
            let told = ids
                .iter()
                .filter_map(|id| open.walks.get(id)?.upgrade())
                .collect();
            drop(open);
            told
        };
        each_apart(told, |walk| walk.look_at_all());
    }

    /// Give `each` the nodes at the ends of the edges that `diff` names, as
    /// they were and as they are. `false` when it can be about every edge.
    fn at_ends(
        &self,
        diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>,
        each: &mut impl FnMut(&EntityRef),
    ) -> bool {
        let mut ends = |edge: &Arc<dyn AnyItem>| {
            // The graph has no edge that names no ends.
            let ends = ends_of(self.edge_type, edge.as_ref());
            ends.iter().flatten().for_each(&mut *each);
        };
        match diff {
            MapDiff::Initial { .. } => return false,
            MapDiff::Insert { value, .. } => ends(value),
            MapDiff::Remove { old_value, .. } => ends(old_value),
            MapDiff::Update {
                old_value,
                new_value,
                ..
            } => {
                ends(old_value);
                ends(new_value);
            }
            MapDiff::Batch { changes } => {
                return changes.iter().all(|change| self.at_ends(change, each));
            }
        }
        true
    }
}

struct Followed {
    walks: Arc<Walks>,
    _guard: SubscriptionGuard,
}

impl Followed {
    fn new(registry: &StoreRegistry, edge_type: &'static str) -> Self {
        let walks = Arc::new(Walks {
            edge_type,
            open: Mutex::default(),
        });
        let to = walks.clone();
        let edges = registry.get_or_create(edge_type);
        Self {
            walks,
            _guard: edges.subscribe_diffs(move |diff| to.tell(diff)),
        }
    }
}

type Nodes = HashSet<EntityRef, ahash::RandomState>;

/// Rows by their type, in the order of [`Walk::judged`].
type Rows = Vec<HashSet<Arc<str>, ahash::RandomState>>;

/// The protected types whose rows a traversal judges, each with the answers
/// that hold them and the name of the traversal among those.
type Judged = Vec<(&'static str, Arc<Watchers>, AnswerId)>;

/// A walk on its way. It names each row to those who tell of it before the
/// row is judged, so that a change stored after that finds the walk.
pub struct Walking<'a> {
    judged: &'a Judged,
    edge_type: &'static str,
    /// The rows that the traversal holds, from its walks before and this one.
    held: &'a mut Rows,
    /// The nodes that this walk left, and the rows that it judged.
    left: Nodes,
    rows: Rows,
}

impl Walking<'_> {
    /// The walk is at `node` and looks at `edges`, each with the node at its
    /// other end.
    pub(crate) fn leaves(&mut self, node: &EntityRef, edges: &[(Arc<str>, EntityRef)]) {
        self.left.insert(node.clone());
        let rows = self.rows.iter_mut().zip(self.held.iter_mut());
        for ((entity_type, watchers, me), (rows, held)) in self.judged.iter().zip(rows) {
            let is_edge = *entity_type == self.edge_type;
            let of_edges = edges.iter().filter(|_| is_edge).map(|(edge, _)| edge);
            let nodes = std::iter::once(node)
                .chain(edges.iter().map(|(_, node)| node))
                .filter(|node| *node.entity_type == **entity_type)
                .map(|node| &node.id);
            let mut came = Vec::new();
            for id in of_edges.chain(nodes) {
                if rows.insert(id.clone()) && held.insert(id.clone()) {
                    came.push(id.clone());
                }
            }
            if !came.is_empty() {
                watchers.hold(*me, Told::Places, &came);
            }
        }
    }

    pub(crate) fn allows(&self, gate: &EdgeGate, edge: &Arc<str>, ends: [&EntityRef; 2]) -> bool {
        gate.allows_ends_as_kept(edge, ends, &|entity_type| {
            self.judged
                .iter()
                .find(|(judged, ..)| *judged == entity_type)
                .map(|(_, watchers, _)| watchers.index.clone())
        })
    }
}

struct Walk<F> {
    walks: Arc<Walks>,
    me: u64,
    judged: Judged,
    find: F,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    left: Nodes,
    held: Rows,
    /// What the last walk found. The cell can have it later, when a batch
    /// around the walk closes.
    found: Arc<TraversalResult>,
    out: Option<hyphae::WeakCell<Arc<TraversalResult>, CellMutable>>,
}

impl<F: Fn(&mut Walking<'_>) -> TraversalResult> Walk<F> {
    fn walk(&self, state: &mut State) -> TraversalResult {
        lock(&self.walks.open).walking.insert(self.me);
        state.held.resize_with(self.judged.len(), HashSet::default);
        let mut walking = Walking {
            judged: &self.judged,
            edge_type: self.walks.edge_type,
            rows: vec![HashSet::default(); self.judged.len()],
            held: &mut state.held,
            left: HashSet::default(),
        };
        let found = (self.find)(&mut walking);
        let Walking { left, rows, .. } = walking;
        for ((_, watchers, me), (held, rows)) in
            self.judged.iter().zip(state.held.iter_mut().zip(rows))
        {
            let went: Vec<_> = held.difference(&rows).cloned().collect();
            if !went.is_empty() {
                watchers.let_go(*me, Told::Places, &went);
            }
            *held = rows;
        }
        let mut open = lock(&self.walks.open);
        for node in state.left.difference(&left) {
            open.forget(node, self.me);
        }
        for node in left.difference(&state.left) {
            open.left.entry(node.clone()).or_default().insert(self.me);
        }
        open.walking.remove(&self.me);
        drop(open);
        state.left = left;
        found
    }

    // The state is held until the batch has the answer, so that two walks go
    // out in the order in which they were made.
    #[allow(clippy::significant_drop_tightening)]
    fn again(&self) {
        let mut state = lock(&self.state);
        let Some(out) = state.out.as_ref().and_then(hyphae::WeakCell::upgrade) else {
            return;
        };
        let found = self.walk(&mut state);
        if *state.found == found {
            return;
        }
        state.found = Arc::new(found);
        hyphae::batch(move || {
            out.set(state.found.clone());
            drop(state);
        });
    }
}

impl Open {
    fn forget(&mut self, node: &EntityRef, walk: u64) {
        if let Some(walks) = self.left.get_mut(node) {
            walks.remove(&walk);
            if walks.is_empty() {
                self.left.remove(node);
            }
        }
    }
}

impl<F: Fn(&mut Walking<'_>) -> TraversalResult + Send + Sync> Answer for Walk<F> {
    fn look_at(&self, _rows: &[Arc<str>]) {
        self.again();
    }

    fn look_at_all(&self) {
        self.again();
    }
}

impl<F> Drop for Walk<F> {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        let none = HashSet::default();
        let held = state.held.iter().chain(std::iter::repeat(&none));
        for ((_, watchers, me), held) in self.judged.iter().zip(held) {
            watchers.leave(*me, Told::Places, held);
        }
        let mut open = lock(&self.walks.open);
        for node in &state.left {
            open.forget(node, self.me);
        }
        open.walking.remove(&self.me);
        let gone = open.walks.remove(&self.me);
        drop(open);
        drop(gone);
    }
}

/// What `walk` finds over the edges of `edge_type`, now and after each change
/// that can change it. `types` are the protected types whose rows it judges.
pub fn open_walk(
    registry: &Arc<StoreRegistry>,
    edge_type: &'static str,
    types: &[&'static str],
    walk: impl Fn(&mut Walking<'_>) -> TraversalResult + Send + Sync + 'static,
) -> Cell<Arc<TraversalResult>, CellImmutable> {
    let walks = Walks::of(registry, edge_type);
    let opened = Arc::new_cyclic(|this: &Weak<Walk<_>>| {
        let me = {
            let mut open = lock(&walks.open);
            open.last = open.last.wrapping_add(1);
            let me = open.last;
            open.walks.insert(me, this.clone());
            me
        };
        let judged = types
            .iter()
            .filter_map(|entity_type| {
                let watchers = Watchers::of(registry, entity_type)?;
                let me = watchers.join(Told::Places, this.clone());
                Some((*entity_type, watchers, me))
            })
            .collect();
        Walk {
            walks: walks.clone(),
            me,
            judged,
            find: walk,
            state: Mutex::default(),
        }
    });
    let mut state = lock(&opened.state);
    state.found = Arc::new(opened.walk(&mut state));
    let out = Cell::new(state.found.clone());
    state.out = Some(out.downgrade());
    drop(state);
    out.own(SubscriptionGuard::from_callback(move || {
        let _held = &opened;
    }));
    out.lock()
}
