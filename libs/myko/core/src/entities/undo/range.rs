//! Checked multi-transaction reversal and inspectable, user-scoped history.
use super::{
    Around, UndoReadContext, check, contains_undoable_changes,
    ensured::{Ensured, Reversed},
    failure, fresh, fresh_history, is_at_rest,
    keyed::Keyed,
    placed, prepare_changes_with, validate_target, write,
};
use crate::{
    command::{CommandContext, CommandError, CommandHandler},
    item::AnyItem,
    prelude::*,
    server::{
        HistoryEntityKey, HistoryReplayProvider, LiveRows, Replacement, ReversalPlan,
        TransactionHistory, aside,
    },
    store::transactions::Watch,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[myko_report_output]
pub struct UndoConflict {
    pub transaction_id: Arc<str>,
    pub user_id: Option<Arc<str>>,
    pub is_other_user: bool,
    pub entity_type: Arc<str>,
    pub entity_id: Arc<str>,
    pub created_at: Arc<str>,
}
#[myko_report_output]
#[allow(clippy::struct_excessive_bools)]
pub struct UndoLogEntry {
    pub transaction_id: Arc<str>,
    pub first_id: i64,
    pub command: Arc<str>,
    pub context: Option<String>,
    pub created_at: Arc<str>,
    pub entity_types: Vec<Arc<str>>,
    pub entities_changed: usize,
    /// Whether a crash interrupted it. Then this is what it wrote until then,
    /// and nobody was told that it was done.
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default)]
    pub entity_diffs: Arc<Vec<super::UndoEntityDiff>>,
    #[serde(default)]
    pub diffs_complete: bool,
    #[serde(default)]
    pub validation_deferred: bool,
    #[serde(default)]
    pub details_truncated: bool,
    #[serde(default)]
    pub affected_entities: Vec<crate::graph::EntityRef>,
    /// Whether undoing the entire prefix through this entry is currently blocked.
    pub blocked_reason: Option<String>,
    pub conflicts: Vec<UndoConflict>,
}
#[myko_report_output]
pub struct UndoLogPage {
    pub entries: Vec<UndoLogEntry>,
    pub next_before: Option<i64>,
}
#[myko_report_output]
pub struct UndoBatchResult {
    pub transactions_undone: usize,
    pub entities_changed: usize,
    /// Rows in partitions that went with what was deleted, and whose values
    /// this undo did not bring back.
    #[serde(default)]
    pub lost: Vec<crate::graph::EntityRef>,
}
#[myko_command(UndoLogPage)]
pub struct GetUndoTransactions {
    pub limit: usize,
}
impl CommandHandler for GetUndoTransactions {
    fn execute(self, ctx: CommandContext) -> Result<UndoLogPage, CommandError> {
        undo_log_matching(&ctx, self.limit, |_, _| Ok(true))
    }
}
#[myko_command(UndoBatchResult)]
pub struct UndoTransactions {
    /// Newest first, covering a contiguous prefix of eligible user actions.
    pub transaction_ids: Vec<Arc<str>>,
}
impl CommandHandler for UndoTransactions {
    fn execute(self, ctx: CommandContext) -> Result<UndoBatchResult, CommandError> {
        undo_range_matching(&ctx, &self.transaction_ids, |_, _| Ok(true))
    }
}

struct Planned {
    /// The row before the reversal.
    now: Option<Arc<dyn AnyItem>>,
    after: Option<Arc<dyn AnyItem>>,
}
type Overlay = HashMap<HistoryEntityKey, Planned>;
type Policy<'a> =
    &'a mut dyn FnMut(&dyn HistoryReplayProvider, &TransactionHistory) -> Result<bool, String>;

fn candidates(
    ctx: &impl UndoReadContext,
    limit: usize,
    matches: Policy<'_>,
) -> Result<Vec<(i64, TransactionHistory)>, CommandError> {
    if !(1..=200).contains(&limit) {
        return Err(failure(ctx, "undo history limit must be between 1 and 200"));
    }
    let user = ctx.undo_actor()?;
    let provider = fresh_history(ctx)?;
    let mut before = None;
    let mut selected = Vec::new();
    let mut ignored = Vec::new();
    loop {
        let page = provider
            .user_transaction_page(user, before, 32)
            .map_err(|e| failure(ctx, e))?;
        if page.is_empty() {
            break;
        }
        for candidate in page {
            if before.is_some_and(|cursor| candidate.first_id >= cursor) {
                return Err(failure(ctx, "transaction history cursor did not advance"));
            }
            before = Some(candidate.first_id);
            let history = provider
                .user_transaction_history(user, &candidate.transaction_id, &ignored)
                .map_err(|e| failure(ctx, e))?;
            if history.author().map_err(|e| failure(ctx, e))? != user {
                return Err(failure(ctx, "history returned another user's transaction"));
            }
            if contains_undoable_changes(&history)
                && matches(provider.as_ref(), &history).map_err(|e| failure(ctx, e))?
            {
                ignored.push(candidate.transaction_id);
                selected.push((candidate.first_id, history));
                if selected.len() == limit {
                    return Ok(selected);
                }
            }
        }
    }
    Ok(selected)
}

