//! What an undo of a deletion does not bring back.
//!
//! A shared row that is deleted takes rows in partitions with it, or closes a
//! partition with all of its rows. None of that belongs to a transaction, so
//! an undo of the deletion does not restore it. It says which rows are not
//! back. What went is found by the links and edges that a deletion follows,
//! from each row that went to the rows that went with that one.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use super::{
    UndoReadContext,
    closure::{Item, key},
    failure, fresh,
};
use crate::{
    command::CommandError,
    graph::{EdgeRegistration, EndpointDeletePolicy, EntityRef},
    hyphae::scheduler::Domain,
    prelude::*,
    server::{
        EnsuredRow, HistoryEntityKey, Link, MykoServerContext, Replacement, Stands,
        TransactionHistory,
    },
};

/// Rows that went with a deleted row, by that row.
#[derive(Default)]
pub(super) struct Went(HashMap<HistoryEntityKey, Vec<EntityRef>>);

/// How a row says that it goes with another.
#[derive(Clone, Copy)]
enum GoesWith<'a> {
    Names(&'a Link),
    EdgeAt(&'static EdgeRegistration),
    /// It lives in the partition that the other opens.
    LivesIn,
}

impl GoesWith<'_> {
    /// The rows of the type `parent` that `row` goes with.
    fn parents(self, server: &MykoServerContext, row: &Item, parent: &Arc<str>) -> Vec<EntityRef> {
        match self {
            Self::Names(link) => link.names(row.as_any()),
            Self::EdgeAt(edge) => (edge.extract)(row.as_ref())
                .map(|ends| {
                    let ends = [(ends.a, edge.a_delete), (ends.b, edge.b_delete)];
                    let taking = ends
                        .into_iter()
                        .filter(|(_, policy)| *policy == EndpointDeletePolicy::CascadeEdge);
                    taking.map(|(end, _)| end.entity).collect()
                })
                .unwrap_or_default(),
            Self::LivesIn => server
                .keyed_to(row)
                .map(|key| EntityRef::new(parent.clone(), key.as_str()))
                .into_iter()
                .collect(),
        }
    }
}

/// What a type in partitions loses with the deleted rows.
#[derive(Default)]
struct Taken<'a> {
    /// The types of the deleted rows, and how a row goes with one.
    by: Vec<(Arc<str>, GoesWith<'a>)>,
    /// The log revision of the oldest deletion.
    oldest: i64,
    /// The log revision of the newest deletion that closed a partition.
    closed_at: Option<i64>,
}

/// The types in partitions whose rows go with a row of `parent`.
fn taken_along<'a>(
    server: &'a MykoServerContext,
    parent: &'a str,
) -> Vec<(&'static str, GoesWith<'a>)> {
    let mut taken: Vec<_> = server
        .dropped_with(parent)
        .into_iter()
        .map(|kind| (kind, GoesWith::LivesIn))
        .collect();
    // All of those rows are looked at already.
    if taken.is_empty() {
        let links = server.relations().going_with(parent);
        taken.extend(links.map(|link| (link.kind, GoesWith::Names(link))));
        let edges = inventory::iter::<EdgeRegistration>.into_iter();
        taken.extend(
            edges
                .filter(|edge| edge.goes_with(parent))
                .map(|edge| (edge.edge_type, GoesWith::EdgeAt(edge))),
        );
    }
    taken.retain(|(kind, _)| server.is_partitioned(kind) && server.persists_durably(kind));
    taken
}

/// The types that lose rows with `deleted`, each once.
fn taken_by<'a>(
    server: &'a MykoServerContext,
    deleted: &'a HashMap<HistoryEntityKey, Vec<i64>>,
) -> BTreeMap<&'static str, Taken<'a>> {
    // The first and the last deletion of each type.
    let mut parents: BTreeMap<&Arc<str>, (i64, i64)> = BTreeMap::new();
    for (key, revision) in deleted
        .iter()
        .flat_map(|(key, all)| all.iter().map(move |revision| (key, revision)))
    {
        parents
            .entry(&key.item_type)
            .and_modify(|(first, last)| {
                *first = (*first).min(*revision);
                *last = (*last).max(*revision);
            })
            .or_insert((*revision, *revision));
    }
    let mut all: BTreeMap<&'static str, Taken<'a>> = BTreeMap::new();
    for (parent, (first, last)) in parents {
        for (kind, goes_with) in taken_along(server, parent) {
            let taken = all.entry(kind).or_insert_with(|| Taken {
                oldest: first,
                ..Taken::default()
            });
            taken.oldest = taken.oldest.min(first);
            if matches!(goes_with, GoesWith::LivesIn) {
                taken.closed_at = taken.closed_at.max(Some(last));
            }
            taken.by.push((parent.clone(), goes_with));
        }
    }
    all
}

