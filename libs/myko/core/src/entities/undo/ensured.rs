//! Rows in partitions that `ensure_for` made and that nobody changed since.
//!
//! A shared row that is created makes each partition create what `ensure_for`
//! says. No command made such a row, so it goes with its parent again when
//! the creation of the parent is undone. The history says whether anybody
//! wrote it since. What it contains says nothing: a field can be made anew
//! each time, be stamped by the server or depend on the time.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use super::{UndoReadContext, failure, keyed::Keyed};
use crate::{
    command::CommandError,
    item::AnyItem,
    prelude::*,
    relationship::{EnsureForDependency, Relation, ensure_for_id, iter_relations},
    server::{EnsuredRow, HistoryEntityKey, MykoServerContext, Replacement, TransactionHistory},
    store::transactions::Written,
};

pub(super) type Item = Arc<dyn AnyItem>;

pub(super) fn key(row: &Item) -> HistoryEntityKey {
    HistoryEntityKey::new(row.entity_type(), row.id())
}

/// The stored types in partitions that `ensure_for` creates rows of.
fn ensured_types(
    server: &MykoServerContext,
) -> impl Iterator<Item = (&'static str, &'static [EnsureForDependency])> {
    iter_relations().filter_map(|registration| match &registration.relation {
        Relation::EnsureFor {
            local_type,
            dependencies,
            ..
        } if server.is_partitioned(local_type) && server.persists_durably(local_type) => {
            Some((*local_type, *dependencies))
        }
        _ => None,
    })
}

/// The parents of `row`, when it has the id that `ensure_for` gives.
fn parents(row: &Item, dependencies: &[EnsureForDependency]) -> Option<Vec<HistoryEntityKey>> {
    let ids: Vec<_> = dependencies
        .iter()
        .map(|dependency| (dependency.extract_fk)(row.as_any()))
        .collect::<Option<_>>()?;
    (ensure_for_id(row.entity_type(), &ids) == row.id()).then(|| {
        dependencies
            .iter()
            .zip(ids)
            .map(|(dependency, id)| HistoryEntityKey::new(dependency.foreign_type, id))
            .collect()
    })
}

/// `row` as it was at the log revision `until`, and what `ensure_for` makes it
/// for, when it makes it.
pub(super) fn as_ensured(server: &MykoServerContext, row: &Item, until: i64) -> Option<EnsuredRow> {
    ensured_types(server)
        .filter(|(kind, _)| *kind == row.entity_type())
        .find_map(|(_, dependencies)| parents(row, dependencies))
        .map(|parents| EnsuredRow {
            key: key(row),
            parents,
            until,
        })
}

/// The rows that `histories` created.
pub(super) fn created<'a>(histories: &[&'a TransactionHistory]) -> HashSet<&'a HistoryEntityKey> {
    histories
        .iter()
        .flat_map(|history| &history.changes)
        .filter(|change| {
            change
                .before
                .as_ref()
                .is_none_or(|before| before.change_type == MEventType::DEL)
        })
        .map(|change| &change.key)
        .collect()
}

/// The ensured rows of every parent that `histories` created, and the ones
/// that `histories` changed themselves.
fn found(server: &MykoServerContext, histories: &[&TransactionHistory]) -> Vec<Item> {
    let changes = || histories.iter().flat_map(|history| &history.changes);
    let created = created(histories);
    let mut rows = Vec::new();
    for (kind, dependencies) in ensured_types(server) {
        if !created.iter().any(|parent| {
            dependencies
                .iter()
                .any(|dependency| dependency.foreign_type == parent.item_type.as_ref())
        }) {
            continue;
        }
        let written = changes()
            .filter(|change| change.key.item_type.as_ref() == kind)
            .filter_map(|change| server.parse_item(kind, change.last.item.clone()));
        rows.extend(
            server
                .admitted_rows(kind)
                .into_iter()
                .chain(written)
                .filter(|row| {
                    parents(row, dependencies)
                        .is_some_and(|parents| parents.iter().any(|key| created.contains(key)))
                }),
        );
    }
    rows
}

