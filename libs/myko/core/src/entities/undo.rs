//! Authenticated, conflict-checked append-only transaction reversal.
use std::sync::Arc;
mod closure;
mod fresh;
mod listed;
mod lost;

use crate::{
    command::{CommandContext, CommandError, CommandHandler},
    core::capability::{EventPublishing, RequestScoped, ServerScoped},
    item::AnyItem,
    prelude::*,
    server::{HistoryEntityKey, LiveRows, Replacement, ReversalPlan, TransactionHistory},
    store::transactions::{Watch, Written},
    wire::MEventType,
};

mod boundary;
pub use boundary::*;
mod preview;
pub use preview::*;
mod list;
pub use list::*;
mod range;
use listed::Taken;
pub use range::*;
use range::{Receipts, changes_of};

/// An immutable log receipt. Removing its live row does not remove the receipt
/// from history or make the original transaction eligible a second time.
#[myko_item]
pub struct TransactionUndo {
    pub transaction_id: Arc<str>,
    pub undo_transaction_id: Arc<str>,
    pub user_id: Arc<str>,
    pub events_applied: usize,
}

#[myko_report_output]
pub struct UndoTransactionResult {
    pub transaction_id: Arc<str>,
    pub undo_transaction_id: Arc<str>,
    pub events_applied: usize,
    /// Rows in partitions that went with what was deleted, and whose values
    /// this undo did not bring back.
    #[serde(default)]
    pub lost: Vec<crate::graph::EntityRef>,
}

/// Reverse one of the caller's transactions. Later edits to any affected
/// entity reject the entire plan; there is no implicit overwrite/force mode.
#[myko_command(UndoTransactionResult)]
pub struct UndoTransaction {
    pub transaction_id: String,
}

/// Undo the authenticated user's latest original transaction that has not
/// already been reversed. Returns None when there is no eligible history.
#[myko_command(Option<UndoTransactionResult>)]
pub struct UndoLastTransaction {}

/// Read-only capabilities shared by command previews and live history reports.
/// This does not grant event publishing or register a command activity.
pub trait UndoReadContext: RequestScoped + ServerScoped + Sized {
    /// Operation name used when reporting a planning error.
    fn undo_operation(&self) -> &str;
    /// Resolve the authenticated author without granting mutation capabilities.
    /// # Errors
    /// Returns an authentication error when no verified user is available.
    fn undo_actor(&self) -> Result<&crate::identity::UserId, CommandError> {
        self.__request()
            .user_id()
            .map_err(|error| failure(self, error))
    }
}
impl UndoReadContext for CommandContext {
    fn undo_operation(&self) -> &str {
        &self.command_id
    }
}
impl UndoReadContext for ReportContext {
    fn undo_operation(&self) -> &'static str {
        "Undo history preview"
    }
}

fn failure(ctx: &impl UndoReadContext, error: impl std::fmt::Display) -> CommandError {
    CommandError::new(
        ctx.tx().to_owned(),
        ctx.undo_operation().to_owned(),
        error.to_string(),
    )
}

impl CommandHandler for UndoTransaction {
    fn execute(self, ctx: CommandContext) -> Result<UndoTransactionResult, CommandError> {
        let user = ctx.user_id()?.clone();
        if ctx.tx().is_empty() || ctx.tx().contains('\0') {
            return Err(failure(&ctx, "undo transaction ID is invalid"));
        }
        // This command is itself active under that id.
        if self.transaction_id == ctx.tx() {
            return Err(failure(&ctx, "undo requires a fresh transaction ID"));
        }
        let ctx = &ctx.on_root();
        fresh::stored(ctx, || {
            fresh::act_on(
                ctx,
                || not_busy(ctx, &self.transaction_id),
                || {
                    let history = fresh_history(ctx)?
                        .user_transaction_history(&user, &self.transaction_id, &[])
                        .map_err(|error| failure(ctx, error))?;
                    let around = Around::read(ctx, &[&history])?;
                    Ok((history, around))
                },
                |(history, around)| fresh::Relies {
                    histories: vec![history],
                    around: Some(around),
                    latest_of: None,
                },
                fresh::Steps {
                    plan: |(history, around): &(_, _), live: &LiveRows<'_>| {
                        reversal(ctx, &[history], around, live)
                    },
                    check: |reversal: &Reversal, live: &LiveRows<'_>| reversal.check(ctx, live),
                    write: |reversal: Reversal| reversal.write_one(ctx, &user),
                },
            )
        })
    }
}

