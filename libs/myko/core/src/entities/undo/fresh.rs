//! Reading the history without keeping anybody from writing.
//!
//! An undo reads what the disk holds, and that can take as long as the disk
//! does. So it reads with no lock. It then takes the locks of root and of
//! each partition that it changes, looks whether anybody wrote what it read,
//! and makes its own changes in memory. If somebody did, it starts again. It
//! waits for the disk once the locks are free.

use std::sync::Arc;

use super::{Around, TransactionUndo, UndoHistoryBoundary, failure};
use crate::{
    command::{CommandContext, CommandError},
    identity::UserId,
    item::AnyItem,
    prelude::*,
    server::{HistoryEntityKey, MykoServerContext, TransactionHistory, UntilStored},
    store::transactions::Written,
};

/// What a caller read and relies on.
pub(super) struct Relies<'a> {
    pub histories: Vec<&'a TransactionHistory>,
    pub around: Option<&'a Around>,
    /// It read which transactions of this user are the latest.
    pub latest_of: Option<UserId>,
}

impl Relies<'_> {
    /// Whether `written` can change what was read.
    fn is_outdated(&self, server: &MykoServerContext, written: &Written) -> bool {
        // A later change of a row stays, and the undo says so.
        let conflicts = |history: &&TransactionHistory| {
            history.changes.iter().any(|change| change.has_conflict)
        };
        if self.histories.iter().any(conflicts) {
            return false;
        }
        let undone = |history: &TransactionHistory| {
            let id = history.transaction_id.clone();
            HistoryEntityKey::new(TransactionUndo::ENTITY_NAME_STATIC, id)
        };
        self.latest_of
            .as_ref()
            .is_some_and(|user| written.users.contains(user))
            || written
                .rows
                .iter()
                .any(|row| row.item_type.as_ref() == UndoHistoryBoundary::ENTITY_NAME_STATIC)
            || self.histories.iter().any(|history| {
                written.transactions.contains(&history.transaction_id)
                    || written.rows.contains(&undone(history))
                    || history
                        .changes
                        .iter()
                        .any(|change| written.rows.contains(&change.key))
            })
            || self
                .around
                .is_some_and(|around| around.is_outdated(server, &self.histories, written))
    }

    /// Each changed row as the transactions left it and as they found it, and
    /// the rows that can go with one.
    fn rows(&self, server: &MykoServerContext) -> Vec<Arc<dyn AnyItem>> {
        self.histories
            .iter()
            .flat_map(|history| &history.changes)
            .flat_map(|change| [Some(&change.last), change.before.as_ref()])
            .flatten()
            .filter_map(|event| server.parse_item(&event.item_type, event.item.clone()))
            .chain(
                self.around
                    .into_iter()
                    .flat_map(|around| around.ensured.rows())
                    .cloned(),
            )
            .collect()
    }
}

/// Reads the history with `read`, and hands what it gave to `act` while nobody
/// else writes what it relies on. `relies` says what of it must still hold
/// then. `may_go_on` is asked before each and must not wait. Returns once what
/// `act` wrote is stored.
pub(super) fn act_on<H, T>(
    ctx: &CommandContext,
    may_go_on: impl Fn() -> Result<(), CommandError>,
    mut read: impl FnMut() -> Result<H, CommandError>,
    relies: impl Fn(&H) -> Relies<'_>,
    act: impl FnOnce(H) -> Result<(T, UntilStored), CommandError>,
) -> Result<T, CommandError> {
    let server = ctx.__server_ctx();
    let mut act = Some(act);
    let (value, stored) = loop {
        may_go_on()?;
        let watch = server.registry.transactions.watch();
        server
            .flush_history_writes()
            .map_err(|error| failure(ctx, error))?;
        let found = read()?;
        let rows = relies(&found).rows(server);
        let done = server.hold_for_reversal(&rows, || {
            may_go_on()?;
            let written = watch.written();
            // Reading looks whether another command has the id of this one.
            if written.transactions.contains(ctx.tx())
                || relies(&found).is_outdated(server, &written)
            {
                return Ok(None);
            }
            drop(written);
            act.take().map(|act| act(found)).transpose()
        });
        if let Some(done) = done.transpose()?.flatten() {
            break done;
        }
    };
    stored().map_err(|error| failure(ctx, error))?;
    Ok(value)
}