/// What the history says of the ensured rows that a reversal can take away.
pub(super) struct Ensured {
    rows: Vec<Item>,
    /// The transactions to reverse that changed a row since `ensure_for` made
    /// it. `None` when another write did, or a command made the row.
    edits: HashMap<HistoryEntityKey, Option<HashSet<Arc<str>>>>,
}

impl Ensured {
    /// Reads it for a reversal of `histories`, or of some of them.
    pub(super) fn read(
        ctx: &impl UndoReadContext,
        histories: &[&TransactionHistory],
    ) -> Result<Self, CommandError> {
        let server = ctx.__server_ctx().root();
        let rows = found(&server, histories);
        let mut edits = HashMap::new();
        if rows.is_empty() {
            return Ok(Self { rows, edits });
        }
        let user = ctx.undo_actor()?;
        let history = ctx
            .__server_ctx()
            .history_replay()
            .ok_or_else(|| failure(ctx, "durable transaction history is unavailable"))?;
        let among: Vec<_> = histories
            .iter()
            .map(|history| history.transaction_id.clone())
            .collect();
        let stored: Vec<_> = rows
            .iter()
            .filter_map(|row| as_ensured(&server, row, i64::MAX))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let since = history
            .edits_since_made(user, &stored, &among)
            .map_err(|error| failure(ctx, error))?;
        for (row, since) in stored.into_iter().zip(since) {
            edits.insert(row.key, since.map(HashSet::from_iter));
        }
        Ok(Self { rows, edits })
    }

    pub(super) fn rows(&self) -> &[Item] {
        &self.rows
    }

    /// Whether `written`, or a row that is there only now, can change what was
    /// read. A row that somebody else changed stays changed.
    pub(super) fn is_outdated(
        &self,
        server: &MykoServerContext,
        histories: &[&TransactionHistory],
        written: &Written,
    ) -> bool {
        self.edits
            .iter()
            .any(|(key, edits)| edits.is_some() && written.rows.contains(key))
            || found(server, histories)
                .iter()
                .any(|row| !self.edits.contains_key(&key(row)))
    }
}

/// Which transactions are reversed, and what is known of the rows around them.
#[derive(Clone, Copy)]
pub(super) struct Reversed<'a> {
    pub(super) ensured: &'a Ensured,
    pub(super) keyed: &'a Keyed,
    pub(super) transactions: &'a [Arc<str>],
}

impl Reversed<'_> {
    /// Whether `row` was made by `ensure_for` for one of `deleted`, and is
    /// again as it was made once the transactions are reversed.
    pub(super) fn goes_with(
        &self,
        server: &MykoServerContext,
        row: &Item,
        deleted: &[Item],
    ) -> bool {
        let is_untouched = self
            .ensured
            .edits
            .get(&key(row))
            .and_then(Option::as_ref)
            .is_some_and(|edits| edits.iter().all(|edit| self.transactions.contains(edit)));
        is_untouched
            && as_ensured(server, row, i64::MAX).is_some_and(|ensured| {
                deleted
                    .iter()
                    .any(|item| ensured.parents.contains(&key(item)))
            })
    }

    /// Rows that the plan sets back to what `ensure_for` made for a parent
    /// that it deletes go with that parent.
    pub(super) fn drop_ensured(&self, server: &MykoServerContext, changes: &mut Replacement) {
        let (dropped, upserts): (Vec<_>, _) = std::mem::take(&mut changes.upserts)
            .into_iter()
            .partition(|row| self.goes_with(server, row, &changes.deletes));
        changes.upserts = upserts;
        changes.deletes.extend(
            dropped
                .into_iter()
                .filter(|row| matches!(server.admitted_row(row), Ok(Some(_)))),
        );
    }
}
