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
//! Neither is a transaction that was undone, or the undo of one. For a person
//! the undo must be their own, as the next section says.
//!
//! What the owner's voters decided is a change of nobody's own. It is part of
//! no transaction, so it is never undone, and it is in the way like a change
//! of another user's.
//!
//! # Whose a transaction is
//!
//! Clients choose the ids of transactions, so a transaction is an id and a
//! [`Doer`] together. A doer is a user that the owner's nodes signed in, or a
//! person in one session. A person is the same in all their sessions, and a
//! transaction never reaches past the session it was begun in. So no session
//! joins, ends or blocks a transaction of another.
//!
//! A row is known by its type, with the package, and its subject. So an undo
//! reaches no row of a type of the same name in another package.
//!
//! What a user did is undone by the name of the transaction, as one node
//! does. The rest of this section says what is different for a person.
//!
//! Each change of an undo names the entries that it takes back. It counts for
//! an entry when both are the same person's and changed the same row. So the
//! undo needs the right to write what it takes back, and a session with few
//! rights hides nothing else from the list. An undo is a transaction like any
//! other, and undoing it brings back what it took. The same answer comes out
//! wherever the entries are, and an undo that stopped half way goes on from
//! there.
//!
//! An undo takes back only what its own person wrote. What another person
//! wrote is in the way when it came later, whether or not it was an undo of
//! theirs. What another person wrote at the same time stays. The undo leaves
//! its entries out of what it says it saw, so it replaces none of them, and the
//! field shows their value beside the one put back. When the two are the same,
//! the other person cannot take theirs away alone, and is told that the undo is
//! in the way. Two concurrent changes of others are in the way all the same. One
//! is a field in a row that the transaction made, since the row would lose its
//! id. The other is an undo that wrote the value of a part again, since then
//! nothing would be undone.
//!
//! A change in a session that names no transaction is one of its own, and so is
//! one that names an entry's id. What a session carried and no undo takes back
//! is one of its own too: what voters decided, and a control change. The
//! person sees it, and it keeps nothing else from being undone. A
//! transaction is at its end when the session said so after its last part, or
//! is over.
//!
//! A change of a major above the level of the root shows nothing yet and
//! replaces nothing. It takes nothing back and is in nobody's way. It is in the
//! list, and it can be undone once the level is there. A change of an older
//! major takes back nothing newer.
//!
//! # A user's transaction
//!
//! The first statement of a chain that it is at its end is final there. What
//! the chain says with the same id and user later is no part of it, and counts
//! as a change of its own.
//!
//! # Late entries
//!
//! A transaction is at its end when each chain that has a part of it says so
//! after that part. A node that holds one of two parts, and not that the other
//! exists, cannot tell. It may undo the part it has. The other part then
//! stays when it arrives, and is not put back.
//!
//! For a person the statement that ends a transaction names its parts. A node
//! that holds a part as a header alone says that it lacks it. The person may
//! undo the rest. A part that comes later is not undone, and the transaction
//! is in their list again.

mod in_session;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko::item::item_origin;
use myko_entry::{
    ActsBy, CONTROL, ChainId, Change, Content, Delivery, Edit, EntryId, FinishedInSession,
    FinishedTransactions, Opened, Origin, PrincipalId, RecordVersion, Root, Seen, Subject,
    TypeName, Undoes,
};
use myko_journal::{Record, Shelf};
use myko_node::{Shown, shown_by};

pub use self::in_session::{
    Asked, Blocked, Done, Older, Parts, UndoRefused, Undone, done_by, undo,
};
pub use crate::history::index::Whose;
use crate::history::index::{BOUNDARY, BOUNDARY_COMMAND, RECEIPT, is_own_type, user_of};

/// Who did something, as far as undo goes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Doer {
    /// The user that a node of the owner's says it had signed in. Empty for
    /// nobody.
    User(Arc<str>),
    /// Whoever signed in for the session. Every holder checked that.
    Person {
        person: PrincipalId,
        session: EntryId,
    },
}

impl Doer {
    /// Whether both are one user or one person. Nobody is not one.
    fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::User(one), Self::User(other)) => one == other && !one.is_empty(),
            (Self::Person { person: one, .. }, Self::Person { person: other, .. }) => one == other,
            _ => false,
        }
    }

    const fn is_person(&self) -> bool {
        matches!(self, Self::Person { .. })
    }
}

/// One transaction: its id, and who did it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Did {
    pub transaction: Arc<str>,
    pub by: Doer,
}

