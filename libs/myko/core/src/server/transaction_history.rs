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

/// One change of a row, as [`Life`] looks at it.
#[derive(Clone, Copy, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is one fact that the log holds of a change"
)]
pub struct RowChange<'a> {
    pub revision: i64,
    /// The transaction that it is a part of. `None` for what came after the
    /// end of its transaction, which no undo of that takes away.
    pub transaction: Option<&'a str>,
    pub is_removal: bool,
    /// Its command names a user or a connection.
    pub by_person: bool,
    /// A command made it, whoever sent the command.
    pub by_command: bool,
    /// Its transaction was undone, or is an undo that stands.
    pub is_cancelled: bool,
}

/// One write that stands in the life of a row.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Wrote {
    /// A transaction that an undo can take away, and whether it removed the
    /// row.
    Undoable(Arc<str>, bool),
    Person,
    Server {
        by_command: bool,
    },
}

/// Reads who wrote a row since it last began to exist.
///
/// Show it the changes of the row from the newest to the oldest, until it says
/// that it has seen enough. The row began after its last removal, and after
/// the last removal of a row that it goes with, which the log does not record
/// for the row itself. Changes that cancel out count for nothing. No value is
/// looked at.
#[derive(Debug)]
pub struct Life<'a> {
    among: &'a [Arc<str>],
    /// The revisions at which something that the row goes with was removed.
    removals: Vec<i64>,
    newer: Option<i64>,
    writes: Vec<Wrote>,
}

impl<'a> Life<'a> {
    /// `among` are the transactions that an undo can take away.
    #[must_use]
    pub const fn new(among: &'a [Arc<str>], removals: Vec<i64>) -> Self {
        Self {
            among,
            removals,
            newer: None,
            writes: Vec::new(),
        }
    }

    /// Whether to show it the next older change.
    pub fn see(&mut self, change: RowChange<'_>) -> bool {
        if change.is_cancelled {
            return true;
        }
        let went_between = self.newer.is_some_and(|newer| {
            let between = change.revision..newer;
            self.removals
                .iter()
                .any(|removal| between.contains(removal))
        });
        self.newer = Some(change.revision);
        if went_between {
            return false;
        }
        let undoable = change
            .transaction
            .and_then(|tx| self.among.iter().find(|among| ***among == *tx));
        let (wrote, goes_on) = match undoable {
            Some(tx) => (Wrote::Undoable(Arc::clone(tx), change.is_removal), true),
            None if change.is_removal => return false,
            None if change.by_person => (Wrote::Person, false),
            None => {
                let by_command = change.by_command;
                (Wrote::Server { by_command }, true)
            }
        };
        self.writes.push(wrote);
        goes_on
    }

    #[must_use]
    pub fn into_row(self) -> RowLife {
        RowLife(self.writes)
    }
}

/// Who wrote a row since it last began to exist, the newest first, up to the
/// first write that no undo of the transactions asked about takes away.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowLife(Vec<Wrote>);

/// Whose a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stands {
    /// A person wrote it, or the log does not know the row.
    Person,
    /// Only the server wrote it. `as_made` when one write that no command
    /// did made it, and nothing wrote it since.
    Server { as_made: bool },
    /// Nobody wrote it.
    Nothing,
}

impl RowLife {
    /// Whose the row is once the transactions `undone` are taken away.
    #[must_use]
    pub fn without(&self, undone: &[Arc<str>]) -> Stands {
        let (mut writes, mut made_by_command) = (0_usize, false);
        for wrote in &self.0 {
            match wrote {
                Wrote::Undoable(tx, _) if undone.contains(tx) => {}
                // Its own removal stands. The row began after it.
                Wrote::Undoable(_, true) => break,
                Wrote::Undoable(_, false) | Wrote::Person => return Stands::Person,
                Wrote::Server { by_command } => {
                    writes = writes.saturating_add(1);
                    made_by_command = *by_command;
                }
            }
        }
        match writes {
            0 if self.0.is_empty() => Stands::Person,
            0 => Stands::Nothing,
            writes => Stands::Server {
                as_made: writes == 1 && !made_by_command,
            },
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

    fn server(revision: i64) -> RowChange<'static> {
        RowChange {
            revision,
            transaction: None,
            is_removal: false,
            by_person: false,
            by_command: false,
            is_cancelled: false,
        }
    }

    fn person(revision: i64) -> RowChange<'static> {
        RowChange {
            by_person: true,
            by_command: true,
            ..server(revision)
        }
    }

    /// Whose a row with these changes is, the newest first, when its parent
    /// went at 5 and `undone` of the transactions `a` and `b` are taken away.
    fn stands(changes: &[RowChange<'_>], undone: &[&str]) -> Stands {
        let among: Vec<Arc<str>> = vec!["a".into(), "b".into()];
        let mut life = Life::new(&among, vec![5]);
        for change in changes {
            if !life.see(*change) {
                break;
            }
        }
        let undone: Vec<Arc<str>> = undone.iter().map(|tx| Arc::from(*tx)).collect();
        life.into_row().without(&undone)
    }

    #[test]
    fn a_row_is_the_servers_until_a_person_wrote_it() {
        let made = Stands::Server { as_made: true };
        let rewritten = Stands::Server { as_made: false };
        assert_eq!(stands(&[server(8)], &[]), made);
        assert_eq!(stands(&[server(9), server(8)], &[]), rewritten);
        assert_eq!(stands(&[server(9), person(8)], &[]), Stands::Person);
        // A command without a person made it.
        let command = RowChange {
            by_command: true,
            ..server(8)
        };
        assert_eq!(stands(&[command], &[]), rewritten);
        // That write was undone.
        let undone = RowChange {
            is_cancelled: true,
            ..person(9)
        };
        assert_eq!(stands(&[undone, server(8)], &[]), made);
        // What a person wrote was removed, by the log or with its parent.
        let removed = RowChange {
            is_removal: true,
            ..server(8)
        };
        assert_eq!(stands(&[server(9), removed, person(7)], &[]), made);
        assert_eq!(stands(&[server(9), person(4)], &[]), made);
        // The log does not know it.
        assert_eq!(stands(&[], &[]), Stands::Person);
    }

    #[test]
    fn a_write_counts_until_its_transaction_is_taken_away() {
        let own = |revision, transaction| RowChange {
            transaction: Some(transaction),
            ..person(revision)
        };
        let changes = [own(9, "b"), own(8, "a"), server(7)];
        let made = Stands::Server { as_made: true };
        assert_eq!(stands(&changes, &["a", "b"]), made);
        assert_eq!(stands(&changes, &["b"]), Stands::Person);
        assert_eq!(stands(&changes, &[]), Stands::Person);
        // Somebody else wrote it before.
        let theirs = [own(9, "a"), person(8), server(7)];
        assert_eq!(stands(&theirs, &["a"]), Stands::Person);
        // A removal of one's own ends the row unless it is taken away.
        let removal = RowChange {
            is_removal: true,
            ..own(8, "a")
        };
        let again = [server(9), removal, person(7)];
        assert_eq!(stands(&again, &["b"]), made);
        assert_eq!(stands(&again, &["a"]), Stands::Person);
        // Only their own writes.
        assert_eq!(stands(&[own(9, "a")], &["a"]), Stands::Nothing);
    }
}
