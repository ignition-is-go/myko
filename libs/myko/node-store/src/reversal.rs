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
//! A change of another user's to a row of a transaction is in the way of its
//! undo when it came after a change of the transaction there. A change of the
//! same user's that a part of the transaction came after is not, because the
//! transaction went over it. Those are the rules of one node.
//!
//! A concurrent change is in the way only when the two meet: they wrote one
//! field, one of them removed the row, or the transaction made the row. Two
//! nodes that wrote different fields of one row agree on all of them, and the
//! undo leaves the other's field as it is.
//!
//! What a level's rewrite wrote is nobody's change and never in the way.
//! Neither is a transaction that was undone, or the undo of one.
//!
//! What the owner's voters decided is a change of nobody's own. It is part of
//! no transaction, so it is never undone, and it is in the way like a change
//! of another user's.
//!
//! # Whose a transaction is
//!
//! Clients choose the ids of transactions, so a transaction is an id and a
//! user together. The first statement of a chain that it is at its end is
//! final there. What the chain says with the same id and user later is no part
//! of it, and counts as a change of its own.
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
    CONTROL, ChainId, Change, Content, Delivery, Edit, EntryId, FinishedTransactions, Opened,
    Origin, Root, Seen, Subject, TypeName,
};
use myko_journal::{Record, Shelf};
use myko_node::{Shown, shown_by};

pub use crate::history::index::Whose;
use crate::history::index::{BOUNDARY, BOUNDARY_COMMAND, RECEIPT, user_of};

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
/// A transaction's id and its user, empty for none.
type Pair = (Arc<str>, Arc<str>);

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
    /// Its transaction was at its end in its chain, so it is no part of it.
    again: bool,
}

enum Kept {
    Change { change: Box<Change>, migrated: bool },
    Finished(FinishedTransactions),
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

    /// The transaction whose id the change has. A rewrite is in none, and
    /// neither is a version that voters decided.
    fn whose(&self) -> Option<Whose<'_>> {
        let Kept::Change {
            change,
            migrated: false,
        } = &self.content
        else {
            return None;
        };
        own_origin(change).map(whose_of)
    }

    fn is_part_of(&self, whose: Whose<'_>) -> bool {
        !self.again && self.whose() == Some(whose)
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
    transactions: BTreeMap<Pair, Vec<EntryId>>,
    /// The chains that have a part of a transaction, and whether each says
    /// that it is at its end.
    chains: BTreeMap<Pair, BTreeMap<ChainId, bool>>,
    boundaries: Vec<EntryId>,
}

fn whose_of(origin: &Origin) -> Whose<'_> {
    Whose {
        transaction: &origin.transaction,
        user: user_of(origin).map_or("", |user| user),
    }
}