impl CommandHandler for UndoLastTransaction {
    fn execute(self, ctx: CommandContext) -> Result<Option<UndoTransactionResult>, CommandError> {
        undo_latest_matching(ctx, |_, _| Ok(true))
    }
}

/// Reverse the caller's latest transaction selected by a trusted domain policy.
///
/// The policy reads the history while others write, so it can run again for the
/// same transaction, when somebody changed what the undo rests on. Conflict
/// validation and inverse writes run under the local authority lock. A matching
/// conflict is returned, never skipped.
/// # Errors
/// Returns authentication, history, policy or reversal errors without forcing conflicts.
#[allow(
    clippy::needless_pass_by_value,
    reason = "a command hands over its context"
)]
pub fn undo_latest_matching(
    ctx: CommandContext,
    mut matches: impl FnMut(
        &dyn crate::server::HistoryReplayProvider,
        &TransactionHistory,
    ) -> Result<bool, String>,
) -> Result<Option<UndoTransactionResult>, CommandError> {
    let user = ctx.user_id()?.clone();
    if ctx.tx().is_empty() || ctx.tx().contains('\0') {
        return Err(failure(&ctx, "undo transaction ID is invalid"));
    }
    let ctx = &ctx.on_root();
    let mut before_undo = || {
        latest_matching(ctx, &user, &mut matches)?
            .map(|history| {
                let around = Around::read(ctx, &[&history])?;
                Ok((history, around))
            })
            .transpose()
    };
    fresh::stored(ctx, || {
        fresh::act_on(
            ctx,
            || is_at_rest(ctx, &user),
            &mut before_undo,
            |found| fresh::Relies {
                histories: found.iter().map(|(history, _)| history).collect(),
                around: found.as_ref().map(|(_, around)| around),
                latest_of: Some(user.clone()),
            },
            fresh::Steps {
                plan: |found: &Option<(_, _)>, live: &LiveRows<'_>| {
                    let Some((history, around)) = found else {
                        return Ok(Some(None));
                    };
                    Ok(reversal(ctx, &[history], around, live)?.map(Some))
                },
                check: |found: &Option<Reversal>, live: &LiveRows<'_>| {
                    found
                        .as_ref()
                        .map_or(Ok(()), |reversal| reversal.check(ctx, live))
                },
                write: |found: Option<Reversal>| {
                    found
                        .map(|reversal| reversal.write_one(ctx, &user))
                        .transpose()
                },
            },
        )
    })
}

fn latest_matching(
    ctx: &CommandContext,
    user: &crate::identity::UserId,
    matches: &mut impl FnMut(
        &dyn crate::server::HistoryReplayProvider,
        &TransactionHistory,
    ) -> Result<bool, String>,
) -> Result<Option<TransactionHistory>, CommandError> {
    let provider = fresh_history(ctx)?;
    let mut before = None;
    loop {
        let page = provider
            .user_transaction_page(user, before, 32)
            .map_err(|error| failure(ctx, error))?;
        if page.is_empty() {
            return Ok(None);
        }
        for candidate in page {
            if before.is_some_and(|cursor| candidate.first_id >= cursor) {
                return Err(failure(ctx, "transaction history cursor did not advance"));
            }
            before = Some(candidate.first_id);
            let history = provider
                .user_transaction_history(user, &candidate.transaction_id, &[])
                .map_err(|error| failure(ctx, error))?;
            // Validate ownership even for entries a domain policy would skip.
            if history.author().map_err(|error| failure(ctx, error))? != user {
                return Err(failure(ctx, "history returned another user's transaction"));
            }
            if contains_undoable_changes(&history)
                && matches(provider.as_ref(), &history).map_err(|error| failure(ctx, error))?
            {
                return Ok(Some(history));
            }
        }
    }
}

