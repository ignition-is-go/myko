//! Which transactions can be undone, and what an undo puts back, when the
//! changes are of several nodes.
//!
//! One node's history has one order, and [`crate::NodeStore`] reads it by
//! number. The histories of several nodes have none. Each node numbers its own
//! chain, and an entry can arrive long after it was written. Everything here
//! is a function of the set of entries a node holds, so two nodes that hold
//! the same entries give the same answers whatever order they came in.
//!
//! # Newer
//!
//! An entry comes *after* another when its writer knew the other: it follows
//! it in the same chain, or it names an entry that is the other or came after
//! it. Two entries of which neither comes after the other are *concurrent*.
//! No clock takes part. A writer's clock only orders a list for a reader, and
//! never puts an entry before one it knew.
//!
//! # Conflict
//!
//! A change of somebody else's to a row of a transaction is in the way of its
//! undo when it came after a change of the transaction there. That is the rule
//! of one node, where every later change of the row is in the way.
//!
//! A concurrent change is in the way only when the two meet: they wrote one
//! field, one of them removed the row, or the transaction made the row. Two
//! nodes that wrote different fields of one row agree on all of them, and the
//! undo leaves the other's field as it is.
//!
//! What a level's rewrite wrote is nobody's change and never in the way.
//! Neither is a transaction that was undone, or the undo of one.
//!
//! # Late entries
//!
//! A transaction is at its end when each chain that has a part of it says so
//! after that part. A node that holds one of two parts, and not that the other
//! exists, cannot tell. It may undo the part it has. The other part then
//! stays when it arrives, and is not put back.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    CONTROL, ChainId, Change, Content, Delivery, Edit, EntryId, Finished, Opened, Root, Seen,
    Subject, TypeName,
};
use myko_journal::{Record, Shelf};
use myko_node::{Shown, shown_by};

use crate::history::index::{BOUNDARY, BOUNDARY_COMMAND, RECEIPT};

/// Why a transaction cannot be undone.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("this node holds no entry of the transaction")]
    Unknown,
    #[error("a chain that has a part of the transaction does not say that it is at its end")]
    Unfinished,
    #[error("the transaction was undone")]
    Undone,
    #[error("the transaction is an undo")]
    Undo,
    #[error("the transaction began before the undo history of its node did")]
    BeforeBoundary,
}

/// What an undo does to one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowPlan {
    pub ty: TypeName,
    pub subject: Subject,
    /// The row without the transaction and without what came after it. No
    /// field has a value when there was no row. A field that was a collision
    /// is one again here, when the transaction settled it. An undo writes one
    /// value, so it writes the one that was displayed, the first.
    pub before: Vec<(Box<str>, Shown)>,
    /// The row as the transaction left it, with what is concurrent to it. The
    /// undo is made only when the row is still this.
    pub last: Vec<(Box<str>, Shown)>,
    /// An entry that is in the way.
    pub blocking: Option<EntryId>,
}

/// The major the rows of a type are shown at, and every major that a counted
/// decision named for its package.
pub type Level = (u32, BTreeSet<u32>);

/// The field that every row has.
const ID: &str = "id";

type Clock = BTreeMap<ChainId, u64>;
type Row = (Arc<str>, Subject);

struct Held {
    record: Record,
    content: Kept,
    chain: ChainId,
    number: u64,
    /// The last entry of each chain that its writer knew. An entry of its own
    /// chain counts, and it does not count itself.
    knew: Clock,
    /// Its writer's clock, or the greatest one it knew when that is later.
    time: u64,
}

enum Kept {
    Change { change: Box<Change>, migrated: bool },
    Finished(Finished),
    Other,
}

impl Held {
    fn change(&self) -> Option<&Change> {
        match &self.content {
            Kept::Change { change, .. } => Some(change),
            _ => None,
        }
    }

    const fn is_migrated(&self) -> bool {
        matches!(&self.content, Kept::Change { migrated: true, .. })
    }

    fn after(&self, other: &Self) -> bool {
        self.knew
            .get(&other.chain)
            .is_some_and(|number| *number >= other.number)
    }
}

/// Every entry of one root that a node holds.
pub struct Histories {
    root: Root,
    held: BTreeMap<EntryId, Held>,
    rows: BTreeMap<Row, Vec<EntryId>>,
    /// The changes of each transaction. A rewrite is in none.
    transactions: BTreeMap<Arc<str>, Vec<EntryId>>,
    /// Each statement that a transaction is at its end, and for whom.
    finished: BTreeMap<Arc<str>, Vec<(EntryId, Arc<str>)>>,
    boundaries: Vec<EntryId>,
}