fn extend(
    ctx: &impl UndoReadContext,
    live: &LiveRows<'_>,
    history: &TransactionHistory,
    overlay: &mut Overlay,
    watch: Option<&Watch>,
) -> Result<usize, CommandError> {
    validate_target(ctx, ctx.undo_actor()?, history)?;
    let read = RefCell::new(HashMap::new());
    let current = |key: &HistoryEntityKey, last: &Arc<dyn AnyItem>| {
        if let Some(planned) = overlay.get(key) {
            return Ok(planned.after.clone());
        }
        let now = live.row(last)?;
        read.borrow_mut().insert(key.clone(), now.clone());
        Ok(now)
    };
    let Replacement { upserts, deletes } = prepare_changes_with(ctx, history, current, watch)?;
    let count = upserts.len().saturating_add(deletes.len());
    let mut read = read.into_inner();
    let upserts = upserts.into_iter().map(|item| (item, true));
    for (item, stays) in upserts.chain(deletes.into_iter().map(|item| (item, false))) {
        let key = HistoryEntityKey::new(item.entity_type(), item.id());
        let now = read.remove(&key).flatten();
        let after = stays.then_some(item);
        overlay
            .entry(key)
            .and_modify(|planned| planned.after.clone_from(&after))
            .or_insert(Planned { now, after });
    }
    Ok(count)
}

fn changes(live: &LiveRows<'_>, overlay: &Overlay, reversed: Reversed<'_>) -> Replacement {
    let mut changes = Replacement::default();
    for planned in overlay.values() {
        match (&planned.after, &planned.now) {
            (Some(after), _) => changes.upserts.push(Arc::clone(after)),
            (None, Some(now)) => changes.deletes.push(Arc::clone(now)),
            (None, None) => {}
        }
    }
    reversed.drop_ensured(live, &mut changes);
    changes
}

fn log_entry(
    first_id: i64,
    history: &TransactionHistory,
    blocked_reason: Option<String>,
) -> UndoLogEntry {
    let first = history.records.first();
    let command = first
        .and_then(|record| record.provenance.as_ref())
        .map_or_else(|| Arc::from("Edit"), |p| p.command_id.clone());
    let mut kinds: Vec<Arc<str>> = history
        .changes
        .iter()
        .map(|change| change.key.item_type.clone())
        .collect();
    kinds.sort();
    kinds.dedup();
    let conflicts = history
        .changes
        .iter()
        .filter_map(|change| {
            let record = change.blocking_record.as_ref()?;
            Some(UndoConflict {
                transaction_id: record.event.tx.clone(),
                is_other_user: record
                    .provenance
                    .as_ref()
                    .and_then(|p| p.actor_user_id.as_ref())
                    .is_some_and(|actor| history.author().is_ok_and(|user| user != actor)),
                user_id: record
                    .provenance
                    .as_ref()
                    .and_then(|p| p.actor_user_id.as_ref())
                    .map(|user| Arc::from(user.as_ref())),
                entity_type: change.key.item_type.clone(),
                entity_id: change.key.item_id.clone(),
                created_at: record.event.created_at.clone(),
            })
        })
        .collect();
    UndoLogEntry {
        transaction_id: history.transaction_id.clone(),
        context: None,
        first_id,
        command,
        created_at: first
            .map(|record| record.event.created_at.clone())
            .unwrap_or_default(),
        entity_types: kinds,
        entities_changed: history.changes.len(),
        interrupted: history.interrupted,
        entity_diffs: Arc::new(Vec::new()),
        diffs_complete: false,
        validation_deferred: false,
        details_truncated: false,
        affected_entities: Vec::new(),
        blocked_reason,
        conflicts,
    }
}

