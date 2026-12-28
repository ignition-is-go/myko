//! The ends of the edges in partitions.
//!
//! An edge has both ends beside it: in its own partition, or shared. Before a
//! write has its place in the log it is refused when an edge would stay
//! without an end. After that nothing refuses it, and an edge that lacks an
//! end waits for it, see `waiting.rs`. An edge that outlives an end by its type
//! does without that one.

use std::collections::{BTreeMap, HashMap, HashSet};

use parking_lot::RwLock;

use super::{
    Arc, Arrival, Domain, EdgeApplyMode, Item, LiveRows, MEventType, Origin, Partition,
    PartitionKey, Partitions, PersistError, Route,
};
use crate::graph::{EdgeRegistration, EntityRef, lacks_end};

/// A keyed row that a write puts into another partition, and the one that
/// still shows it.
pub struct Leaving {
    from: Arc<Partition>,
    row: Item,
}

fn named(row: &Item) -> EntityRef {
    EntityRef::new(row.entity_type(), row.id())
}

/// The types of `kinds` that are edges of a partition or can be the end of one.
pub(super) fn in_graphs(kinds: &[&'static str]) -> HashSet<&'static str> {
    let edges: Vec<_> = inventory::iter::<EdgeRegistration>
        .into_iter()
        .filter(|edge| kinds.contains(&edge.edge_type))
        .collect();
    let concerns = |kind: &&&'static str| {
        let is_end = |edge: &&EdgeRegistration| edge.edge_type == **kind || edge.goes_with(kind);
        edges.iter().any(is_end)
    };
    kinds.iter().filter(concerns).copied().collect()
}

impl Partition {
    /// Whether an edge here finds the row, with every admitted write.
    fn has(&self, row: &EntityRef) -> bool {
        self.row(&row.entity_type, &row.id).is_some()
            || self.ctx.exists_unloaded(&row.entity_type, &row.id)
    }

    /// What each edge of `rows` lacks, by its place there. The rows are there
    /// for one another, except the ones that lack something themselves.
    fn lacking(&self, rows: &[Item]) -> BTreeMap<usize, Vec<EntityRef>> {
        let mut lacking = BTreeMap::new();
        let Some(graph) = self.ctx.graph_index() else {
            return lacking;
        };
        let needed: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| self.is_keyed(row))
            .map(|(place, row)| (place, graph.needed_ends(row.as_ref())))
            .filter(|(_, ends)| !ends.is_empty())
            .collect();
        if needed.is_empty() {
            return lacking;
        }
        let mut here: HashSet<_> = rows.iter().map(named).collect();
        loop {
            let before = lacking.len();
            for (place, ends) in &needed {
                let Some(row) = rows.get(*place).filter(|_| !lacking.contains_key(place)) else {
                    continue;
                };
                let missing: Vec<_> = ends
                    .iter()
                    .map(|(_, end)| end)
                    .filter(|end| !here.contains(end) && !self.has(end))
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    here.remove(&named(row));
                    lacking.insert(*place, missing);
                }
            }
            if lacking.len() == before {
                return lacking;
            }
        }
    }

    fn is_keyed(&self, row: &Item) -> bool {
        self.ctx.partitions().is_some_and(|partitions| {
            let route = partitions.schema.routes.get(row.entity_type());
            matches!(route, Some(Route::Keyed(_)))
        })
    }

    /// The ones of `rows` that can be here. They have their place in the log.
    /// The others wait.
    pub(super) fn standing(&self, rows: Vec<Item>) -> Vec<Item> {
        let mut lacking = self.lacking(&rows);
        if lacking.is_empty() {
            return rows;
        }
        let mut stand = Vec::with_capacity(rows.len().saturating_sub(lacking.len()));
        for (place, row) in rows.into_iter().enumerate() {
            match lacking.remove(&place) {
                Some(ends) => self.set_aside(&row, &ends),
                None => stand.push(row),
            }
        }
        stand
    }

    /// Takes an edge out until `ends` are here. One that was written here
    /// since stays.
    fn set_aside(&self, edge: &Item, ends: &[EntityRef]) {
        let Some(partitions) = self.ctx.partitions() else {
            return;
        };
        let (kind, id) = (edge.entity_type(), edge.id());
        let mut waits = false;
        drop(self.take_when(kind, &id, |remove| {
            let _held = self.ctx.registry.hold_row(kind, &id);
            if self.transit.arrives(edge) == Arrival::Late {
                return None;
            }
            waits = true;
            self.remember(edge, MEventType::DEL);
            let key = Some(self.key.clone());
            partitions.waiting.put(key, edge, ends.to_vec());
            remove()
        }));
        if !waits {
            return;
        }
        let ends_named: Vec<_> = ends
            .iter()
            .map(|end| format!("{}:{}", end.entity_type, end.id))
            .collect();
        tracing::warn!(
            partition = %self.key,
            edge = %format!("{kind}:{id}"),
            ends = %ends_named.join(", "),
            "an edge without an end is set aside until the end is there"
        );
        // An end can have come between the look and this.
        if ends.iter().any(|end| self.has(end)) {
            partitions.waiting.look_again(&Some(self.key.clone()));
        }
    }

    /// Takes `row` out, behind what is still applied here. One that was
    /// written here since stays.
    fn depart(self: &Arc<Self>, row: Item) {
        let ticket = self.ctx.registry.with_mutation(|| {
            let admitting = self.admitting.hold(RwLock::read_recursive);
            let _held = self.ctx.registry.hold_row(row.entity_type(), &row.id());
            let newest = self.admitted(&row);
            if !*admitting || newest.is_none_or(|newest| !Arc::ptr_eq(&newest, &row)) {
                return None;
            }
            self.transit.sent(&row, MEventType::DEL);
            self.remember(&row, MEventType::DEL);
            let here = Arc::clone(self);
            let ticket = self.queue(Box::new(move || here.take_sent(&row)));
            // A close finds it queued.
            drop(admitting);
            Some(ticket)
        });
        if let Some(ticket) = ticket {
            self.dispatch(ticket);
        }
    }

    /// Sets aside what cannot be here without `row`, which left.
    pub(super) fn left(&self, row: &Item) {
        let Some(graph) = self.ctx.graph_index() else {
            return;
        };
        let end = named(row);
        let Ok(edges) = graph.edges_at(&end) else {
            return;
        };
        for edge in edges {
            let needs = graph.needed_ends(edge.as_ref());
            let is_newest = || {
                self.admitted(&edge)
                    .is_some_and(|row| Arc::ptr_eq(&row, &edge))
            };
            if needs.iter().any(|(_, needed)| *needed == end)
                && self.is_keyed(&edge)
                && is_newest()
                && !self.has(&end)
            {
                self.set_aside(&edge, std::slice::from_ref(&end));
            }
        }
    }

    /// Brings back the edges whose ends came. The caller holds no row and is
    /// in the domain of this partition.
    pub(crate) fn bring_back(&self) {
        let Some(partitions) = self.ctx.partitions() else {
            return;
        };
        let waiting = partitions.waiting.to_look_at(&Some(self.key.clone()));
        if waiting.is_empty() {
            return;
        }
        let lacking = self.lacking(&waiting);
        let mut back = Vec::new();
        for (place, edge) in waiting.into_iter().enumerate() {
            if lacking.contains_key(&place) {
                continue;
            }
            let _held = self.ctx.registry.hold_row(edge.entity_type(), &edge.id());
            if partitions.waiting.take(&edge) {
                self.transit.sent(&edge, MEventType::SET);
                self.remember(&edge, MEventType::SET);
                back.push(edge);
            }
        }
        if !back.is_empty() {
            let mode = EdgeApplyMode::Replay;
            self.apply(back, MEventType::SET, Origin::Replay, mode);
        }
    }
}