impl From<Whose<'_>> for Did {
    fn from(whose: Whose<'_>) -> Self {
        Self {
            transaction: whose.transaction.into(),
            by: Doer::User(whose.user.into()),
        }
    }
}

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
    /// Voters decided the change, or it is of a control type. The person's
    /// session carried it, and no undo takes such a change back.
    #[error("no undo takes back what voters decided or a control change")]
    Fixed,
    /// Nobody shows the change yet, and nothing at the level replaces it. It
    /// can be undone once the level is there.
    #[error("the change is of a major above the level of the root")]
    AboveLevel,
    /// The session said that these are parts, and this node holds their
    /// headers alone.
    #[error("this node lacks {} parts of the transaction", .0.len())]
    Lacks(Vec<EntryId>),
}

/// What an undo does to one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowPlan {
    pub ty: TypeName,
    pub subject: Subject,
    /// The row without the transaction and without what came after it. No
    /// field has a value when there was no row. A field that was a collision
    /// is one again here, when the transaction settled it. An undo writes one
    /// value, so it writes the one that was displayed, the first. A person's undo
    /// writes the first that no change beside it has.
    pub before: Vec<(Box<str>, Shown)>,
    /// The row as the transaction left it, with what is concurrent to it. The
    /// undo is made only when the row is still this.
    pub last: Vec<(Box<str>, Shown)>,
    /// An entry that is in the way.
    pub blocking: Option<EntryId>,
    /// The newest undo after the transaction here, which is in nobody's way.
    /// When the row is not as the transaction left it, that undo wrote more
    /// than it took back.
    pub undo_since: Option<EntryId>,
    /// The entries that the undo takes back here. A person's undo names them.
    pub takes: Vec<EntryId>,
    /// Every field that they wrote.
    pub fields: Vec<Box<str>>,
    /// The entries of the row that are not the person's own. The undo replaces
    /// none of them. Empty for a user.
    pub beside: BTreeSet<EntryId>,
}

/// The major the rows of a type are shown at, and every major that a counted
/// decision named for its package.
pub type Level = (u32, BTreeSet<u32>);

/// The field that every row has.
const ID: &str = "id";

type Clock = BTreeMap<ChainId, u64>;

/// The row that a change is of: its type with the package, and its subject,
/// whatever major the change names them at. The node knows a row by the same.
type Row = (TypeName, Subject);

struct Held {
    record: Record,
    content: Kept,
    chain: ChainId,
    number: u64,
    /// The last entry of each chain that its writer knew. An entry of its own
    /// chain counts, and it does not count itself.
    knew: Clock,
    /// The same for a change that voters decided, but by the names in it
    /// alone. Whoever carries a decision chooses the place of the entry, and
    /// says nothing by it of what the voters knew.
    decided_on: Option<Clock>,
    /// Its writer's clock, or the greatest one it knew when that is later.
    time: u64,
    /// Its transaction was at its end in its chain, so it is no part of it.
    /// Never so in a session.
    again: bool,
    /// The transaction whose id the change has. A rewrite is in none, and
    /// neither is a version that voters decided, unless a session carried it.
    did: Option<Did>,
}

enum Kept {
    Change {
        change: Box<Change>,
        migrated: bool,
    },
    Finished(FinishedTransactions),
    FinishedInSession(FinishedInSession),
    /// The header alone.
    Withheld,
    Other,
}

/// What a session said of one of its transactions.
#[derive(Default)]
struct Ending {
    /// Nothing of it came after the last statement that it is at its end.
    is_said: bool,
    /// What the session named as its parts and wrote before it said so.
    parts: BTreeSet<EntryId>,
}

impl Held {
    const fn id(&self) -> EntryId {
        self.record.header().id()
    }

    fn change(&self) -> Option<&Change> {
        match &self.content {
            Kept::Change { change, .. } => Some(change),
            _ => None,
        }
    }

    const fn is_migrated(&self) -> bool {
        matches!(&self.content, Kept::Change { migrated: true, .. })
    }

    fn is_part_of(&self, did: &Did) -> bool {
        !self.again && self.did.as_ref() == Some(did)
    }

    fn is_by(&self, doer: &Doer) -> bool {
        self.did.as_ref().is_some_and(|did| did.by.is_same(doer))
    }

    /// Whether no undo takes the change back.
    fn is_fixed(&self) -> bool {
        self.change().is_some_and(is_fixed)
    }

    /// The version of its row that voters decided it to be.
    fn version(&self) -> Option<RecordVersion> {
        let decision = self.change()?.authority.decision();
        decision.map(|decision| decision.record)
    }

    fn after(&self, other: &Self) -> bool {
        self.decided_on
            .as_ref()
            .unwrap_or(&self.knew)
            .get(&other.chain)
            .is_some_and(|number| *number >= other.number)
    }
}

