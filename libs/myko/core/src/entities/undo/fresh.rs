//! Reading the history without keeping anybody from writing.
//!
//! An undo reads what the disk holds, and that can take as long as the disk
//! does. So it waits and reads with no lock. It then keeps others from writing
//! root and the rows in partitions that it looks at, looks whether anybody
//! wrote what it read, and makes its own changes in memory. If somebody did, it
//! starts again.

use super::{
    Around, TransactionUndo, UndoHistoryBoundary, UndoReadContext, failure, listed::Taken,
};
use crate::{
    command::{CommandContext, CommandError, answer},
    identity::UserId,
    prelude::*,
    server::{HistoryEntityKey, LiveRows, MykoServerContext, Reads, TransactionHistory, aside},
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
    answer(result, unstored.wait(), ctx.tx(), &ctx.command_id)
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
    pub around: Option<&'a Around>,
    /// It read which transactions of this user are the latest.
    pub latest_of: Option<UserId>,
}

impl Relies<'_> {
    /// Whether `written` can change what was read.
    fn is_outdated(&self, server: &MykoServerContext, written: &Written) -> bool {
        // A later change of a row stays, and the undo says so. One of a list
        // that only lost ids does not refuse it.
        let conflicts = |history: &&TransactionHistory| {
            history
                .changes
                .iter()
                .any(|change| change.has_conflict && Taken::of(server, history, change).is_none())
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
                .is_some_and(|around| around.is_outdated(&self.histories, written))
    }
}

/// What an undo does with the history that it read.
pub(super) struct Steps<P, C, W> {
    /// Says what to write, from the rows as they are. `None` when these are
    /// rows that the history was not read for.
    pub plan: P,
    /// Runs what else can refuse the plan. It can call the application.
    pub check: C,
    pub write: W,
}

/// Reads the history with `read`, and takes `steps` with what it gave while
/// nobody else writes what they read. `relies` says what of the history must
/// still hold then. `may_go_on` is asked before each and must not wait.
///
/// It plans once with nothing held, only to learn which rows that reads. That
/// keeps the time short in which others wait.
pub(super) fn act_on<H, P, T>(
    ctx: &CommandContext,
    may_go_on: impl Fn() -> Result<(), CommandError>,
    mut read: impl FnMut() -> Result<H, CommandError>,
    relies: impl Fn(&H) -> Relies<'_>,
    steps: Steps<
        impl Fn(&H, &LiveRows<'_>) -> Result<Option<P>, CommandError>,
        impl Fn(&P, &LiveRows<'_>) -> Result<(), CommandError>,
        impl FnOnce(P) -> Result<T, CommandError>,
    >,
) -> Result<T, CommandError> {
    enum Look<P> {
        Outdated,
        Reads(Reads),
        Ready(P),
    }
    let server = ctx.__server_ctx();
    let Steps { plan, check, write } = steps;
    let mut write = Some(write);
    'read: loop {
        may_go_on()?;
        let watch = server.registry.transactions.watch();
        settle(ctx)?;
        let found = aside(&mut read)?;
        let is_outdated = || {
            let written = watch.written();
            // Reading looks whether another command has the id of this one.
            written.transactions.contains(ctx.tx()) || relies(&found).is_outdated(server, &written)
        };
        let mut held = {
            let live = LiveRows::of(server);
            if is_outdated() {
                continue;
            }
            // What it says can be wrong already. It is asked again.
            drop(plan(&found, &live));
            live.reads().clone()
        };
        loop {
            let done = server.hold(&held, || {
                may_go_on()?;
                let live = LiveRows::of(server);
                if is_outdated() {
                    return Ok(Look::Outdated);
                }
                let planned = plan(&found, &live).and_then(|planned| {
                    let checked = planned.as_ref().map(|planned| check(planned, &live));
                    checked.transpose().map(|_| planned)
                });
                if !held.covers(&live.reads()) {
                    return Ok(Look::Reads(live.reads().clone()));
                }
                let Some(planned) = planned? else {
                    return Ok(Look::Outdated);
                };
                write
                    .take()
                    .map_or(Ok(Look::Outdated), |write| write(planned).map(Look::Ready))
            });
            match done.transpose()? {
                None => {}
                Some(Look::Reads(reads)) => held.add(&reads),
                Some(Look::Outdated) => continue 'read,
                Some(Look::Ready(done)) => return Ok(done),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use std::{cell::Cell, sync::Arc, time::Duration};

    use super::*;
    use crate::{
        request::RequestContext,
        server::{
            PartitionKey,
            partition::testing::{roomed, rooms},
        },
    };

    /// The second look can read rows that the first did not, when somebody
    /// wrote in between. It then holds those too and looks once more. Here the
    /// plan reads the partition `b` only from its second look on, and at the
    /// write a writer of `b` has to wait.
    #[test]
    fn it_writes_only_while_it_holds_all_that_its_last_look_read() {
        let server = Arc::new(rooms());
        let request = RequestContext::internal("undo".into(), server.host_id, "test");
        let ctx = CommandContext::new("Undo".into(), Arc::new(request), server.clone());
        let in_b = roomed("x", "b");
        let b = server
            .partition(&PartitionKey::new("b"))
            .expect("it is open");
        let looks = Cell::new(0_u32);
        let (waited, writer) = act_on(
            &ctx,
            || Ok(()),
            || Ok(()),
            |()| Relies {
                histories: Vec::new(),
                around: None,
                latest_of: None,
            },
            Steps {
                plan: |(): &(), live: &LiveRows<'_>| {
                    looks.set(looks.get().saturating_add(1));
                    if looks.get() > 1 {
                        drop(live.row(&in_b));
                    }
                    Ok(Some(()))
                },
                check: |(): &(), _: &LiveRows<'_>| Ok(()),
                write: |()| {
                    let gate = Arc::clone(&b.registry);
                    let writer = std::thread::spawn(move || {
                        gate.transactions.coordinate_guarded(false, true, || ());
                    });
                    // Long enough for a writer that does not wait.
                    std::thread::sleep(Duration::from_millis(50));
                    Ok((!writer.is_finished(), writer))
                },
            },
        )
        .expect("nothing refuses it");
        assert!(writer.join().is_ok());
        assert!(waited, "it wrote without holding what its last look read");
        assert_eq!(
            looks.get(),
            3,
            "one look with nothing held, and two that hold"
        );
    }
}