impl Partitions {
    pub(crate) fn row_written(&self, entity_type: &'static str, id: &Arc<str>) {
        self.waiting.written(entity_type, id);
    }

    /// What waits of a row.
    pub(crate) fn waiting_row(&self, entity_type: &str, id: &Arc<str>) -> Option<Item> {
        self.waiting.get(entity_type, id)
    }

    /// Rows came to the partition of `key`.
    pub(crate) fn ends_came(&self, key: &PartitionKey, rows: &[Item]) {
        self.waiting.came(&Some(key.clone()), rows);
    }

    /// Shared rows came. Each partition where an edge waits for one looks.
    pub(super) fn shared_ends_came(&self, rows: &[Item]) {
        if self.waiting.is_empty() {
            return;
        }
        for partition in self.all() {
            if !self.waiting.came(&Some(partition.key.clone()), rows) {
                continue;
            }
            // Held while the job is queued: a close finds it queued.
            let admitting = partition.admitting.hold(RwLock::read_recursive);
            if !*admitting {
                continue;
            }
            let here = Arc::clone(&partition);
            let ticket = partition.queue(Box::new(move || {
                here.domain.enter(|| here.bring_back());
            }));
            drop(admitting);
            partition.dispatch(ticket);
        }
    }

    /// Refuses a write that would leave an edge without an end beside it. Both
    /// the edge and the end can be what the write moves, sets or deletes, and
    /// each is judged by where all of the write leaves it.
    ///
    /// Returns the rows that it moves.
    pub(crate) fn check_ends(
        &self,
        upserts: &[Item],
        deletes: &[Item],
        mode: EdgeApplyMode,
    ) -> Result<Vec<Leaving>, PersistError> {
        // A route reads shared rows, so where it leads is not known before
        // they are written. A routed row of such a batch is not asked about.
        let is_shared = |row: &Item| !self.is_partitioned(row.entity_type());
        let reroutes = !self.placements.is_empty() && upserts.iter().any(is_shared);
        let in_graph = |row: &&Item| {
            self.in_graphs.contains(row.entity_type())
                && !(reroutes && self.placements.contains_key(row.entity_type()))
        };
        if !upserts.iter().any(|row| in_graph(&row)) {
            return Ok(Vec::new());
        }
        let live = LiveRows::of(&self.root);
        let set: HashMap<_, _> = upserts.iter().map(|row| (named(row), row)).collect();
        let gone: HashSet<_> = deletes.iter().map(named).collect();
        let refused = |edge: &Item, message| PersistError {
            entity_type: Arc::from(edge.entity_type()),
            message,
        };
        let mut leaving = Vec::new();
        for row in upserts.iter().filter(in_graph) {
            let end = named(row);
            let (was, from) = self.leaves(&live, row);
            for old in was {
                let edges = live
                    .needing(&old)
                    .map_err(|message| refused(row, message))?;
                for (edge, position) in edges {
                    let edge_named = named(&edge);
                    if !set.contains_key(&edge_named)
                        && !gone.contains(&edge_named)
                        && mode == EdgeApplyMode::Authoritative
                    {
                        let message = lacks_end(edge.as_ref(), position, &end);
                        return Err(refused(&edge, format!("{message}, which would move away")));
                    }
                }
            }
            leaving.extend(from);
        }
        if mode != EdgeApplyMode::Authoritative {
            return Ok(leaving);
        }
        for edge in upserts.iter().filter(in_graph) {
            let Some(home) = self.home_of(edge.as_ref()) else {
                continue;
            };
            let Some(partition) = self.get(&home) else {
                continue;
            };
            let Some(graph) = partition.ctx.graph_index() else {
                continue;
            };
            for (position, end) in graph.needed_ends(edge.as_ref()) {
                let is_there = set.get(&end).map_or_else(
                    || !gone.contains(&end) && partition.has(&end),
                    |end| self.is_beside(end, &home),
                );
                if !is_there {
                    return Err(refused(edge, lacks_end(edge.as_ref(), position, &end)));
                }
            }
        }
        Ok(leaving)
    }