fn not_busy(ctx: &impl UndoReadContext, transaction_id: &str) -> Result<(), CommandError> {
    let transactions = &ctx.__server_ctx().registry.transactions;
    if transactions.busy(transaction_id) {
        return Err(failure(
            ctx,
            "transaction still has active commands or pending saga work",
        ));
    }
    Ok(())
}

/// Refuses while `user` has work under way that would be their latest.
fn is_at_rest(ctx: &CommandContext, user: &crate::identity::UserId) -> Result<(), CommandError> {
    let transactions = &ctx.__server_ctx().registry.transactions;
    if transactions.busy_user(user, ctx.tx()) {
        return Err(failure(
            ctx,
            "user still has active commands or pending saga work",
        ));
    }
    Ok(())
}

fn fresh_history(
    ctx: &impl UndoReadContext,
) -> Result<Arc<dyn crate::server::HistoryReplayProvider>, CommandError> {
    if ctx.tx().is_empty() || ctx.tx().contains('\0') {
        return Err(failure(ctx, "undo transaction ID is invalid"));
    }
    let provider = ctx
        .__server_ctx()
        .history_replay()
        .cloned()
        .ok_or_else(|| failure(ctx, "durable transaction history is unavailable"))?;
    if provider
        .transaction_exists(ctx.tx())
        .map_err(|error| failure(ctx, error))?
    {
        return Err(failure(ctx, "undo requires a fresh transaction ID"));
    }
    Ok(provider)
}

/// What the journal says of rows that no transaction to reverse has written.
struct Around {
    /// Who wrote the rows that go with the reversal.
    lives: closure::Lives,
    /// What went with the rows that it brings back.
    went: lost::Went,
}

fn ids(histories: &[&TransactionHistory]) -> Vec<Arc<str>> {
    let ids = histories.iter().map(|history| &history.transaction_id);
    ids.cloned().collect()
}

impl Around {
    /// Reads it for a reversal of `histories`, the newest first, from the
    /// rows as they are with nothing held. The undo looks at them again when
    /// it holds them, and reads this again when other rows go with it then.
    fn read(
        ctx: &impl UndoReadContext,
        histories: &[&TransactionHistory],
    ) -> Result<Self, CommandError> {
        let went = lost::Went::read(ctx, histories)?;
        let mut lives = closure::Lives::default();
        let server = ctx.__server_ctx().root();
        let live = LiveRows::of(&server);
        // A reversal that cannot be planned says so when it is.
        if let Ok((changes, _)) = changes_of(ctx, &live, histories)
            && let Ok(closure) = closure::Closure::of(&live, &changes)
        {
            lives.read(ctx, closure.asked(&live, &changes), &ids(histories))?;
        }
        Ok(Self { lives, went })
    }

    /// Whether `written` can change what was read.
    fn is_outdated(&self, histories: &[&TransactionHistory], written: &Written) -> bool {
        self.lives.is_outdated(written, &ids(histories))
    }
}

/// A reversal of some transactions, the newest first, that the rule allows.
struct Reversal {
    plan: ReversalPlan,
    receipts: Receipts,
    /// How many rows it writes.
    rows: usize,
    lost: Vec<crate::graph::EntityRef>,
}

