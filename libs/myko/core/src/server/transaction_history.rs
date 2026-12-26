//! Backend-independent transaction history consumed by reversal planning.
use std::sync::Arc;

use super::{EventRecord, HistoryEntityKey};
use crate::wire::{MEvent, MEventType};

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
#[allow(clippy::struct_excessive_bools)]
pub struct TransactionHistory {
    pub transaction_id: Arc<str>,
    pub records: Vec<EventRecord>,
    pub changes: Vec<TransactionChange>,
    pub already_undone: bool,
    pub complete: bool,
    /// Whether a crash interrupted it, so the records are a part of it.
    pub interrupted: bool,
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
    /// The row as it was last. It is a removal when the log has one, and a SET
    /// when the row closed with its partition.
    pub last: MEvent,
    /// The log revision at which it was that.
    pub row_id: i64,
}

impl GoneRow {
    /// Whether the row was there when something was removed at the log
    /// revision `removal`, and is gone since.
    #[must_use]
    pub fn is_gone_since(&self, removal: i64) -> bool {
        if self.was_removed() {
            self.row_id >= removal
        } else {
            self.row_id <= removal
        }
    }

    /// Whether the log says that it was removed.
    #[must_use]
    pub fn was_removed(&self) -> bool {
        self.last.change_type == MEventType::DEL
    }
}

/// A row that goes with others, as one that `ensure_for` makes goes with the
/// rows that it is made for. When one of those goes, the row goes, and the log
/// need not say so.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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

/// One change of a row, as [`OnlyServer`] looks at it.
#[derive(Clone, Copy, Debug)]
pub struct RowWrite {
    pub revision: i64,
    pub is_removal: bool,
    /// Its command names a user or a connection.
    pub by_person: bool,
    /// As in [`RowChange`].
    pub is_cancelled: bool,
}

/// Finds whether only the server wrote a row since it was made.
///
/// Show it the changes of the row from the newest to the oldest, until it has
/// seen enough. A row that a person wrote and that
/// the server wrote again later still holds what the person wrote. Changes
/// that cancel out count for nothing.
#[derive(Debug)]
pub struct OnlyServer {
    /// The revisions at which something that the row goes with was removed.
    removals: Vec<i64>,
    newer: Option<i64>,
}

impl OnlyServer {
    #[must_use]
    pub const fn new(removals: Vec<i64>) -> Self {
        Self {
            removals,
            newer: None,
        }
    }

    /// [`Seen::Made`] when only the server wrote it, and [`Seen::InTheWay`]
    /// when a person did. A row with no more changes is the server's.
    pub fn see(&mut self, write: RowWrite) -> Seen {
        if write.is_cancelled {
            return Seen::GoOn;
        }
        let went_between = self.newer.is_some_and(|newer| {
            self.removals
                .iter()
                .any(|removal| (write.revision..newer).contains(removal))
        });
        self.newer = Some(write.revision);
        if write.is_removal || went_between {
            Seen::Made
        } else if write.by_person {
            Seen::InTheWay
        } else {
            Seen::GoOn
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_went_with_a_removal_when_it_was_there_until_then() {
        let gone = |change_type, row_id| GoneRow {
            last: MEvent {
                item: serde_json::Value::Null,
                change_type,
                item_type: "Row".into(),
                created_at: "".into(),
                tx: "".into(),
                source_id: None,
            },
            row_id,
        };
        // The log says when it was removed.
        assert!(!gone(MEventType::DEL, 4).is_gone_since(5));
        assert!(gone(MEventType::DEL, 5).is_gone_since(5));
        // It closed with its partition, so it was written before.
        assert!(gone(MEventType::SET, 4).is_gone_since(5));
        assert!(!gone(MEventType::SET, 6).is_gone_since(5));
    }

    #[test]
    fn a_row_is_the_servers_until_a_person_wrote_it() {
        // The changes of a row, the newest first. Its parent went at 5.
        let is_in_the_way = |changes: &[RowWrite]| {
            let mut only_server = OnlyServer::new(vec![5]);
            changes
                .iter()
                .map(|change| only_server.see(*change))
                .find(|seen| *seen != Seen::GoOn)
                == Some(Seen::InTheWay)
        };
        let server = |revision| RowWrite {
            revision,
            is_removal: false,
            by_person: false,
            is_cancelled: false,
        };
        let person = |revision| RowWrite {
            by_person: true,
            ..server(revision)
        };
        assert!(!is_in_the_way(&[server(9), server(8)]));
        assert!(is_in_the_way(&[server(9), person(8)]));
        // That write was undone.
        let undone = RowWrite {
            is_cancelled: true,
            ..person(8)
        };
        assert!(!is_in_the_way(&[server(9), undone]));
        // What a person wrote was removed, by the log or with its parent.
        let removed = RowWrite {
            is_removal: true,
            ..server(8)
        };
        assert!(!is_in_the_way(&[server(9), removed, person(7)]));
        assert!(!is_in_the_way(&[server(9), person(4)]));
    }
}