    /// Whether `row` is where an edge in `home` can end at it.
    pub(super) fn is_beside(&self, row: &Item, home: &PartitionKey) -> bool {
        !self.is_partitioned(row.entity_type()) || self.home_of(row.as_ref()).as_ref() == Some(home)
    }

    /// What `row` was in the partitions that a write of it takes it out of,
    /// and, for a keyed row, those partitions.
    fn leaves(&self, live: &LiveRows<'_>, row: &Item) -> (Vec<Item>, Vec<Leaving>) {
        let (kind, id) = (row.entity_type(), row.id());
        if self.placements.contains_key(kind) {
            let was = self.placement(kind, &id);
            let moves = was.is_some() && was != self.home_of(row.as_ref());
            let old = moves.then(|| self.placements.get(kind)?.rows.get(&id)?.row().cloned());
            return (old.flatten().into_iter().collect(), Vec::new());
        }
        let Some(key) = self.key_of(row) else {
            return (Vec::new(), Vec::new());
        };
        if self
            .get(&key)
            .is_some_and(|home| home.admitted(row).is_some())
        {
            return (Vec::new(), Vec::new());
        }
        let from = live.elsewhere(self, &key, row).into_iter();
        let leaving: Vec<_> = from.map(|(from, row)| Leaving { from, row }).collect();
        let was = leaving.iter().map(|left| Arc::clone(&left.row)).collect();
        (was, leaving)
    }

    /// Takes rows that were written in another partition out of the ones that
    /// they left. The log says nothing of it.
    pub(crate) fn take_out(&self, leaving: Vec<Leaving>) {
        // A partition's own wave holds its gate, and must not wait for that of
        // another, which can do the same.
        let is_in_a_partition =
            Domain::propagating().is_some_and(|wave| wave != self.root.domain());
        for Leaving { from, row } in leaving {
            let left = Arc::clone(&from);
            if is_in_a_partition {
                from.follow(Box::new(move || left.depart(row)));
            } else {
                left.depart(row);
            }
        }
    }
}