/// Inspect eligible user transactions and whether each prefix can be reversed.
/// # Errors
/// Returns authentication, persistence or history-selection errors.
pub fn undo_log_matching(
    ctx: &impl UndoReadContext,
    limit: usize,
    mut matches: impl FnMut(&dyn HistoryReplayProvider, &TransactionHistory) -> Result<bool, String>,
) -> Result<UndoLogPage, CommandError> {
    ctx.undo_actor()?;
    // It keeps nobody from writing. An undo checks all of it again.
    let server = ctx.__server_ctx().root();
    let watch = server.registry.transactions.watch();
    fresh::settle(ctx)?;
    let (histories, ensured, keyed) = aside(|| {
        let histories = candidates(ctx, limit, &mut matches)?;
        let all: Vec<_> = histories.iter().map(|(_, history)| history).collect();
        let ensured = Ensured::read(ctx, &all)?;
        let keyed = Keyed::read(ctx, &all)?;
        Ok((histories, ensured, keyed))
    })?;
    let next_before = (histories.len() == limit)
        .then(|| histories.last().map(|(id, _)| *id))
        .flatten();
    let ids: Vec<_> = histories
        .iter()
        .map(|(_, history)| history.transaction_id.clone())
        .collect();
    let live = LiveRows::of(&server);
    let mut overlay = Overlay::new();
    let mut hard_error: Option<String> = None;
    let mut entries = Vec::new();
    for (index, (first_id, history)) in histories.into_iter().enumerate() {
        let reversed = Reversed {
            ensured: &ensured,
            keyed: &keyed,
            transactions: ids.get(..=index).unwrap_or_default(),
        };
        if hard_error.is_none()
            && let Err(error) = extend(ctx, &live, &history, &mut overlay, Some(&watch))
        {
            hard_error = Some(error.message);
        }
        let reason = hard_error.clone().or_else(|| {
            placed(ctx, changes(&live, &overlay, reversed), reversed, &live)
                .and_then(|plan| check(ctx, &plan, &live, None))
                .err()
                .map(|error| error.message)
        });
        entries.push(log_entry(first_id, &history, reason));
    }
    Ok(UndoLogPage {
        entries,
        next_before,
    })
}

/// Revalidate and undo a newest-first prefix in one coordinated request.
/// All conflicts and final-state dependencies are checked before any inverse write.
/// # Errors
/// Returns stale-selection, authorization, conflict, dependency or persistence errors.
pub fn undo_range_matching(
    ctx: &CommandContext,
    ids: &[Arc<str>],
    mut matches: impl FnMut(&dyn HistoryReplayProvider, &TransactionHistory) -> Result<bool, String>,
) -> Result<UndoBatchResult, CommandError> {
    let user = ctx.user_id()?.clone();
    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        return Err(failure(
            ctx,
            "undo selection contains duplicate transactions",
        ));
    }
    let ctx = &ctx.clone().on_root();
    let is_selection = |histories: &[(i64, TransactionHistory)]| {
        histories
            .iter()
            .map(|(_, history)| &history.transaction_id)
            .eq(ids)
    };
    fresh::stored(ctx, || {
        fresh::act_on(
            ctx,
            || is_at_rest(ctx, &user),
            || {
                let histories = candidates(ctx, ids.len(), &mut matches)?;
                let around = Around::read(
                    ctx,
                    &histories
                        .iter()
                        .map(|(_, history)| history)
                        .collect::<Vec<_>>(),
                )?;
                Ok((histories, around))
            },
            |(histories, around)| fresh::Relies {
                histories: histories.iter().map(|(_, history)| history).collect(),
                around: Some(around),
                // Another selection is refused, whatever was written since.
                latest_of: is_selection(histories).then(|| user.clone()),
            },
            fresh::Steps {
                plan: |(histories, around): &(Vec<_>, Around), live: &LiveRows<'_>| {
                    if !is_selection(histories) {
                        return Err(failure(
                            ctx,
                            "Undo history changed. Refresh the log and select the range again.",
                        ));
                    }
                    planned_range(ctx, histories, around, ids, live)
                },
                check: |range: &PlannedRange, live: &LiveRows<'_>| {
                    check(ctx, &range.plan, live, Some(ctx.__write_authority()))
                },
                write: |range: PlannedRange| {
                    write(ctx, &user, range.plan, &range.receipts)?;
                    Ok(range.result)
                },
            },
        )
    })
}

struct PlannedRange {
    plan: ReversalPlan,
    /// Each transaction, and how many rows its reversal changes.
    receipts: Vec<(Arc<str>, usize)>,
    result: UndoBatchResult,
}

fn planned_range(
    ctx: &CommandContext,
    histories: &[(i64, TransactionHistory)],
    around: &Around,
    ids: &[Arc<str>],
    live: &LiveRows<'_>,
) -> Result<PlannedRange, CommandError> {
    let mut overlay = Overlay::new();
    let mut receipts = Vec::new();
    for (_, history) in histories {
        let count = extend(ctx, live, history, &mut overlay, None)?;
        receipts.push((history.transaction_id.clone(), count));
    }
    let undone = Reversed {
        ensured: &around.ensured,
        keyed: &around.keyed,
        transactions: ids,
    };
    let changes = changes(live, &overlay, undone);
    let result = UndoBatchResult {
        transactions_undone: ids.len(),
        entities_changed: changes.upserts.len().saturating_add(changes.deletes.len()),
        lost: around.lost.after(&changes),
    };
    let plan = placed(ctx, changes, undone, live)?;
    Ok(PlannedRange {
        plan,
        receipts,
        result,
    })
}