/// Every entry of one root that a node holds.
pub struct Histories {
    root: Root,
    held: BTreeMap<EntryId, Held>,
    /// The changes of each row, each after the ones it names.
    rows: BTreeMap<Row, Vec<EntryId>>,
    /// The changes of each transaction. A rewrite is in none.
    transactions: BTreeMap<Did, Vec<EntryId>>,
    /// The chains that have a part of a user's transaction, and whether each
    /// says that it is at its end.
    chains: BTreeMap<Did, BTreeMap<ChainId, bool>>,
    /// What each session said of its transactions.
    endings: BTreeMap<(EntryId, Arc<str>), Ending>,
    /// The sessions that are over.
    over: BTreeSet<EntryId>,
    /// The changes of a major above the level of the root. They show nothing
    /// and replace nothing.
    above: BTreeSet<EntryId>,
    boundaries: Vec<EntryId>,
}

const fn is_in_session(change: &Change) -> bool {
    matches!(change.by, ActsBy::Session { .. })
}

/// Whether no undo takes `change` back: voters decided it, or it is of a
/// control type.
fn is_fixed(change: &Change) -> bool {
    change.authority.decision().is_some() || &*change.ty.package == CONTROL
}

/// The transaction that a change in a session names. The holder of the key
/// chooses the name.
///
/// The id of an entry is no name. A change that names nothing has its own id
/// for one, and nothing that comes later can join it. A change that no undo
/// takes back is on its own too, or it would keep the rest from being undone.
fn named_in_session(change: &Change) -> Option<&Arc<str>> {
    change
        .origin
        .as_ref()
        .map(|origin| &origin.transaction)
        .filter(|name| !is_fixed(change) && EntryId::parse(name).is_err())
}

/// The transaction of the change `id`.
fn did_of(id: &EntryId, change: &Change) -> Option<Did> {
    if let ActsBy::Session { session, .. } = &change.by {
        return Some(Did {
            transaction: named_in_session(change).map_or_else(|| id.to_string().into(), Arc::clone),
            by: Doer::Person {
                person: change.made_for,
                session: *session,
            },
        });
    }
    if is_fixed(change) {
        return None;
    }
    let origin = change.origin.as_ref()?;
    Some(Did {
        transaction: Arc::clone(&origin.transaction),
        by: Doer::User(user_of(origin).map_or_else(|| "".into(), Arc::clone)),
    })
}

/// The entries `change` names. An undo names what it takes back too, so it is
/// read after that.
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
        .chain(entries_undone(change))
}