/// Plans the reversal of `histories`, the newest first, from the rows as they
/// are. `None` when a row goes with it that the journal was not asked about.
fn reversal(
    ctx: &impl UndoReadContext,
    histories: &[&TransactionHistory],
    around: &Around,
    live: &LiveRows<'_>,
) -> Result<Option<Reversal>, CommandError> {
    let (changes, receipts) = changes_of(ctx, live, histories)?;
    let closure = closure::Closure::of(live, &changes).map_err(|error| failure(ctx, error))?;
    if !around.lives.has_all(&closure.asked(live, &changes)) {
        return Ok(None);
    }
    let undone = ids(histories);
    let rows = placed(ctx, live, &changes, &closure, &around.lives, &undone)?;
    let mut lost = closure.lost(live, &changes, &around.lives, &undone);
    lost.extend(around.went.after(&rows));
    let count = rows.upserts.len().saturating_add(rows.deletes.len());
    let plan = live
        .server()
        .plan_reversal(live, rows)
        .map_err(|error| failure(ctx, error))?;
    Ok(Some(Reversal {
        plan,
        receipts,
        rows: count,
        lost,
    }))
}

impl Reversal {
    fn check(&self, ctx: &CommandContext, live: &LiveRows<'_>) -> Result<(), CommandError> {
        check(ctx, &self.plan, live, Some(ctx.__write_authority()))
    }

    /// Writes the reversal of one transaction.
    fn write_one(
        self,
        ctx: &CommandContext,
        user: &crate::identity::UserId,
    ) -> Result<UndoTransactionResult, CommandError> {
        let Some((transaction_id, _)) = self.receipts.first().cloned() else {
            return Err(failure(ctx, "select at least one transaction"));
        };
        write(ctx, user, self.plan, &[(transaction_id.clone(), self.rows)])?;
        Ok(UndoTransactionResult {
            transaction_id,
            undo_transaction_id: ctx.req.tx.clone(),
            events_applied: self.rows,
            lost: self.lost,
        })
    }
}

/// Refuses a reversal that would take what is not its own, and says what it
/// writes.
fn placed(
    ctx: &impl UndoReadContext,
    live: &LiveRows<'_>,
    changes: &closure::Changes,
    closure: &closure::Closure,
    lives: &closure::Lives,
    undone: &[Arc<str>],
) -> Result<Replacement, CommandError> {
    closure
        .allow(live, changes, lives, undone)
        .map_err(|error| failure(ctx, error))?;
    Ok(closure.changes(changes))
}

/// Runs what the application and the schema say of a reversal.
fn check(
    ctx: &impl UndoReadContext,
    plan: &ReversalPlan,
    live: &LiveRows<'_>,
    writer: Option<&crate::server::WriteAuthority>,
) -> Result<(), CommandError> {
    live.server()
        .check_reversal(live, plan, ctx.__request(), writer)
        .map_err(|error| failure(ctx, error))
}

/// Writes a checked reversal and the receipt of each transaction it reverses,
/// the newest first. All of it and its end are stored as one, so a crash
/// cannot leave a part that nobody could undo or finish.
fn write(
    ctx: &CommandContext,
    user: &crate::identity::UserId,
    plan: ReversalPlan,
    reversed: &[(Arc<str>, usize)],
) -> Result<(), CommandError> {
    let server = ctx.__server_ctx();
    server
        .require_undo_backend(TransactionUndo::ENTITY_NAME_STATIC)
        .map_err(|error| failure(ctx, error))?;
    let Some((primary, _)) = reversed.first() else {
        return Err(failure(ctx, "select at least one transaction"));
    };
    if ctx.user_id()? != user {
        return Err(failure(
            ctx,
            "authenticated user changed while planning undo",
        ));
    }
    let undo = ctx.clone().for_undo(primary.clone());
    let plan_rows = plan.rows();
    let emit = || {
        let _operation = undo
            .__operation_provenance()
            .map(|provenance| server.operation_scope(provenance));
        server.write_reversal(
            plan,
            |rows| undo.emit_replace_any_batch(rows.upserts, rows.deletes),
            |error| failure(ctx, error),
        )?;
        for (transaction, count) in reversed {
            let receipt = TransactionUndo {
                id: TransactionUndoId::from(transaction.clone()),
                transaction_id: transaction.clone(),
                undo_transaction_id: ctx.req.tx.clone(),
                user_id: Arc::from(user.as_ref()),
                events_applied: *count,
            };
            ctx.clone()
                .for_undo(transaction.clone())
                .emit_set(&receipt)?;
        }
        Ok(())
    };
    // Nobody else writes these rows now, so what is noted of them is ours.
    let (rows, watch) = (plan_rows, server.registry.transactions.watch());
    server
        .persist_whole((ctx.tx(), user), emit, |error| failure(ctx, error))
        .map_err(|error| {
            let written = watch.written();
            let stored: Vec<_> = rows
                .iter()
                .filter(|row| written.rows.contains(row))
                .map(|row| format!("{}:{}", row.item_type, row.item_id))
                .collect();
            drop(written);
            if stored.is_empty() {
                return error;
            }
            let message = format!(
                "{}. This part of the undo is stored: {}",
                error.message,
                stored.join(", ")
            );
            failure(ctx, message)
        })
}