/// The entries `change` names.
fn named(change: &Change) -> impl Iterator<Item = &EntryId> {
    let (fields, removal): (&[_], Option<&Seen>) = match &change.edit {
        Edit::Fields(edits) => (edits.edits(), None),
        Edit::Remove(seen) => (&[], Some(seen)),
    };
    fields
        .iter()
        .map(|edit| &edit.seen)
        .chain(removal)
        .flat_map(Seen::entries)
}

fn merge(into: &mut Clock, chain: ChainId, number: u64) {
    let held = into.entry(chain).or_default();
    *held = number.max(*held);
}

impl Histories {
    /// Reads the accepted ones of `records`, which are of `root`, in any
    /// order. Each chain has to be there from its start on, as a node holds it.
    #[must_use]
    pub fn of(root: Root, records: impl IntoIterator<Item = Record>) -> Self {
        let mut chains: BTreeMap<ChainId, BTreeMap<u64, Record>> = BTreeMap::new();
        let mut waiting = BTreeSet::new();
        for record in records {
            if record.shelf != Shelf::Accepted {
                continue;
            }
            let header = record.header();
            waiting.insert(header.id());
            chains
                .entry(header.chain())
                .or_default()
                .insert(record.number().get(), record);
        }
        let mut histories = Self {
            root,
            held: BTreeMap::new(),
            rows: BTreeMap::new(),
            transactions: BTreeMap::new(),
            finished: BTreeMap::new(),
            boundaries: Vec::new(),
        };
        // NOTE(ts): an entry is read once every entry it names is. A name is a
        // hash of what it names, so names never go around in a circle, and one
        // chain or another can always go on.
        let mut ends: BTreeMap<ChainId, EntryId> = BTreeMap::new();
        loop {
            let mut moved = false;
            for (chain, records) in &mut chains {
                while let Some(next) = records.first_entry() {
                    let content = histories.content(next.get());
                    if let Kept::Change { change, .. } = &content
                        && named(change).any(|name| waiting.contains(name))
                    {
                        break;
                    }
                    let (number, record) = next.remove_entry();
                    let id = record.header().id();
                    waiting.remove(&id);
                    let before = ends.insert(*chain, id);
                    histories.take(record, content, (*chain, number), before);
                    moved = true;
                }
            }
            if !moved {
                return histories;
            }
        }
    }

    fn content(&self, record: &Record) -> Kept {
        let Delivery::Full(entry) = record.delivery() else {
            return Kept::Other;
        };
        match entry.open() {
            Ok(Opened::Content(Content::Change(change))) if &*change.ty.package != CONTROL => {
                let migrated = change.migration(&self.root).is_some();
                Kept::Change { change, migrated }
            }
            Ok(Opened::Content(Content::Finished(finished))) => Kept::Finished(finished),
            _ => Kept::Other,
        }
    }

    fn take(
        &mut self,
        record: Record,
        content: Kept,
        (chain, number): (ChainId, u64),
        before: Option<EntryId>,
    ) {
        let id = record.header().id();
        let mut held = Held {
            record,
            chain,
            number,
            knew: Clock::new(),
            time: 0,
            content,
        };
        if let Some(change) = held.change() {
            held.time = change.time.0;
        }
        let known: Vec<EntryId> = held
            .change()
            .into_iter()
            .flat_map(named)
            .copied()
            .chain(before)
            .collect();
        for known in known.iter().filter_map(|known| self.held.get(known)) {
            for (chain, number) in &known.knew {
                merge(&mut held.knew, *chain, *number);
            }
            merge(&mut held.knew, known.chain, known.number);
            held.time = held.time.max(known.time);
        }
        match &held.content {
            Kept::Change { change, migrated } => {
                self.rows
                    .entry((Arc::clone(&change.ty.name), change.subject.clone()))
                    .or_default()
                    .push(id);
                if let Some(origin) = change.origin.as_ref().filter(|_| !migrated) {
                    self.transactions
                        .entry(Arc::clone(&origin.transaction))
                        .or_default()
                        .push(id);
                }
                if is_boundary(change) {
                    self.boundaries.push(id);
                }
            }
            Kept::Finished(finished) => {
                for finish in finished.transactions() {
                    self.finished
                        .entry(Arc::clone(&finish.transaction))
                        .or_default()
                        .push((id, Arc::clone(&finish.user)));
                }
            }
            Kept::Other => {}
        }
        self.held.insert(id, held);
    }

    fn all<'h>(&'h self, ids: Option<&'h Vec<EntryId>>) -> impl Iterator<Item = &'h Held> {
        ids.into_iter().flatten().filter_map(|id| self.held.get(id))
    }