/// The entries that `change` says it takes back.
fn entries_undone(change: &Change) -> &[EntryId] {
    match own_origin(change).and_then(|origin| origin.operation.as_ref()?.undoes.as_ref()) {
        Some(Undoes::Entries(entries)) => entries,
        _ => &[],
    }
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
            endings: BTreeMap::new(),
            over: BTreeSet::new(),
            above: BTreeSet::new(),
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

    /// The same, with what the node knows of the sessions: `is_over` says
    /// whether one has ended, so that nothing more will be written in it.
    #[must_use]
    pub fn with_sessions(mut self, is_over: impl Fn(&EntryId) -> bool) -> Self {
        let sessions: BTreeSet<EntryId> = self
            .transactions
            .keys()
            .filter_map(|did| match did.by {
                Doer::Person { session, .. } => Some(session),
                Doer::User(_) => None,
            })
            .collect();
        self.over = sessions.into_iter().filter(is_over).collect();
        self
    }

    /// The same, with the levels of the root: `level` gives the one of a type,
    /// if the root records any.
    #[must_use]
    pub fn at_levels(mut self, level: impl Fn(&TypeName) -> Option<u32>) -> Self {
        let is_above = |held: &&Held| {
            held.change()
                .is_some_and(|change| level(&change.ty).is_none_or(|level| change.ty.major > level))
        };
        self.above = self.held.values().filter(is_above).map(Held::id).collect();
        self
    }

    fn content(&self, record: &Record) -> Kept {
        let Delivery::Full(entry) = record.delivery() else {
            return Kept::Withheld;
        };
        match entry.open() {
            Ok(Opened::Content(Content::Change(change)))
                if is_in_session(&change) || &*change.ty.package != CONTROL =>
            {
                // NOTE(ts): a change in a session is its person's, whatever
                // group it states. No node accepts one of a migration.
                let migrated = !is_in_session(&change) && change.migration(&self.root).is_some();
                Kept::Change { change, migrated }
            }
            Ok(Opened::Content(Content::FinishedTransactions(finished))) => {
                Kept::Finished(finished)
            }
            Ok(Opened::Content(Content::FinishedInSession(finished))) => {
                Kept::FinishedInSession(finished)
            }
            _ => Kept::Other,
        }
    }

    /// What the voters knew who decided `change`, from what it names.
    fn decided_on(&self, change: &Change) -> Option<Clock> {
        change.authority.decision()?;
        let mut on = Clock::new();
        for known in named(change).filter_map(|known| self.held.get(known)) {
            let knew = known.decided_on.as_ref().unwrap_or(&known.knew);
            for (chain, number) in knew {
                merge(&mut on, *chain, *number);
            }
            merge(&mut on, known.chain, known.number);
        }
        Some(on)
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
            decided_on: None,
            time: 0,
            again: false,
            did: match &content {
                Kept::Change {
                    change,
                    migrated: false,
                } => did_of(&id, change),
                _ => None,
            },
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
        held.decided_on = held.change().and_then(|change| self.decided_on(change));
        for known in known.iter().filter_map(|known| self.held.get(known)) {
            for (chain, number) in &known.knew {
                merge(&mut held.knew, *chain, *number);
            }
            merge(&mut held.knew, known.chain, known.number);
            held.time = held.time.max(known.time);
        }
        match &held.content {
            Kept::Change { change, .. } => {
                self.rows.entry(row_of(change)).or_default().push(id);
                if let Some(did) = &held.did {
                    if let Doer::Person { session, .. } = did.by {
                        let ending = self
                            .endings
                            .entry((session, Arc::clone(&did.transaction)))
                            .or_default();
                        // One that names no transaction is all there is of it.
                        ending.is_said = named_in_session(change).is_none();
                    } else {
                        let ended = self.chains.entry(did.clone()).or_default();
                        held.again = *ended.entry(chain).or_default();
                    }
                    if !held.again {
                        self.transactions.entry(did.clone()).or_default().push(id);
                    }
                }
                if is_boundary(change) {
                    self.boundaries.push(id);
                }
            }
            Kept::Finished(finished) => {
                for finish in finished.transactions() {
                    let of = Did {
                        transaction: Arc::clone(&finish.transaction),
                        by: Doer::User(Arc::clone(&finish.user)),
                    };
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
            Kept::FinishedInSession(finished) => {
                for finish in finished.transactions() {
                    // NOTE(ts): the chain is here from its start up to this
                    // entry. So a name of anything else is a false one, and
                    // nobody waits for it.
                    let parts =
                        finish.entries().iter().copied().filter(|part| {
                            self.held.get(part).is_some_and(|held| held.chain == chain)
                        });
                    let ending = self
                        .endings
                        .entry((finished.session, Arc::clone(&finish.transaction)))
                        .or_default();
                    ending.is_said = true;
                    ending.parts.extend(parts);
                }
            }
            Kept::Withheld | Kept::Other => {}
        }
        self.held.insert(id, held);
    }

    fn all<'h>(&'h self, ids: Option<&'h Vec<EntryId>>) -> impl Iterator<Item = &'h Held> {
        ids.into_iter().flatten().filter_map(|id| self.held.get(id))
    }

    fn parts(&self, did: &Did) -> impl Iterator<Item = &Held> {
        self.all(self.transactions.get(did))
    }

    /// The parts of a person's transaction that nothing took back.
    fn open_parts(&self, did: &Did) -> BTreeSet<EntryId> {
        let nothing = BTreeSet::new();
        self.rows_of(did)
            .iter()
            .flat_map(|row| {
                let taken = self.taken(row, &nothing).0;
                self.all(self.rows.get(row))
                    .filter(|held| held.is_part_of(did))
                    .map(Held::id)
                    .filter(move |id| !taken.contains(id))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn rows_of(&self, did: &Did) -> BTreeSet<Row> {
        self.parts(did)
            .filter_map(Held::change)
            .map(row_of)
            .collect()
    }

    /// What the change `held` takes back: entries of the same person that
    /// changed the same row, and that it replaces there. One of a major above
    /// the level replaces nothing, and one of an older major nothing newer.
    fn takes_back<'h>(&'h self, held: &'h Held) -> impl Iterator<Item = &'h Held> {
        let change = held.change();
        change
            .into_iter()
            .flat_map(entries_undone)
            .filter_map(|id| self.held.get(id))
            .filter(move |named| {
                // What a decision says it takes back is not read, and a control
                // change shares its row with control changes alone.
                held.did.as_ref().is_some_and(|did| named.is_by(&did.by))
                    && !named.is_fixed()
                    && !self.above.contains(&held.id())
                    // So neither is above the level.
                    && named.change().map(|named| named.ty.major)
                        <= change.map(|change| change.ty.major)
                    && named.change().map(row_of) == change.map(row_of)
            })
    }

    /// The changes of `row` that are taken back, and the undos that take
    /// something back, when nobody made the ones in `without`.
    ///
    /// An undo that is itself taken back takes nothing. It is always read
    /// after what it names, so the last one is looked at first.
    fn taken(
        &self,
        row: &Row,
        without: &BTreeSet<EntryId>,
    ) -> (BTreeSet<EntryId>, BTreeSet<EntryId>) {
        let (mut gone, mut undos) = (BTreeSet::new(), BTreeSet::new());
        for id in self.rows.get(row).into_iter().flatten().rev() {
            let Some(held) = self.held.get(id) else {
                continue;
            };
            if without.contains(id) || gone.contains(id) {
                continue;
            }
            let mut takes = self.takes_back(held).map(Held::id).peekable();
            if takes.peek().is_some() {
                gone.extend(takes);
                undos.insert(*id);
            }
        }
        (gone, undos)
    }

    /// What a node lacks of a person's transaction, by the word of the
    /// session.
    fn lacks(&self, did: &Did) -> Vec<EntryId> {
        let Doer::Person { session, .. } = did.by else {
            return Vec::new();
        };
        let said = self.endings.get(&(session, Arc::clone(&did.transaction)));
        said.into_iter()
            .flat_map(|ending| &ending.parts)
            .filter(|part| {
                self.held
                    .get(part)
                    .is_some_and(|held| matches!(held.content, Kept::Withheld))
            })
            .copied()
            .collect()
    }

    /// Whether the transaction is at its end. For a user, every chain that has
    /// a part of it says so. For a person, the session does, or it is over.
    #[must_use]
    pub fn is_complete(&self, did: impl Into<Did>) -> bool {
        self.is_at_its_end(&did.into())
    }

    fn is_at_its_end(&self, did: &Did) -> bool {
        if let Doer::Person { session, .. } = did.by {
            return self.over.contains(&session)
                || self
                    .endings
                    .get(&(session, Arc::clone(&did.transaction)))
                    .is_some_and(|ending| ending.is_said);
        }
        self.chains
            .get(did)
            .is_some_and(|chains| chains.values().all(|ended| *ended))
    }

    /// Whether the transaction is undone. For a user, a finished undo of it is
    /// held. For a person, each part that is held was taken back.
    #[must_use]
    pub fn is_undone(&self, did: impl Into<Did>) -> bool {
        self.was_undone(&did.into())
    }

    fn was_undone(&self, did: &Did) -> bool {
        if did.by.is_person() {
            return self.parts(did).next().is_some() && self.open_parts(did).is_empty();
        }
        let Some(origin) = item_origin(RECEIPT) else {
            return false;
        };
        let receipt = (
            TypeName::new(origin.package, RECEIPT, 0),
            Subject::Entity(Arc::clone(&did.transaction)),
        );
        self.all(self.rows.get(&receipt))
            .any(|held| self.stands(held) && held.is_by(&did.by))
    }

    /// Whether `held` is the receipt of a user's undo that is at its end.
    fn stands(&self, held: &Held) -> bool {
        !held.again
            && held
                .change()
                .is_some_and(|change| receipt_of(change).is_some())
            && held.did.as_ref().is_some_and(|by| self.is_at_its_end(by))
    }

    fn is_undo(&self, did: &Did) -> bool {
        self.parts(did)
            .filter_map(Held::change)
            .any(|change| undoes(change).is_some())
    }

    /// Whether the change `held` of a user cancels out with another, because
    /// its transaction was undone or is an undo that stands. What an undo
    /// still does after its end belongs to it too.
    fn is_compensated(&self, held: &Held) -> bool {
        let is_undo = held.change().is_some_and(|change| undoes(change).is_some());
        held.did
            .as_ref()
            .filter(|did| !did.by.is_person())
            .is_some_and(|did| {
                ((!held.again || is_undo) && self.parts(did).any(|part| self.stands(part)))
                    || (!held.again && self.was_undone(did))
            })
    }

    /// Whether the change `held` is of a user's transaction that was undone.
    fn is_undone_by_its_user(&self, held: &Held) -> bool {
        let did = held.did.as_ref().filter(|did| !did.by.is_person());
        !held.again && did.is_some_and(|did| self.was_undone(did))
    }

    /// Whether `held` is a change of `doer`, or what a level's rewrite made of
    /// one.
    fn is_own(&self, held: &Held, doer: &Doer) -> bool {
        held.is_by(doer)
            || held.is_migrated()
                && held
                    .change()
                    .into_iter()
                    .flat_map(named)
                    .filter_map(|id| self.held.get(id))
                    .any(|from| self.is_own(from, doer))
    }

    fn predates_boundary(&self, did: &Did) -> bool {
        self.all(Some(&self.boundaries))
            .any(|boundary| self.parts(did).any(|part| boundary.after(part)))
    }

    /// Whether the transaction can be undone at all.
    ///
    /// # Errors
    ///
    /// Says why it cannot.
    pub fn check(&self, did: impl Into<Did>) -> Result<(), Refusal> {
        self.may_undo(&did.into(), Parts::All)
    }

    fn may_undo(&self, did: &Did, parts: Parts) -> Result<(), Refusal> {
        let lacks = match parts {
            Parts::All => self.lacks(did),
            Parts::Held => Vec::new(),
        };
        let is_person = did.by.is_person();
        if self.parts(did).next().is_none() && lacks.is_empty() {
            Err(Refusal::Unknown)
        } else if self.parts(did).any(Held::is_fixed) {
            Err(Refusal::Fixed)
        } else if !is_person && self.is_undo(did) {
            Err(Refusal::Undo)
        } else if !self.is_at_its_end(did) {
            Err(Refusal::Unfinished)
        } else if !lacks.is_empty() {
            Err(Refusal::Lacks(lacks))
        } else if self.was_undone(did) {
            Err(Refusal::Undone)
        } else if is_person
            && self
                .open_parts(did)
                .iter()
                .all(|part| self.above.contains(part))
        {
            Err(Refusal::AboveLevel)
        } else if !is_person && self.predates_boundary(did) {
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
        self.newest_first(|by| matches!(by, Doer::User(held) if **held == *user))
            .into_iter()
            .filter(|did| self.may_undo(did, Parts::All).is_ok())
            .map(|did| Arc::clone(&did.transaction))
            .collect()
    }

    /// What `person` did in any session, the newest first, each with why it
    /// cannot be undone here, if so. An undo is among them, since it can be
    /// undone too.
    #[must_use]
    pub fn done_by(&self, person: &PrincipalId) -> Vec<Done> {
        self.newest_first(|by| matches!(by, Doer::Person { person: by, .. } if by == person))
            .into_iter()
            .map(|did| Done {
                did: did.clone(),
                changes: self.parts(did).map(Held::id).collect(),
                is_undo: self
                    .parts(did)
                    .any(|part| self.takes_back(part).next().is_some()),
                refused: self.may_undo(did, Parts::All).err(),
            })
            .collect()
    }

    fn newest_first(&self, is_theirs: impl Fn(&Doer) -> bool) -> Vec<&Did> {
        let mut found: Vec<_> = self
            .transactions
            .keys()
            .filter(|did| is_theirs(&did.by))
            .filter_map(|did| Some((self.began(did)?, did)))
            .collect();
        found.sort_unstable_by(|left, right| right.cmp(left));
        found.into_iter().map(|(_, did)| did).collect()
    }

    /// Where a transaction stands in a list. An entry that knew another one
    /// has no lesser time and knew more entries, so it always stands later.
    fn began(&self, did: &Did) -> Option<(u64, u64)> {
        self.parts(did)
            .map(|part| (part.time, part.knew.values().sum()))
            .min()
    }

    /// What an undo of a transaction does to each of its rows. The changes of
    /// the transactions in `ignored` that are of the same doer are in nobody's
    /// way, because they are undone together with it.
    ///
    /// # Errors
    ///
    /// Says why the transaction cannot be undone at all.
    pub fn plan(
        &self,
        did: impl Into<Did>,
        ignored: &[Did],
        level: impl Fn(&TypeName) -> Level,
    ) -> Result<Vec<RowPlan>, Refusal> {
        self.plan_of(&did.into(), ignored, Parts::All, level)
    }

    fn plan_of(
        &self,
        did: &Did,
        ignored: &[Did],
        parts: Parts,
        level: impl Fn(&TypeName) -> Level,
    ) -> Result<Vec<RowPlan>, Refusal> {
        self.may_undo(did, parts)?;
        Ok(self
            .rows_of(did)
            .iter()
            .filter_map(|row| self.row(did, ignored, row, &level))
            .collect())
    }

    /// The entries that an undo of `did` takes back in `row`. For a person that
    /// is what nothing took back yet. An undo that was made in two sessions at
    /// once is taken back whole, or one of the two would still stand.
    fn takes(&self, did: &Did, row: &Row) -> BTreeSet<EntryId> {
        let all = || self.all(self.rows.get(row));
        let parts = all().filter(|held| held.is_part_of(did)).map(Held::id);
        if !did.by.is_person() {
            return parts.collect();
        }
        let (gone, _) = self.taken(row, &BTreeSet::new());
        let mut takes: BTreeSet<EntryId> = parts
            .filter(|id| !gone.contains(id) && !self.above.contains(id))
            .collect();
        if takes.is_empty() {
            return takes;
        }
        let undone: BTreeSet<EntryId> = takes
            .iter()
            .filter_map(|id| self.held.get(id))
            .flat_map(|held| self.takes_back(held))
            .map(Held::id)
            .collect();
        takes.extend(
            all()
                .filter(|held| held.is_by(&did.by) && !gone.contains(&held.id()))
                .filter(|held| {
                    self.takes_back(held)
                        .any(|took| undone.contains(&took.id()))
                })
                .map(Held::id),
        );
        takes
    }

    fn row(
        &self,
        did: &Did,
        ignored: &[Did],
        row: &Row,
        level: &impl Fn(&TypeName) -> Level,
    ) -> Option<RowPlan> {
        let takes = self.takes(did, row);
        let all: Vec<&Held> = self.all(self.rows.get(row)).collect();
        let (parts, others) = all.iter().partition(|held| takes.contains(&held.id()));
        let (gone, undos) = self.taken(row, &takes);
        let around = Around {
            histories: self,
            did,
            all,
            parts,
            others,
            gone,
            undos,
        };
        let Change { ty, subject, .. } = around.parts.first()?.change()?;
        let (major, published) = level(ty);
        let shown = |wanted: &dyn Fn(&Held) -> bool| {
            let records = around.wanted(wanted).into_iter().map(|held| &held.record);
            shown_by(self.root, ty, subject, records, major, &published)
        };
        let is_part = |held: &Held| takes.contains(&held.id());
        let before = shown(&|held| !is_part(held) && !around.follows(held));
        let last = shown(&|held| is_part(held) || !around.follows(held) || around.precedes(held));
        let fields: BTreeSet<&str> = around
            .parts
            .iter()
            .filter_map(|held| held.change())
            .flat_map(fields_of)
            .collect();
        // A row begins with its id. What is concurrent does not count here, or
        // a field that somebody wrote in the new row would hide that the undo
        // takes the row away.
        let made = fields.contains(ID)
            && !has_id(&shown(&|held| {
                !is_part(held) && around.precedes(held) && !around.follows(held)
            }));
        let effect = Effect {
            made,
            // The undo would leave a part of a row that has no id.
            is_orphan: made && before.iter().any(|(_, shown)| is_value(shown)) && !has_id(&before),
            is_idle: values_of(&before) == values_of(&last),
        };
        let blocking = around.blocking(ignored, &fields, &effect);
        let undo_since = around.others.iter().rev();
        let undo_since = undo_since
            .copied()
            .find(|held| around.is_undo(held) && around.follows(held));
        Some(RowPlan {
            ty: ty.clone(),
            subject: subject.clone(),
            before,
            last,
            blocking: blocking.map(Held::id),
            undo_since: undo_since.map(Held::id),
            fields: fields.into_iter().map(Into::into).collect(),
            beside: around
                .others
                .iter()
                .filter(|held| did.by.is_person() && !self.is_own(held, &did.by))
                .map(|held| held.id())
                .collect(),
            takes: takes.into_iter().collect(),
        })
    }
}

/// What an undo does to a row as a whole.
struct Effect {
    /// The transaction made the row.
    made: bool,
    is_orphan: bool,
    /// It would change nothing that anybody sees.
    is_idle: bool,
}

/// The changes of one row around those that an undo takes back.
struct Around<'a> {
    histories: &'a Histories,
    did: &'a Did,
    all: Vec<&'a Held>,
    /// What the undo takes back.
    parts: Vec<&'a Held>,
    others: Vec<&'a Held>,
    /// What is taken back when nobody made the parts, and by which undos.
    gone: BTreeSet<EntryId>,
    undos: BTreeSet<EntryId>,
}

impl<'a> Around<'a> {
    fn follows(&self, held: &Held) -> bool {
        self.parts.iter().any(|part| held.after(part))
    }

    /// Whether a part came after `held`. A second entry with a decision stands
    /// where the first does.
    fn precedes(&self, held: &Held) -> bool {
        let version = held.version();
        self.all
            .iter()
            .filter(|one| one.id() == held.id() || version.is_some() && one.version() == version)
            .any(|one| self.parts.iter().any(|part| part.after(one)))
    }

    fn is_undo(&self, held: &Held) -> bool {
        self.undos.contains(&held.id())
    }

    /// The changes that `wanted` picks, without what was taken back.
    fn wanted(&self, wanted: &dyn Fn(&Held) -> bool) -> Vec<&'a Held> {
        // NOTE(ts): an entry that was taken back shows again where the undo
        // that replaced it is left out, so it is left out with it.
        let is_back = |held: &Held| {
            self.gone.contains(&held.id())
                && !self.all.iter().any(|undo| {
                    self.is_undo(undo)
                        && wanted(undo)
                        && self
                            .histories
                            .takes_back(undo)
                            .any(|took| took.id() == held.id())
                })
        };
        self.all
            .iter()
            .copied()
            .filter(|held| wanted(held) && !is_back(held))
            .collect()
    }

    /// Whether `held`, which neither knew the parts nor was known to them, is
    /// in the way of their undo.
    ///
    /// For a user it is where the two meet. A person's undo leaves what stands
    /// beside it, so only two things are: a row that it cannot take away
    /// whole, and an undo that wrote the value of a part again, which would
    /// leave nothing undone.
    fn is_met_by(&self, held: &Held, fields: &BTreeSet<&str>, effect: &Effect) -> bool {
        let removes = |held: &Held| {
            held.change()
                .is_some_and(|change| matches!(change.edit, Edit::Remove(_)))
        };
        let meets = || {
            effect.made
                || removes(held)
                || self.parts.iter().any(|part| removes(part))
                || held
                    .change()
                    .is_some_and(|change| fields_of(change).any(|field| fields.contains(field)))
        };
        if !self.did.by.is_person() {
            return meets();
        }
        // Of two changes that a person made without knowing the other, the
        // undo of one leaves the other. If each were in the way of the other,
        // neither could be undone.
        !held.is_by(&self.did.by)
            && (effect.is_orphan && meets()
                || effect.is_idle
                    && self.is_undo(held)
                    && self.parts.iter().any(|part| agree(held, part)))
    }

    /// The newest change that is in the way.
    fn blocking(
        &self,
        ignored: &[Did],
        fields: &BTreeSet<&str>,
        effect: &Effect,
    ) -> Option<&'a Held> {
        let is_passed = |held: &Held| {
            let own = held.is_by(&self.did.by);
            let is_ignored = own
                && !held.again
                && ignored
                    .iter()
                    .any(|ignored| held.did.as_ref() == Some(ignored));
            is_ignored
                || held.is_migrated()
                || self.histories.above.contains(&held.id())
                || self.gone.contains(&held.id())
                || if self.did.by.is_person() {
                    // An undo of somebody else's wrote the row as any change
                    // of theirs does.
                    self.is_undo(held) && own || self.histories.is_undone_by_its_user(held)
                } else {
                    self.is_undo(held) || self.histories.is_compensated(held)
                }
        };
        let mut others = self.others.iter().rev().copied();
        others.find(|held| {
            !is_passed(held)
                && if self.precedes(held) {
                    self.follows(held) && !held.is_by(&self.did.by)
                } else {
                    self.follows(held) || self.is_met_by(held, fields, effect)
                }
        })
    }
}

fn has_id(row: &[(Box<str>, Shown)]) -> bool {
    row.iter()
        .any(|(field, shown)| **field == *ID && is_value(shown))
}

fn row_of(change: &Change) -> Row {
    (
        change.ty.clone().at_any_major(),
        change.subject.clone().at_any_major(),
    )
}

/// The values of a row, whoever wrote them.
fn values_of(row: &[(Box<str>, Shown)]) -> BTreeSet<(&str, Option<&[u8]>)> {
    row.iter()
        .flat_map(|(field, shown)| {
            let values = match shown {
                Shown::Collision(sides) => sides.iter().map(|side| side.value.as_deref()).collect(),
                Shown::Value(value) | Shown::Older { value, .. } => vec![Some(&**value)],
                _ => Vec::new(),
            };
            values.into_iter().map(|value| (&**field, value))
        })
        .collect()
}

/// Whether both wrote one value in some field. An undo that wrote what stood
/// beside it wrote that of somebody else, who cannot take it back alone then.
fn agree(one: &Held, other: &Held) -> bool {
    let edits = |held: &Held| match held.change().map(|change| &change.edit) {
        Some(Edit::Fields(edits)) => edits.edits().to_vec(),
        _ => Vec::new(),
    };
    let others = edits(other);
    edits(one).iter().any(|edit| {
        edit.value.is_some()
            && others
                .iter()
                .any(|other| other.field == edit.field && other.value == edit.value)
    })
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

/// The transaction of a user that `change` says it undoes.
fn undoes(change: &Change) -> Option<&str> {
    let undoes = own_origin(change)?.operation.as_ref()?.undoes.as_ref()?;
    undoes.transaction().map(|transaction| &**transaction)
}

/// The transaction that `change` is the receipt of. Only the command that
/// undoes it can make one.
fn receipt_of(change: &Change) -> Option<&str> {
    let Subject::Entity(id) = &change.subject else {
        return None;
    };
    (is_own_type(&change.ty, RECEIPT)
        && matches!(change.edit, Edit::Fields(_))
        && undoes(change) == Some(&**id))
    .then_some(&**id)
}

fn is_boundary(change: &Change) -> bool {
    let operation = own_origin(change).and_then(|origin| origin.operation.as_ref());
    !is_in_session(change)
        && is_own_type(&change.ty, BOUNDARY)
        && matches!(change.edit, Edit::Fields(_))
        && operation.is_some_and(|operation| {
            operation.user.is_none() && &*operation.command == BOUNDARY_COMMAND
        })
}
