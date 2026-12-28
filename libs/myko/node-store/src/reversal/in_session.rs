//! Undo for a person, in a session.
//!
//! Any server that holds the data serves it. What was done in one session is
//! undone in another, at another server, and after the first has ended. The
//! server reads every entry it holds of the root to answer, so the cost grows
//! with the root and not with what the person did.

use std::{collections::BTreeSet, sync::Arc};

use myko_entry::{
    Authority, ChainId, Edit, EntryId, FieldEdit, FieldEdits, FinishedParts, Operation, Origin,
    Payload, PrincipalId, Root, Seen, Sequence, Signer, Subject, TypeName, Undoes,
};
use myko_journal::{Journal, JournalError};
use myko_node::{
    Alternate, Draft, Node, Refusal as NotKept, SessionOver, Shown, Verdict, WriteError,
};

use super::{Did, Histories, Refusal, RowPlan};

/// One transaction of a person, in the list that they undo from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    pub did: Did,
    /// Every change of it that this node holds.
    pub changes: Vec<EntryId>,
    /// It took back something that the person did before.
    pub is_undo: bool,
    /// Why this node cannot undo it now.
    pub refused: Option<Refusal>,
}

/// What an undo does at a node that knows it lacks a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parts {
    /// It is refused, and the refusal names the parts.
    All,
    /// It takes back the parts that are here. The others stay as they are, and
    /// can be undone once they arrive.
    Held,
}

/// What an undo does where the value to put back was written at a major below
/// the root's level. Only a reader of the type can bring it up, and a node has
/// none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Older {
    /// It is refused.
    Refuse,
    /// It leaves the field empty. Whoever holds the key of a session can write
    /// at an older major, so without this they could keep a later change of the
    /// person from being undone.
    Empty,
}

/// An undo that a person asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// The transaction to undo.
    pub undoes: Did,
    /// The id of the undo's own transaction, new in the session.
    pub transaction: Arc<str>,
    pub command: Arc<str>,
    pub parts: Parts,
    pub older: Older,
}

/// An undo that was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undone {
    pub did: Did,
    /// Its changes, one for each row.
    pub changes: Vec<EntryId>,
}

/// A row that cannot be put back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    pub ty: TypeName,
    pub subject: Subject,
    /// An entry that is in the way, when one is known.
    pub by: Option<EntryId>,
}

/// Why an undo did not come to its end.
///
/// Nothing was written, unless it says [`UndoRefused::Partly`] or a commit
/// failed. After a failed commit the node is stopped, and what was stored shows
/// when it opens again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UndoRefused {
    #[error(transparent)]
    Refusal(#[from] Refusal),
    #[error("{0:?} is not something that the person of the session did")]
    NotTheirs(Box<Did>),
    /// Somebody changed the row since, or the person did in a later
    /// transaction.
    #[error("{:?} was changed since", .0.subject)]
    InTheWay(Box<Blocked>),
    /// The value to put back was written at a major below the root's level, and
    /// only a reader of the type can bring it up.
    #[error("the value to put back in {:?} is of an older major", .0.subject)]
    OlderMajor(Box<Blocked>),
    #[error("the person signed out of this session, and can undo after they sign in again")]
    SignedOut,
    #[error("this session has ended, and the person can undo after they sign in again")]
    SessionEnded,
    /// The owner withdrew the sign-in, or the grant to write this.
    #[error("the person's access to this was withdrawn")]
    AccessWithdrawn,
    /// The person may write it, and this session was not given the right.
    #[error("this session may not write all that the undo changes")]
    OutsideSession,
    /// The write failed for another reason.
    #[error(transparent)]
    Write(Box<WriteError>),
    /// Some of it was written before `why` came, such as the end of the session.
    /// Each of these changes stands as any other of its session does. So one that
    /// no voter confirms in the time of the session ends with it. Asking again,
    /// in a session that holds, does what is left.
    #[error("{} changes were written, and then the undo stopped: {why}", .changes.len())]
    Partly {
        /// The changes that were written.
        changes: Vec<EntryId>,
        why: Box<Self>,
    },
}

impl From<WriteError> for UndoRefused {
    fn from(error: WriteError) -> Self {
        match error {
            // The session holds, so one that lies under another root is of
            // another owner than this root's.
            WriteError::NotAccepted(Verdict::Refused(
                NotKept::OutsideSessionRights | NotKept::UnderAnotherRoot { .. },
            )) => Self::OutsideSession,
            WriteError::NotAccepted(
                Verdict::Refused(NotKept::NamesNoGrant | NotKept::OutsideGrant)
                | Verdict::NotInForce(_),
            ) => Self::AccessWithdrawn,
            error => Self::Write(Box::new(error)),
        }
    }
}

