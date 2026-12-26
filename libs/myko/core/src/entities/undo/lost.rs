//! What an undo of a deletion does not bring back.
//!
//! A shared row that is deleted takes rows in partitions with it, or closes a
//! partition with all of its rows. None of that belongs to a transaction, so
//! an undo of the deletion does not restore it. It says which rows are not
//! back.
use std::{collections::HashMap, sync::Arc};

use super::{UndoReadContext, ensured::as_ensured, failure};
use crate::{
    command::CommandError,
    graph::EntityRef,
    hyphae::scheduler::Domain,
    item::AnyItem,
    prelude::*,
    relationship::{FkExtractor, Relation, iter_relations},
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
    fn holds(self, server: &MykoServerContext, row: &Arc<dyn AnyItem>, parent: &Arc<str>) -> bool {
        match self {
            Self::Refers(extract) => extract(row.as_any()).as_ref() == Some(parent),
            Self::LivesIn => server.is_keyed_to(row, parent),
        }
    }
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
        for registration in iter_relations() {
            match &registration.relation {
                Relation::BelongsTo {
                    local_type,
                    foreign_type,
                    extract_fk,
                    ..
                } if *foreign_type == parent => {
                    taken.push((*local_type, GoesWith::Refers(*extract_fk)));
                }
                Relation::EnsureFor {
                    local_type,
                    dependencies,
                    ..
                } => taken.extend(
                    dependencies
                        .iter()
                        .filter(|dependency| dependency.foreign_type == parent)
                        .map(|dependency| (*local_type, GoesWith::Refers(dependency.extract_fk))),
                ),
                _ => {}
            }
        }
    }
    taken.retain(|(kind, _)| server.is_partitioned(kind) && server.is_stored(kind));
    taken
}

impl Lost {
    /// Reads what went with the rows that `histories` deleted. It waits until
    /// the partitions have done what those deletions made them do.
    pub(super) fn read(
        ctx: &impl UndoReadContext,
        histories: &[&TransactionHistory],
    ) -> Result<Self, CommandError> {
        let server = ctx.__server_ctx().root();
        let deleted: Vec<_> = histories
            .iter()
            .flat_map(|history| &history.changes)
            .filter(|change| change.last.change_type == MEventType::DEL)
            .map(|change| (change, taken_along(&server, &change.key.item_type)))
            .filter(|(_, taken)| !taken.is_empty())
            .collect();
        let mut lost = Self::default();
        if deleted.is_empty() {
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
        let user = ctx.undo_actor()?;
        for (change, taken) in deleted {
            let mut gone: Vec<EntityRef> = Vec::new();
            for (kind, goes_with) in taken {
                let is_closed = matches!(goes_with, GoesWith::LivesIn);
                let rows = history
                    .gone_without_command(kind, change.last_id, is_closed)
                    .map_err(|error| failure(ctx, error))?;
                for found in rows {
                    let Some(row) = server.parse_item(kind, found.last.item) else {
                        continue;
                    };
                    let entity = EntityRef::new(kind, row.id());
                    if !goes_with.holds(&server, &row, &change.key.item_id)
                        || gone.contains(&entity)
                    {
                        continue;
                    }
                    // One that nobody changed is made again, and is as good.
                    let is_made_again = match as_ensured(&server, &row) {
                        Some(ensured) => history
                            .edits_since_made(user, &ensured, &[], found.row_id)
                            .map_err(|error| failure(ctx, error))?
                            .is_some(),
                        None => false,
                    };
                    if !is_made_again {
                        gone.push(entity);
                    }
                }
            }
            lost.0.entry(change.key.clone()).or_default().extend(gone);
        }
        Ok(lost)
    }

    /// The rows that stay away after `changes`.
    pub(super) fn after(&self, changes: &Replacement) -> Vec<EntityRef> {
        let restored = |row: &EntityRef| {
            changes
                .upserts
                .iter()
                .any(|item| item.entity_type() == &*row.entity_type && item.id() == row.id)
        };
        let mut lost: Vec<EntityRef> = Vec::new();
        for item in &changes.upserts {
            let key = HistoryEntityKey::new(item.entity_type(), item.id());
            for row in self.0.get(&key).into_iter().flatten() {
                if !restored(row) && !lost.contains(row) {
                    lost.push(row.clone());
                }
            }
        }
        lost
    }
}
