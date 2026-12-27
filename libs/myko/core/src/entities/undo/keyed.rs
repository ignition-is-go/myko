//! Rows in the partition that a created row opened.
//!
//! The partition closes when the creation is undone, and its rows go with it.
//! What only the server wrote there can go. What a person wrote is in the way,
//! as a row is that belongs to the created one.
use std::collections::HashMap;

use super::{
    UndoReadContext,
    ensured::{Item, created, key},
    failure,
};
use crate::{
    command::CommandError,
    server::{EnsuredRow, HistoryEntityKey, LiveRows, TransactionHistory},
    store::transactions::Written,
};

/// The rows that close with `owner`.
fn found(live: &LiveRows<'_>, owner: &HistoryEntityKey) -> Vec<Item> {
    let mut rows = live.closed_with(&owner.item_type, &owner.item_id);
    rows.retain(|row| live.server().persists_durably(row.entity_type()));
    rows
}

/// Who wrote the rows that close with what the transactions created.
pub(super) struct Keyed(HashMap<HistoryEntityKey, bool>);

impl Keyed {
    pub(super) fn read(
        ctx: &impl UndoReadContext,
        histories: &[&TransactionHistory],
    ) -> Result<Self, CommandError> {
        let server = ctx.__server_ctx().root();
        let live = LiveRows::of(&server);
        let rows: Vec<_> = created(histories)
            .into_iter()
            .flat_map(|owner| {
                found(&live, owner).into_iter().map(|row| EnsuredRow {
                    key: key(&row),
                    parents: vec![owner.clone()],
                    until: i64::MAX,
                })
            })
            .collect();
        if rows.is_empty() {
            return Ok(Self(HashMap::new()));
        }
        let by_person = ctx
            .__server_ctx()
            .history_replay()
            .ok_or_else(|| failure(ctx, "durable transaction history is unavailable"))?
            .written_by_person(&rows)
            .map_err(|error| failure(ctx, error))?;
        Ok(Self(
            rows.into_iter().map(|row| row.key).zip(by_person).collect(),
        ))
    }

    /// Whether `written`, or a row that is there only now, can change what was
    /// read. A row that a person wrote stays that.
    pub(super) fn is_outdated(
        &self,
        live: &LiveRows<'_>,
        histories: &[&TransactionHistory],
        written: &Written,
    ) -> bool {
        self.0
            .iter()
            .any(|(key, by_person)| !by_person && written.rows.contains(key))
            || created(histories)
                .into_iter()
                .flat_map(|owner| found(live, owner))
                .any(|row| !self.0.contains_key(&key(&row)))
    }

    /// The rows that a person wrote and that close with `owner`.
    pub(super) fn in_the_way(&self, live: &LiveRows<'_>, owner: &Item) -> Vec<Item> {
        let mut rows = found(live, &key(owner));
        rows.retain(|row| self.0.get(&key(row)).is_some_and(|by_person| *by_person));
        rows
    }
}