/// Whether a transaction contains any explicitly opted-in authored state.
#[must_use]
pub fn contains_undoable_changes(history: &TransactionHistory) -> bool {
    history
        .changes
        .iter()
        .any(|change| crate::item::is_undoable_entity(&change.key.item_type))
}

fn validate_target(
    ctx: &impl UndoReadContext,
    user: &crate::identity::UserId,
    history: &TransactionHistory,
) -> Result<(), CommandError> {
    if history.author().map_err(|error| failure(ctx, error))? != user {
        return Err(failure(ctx, "cannot undo another user's transaction"));
    }
    if history.transaction_id.as_ref() == ctx.tx() {
        return Err(failure(ctx, "undo requires a fresh transaction ID"));
    }
    let mut excluded: Vec<_> = history
        .changes
        .iter()
        .filter(|change| !crate::item::is_undoable_entity(&change.key.item_type))
        .map(|change| change.key.item_type.as_ref())
        .collect();
    excluded.sort_unstable();
    excluded.dedup();
    if !excluded.is_empty() {
        return Err(failure(
            ctx,
            format!(
                "transaction includes entities not opted into undo: {}",
                excluded.join(", ")
            ),
        ));
    }
    if history.predates_undo_boundary {
        return Err(failure(
            ctx,
            "transaction predates the start of undo history",
        ));
    }
    if !history.complete {
        return Err(failure(ctx, "transaction has no durable completion record"));
    }
    if history.already_undone
        || history.records.iter().any(|record| {
            record
                .provenance
                .as_ref()
                .is_some_and(|p| p.undo_of_tx.is_some())
        })
    {
        return Err(failure(
            ctx,
            "transaction is already reversed or is itself an undo",
        ));
    }
    not_busy(ctx, &history.transaction_id)
}

/// Whether `current` is what `record` says, where `last` is read from it.
///
/// A field that the record lacks came to the type later. Each reading makes a
/// value for it, so no two need to be equal, and it says nothing.
fn is_as_recorded(
    current: &Arc<dyn AnyItem>,
    last: &dyn AnyItem,
    record: &serde_json::Value,
) -> bool {
    if current.equals(last) {
        return true;
    }
    let fields = |row: &dyn AnyItem| match serde_json::to_value(row) {
        Ok(serde_json::Value::Object(fields)) => Some(fields),
        _ => None,
    };
    let (Some(current), Some(last)) = (fields(current.as_ref()), fields(last)) else {
        return false;
    };
    current.keys().chain(last.keys()).all(|name| {
        let is_made_up = record.get(name).is_none() && last.contains_key(name);
        is_made_up || current.get(name) == last.get(name)
    })
}

