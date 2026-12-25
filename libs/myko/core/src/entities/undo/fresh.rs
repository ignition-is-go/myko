//! Reading the history without keeping anybody from writing.
//!
//! An undo reads what the disk holds, and that can take as long as the disk
//! does. So it waits and reads with no lock. It then takes the lock, looks
//! whether anybody wrote what it read, and makes its own changes in memory.
//! If somebody did, it starts again.

use std::sync::Arc;

use super::{TransactionUndo, UndoHistoryBoundary, UndoReadContext, failure};
use crate::{
    command::{CommandContext, CommandError, answer},
    identity::UserId,
    prelude::*,
    server::{HistoryEntityKey, MykoServerContext, TransactionHistory, aside},
    store::transactions::Written,
};

/// Runs `work`, which undoes something, and returns once that is stored.
/// Inside a command it does not wait: the command is answered after that.
pub(super) fn stored<T>(
    ctx: &CommandContext,
    work: impl FnOnce() -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    let server = ctx.__server_ctx();
    let (result, unstored) = server.operate(work);
    let result = result.and_then(|result| {
        server
            .flush_what_no_answer_waits_for()
            .map(|()| result)
            .map_err(|error| failure(ctx, error))
    });
    if unstored.is_empty() {
        return result;
    }
    answer(result, aside(|| unstored.wait()), ctx.tx(), &ctx.command_id)
}

/// Waits until the history holds all that was written before this, and every
/// command that ran then is at its end. Nobody waits for this.
pub(super) fn settle(ctx: &impl UndoReadContext) -> Result<(), CommandError> {
    ctx.__server_ctx()
        .settle_history()
        .map_err(|error| failure(ctx, error))
}

/// What a caller read and relies on.
pub(super) struct Relies<'a> {
    pub histories: Vec<&'a TransactionHistory>,
    /// It read which transactions of this user are the latest.
    pub latest_of: Option<UserId>,
}

impl Relies<'_> {
    /// Whether `written` can change what was read.
    fn is_outdated(&self, written: &Written) -> bool {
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
    }
}

/// Reads the history with `read`, and hands what it gave to `act` while nobody
/// else writes. `relies` says what of it must still hold then. `may_go_on` is
/// asked before each and must not wait.
pub(super) fn act_on<H, T>(
    server: &Arc<MykoServerContext>,
    may_go_on: impl Fn() -> Result<(), CommandError>,
    settle: impl Fn() -> Result<(), CommandError>,
    mut read: impl FnMut() -> Result<H, CommandError>,
    relies: impl Fn(&H) -> Relies<'_>,
    act: impl FnOnce(H) -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    let mut act = Some(act);
    loop {
        may_go_on()?;
        let watch = server.registry.transactions.watch();
        settle()?;
        let found = aside(&mut read)?;
        let done = server.registry.coordinate_exclusive(|| {
            may_go_on()?;
            if relies(&found).is_outdated(&watch.written()) {
                return Ok(None);
            }
            act.take().map(|act| act(found)).transpose()
        })?;
        if let Some(done) = done {
            return Ok(done);
        }
    }
}