impl From<JournalError> for UndoRefused {
    fn from(error: JournalError) -> Self {
        WriteError::from(error).into()
    }
}

fn histories<J: Journal, S: Signer>(
    node: &Node<J, S>,
    root: Root,
) -> Result<Histories, JournalError> {
    let records = node.records(&root)?;
    Ok(Histories::of(root, records)
        .with_sessions(|session| !matches!(node.session(session), Ok(Some(_))))
        .at_levels(|ty| Some(node.majors(&root, &ty.package).ok()??.0)))
}

/// What `person` did under `root` in any session, the newest first.
///
/// # Errors
///
/// Returns an error if the journal cannot be read.
pub fn done_by<J: Journal, S: Signer>(
    node: &Node<J, S>,
    root: Root,
    person: &PrincipalId,
) -> Result<Vec<Done>, JournalError> {
    Ok(histories(node, root)?.done_by(person))
}

/// Undoes what the person of `session` did under `root`. The node holds the
/// session's key.
///
/// Every row is checked before the first change is written. A stop in between
/// leaves some rows undone, and asking again does the others.
///
/// # Errors
///
/// Says why it cannot, and what of it was written all the same. Each change is
/// an entry of its own, so a session can end between two of them.
pub fn undo<J: Journal, S: Signer>(
    node: &mut Node<J, S>,
    root: Root,
    session: EntryId,
    asked: &Asked,
) -> Result<Undone, UndoRefused> {
    node.expire()?;
    let Some((_, person)) = node.session(&session)? else {
        let over = node.session_over(&session)?.and_then(ended);
        return Err(over.unwrap_or_else(|| WriteError::no_session(session).into()));
    };
    let by = super::Doer::Person { person, session };
    if !asked.undoes.by.is_same(&by) {
        return Err(UndoRefused::NotTheirs(Box::new(asked.undoes.clone())));
    }
    let histories = histories(node, root)?;
    // A type whose level this node does not know shows nothing, and the write
    // is refused for it.
    let level = |ty: &TypeName| {
        node.majors(&root, &ty.package)
            .ok()
            .flatten()
            .unwrap_or_default()
    };
    let plan = histories.plan_of(&asked.undoes, &[], asked.parts, level)?;
    let beside = plan.iter().flat_map(|row| &row.beside).copied().collect();
    let drafts = plan
        .into_iter()
        .map(|row| {
            let origin = Origin {
                transaction: Arc::clone(&asked.transaction),
                operation: Some(Operation {
                    command: Arc::clone(&asked.command),
                    user: None,
                    undoes: Undoes::entries(row.takes.iter().copied()),
                    client: None,
                    lineage: Vec::new(),
                }),
            };
            Ok((draft(node, root, row, asked.older)?, origin))
        })
        .collect::<Result<Vec<_>, UndoRefused>>()?;
    let did = Did {
        transaction: Arc::clone(&asked.transaction),
        by,
    };
    let chain = ChainId::of(&node.key(), &root);
    let before = node.journal().top(&chain)?;
    let written = node
        .write_beside_in_session(root, session, drafts, &beside)
        .and_then(|entries| {
            let changes: Vec<_> = entries.iter().map(|entry| entry.header().id()).collect();
            let finished =
                FinishedParts::new(Arc::clone(&did.transaction), changes.iter().copied());
            node.finish_in_session(root, session, finished.into_iter().collect())?;
            Ok(changes)
        });
    match written {
        Ok(changes) => Ok(Undone { did, changes }),
        Err(error) => Err(stopped(node, &session, (&chain, before), error)),
    }
}

/// Why a session that is over undoes nothing. `None` for one that nobody
/// knows.
const fn ended(over: SessionOver) -> Option<UndoRefused> {
    match over {
        SessionOver::SignedOut => Some(UndoRefused::SignedOut),
        SessionOver::Expired => Some(UndoRefused::SessionEnded),
        SessionOver::Withdrawn => Some(UndoRefused::AccessWithdrawn),
        SessionOver::Unknown => None,
    }
}

/// What to say when `error` came after every row was checked, and the last
/// entry of the browser's `chain` had been `before`. A session that ended since
/// is the reason, whatever the write says of it.
///
/// NOTE(ts): a node whose commit failed answers nothing more, so its error
/// stays as it is.
fn stopped<J: Journal, S: Signer>(
    node: &Node<J, S>,
    session: &EntryId,
    (chain, before): (&ChainId, Option<Sequence>),
    error: WriteError,
) -> UndoRefused {
    let (Ok(over), Ok(changes)) = (
        node.session_over(session),
        written_since(node, chain, before),
    ) else {
        return error.into();
    };
    let why = over.and_then(ended).unwrap_or_else(|| error.into());
    if changes.is_empty() {
        why
    } else {
        UndoRefused::Partly {
            changes,
            why: Box::new(why),
        }
    }
}