/// Plans the reversal of `history`. `current` reads the value of a row now, by
/// the value the transaction left. `watch` notes what was written since the
/// history was read, for a caller that keeps nobody from writing.
fn prepare_changes_with(
    ctx: &impl UndoReadContext,
    history: &TransactionHistory,
    current: impl Fn(&HistoryEntityKey, &Arc<dyn AnyItem>) -> Result<Option<Arc<dyn AnyItem>>, String>,
    watch: Option<&Watch>,
) -> Result<Replacement, CommandError> {
    let mut upserts = Vec::<Arc<dyn AnyItem>>::new();
    let mut deletes = Vec::<Arc<dyn AnyItem>>::new();
    let mut conflicts = Vec::new();
    let mut unreadable = Vec::new();
    let mut unexplained = Vec::new();
    for change in &history.changes {
        ctx.__server_ctx()
            .require_undo_backend(&change.key.item_type)
            .map_err(|error| failure(ctx, error))?;
        let name = format!("{}:{}", change.key.item_type, change.key.item_id);
        let taken = Taken::of(ctx.__server_ctx(), history, change);
        if change.has_conflict && taken.is_none() {
            conflicts.push(name);
            continue;
        }
        let last = ctx
            .__server_ctx()
            .parse_item(&change.key.item_type, change.last.item.clone());
        let Some(last) = last else {
            return Err(failure(ctx, format!("cannot decode historical {name}")));
        };
        let current = match current(&change.key, &last) {
            Ok(current) => current,
            Err(why) => {
                unreadable.push(why);
                continue;
            }
        };
        let is_set = change.last.change_type == MEventType::SET;
        let matches = current.as_ref().map_or(!is_set, |current| {
            is_set && is_as_recorded(current, last.as_ref(), &change.last.item)
        });
        if let (false, Some(taken), Some(current)) = (matches, &taken, &current) {
            upserts.push(taken.give_back(current));
            continue;
        }
        if !matches {
            // The history was read before this value was.
            if change.has_conflict
                || watch.is_some_and(|watch| watch.written().rows.contains(&change.key))
            {
                conflicts.push(name);
            } else {
                unexplained.push(name);
            }
            continue;
        }
        if let Some(before) = change
            .before
            .as_ref()
            .filter(|event| event.change_type == MEventType::SET)
        {
            let item = ctx
                .__server_ctx()
                .parse_item(&change.key.item_type, before.item.clone())
                .ok_or_else(|| {
                    failure(
                        ctx,
                        format!(
                            "cannot decode prior {}:{}",
                            change.key.item_type, change.key.item_id
                        ),
                    )
                })?;
            if item.id() != change.key.item_id {
                return Err(failure(ctx, "historical entity identity mismatch"));
            }
            upserts.push(item);
        } else if let Some(current) = current {
            deletes.push(current);
        }
    }
    if !conflicts.is_empty() {
        return Err(failure(
            ctx,
            format!("undo conflicts with later edits: {}", conflicts.join(", ")),
        ));
    }
    if !unreadable.is_empty() {
        return Err(failure(
            ctx,
            format!("undo cannot check its rows: {}", unreadable.join(", ")),
        ));
    }
    if !unexplained.is_empty() {
        return Err(failure(
            ctx,
            format!(
                "undo found a value that no recorded edit left: {}",
                unexplained.join(", ")
            ),
        ));
    }
    Ok(Replacement { upserts, deletes })
}

/// Restrict transaction-history reads to the authenticated originating user.
pub(crate) fn own_history(
    ctx: &ReportContext,
    tx: &str,
) -> Result<Vec<crate::wire::MEvent>, String> {
    let user = ctx.req.user_id().map_err(|error| error.to_string())?;
    let provider = ctx
        .__server_ctx()
        .history_replay()
        .ok_or("durable transaction history is unavailable")?;
    let history = provider.user_transaction_history(user, tx, &[])?;
    if history.author()? != user {
        return Err("cannot inspect another user's transaction".into());
    }
    Ok(history
        .records
        .into_iter()
        .map(|record| record.event)
        .collect())
}
