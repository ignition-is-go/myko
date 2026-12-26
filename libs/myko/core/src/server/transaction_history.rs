//! Backend-independent transaction history consumed by reversal planning.
use std::sync::Arc;

use super::{EventRecord, HistoryEntityKey};
use crate::wire::MEvent;

/// Stable keyset cursor for an original, completed user transaction.
#[derive(Clone, Debug)]
pub struct UserTransaction {
    pub transaction_id: Arc<str>,
    pub first_id: i64,
}

#[derive(Clone, Debug)]
pub struct TransactionChange {
    pub key: HistoryEntityKey,
    pub before: Option<MEvent>,
    pub last: MEvent,
    pub last_id: i64,
    pub latest_id: i64,
    pub has_conflict: bool,
    pub blocking_record: Option<EventRecord>,
}

#[derive(Clone, Debug)]
pub struct TransactionHistory {
    pub transaction_id: Arc<str>,
    pub records: Vec<EventRecord>,
    pub changes: Vec<TransactionChange>,
    pub already_undone: bool,
    pub complete: bool,
    pub predates_undo_boundary: bool,
}

impl TransactionHistory {
    /// Reject unknown or mixed authors rather than treating connection IDs as users.
    /// # Errors
    /// Returns an error if any event lacks the same verified originating user.
    pub fn author(&self) -> Result<&crate::identity::UserId, String> {
        let author = self
            .records
            .first()
            .and_then(|record| record.provenance.as_ref())
            .and_then(|provenance| provenance.actor_user_id.as_ref())
            .ok_or_else(|| "transaction has no authenticated author".to_owned())?;
        if self.records.iter().any(|record| {
            record.provenance.as_ref().is_none_or(|p| {
                p.actor_user_id.as_ref() != Some(author) || p.request_tx != self.transaction_id
            })
        }) {
            return Err("transaction has unknown or mixed authenticated authors".into());
        }
        Ok(author)
    }
}

/// A row that is gone, and that no command removed.
#[derive(Clone, Debug)]
pub struct GoneRow {
    /// The row as it was last.
    pub last: MEvent,
    /// The log revision at which it was that.
    pub row_id: i64,
}

/// A row that `ensure_for` makes, with the rows that it makes it for. When one
/// of those goes, the row goes, and the log need not say so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnsuredRow {
    pub key: HistoryEntityKey,
    pub parents: Vec<HistoryEntityKey>,
    /// Only the changes up to this log revision count.
    pub until: i64,
}

/// One change of a row, as [`SinceMade`] looks at it.
#[derive(Clone, Copy, Debug)]
pub struct RowChange<'a> {
    /// The transaction that it is a part of, when the user in question made it.
    pub own: Option<&'a str>,
    pub is_removal: bool,
    /// A command made it, whoever sent the command.
    pub by_command: bool,
    /// Its transaction was undone, or is an undo that stands.
    pub is_cancelled: bool,
}

/// Finds what stands between a row and the write that made it.
///
/// Show it the changes of the row from the newest to the oldest, until it has
/// seen enough. The write that made the row is one that no command did. The
/// caller then looks whether the row was gone before that write, and only then
/// has the write made it. Changes that cancel out count for nothing, and the
/// ones of `among` are collected. No value is looked at.
#[derive(Debug)]
pub struct SinceMade<'a> {
    among: &'a [Arc<str>],
    edits: Vec<Arc<str>>,
}

/// What [`SinceMade`] says to a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// Show it the next older one.
    GoOn,
    /// This one made the row, if there was no row before.
    Made,
    /// Something else is in the way.
    InTheWay,
}

impl<'a> SinceMade<'a> {
    #[must_use]
    pub const fn new(among: &'a [Arc<str>]) -> Self {
        Self {
            among,
            edits: Vec::new(),
        }
    }

    pub fn see(&mut self, change: RowChange<'_>) -> Seen {
        if change.is_cancelled {
            return Seen::GoOn;
        }
        if let Some(own) = change.own
            && let Some(edit) = self.among.iter().find(|tx| ***tx == *own)
        {
            if !self.edits.contains(edit) {
                self.edits.push(Arc::clone(edit));
            }
            return Seen::GoOn;
        }
        if change.is_removal || change.by_command {
            Seen::InTheWay
        } else {
            Seen::Made
        }
    }

    /// The transactions of `among` that changed the row since.
    #[must_use]
    pub fn edits(self) -> Vec<Arc<str>> {
        self.edits
    }
}