/// The entries of `chain` after the one with the number `before`.
fn written_since<J: Journal, S: Signer>(
    node: &Node<J, S>,
    chain: &ChainId,
    before: Option<Sequence>,
) -> Result<Vec<EntryId>, JournalError> {
    let mut found = Vec::new();
    let mut at = before.map_or(Some(Sequence::FIRST), Sequence::next);
    while let Some(number) = at {
        let records = node.journal().at(chain, number)?;
        at = number.next().filter(|_| !records.is_empty());
        found.extend(records.iter().map(|record| record.header().id()));
    }
    Ok(found)
}

/// The change that puts `row` back, when it is still as the transaction left
/// it.
fn draft<J: Journal, S: Signer>(
    node: &Node<J, S>,
    root: Root,
    row: RowPlan,
    older: Older,
) -> Result<Draft, UndoRefused> {
    let now = node.fields(root, &row.ty, &row.subject)?;
    let now = present(now.map(|(field, shown)| (field.into(), shown)));
    if row.blocking.is_some() || now != present(row.last) {
        return Err(UndoRefused::InTheWay(Box::new(Blocked {
            ty: row.ty,
            subject: row.subject,
            by: row.blocking.or(row.undo_since),
        })));
    }
    let level = node.majors(&root, &row.ty.package)?;
    let major = level.map_or(row.ty.major, |(level, _)| level);
    let before = present(row.before);
    let edit = if before.is_empty() {
        Edit::Remove(Seen::default())
    } else {
        // NOTE(ts): every field that the parts wrote is written again, also
        // one that shows the same value. So the undo stands in for them, and
        // an entry that it takes back is never what the row shows.
        let differs = before.iter().chain(&now).filter_map(|(field, _)| {
            (value_in(&before, field) != value_in(&now, field)).then_some(field)
        });
        let mut fields: BTreeSet<&str> = row
            .fields
            .iter()
            .chain(differs)
            .map(|field| &**field)
            .collect();
        // A removal of a row that others wrote in since may show nothing. The
        // undo of it is an entry all the same.
        if fields.is_empty() {
            fields.insert(super::ID);
        }
        let edits = fields.into_iter().map(|field| {
            // What others wrote stays, whatever the undo writes.
            let mut stays = node.current(root, &row.ty, &row.subject, field)?;
            stays.retain(|side| row.beside.contains(&side.entry));
            let is_there = |side: &&Alternate| {
                stays
                    .iter()
                    .any(|one| (&one.value, one.major) == (&side.value, side.major))
            };
            let value = match value_in(&before, field) {
                None => None,
                Some(Shown::Value(value)) => Some(value.clone()),
                // An undo writes one value, so it writes the first that is
                // not there, or the one displayed.
                Some(Shown::Collision(sides))
                    if let Some(side) = sides
                        .iter()
                        .find(|side| !is_there(side))
                        .or_else(|| sides.first())
                        .filter(|side| side.major == major) =>
                {
                    side.value.clone()
                }
                Some(_) if older == Older::Empty => None,
                Some(_) => {
                    return Err(UndoRefused::OlderMajor(Box::new(Blocked {
                        ty: row.ty.clone(),
                        subject: row.subject.clone(),
                        by: None,
                    })));
                }
            };
            Ok(FieldEdit {
                field: field.into(),
                value: value.map(Payload::new),
                seen: Seen::default(),
            })
        });
        let edits = FieldEdits::new(edits.collect::<Result<_, _>>()?);
        Edit::Fields(edits.ok_or(WriteError::Unbuildable("a part of an undo writes a field"))?)
    };
    Ok(Draft {
        ty: TypeName { major, ..row.ty },
        subject: row.subject,
        edit,
        authority: Authority::Relaxed,
    })
}

type Fields = Vec<(Box<str>, Shown)>;

/// The fields that have a value, in order.
fn present(fields: impl IntoIterator<Item = (Box<str>, Shown)>) -> Fields {
    let mut fields: Fields = fields
        .into_iter()
        .filter(|(_, shown)| super::is_value(shown))
        .collect();
    fields.sort_by(|(one, _), (other, _)| one.cmp(other));
    fields
}

fn value_in<'a>(fields: &'a Fields, field: &str) -> Option<&'a Shown> {
    fields
        .iter()
        .find(|(held, _)| **held == *field)
        .map(|(_, shown)| shown)
}