    fn parts(&self, transaction: &str) -> impl Iterator<Item = &Held> {
        self.all(self.transactions.get(transaction))
    }

    /// The user `transaction` was finished for. `None` when it is not at its
    /// end in a chain that has a part of it, or when two chains name
    /// different users.
    #[must_use]
    pub fn finished_for(&self, transaction: &str) -> Option<&Arc<str>> {
        let mut ends: BTreeMap<ChainId, u64> = BTreeMap::new();
        for part in self.parts(transaction) {
            merge(&mut ends, part.chain, part.number);
        }
        let mut users = BTreeSet::new();
        for (chain, end) in ends {
            let (_, user) = self
                .finished
                .get(transaction)?
                .iter()
                .filter_map(|(id, user)| Some((self.held.get(id)?, user)))
                .filter(|(statement, _)| statement.chain == chain && statement.number > end)
                .map(|(statement, user)| (statement.number, user))
                .max()?;
            users.insert(user);
        }
        let user = users.pop_first();
        user.filter(|_| users.is_empty())
    }

    /// Whether a finished undo of `transaction` is held.
    #[must_use]
    pub fn is_undone(&self, transaction: &str) -> bool {
        let receipt = (Arc::from(RECEIPT), Subject::Entity(transaction.into()));
        self.all(self.rows.get(&receipt))
            .filter_map(Held::change)
            .any(|change| self.stands(change))
    }

    /// Whether `change` is the receipt of an undo that is at its end, and was
    /// made by the user it was finished for.
    fn stands(&self, change: &Change) -> bool {
        receipt_of(change).is_some()
            && change.origin.as_ref().is_some_and(|origin| {
                let operation = origin.operation.as_ref();
                let user = operation.and_then(|operation| operation.user.as_ref());
                user.is_some() && self.finished_for(&origin.transaction) == user
            })
    }

    fn is_undo(&self, transaction: &str) -> bool {
        self.parts(transaction)
            .filter_map(Held::change)
            .any(|change| undoes(change).is_some())
    }

    /// Whether `transaction` was undone, or is an undo that stands.
    fn is_compensated(&self, transaction: &str) -> bool {
        self.is_undone(transaction)
            || self
                .parts(transaction)
                .filter_map(Held::change)
                .any(|change| self.stands(change))
    }

    fn predates_boundary(&self, transaction: &str) -> bool {
        self.all(Some(&self.boundaries))
            .any(|boundary| self.parts(transaction).any(|part| boundary.after(part)))
    }

    /// Whether `transaction` can be undone at all.
    ///
    /// # Errors
    ///
    /// Says why it cannot.
    pub fn check(&self, transaction: &str) -> Result<(), Refusal> {
        if self.parts(transaction).next().is_none() {
            Err(Refusal::Unknown)
        } else if self.is_undo(transaction) {
            Err(Refusal::Undo)
        } else if self.finished_for(transaction).is_none() {
            Err(Refusal::Unfinished)
        } else if self.is_undone(transaction) {
            Err(Refusal::Undone)
        } else if self.predates_boundary(transaction) {
            Err(Refusal::BeforeBoundary)
        } else {
            Ok(())
        }
    }

    /// What `user` can undo, wherever they did it, the newest first.
    ///
    /// Of two transactions, the one that began knowing the start of the other
    /// is the newer one. Two that began without knowing each other stand in
    /// the order of their writers' clocks, which only a reader sees.
    #[must_use]
    pub fn undoable(&self, user: &str) -> Vec<Arc<str>> {
        let mut found: Vec<_> = self
            .transactions
            .keys()
            .filter(|transaction| self.check(transaction).is_ok())
            .filter(|transaction| {
                self.finished_for(transaction)
                    .is_some_and(|held| **held == *user)
            })
            .filter_map(|transaction| Some((self.began(transaction)?, transaction)))
            .collect();
        found.sort_unstable_by(|left, right| right.cmp(left));
        found
            .into_iter()
            .map(|(_, transaction)| Arc::clone(transaction))
            .collect()
    }

    /// Where a transaction stands in a list. An entry that knew another one
    /// has no lesser time and knew more entries, so it always stands later.
    fn began(&self, transaction: &str) -> Option<(u64, u64)> {
        self.parts(transaction)
            .map(|part| (part.time, part.knew.values().sum()))
            .min()
    }