fn pair(whose: Whose<'_>) -> Pair {
    (whose.transaction.into(), whose.user.into())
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
            chains: BTreeMap::new(),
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
            Ok(Opened::Content(Content::FinishedTransactions(finished))) => {
                Kept::Finished(finished)
            }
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
            again: false,
            content,
        };
        let of = held.whose().map(pair);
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
            Kept::Change { change, .. } => {
                self.rows
                    .entry((Arc::clone(&change.ty.name), change.subject.clone()))
                    .or_default()
                    .push(id);
                if let Some(of) = of {
                    let ended = self.chains.entry(of.clone()).or_default();
                    held.again = *ended.entry(chain).or_default();
                    if !held.again {
                        self.transactions.entry(of).or_default().push(id);
                    }
                }
                if is_boundary(change) {
                    self.boundaries.push(id);
                }
            }
            Kept::Finished(finished) => {
                for finish in finished.transactions() {
                    let of = (Arc::clone(&finish.transaction), Arc::clone(&finish.user));
                    // Nobody's change is in a transaction that can end.
                    if !finish.user.is_empty()
                        && let Some(ended) = self
                            .chains
                            .get_mut(&of)
                            .and_then(|chains| chains.get_mut(&chain))
                    {
                        *ended = true;
                    }
                }
            }
            Kept::Other => {}
        }
        self.held.insert(id, held);
    }

    fn all<'h>(&'h self, ids: Option<&'h Vec<EntryId>>) -> impl Iterator<Item = &'h Held> {
        ids.into_iter().flatten().filter_map(|id| self.held.get(id))
    }

    fn parts(&self, whose: Whose<'_>) -> impl Iterator<Item = &Held> {
        self.all(self.transactions.get(&pair(whose)))
    }

    /// Whether every chain that has a part of `whose` says that it is at its
    /// end.
    #[must_use]
    pub fn is_complete(&self, whose: Whose<'_>) -> bool {
        self.chains
            .get(&pair(whose))
            .is_some_and(|chains| chains.values().all(|ended| *ended))
    }

    /// Whether a finished undo of `whose` by its user is held.
    #[must_use]
    pub fn is_undone(&self, whose: Whose<'_>) -> bool {
        let receipt = (
            Arc::from(RECEIPT),
            Subject::Entity(whose.transaction.into()),
        );
        self.all(self.rows.get(&receipt))
            .any(|held| self.stands(held) && held.whose().is_some_and(|by| by.user == whose.user))
    }

    /// Whether `held` is the receipt of an undo that is at its end.
    fn stands(&self, held: &Held) -> bool {
        !held.again
            && held
                .change()
                .is_some_and(|change| receipt_of(change).is_some())
            && held.whose().is_some_and(|by| self.is_complete(by))
    }

    fn is_undo(&self, whose: Whose<'_>) -> bool {
        self.parts(whose)
            .filter_map(Held::change)
            .any(|change| undoes(change).is_some())
    }

    /// Whether the change `held` cancels out with another, because its
    /// transaction was undone or is an undo that stands. What an undo still
    /// does after its end belongs to it too.
    fn is_compensated(&self, held: &Held) -> bool {
        let is_undo = held.change().is_some_and(|change| undoes(change).is_some());
        held.whose().is_some_and(|whose| {
            ((!held.again || is_undo) && self.parts(whose).any(|part| self.stands(part)))
                || (!held.again && self.is_undone(whose))
        })
    }

    fn predates_boundary(&self, whose: Whose<'_>) -> bool {
        self.all(Some(&self.boundaries))
            .any(|boundary| self.parts(whose).any(|part| boundary.after(part)))
    }

    /// Whether `whose` can be undone at all.
    ///
    /// # Errors
    ///
    /// Says why it cannot.
    pub fn check(&self, whose: Whose<'_>) -> Result<(), Refusal> {
        if self.parts(whose).next().is_none() {
            Err(Refusal::Unknown)
        } else if self.is_undo(whose) {
            Err(Refusal::Undo)
        } else if !self.is_complete(whose) {
            Err(Refusal::Unfinished)
        } else if self.is_undone(whose) {
            Err(Refusal::Undone)
        } else if self.predates_boundary(whose) {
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
            .filter(|(_, held)| **held == *user)
            .filter_map(|(transaction, _)| {
                let whose = Whose { transaction, user };
                self.check(whose).ok()?;
                Some((self.began(whose)?, transaction))
            })
            .collect();
        found.sort_unstable_by(|left, right| right.cmp(left));
        found
            .into_iter()
            .map(|(_, transaction)| Arc::clone(transaction))
            .collect()
    }

    /// Where a transaction stands in a list. An entry that knew another one
    /// has no lesser time and knew more entries, so it always stands later.
    fn began(&self, whose: Whose<'_>) -> Option<(u64, u64)> {
        self.parts(whose)
            .map(|part| (part.time, part.knew.values().sum()))
            .min()
    }

    /// What an undo of `whose` does to each of its rows. The changes of the
    /// transactions of the same user in `ignored` are in nobody's way, because
    /// they are undone together with it.
    ///
    /// # Errors
    ///
    /// Says why the transaction cannot be undone at all.
    pub fn plan(
        &self,
        whose: Whose<'_>,
        ignored: &[Arc<str>],
        level: impl Fn(&TypeName) -> Level,
    ) -> Result<Vec<RowPlan>, Refusal> {
        self.check(whose)?;
        let rows: BTreeSet<Row> = self
            .parts(whose)
            .filter_map(Held::change)
            .map(|change| (Arc::clone(&change.ty.name), change.subject.clone()))
            .collect();
        Ok(rows
            .iter()
            .filter_map(|row| self.row(whose, ignored, row, &level))
            .collect())
    }

    fn row(
        &self,
        whose: Whose<'_>,
        ignored: &[Arc<str>],
        row: &Row,
        level: &impl Fn(&TypeName) -> Level,
    ) -> Option<RowPlan> {
        let is_part = |held: &Held| held.is_part_of(whose);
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
            let by = held.whose();
            let own = !whose.user.is_empty() && by.is_some_and(|by| by.user == whose.user);
            let passed = own
                && !held.again
                && ignored
                    .iter()
                    .any(|ignored| by.is_some_and(|by| by.transaction == &**ignored));
            !held.is_migrated()
                && !is_part(held)
                && !passed
                && if precedes(held) {
                    follows(held) && !own
                } else {
                    follows(held) || meets(held)
                }
                && !self.is_compensated(held)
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

/// Where `change` came from, unless the owner's voters decided it.
fn own_origin(change: &Change) -> Option<&Origin> {
    change
        .origin
        .as_ref()
        .filter(|_| change.authority.decision().is_none())
}

fn undoes(change: &Change) -> Option<&str> {
    own_origin(change)?.operation.as_ref()?.undoes.as_deref()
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
    let operation = own_origin(change).and_then(|origin| origin.operation.as_ref());
    &*change.ty.name == BOUNDARY
        && matches!(change.edit, Edit::Fields(_))
        && operation.is_some_and(|operation| {
            operation.user.is_none() && &*operation.command == BOUNDARY_COMMAND
        })
}
