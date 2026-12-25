//! Undo for a person, in a session.
//!
//! Any server that holds the data serves it. What was done in one session is
//! undone in another, at another server, and after the first has ended. The
//! server reads every entry it holds of the root to answer, so the cost grows
//! with the root and not with what the person did.

use std::{collections::BTreeSet, sync::Arc};

use myko_entry::{
    Authority, Edit, EntryId, FieldEdit, FieldEdits, FinishedParts, Operation, Origin, Payload,
    PrincipalId, Root, Seen, Signer, Subject, TypeName, Undoes,
};
use myko_journal::{Journal, JournalError};
use myko_node::{Draft, Node, Shown, WriteError};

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

/// Why nothing was undone.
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
    /// The session or its grants do not cover it, or a commit failed.
    #[error(transparent)]
    Write(Box<WriteError>),
}

impl From<WriteError> for UndoRefused {
    fn from(error: WriteError) -> Self {
        Self::Write(Box::new(error))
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
        .with_sessions(|session| node.session(session).is_none())
        .at_levels(|ty| Some(node.majors(&root, &ty.package)?.0)))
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
/// Says why it cannot. Nothing is undone then, unless a commit failed after
/// another.
pub fn undo<J: Journal, S: Signer>(
    node: &mut Node<J, S>,
    root: Root,
    session: EntryId,
    asked: &Asked,
) -> Result<Undone, UndoRefused> {
    node.expire()?;
    let by = super::Doer::Person {
        person: node
            .session(&session)
            .map(|(_, person)| person)
            .ok_or_else(|| WriteError::no_session(session))?,
        session,
    };
    if !asked.undoes.by.is_same(&by) {
        return Err(UndoRefused::NotTheirs(Box::new(asked.undoes.clone())));
    }
    let histories = histories(node, root)?;
    // A type whose level this node does not know shows nothing, and the write
    // is refused for it.
    let level = |ty: &TypeName| node.majors(&root, &ty.package).unwrap_or_default();
    let plan = histories.plan_of(&asked.undoes, &[], asked.parts, level)?;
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
    let changes: Vec<EntryId> = node
        .write_seen_in_session(root, session, drafts)?
        .iter()
        .map(|entry| entry.header().id())
        .collect();
    let finished = FinishedParts::new(Arc::clone(&asked.transaction), changes.iter().copied());
    node.finish_in_session(root, session, finished.into_iter().collect())?;
    Ok(Undone {
        did: Did {
            transaction: Arc::clone(&asked.transaction),
            by,
        },
        changes,
    })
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
    let level = node.majors(&root, &row.ty.package);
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
        let fields: BTreeSet<&Box<str>> = row.fields.iter().chain(differs).collect();
        let edits = fields.into_iter().map(|field| {
            let value = match value_in(&before, field) {
                None => None,
                Some(Shown::Value(value)) => Some(value.clone()),
                // An undo writes one value, so it writes the one displayed.
                Some(Shown::Collision(sides))
                    if sides.first().is_none_or(|side| side.major == major) =>
                {
                    sides.first().and_then(|side| side.value.clone())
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
                field: (&**field).into(),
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
