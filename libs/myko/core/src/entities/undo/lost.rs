//! What an undo of a deletion does not bring back.
//!
//! A shared row that is deleted takes rows in partitions with it, or closes a
//! partition with all of its rows. None of that belongs to a transaction, so
//! an undo of the deletion does not restore it. It says which rows are not
//! back.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use super::{UndoReadContext, dependencies::links, ensured::as_ensured, failure};
use crate::{
    command::CommandError,
    graph::EntityRef,
    hyphae::scheduler::Domain,
    item::AnyItem,
    prelude::*,
    relationship::{FkExtractor, iter_relations},
    server::{HistoryEntityKey, MykoServerContext, Replacement, TransactionHistory},
};

/// Rows in partitions that went with a deleted row, by that row.
#[derive(Default)]
pub(super) struct Lost(HashMap<HistoryEntityKey, Vec<EntityRef>>);

/// How a row says that it goes with another.
#[derive(Clone, Copy)]
enum GoesWith {
    Refers(FkExtractor),
    /// It lives in the partition that the other opens.
    LivesIn,
}

impl GoesWith {
    fn parent(self, server: &MykoServerContext, row: &Arc<dyn AnyItem>) -> Option<Arc<str>> {
        match self {
            Self::Refers(extract) => extract(row.as_any()),
            Self::LivesIn => server.keyed_to(row).map(|key| key.as_str().into()),
        }
    }
}

/// What a type in partitions loses with the deleted rows.
#[derive(Default)]
struct Taken {
    /// The types of the deleted rows, and how a row goes with one.
    by: Vec<(Arc<str>, GoesWith)>,
    /// The log revision of the oldest deletion.
    oldest: i64,
    /// The log revision of the newest deletion that closed a partition.
    closed_at: Option<i64>,
}

/// The types in partitions whose rows go with a row of `parent`.
fn taken_along(server: &MykoServerContext, parent: &str) -> Vec<(&'static str, GoesWith)> {
    let mut taken: Vec<_> = server
        .closes_with(parent)
        .into_iter()
        .map(|kind| (kind, GoesWith::LivesIn))
        .collect();
    // All of those rows are looked at already.
    if taken.is_empty() {
        taken = iter_relations()
            .flat_map(|registration| links(&registration.relation))
            .filter(|link| link.parent == parent)
            .map(|link| (link.kind, GoesWith::Refers(link.extract)))
            .collect();
    }
    taken.retain(|(kind, _)| server.is_partitioned(kind) && server.persists_durably(kind));
    taken
}

/// The types that lose rows with `deleted`, each once.
fn taken_by(
    server: &MykoServerContext,
    deleted: &HashMap<HistoryEntityKey, Vec<i64>>,
) -> BTreeMap<&'static str, Taken> {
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
    let mut all: BTreeMap<&'static str, Taken> = BTreeMap::new();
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

impl Lost {
    /// Reads what went with the rows that `histories` deleted. It waits until
    /// the partitions have done what those deletions made them do.
    ///
    /// It asks the history once for each type and not for each deleted row.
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
        let taken = taken_by(&server, &deleted);
        let mut lost = Self::default();
        if taken.is_empty() {
            return Ok(lost);
        }
        if Domain::propagating().is_none() {
            server.settle();
            server
                .flush_history_writes()
                .map_err(|error| failure(ctx, error))?;
        }
        let history = ctx
            .__server_ctx()
            .history_replay()
            .ok_or_else(|| failure(ctx, "durable transaction history is unavailable"))?;
        let mut ensured = Vec::new();
        let mut parents_of = Vec::new();
        for (kind, taken) in taken {
            let rows = history
                .gone_without_command(kind, taken.oldest, taken.closed_at)
                .map_err(|error| failure(ctx, error))?;
            for found in rows {
                let (row_id, was_removed) = (found.row_id, found.was_removed());
                let Some(row) = server.parse_item(kind, found.last.item.clone()) else {
                    continue;
                };
                let parents: HashSet<_> = taken
                    .by
                    .iter()
                    .filter(|(_, goes_with)| was_removed || matches!(goes_with, GoesWith::LivesIn))
                    .filter_map(|(parent, goes_with)| {
                        let id = goes_with.parent(&server, &row)?;
                        let key = HistoryEntityKey::new(parent.clone(), id);
                        deleted
                            .get(&key)?
                            .iter()
                            .any(|deletion| found.is_gone_since(*deletion))
                            .then_some(key)
                    })
                    .collect();
                if parents.is_empty() {
                    continue;
                }
                if let Some(row) = as_ensured(&server, &row, row_id) {
                    ensured.push(row);
                    parents_of.push(parents);
                } else {
                    lost.add(parents, &EntityRef::new(kind, row.id()));
                }
            }
        }
        if ensured.is_empty() {
            return Ok(lost);
        }
        // One that nobody changed is made again, and is as good.
        let since = history
            .edits_since_made(ctx.undo_actor()?, &ensured, &[])
            .map_err(|error| failure(ctx, error))?;
        for ((row, parents), since) in ensured.into_iter().zip(parents_of).zip(since) {
            if since.is_none() {
                lost.add(parents, &EntityRef::new(row.key.item_type, row.key.item_id));
            }
        }
        Ok(lost)
    }

    fn add(&mut self, parents: HashSet<HistoryEntityKey>, row: &EntityRef) {
        for parent in parents {
            self.0.entry(parent).or_default().push(row.clone());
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
            let key = HistoryEntityKey::new(item.entity_type(), item.id());
            for row in self.0.get(&key).into_iter().flatten() {
                if named.insert(row.clone()) {
                    lost.push(row.clone());
                }
            }
        }
        lost
    }
}