    /// What an undo of `transaction` does to each of its rows. The changes of
    /// the transactions in `ignored` are in nobody's way, because they are
    /// undone together with it.
    ///
    /// # Errors
    ///
    /// Says why the transaction cannot be undone at all.
    pub fn plan(
        &self,
        transaction: &str,
        ignored: &[Arc<str>],
        level: impl Fn(&TypeName) -> Level,
    ) -> Result<Vec<RowPlan>, Refusal> {
        self.check(transaction)?;
        let rows: BTreeSet<Row> = self
            .parts(transaction)
            .filter_map(Held::change)
            .map(|change| (Arc::clone(&change.ty.name), change.subject.clone()))
            .collect();
        Ok(rows
            .iter()
            .filter_map(|row| self.row(transaction, ignored, row, &level))
            .collect())
    }

    fn row(
        &self,
        transaction: &str,
        ignored: &[Arc<str>],
        row: &Row,
        level: &impl Fn(&TypeName) -> Level,
    ) -> Option<RowPlan> {
        let is_part = |held: &Held| {
            !held.is_migrated() && held.change().and_then(transaction_of) == Some(transaction)
        };
        let all: Vec<&Held> = self.all(self.rows.get(row)).collect();
        let parts: Vec<&Held> = all.iter().copied().filter(|held| is_part(held)).collect();
        let ty = &parts.first()?.change()?.ty;
        let follows = |held: &Held| parts.iter().any(|part| held.after(part));
        let precedes = |held: &Held| parts.iter().any(|part| part.after(held));
        let (major, published) = level(ty);
        let shown = |wanted: &dyn Fn(&Held) -> bool| {
            let records = all
                .iter()
                .filter(|held| wanted(held))
                .map(|held| &held.record);
            shown_by(self.root, ty, &row.1, records, major, &published)
        };
        let before = shown(&|held| !is_part(held) && !follows(held));
        let last = shown(&|held| is_part(held) || !follows(held) || precedes(held));

        let removes = |held: &Held| {
            held.change()
                .is_some_and(|change| matches!(change.edit, Edit::Remove(_)))
        };
        let fields: BTreeSet<&str> = parts
            .iter()
            .filter_map(|held| held.change())
            .flat_map(fields_of)
            .collect();
        // A row begins with its id. What is concurrent does not count here, or
        // a field that somebody wrote in the new row would hide that the undo
        // takes the row away.
        let made = fields.contains(ID)
            && !shown(&|held| !is_part(held) && precedes(held) && !follows(held))
                .iter()
                .any(|(field, shown)| **field == *ID && is_value(shown));
        let part_removes = parts.iter().any(|part| removes(part));
        let meets = |held: &Held| {
            made || part_removes
                || removes(held)
                || held
                    .change()
                    .is_some_and(|change| fields_of(change).any(|field| fields.contains(field)))
        };
        let blocking = all.iter().rev().find(|held| {
            let by = held.change().and_then(transaction_of).unwrap_or("");
            !held.is_migrated()
                && by != transaction
                && !ignored.iter().any(|ignored| **ignored == *by)
                && (follows(held) || (!precedes(held) && meets(held)))
                && !self.is_compensated(by)
        });
        Some(RowPlan {
            ty: ty.clone(),
            subject: row.1.clone(),
            before,
            last,
            blocking: blocking.map(|held| held.record.header().id()),
        })
    }
}

const fn is_value(shown: &Shown) -> bool {
    !matches!(shown, Shown::Unknown | Shown::Absent)
}

fn fields_of(change: &Change) -> impl Iterator<Item = &str> {
    let edits = match &change.edit {
        Edit::Fields(edits) => edits.edits(),
        Edit::Remove(_) => &[],
    };
    edits.iter().map(|edit| &*edit.field)
}

fn transaction_of(change: &Change) -> Option<&str> {
    change.origin.as_ref().map(|origin| &*origin.transaction)
}

fn undoes(change: &Change) -> Option<&str> {
    change
        .origin
        .as_ref()?
        .operation
        .as_ref()?
        .undoes
        .as_deref()
}

/// The transaction that `change` is the receipt of. Only the command that
/// undoes it can make one.
fn receipt_of(change: &Change) -> Option<&str> {
    let Subject::Entity(id) = &change.subject else {
        return None;
    };
    (&*change.ty.name == RECEIPT
        && matches!(change.edit, Edit::Fields(_))
        && undoes(change) == Some(&**id))
    .then_some(&**id)
}

fn is_boundary(change: &Change) -> bool {
    let operation = change
        .origin
        .as_ref()
        .and_then(|origin| origin.operation.as_ref());
    &*change.ty.name == BOUNDARY
        && matches!(change.edit, Edit::Fields(_))
        && operation.is_some_and(|operation| {
            operation.user.is_none() && &*operation.command == BOUNDARY_COMMAND
        })
}