impl Went {
    /// Reads what went with the rows that `histories` deleted. It waits until
    /// the partitions have done what those deletions made them do.
    ///
    /// It asks the history once for each type and not for each deleted row,
    /// and again for what went with the rows that it found.
    pub(super) fn read(
        ctx: &impl UndoReadContext,
        histories: &[&TransactionHistory],
    ) -> Result<Self, CommandError> {
        let server = ctx.__server_ctx().root();
        // One that is deleted twice took rows with it each time.
        let mut deleted: HashMap<HistoryEntityKey, Vec<i64>> = HashMap::new();
        for change in histories.iter().flat_map(|history| &history.changes) {
            if change.last.change_type == MEventType::DEL {
                deleted
                    .entry(change.key.clone())
                    .or_default()
                    .push(change.last_id);
            }
        }
        // For which of the rows that the histories deleted each row went.
        let mut went_for: HashMap<HistoryEntityKey, HashSet<HistoryEntityKey>> = deleted
            .keys()
            .map(|key| (key.clone(), HashSet::from([key.clone()])))
            .collect();
        let mut went = Self::default();
        let mut ensured = Vec::new();
        let mut history = None;
        while !deleted.is_empty() {
            let taken = taken_by(&server, &deleted);
            if taken.is_empty() {
                break;
            }
            let history =
                if let Some(history) = &history {
                    history
                } else {
                    if Domain::propagating().is_none() {
                        server.settle();
                        fresh::settle(ctx)?;
                    }
                    let provider = ctx.__server_ctx().history_replay().cloned();
                    history.insert(provider.ok_or_else(|| {
                        failure(ctx, "durable transaction history is unavailable")
                    })?)
                };
            let mut found_now = HashMap::new();
            for (kind, taken) in taken {
                let rows = history
                    .gone_without_command(kind, taken.oldest, taken.closed_at)
                    .map_err(|error| failure(ctx, error))?;
                for found in rows {
                    let was_removed = found.was_removed();
                    let Some(row) = server.parse_item(kind, found.last.item.clone()) else {
                        continue;
                    };
                    let key = key(&row);
                    let lives_in =
                        |goes_with: &GoesWith<'_>| matches!(goes_with, GoesWith::LivesIn);
                    let parents = taken
                        .by
                        .iter()
                        .filter(|(_, goes_with)| was_removed || lives_in(goes_with))
                        .flat_map(|(parent, goes_with)| goes_with.parents(&server, &row, parent))
                        .map(|parent| HistoryEntityKey::new(parent.entity_type, parent.id))
                        .filter(|parent| {
                            let deletions = deleted.get(parent).into_iter().flatten();
                            deletions.into_iter().any(|at| found.is_gone_since(*at))
                        });
                    let of: HashSet<_> = parents
                        .filter_map(|parent| went_for.get(&parent))
                        .flatten()
                        .cloned()
                        .collect();
                    if of.is_empty() || went_for.contains_key(&key) {
                        continue;
                    }
                    if was_removed {
                        found_now.insert(key.clone(), vec![found.row_id]);
                    }
                    let parents = server.relations().ensured_for(row.as_ref());
                    match parents {
                        Some(parents) => ensured.push(EnsuredRow {
                            key: key.clone(),
                            parents: parents
                                .into_iter()
                                .map(|parent| HistoryEntityKey::new(parent.entity_type, parent.id))
                                .collect(),
                            until: found.row_id,
                        }),
                        None => went.add(&of, &key),
                    }
                    went_for.insert(key, of);
                }
            }
            deleted = found_now;
        }
        let Some(history) = history.filter(|_| !ensured.is_empty()) else {
            return Ok(went);
        };
        // One that nobody changed is made again, and is as good.
        let lives = history
            .lives(&ensured, &[])
            .map_err(|error| failure(ctx, error))?;
        for (row, life) in ensured.into_iter().zip(lives) {
            if life.without(&[]) != (Stands::Server { as_made: true })
                && let Some(parents) = went_for.get(&row.key)
            {
                went.add(parents, &row.key);
            }
        }
        Ok(went)
    }

    fn add(&mut self, of: &HashSet<HistoryEntityKey>, row: &HistoryEntityKey) {
        let row = EntityRef::new(row.item_type.clone(), row.item_id.clone());
        for parent in of {
            self.0.entry(parent.clone()).or_default().push(row.clone());
        }
    }

    /// The rows that stay away after `changes`.
    pub(super) fn after(&self, changes: &Replacement) -> Vec<EntityRef> {
        let mut named: HashSet<EntityRef> = changes
            .upserts
            .iter()
            .map(|item| EntityRef::new(item.entity_type(), item.id()))
            .collect();
        let mut lost = Vec::new();
        for item in &changes.upserts {
            for row in self.0.get(&key(item)).into_iter().flatten() {
                if named.insert(row.clone()) {
                    lost.push(row.clone());
                }
            }
        }
        lost
    }
}
