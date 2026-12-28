//! The index over the journal of one node: which entries a transaction, a
//! row, a field and a person have, by number.
//!
//! The number of an entry here is its position in the order in which the node
//! stored its entries, see [`myko_journal::Position`]. It is not the number
//! in a chain: the node writes a chain under each root, and holds the chains
//! of other nodes.
//!
//! It holds no value. A reader finds the number of an entry here and the
//! value in the journal. It is made from the journal alone, so it can be
//! thrown away. An open checks every page of the file against its checksum. A
//! file that is missing, damaged or of another journal is made again, and so
//! is one that fails while it is in use.
//!
//! # Whose a transaction is
//!
//! Clients choose the ids of transactions, so two users can choose one. Here a
//! transaction is an id and a user together. Its first statement that it is at
//! its end is final. A later entry with the same id and user is no part of it,
//! and counts as a change of its own. A change that no user made is in no
//! transaction that can end.
//!
//! # What the voters decided
//!
//! A version that the owner's voters decided is nobody's own change. It is in
//! no transaction, whatever its entry says, so nobody can undo it. It is a
//! change of its row like any other, and one that came after a transaction is
//! in the way of its undo. No change of a user moves a field that was decided
//! before, so the undo of such a change leaves the field as it was decided.
//!
//! # What another node wrote
//!
//! An entry of a chain that this node does not write is nobody's own change
//! here either. It is in no transaction and in no command, so nobody undoes it
//! through this node. It is a change of its row, and one that came after a
//! transaction is in the way of its undo. Its row is read by the node's rule.
//!
//! The index has every change that the journal holds, also one that changes no
//! row here, see [`crate::counts`]. An entry can begin to count long after it
//! was stored. So the index says what there is, and [`View`] asks what counts
//! each time it reads.
//!
//! # Under which name a row is
//!
//! A row is under its type and the package that defines the type. A type that
//! moved to another package can keep its name, and its rows there are others.
//! Everybody outside this file knows a type that this build defines by its
//! name alone, and one it does not define by both, as `package/Type`.
//!
//! # Commands that are stored in part
//!
//! A command that one commit holds whole is not named here. One that a commit
//! went through is, with its entries, until a statement says that it is at its
//! end. So the ones that are here when a store opens were interrupted.
//!
//! The journal's commit comes first and the index follows it, so the index
//! never names an entry that is not on the disk. Most of its own commits are
//! not flushed. A crash takes it back to an earlier number, and the next open
//! reads the entries after that one again.

use std::{
    cell::Cell,
    collections::BTreeMap,
    fs::File,
    ops::Bound,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
};

use myko::item::item_origin;
use myko_entry::{
    CONTROL, ChainId, Change, Commands, Content, Control, Delivery, Edit, FinishedTransactions,
    Group, Opened, Origin, PublicKey, Root, Subject, TypeName,
};
use myko_journal::Record;
use myko_journal_redb::Checked;
use redb::{
    Database, Durability, Key, ReadTransaction, ReadableDatabase, ReadableTable, Table,
    TableDefinition, Value, WriteTransaction, backends::FileBackend,
};

use crate::counts::Shared;

/// Raised when what a table holds changes. A file of another form is made
/// again.
const FORM: u64 = 8;

/// Entries indexed between two flushes of the index. It bounds what a crash
/// makes the next open read again.
const FLUSH_EVERY: u64 = 1 << 16;

pub const RECEIPT: &str = "TransactionUndo";
pub const BOUNDARY: &str = "UndoHistoryBoundary";
pub const BOUNDARY_COMMAND: &str = "myko:undo-history-boundary";

type RowKey = (&'static str, &'static str);
type Pair = (&'static str, &'static str);
type Triple = (&'static str, &'static str, &'static str);
/// The first and the last entry of a transaction, whether it undoes one, and
/// the entry that says it is at its end, or 0.
type Bounds = (u64, u64, bool, u64);
/// A root, a package, a major, and the entry that decided it.
type Level = (&'static str, &'static str, u32, u64);
type RowEntry = (&'static str, &'static str, u64);

const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
/// The chain and the entry the index reaches to.
const HEAD: TableDefinition<&str, &str> = TableDefinition::new("head");
/// Each row, how many changes of it are not a migration's, and whether it
/// holds a change that did not name the one before it, or that voters decided.
const ROWS: TableDefinition<RowKey, (u64, bool)> = TableDefinition::new("rows");
/// Each change of a row: its time, its flags, its transaction and its user.
const ENTRIES: TableDefinition<RowEntry, (u64, u8, &str, &str)> = TableDefinition::new("entries");
/// The major each field was written at, and [`MIGRATED`] and [`REMOVED`].
const WRITES: TableDefinition<(&str, &str, &str, u64), (u32, u8)> = TableDefinition::new("writes");
const REMOVALS: TableDefinition<RowEntry, ()> = TableDefinition::new("removals");
/// Each transaction, by its id and its user.
const TRANSACTIONS: TableDefinition<Pair, Bounds> = TableDefinition::new("transactions");
/// The row of each entry of a transaction.
const PARTS: TableDefinition<RowEntry, Pair> = TableDefinition::new("parts");
/// Each receipt: the transaction undone, the user, and the one that undid it.
const RECEIPTS: TableDefinition<Triple, ()> = TableDefinition::new("receipts");
/// The same the other way around: what undid, the user, and what it undid.
const UNDID: TableDefinition<Triple, ()> = TableDefinition::new("undid");
/// What each user can undo, by the number of its first entry.
const OPEN: TableDefinition<(&str, u64), &str> = TableDefinition::new("open");
const BOUNDARIES: TableDefinition<&str, u64> = TableDefinition::new("boundaries");
/// Every decision that named a major for a package, by the root it is under.
const LEVELS: TableDefinition<Level, ()> = TableDefinition::new("levels");
/// The entries that are held without their content.
const WITHHELD: TableDefinition<u64, ()> = TableDefinition::new("withheld");

/// Each command without an end: the entry that names it, whether an operator
/// has seen it, its name, its transaction and its user, empty for none.
const COMMANDS: TableDefinition<[u8; 16], (u64, bool, &str, &str, &str)> =
    TableDefinition::new("commands");
/// The entries of each of them, as ranges: its first and its last.
const COMMAND_ENTRIES: TableDefinition<([u8; 16], u64), u64> =
    TableDefinition::new("command entries");

const MIGRATED: u8 = 1;
const REMOVED: u8 = 2;
/// The entry names a transaction that was at its end, so it is no part of it.
const AGAIN: u8 = 4;
/// The command that made the entry undoes a transaction.
const UNDOES: u8 = 8;

/// One change of one row, as the index has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub number: u64,
    /// The writer's clock, in milliseconds.
    pub time: u64,
    pub removal: bool,
    pub transaction: String,
    /// Empty when no user made it.
    pub user: String,
    /// It came after its transaction was at its end, and is no part of it.
    pub again: bool,
    undoes: bool,
}

/// A transaction: its id, and the user who made it, empty for none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Whose<'a> {
    pub transaction: &'a str,
    pub user: &'a str,
}

impl Whose<'_> {
    const fn key(&self) -> (&str, &str) {
        (self.transaction, self.user)
    }
}

impl Place {
    /// The transaction whose id the change has.
    pub fn whose(&self) -> Whose<'_> {
        Whose {
            transaction: &self.transaction,
            user: &self.user,
        }
    }

    pub fn is_part_of(&self, whose: Whose<'_>) -> bool {
        !self.again && self.whose() == whose
    }
}

/// A command that is stored in part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unended {
    pub command: Group,
    /// The entry that names it.
    pub began: u64,
    /// Whether an operator has seen it.
    pub seen: bool,
    pub name: std::sync::Arc<str>,
    pub transaction: std::sync::Arc<str>,
    pub user: Option<std::sync::Arc<str>>,
}

/// Where a row's state comes from at one number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Each field that has a value, and the entry that wrote it.
    Fields(Vec<(String, u64)>),
    /// Changes of the row collide, so the node's rule must read all of them:
    /// the numbers of every one, the last one first.
    All(Vec<u64>),
}

pub type Fault = String;

/// A type as the tables have it.
fn full(ty: &TypeName) -> String {
    format!("{}/{}", ty.package, ty.name)
}

/// The type that `name` is outside this file, as the tables have it.
fn kept_as(name: &str) -> String {
    item_origin(name).map_or_else(
        || name.to_owned(),
        |origin| format!("{}/{name}", origin.package),
    )
}

/// The name outside this file of a type that the tables have as `full`.
fn known_as(full: &str) -> &str {
    full.split_once('/')
        .filter(|(package, name)| {
            item_origin(name).is_some_and(|origin| origin.package == *package)
        })
        .map_or(full, |(_, name)| name)
}

/// The name of a type outside this file.
pub fn name_of(ty: &TypeName) -> String {
    known_as(&full(ty)).to_owned()
}

thread_local! {
    /// Whether the index failed on this thread since it was last asked.
    static FAILED: Cell<bool> = const { Cell::new(false) };
}

/// Every failure of the index is made here, so [`guarded`] knows of it
/// whatever a reader does with the error.
pub fn fault(error: impl std::fmt::Display) -> Fault {
    FAILED.set(true);
    format!("the history index failed: {error}")
}

/// Runs `call`, and says whether the index failed in it. redb panics on some
/// damaged files, and that is a failure of the index too.
pub fn guarded<T>(call: impl FnOnce() -> Result<T, String>) -> (Result<T, String>, bool) {
    FAILED.set(false);
    let done = catch_unwind(AssertUnwindSafe(call))
        .unwrap_or_else(|_| Err(fault("a read or a write of it panicked")));
    (done, FAILED.replace(false))
}

/// The user of the command that `origin` names.
pub fn user_of(origin: &Origin) -> Option<&std::sync::Arc<str>> {
    // NOTE(ts): an empty name is nobody's, here and in every table.
    origin
        .operation
        .as_ref()?
        .user
        .as_ref()
        .filter(|user| !user.is_empty())
}

/// The change in `record`, when it is one with its content.
pub fn change_of(record: &Record) -> Option<Box<Change>> {
    let Delivery::Full(entry) = record.delivery() else {
        return None;
    };
    match entry.open() {
        Ok(Opened::Content(Content::Change(change))) => Some(change),
        _ => None,
    }
}

/// One stored entry as the index takes it.
pub struct Taken<'a> {
    /// Its position.
    pub at: u64,
    /// The root its chain sits under.
    pub root: Root,
    /// Whether this node writes its chain.
    pub is_own: bool,
    /// The key that signs its chain. `None` when the journal does not give
    /// the chain's first entry.
    pub key: Option<PublicKey>,
    pub record: &'a Record,
}

/// The position of the entry that came first to a number of a chain.
pub type Positions<'a> = &'a dyn Fn(&ChainId, u64) -> Result<u64, Fault>;

/// `file` as the index uses it: a page that the disk returns damaged is an
/// error, and never an answer.
fn storage(file: File) -> Result<Checked<FileBackend>, Fault> {
    Checked::new(FileBackend::new(file).map_err(fault)?).map_err(fault)
}

pub struct Index {
    db: Database,
    /// Entries indexed since the last flush.
    unflushed: u64,
}

impl Index {
    /// Opens the index at `path`. `None` when there is no file.
    ///
    /// Every page is checked against its checksum, so the time this takes
    /// grows with the file. A file that does not pass gives an error.
    pub fn open(path: &Path, cache: usize) -> Result<Option<Self>, Fault> {
        if !path.try_exists().map_err(fault)? {
            return Ok(None);
        }
        let file = File::options()
            .read(true)
            .write(true)
            .open(path)
            .map_err(fault)?;
        if file.metadata().map_err(fault)?.len() == 0 {
            return Err(fault("its file is empty"));
        }
        let db = Database::builder()
            .set_cache_size(cache)
            .set_check_integrity_on_open(true)
            .create_with_backend(storage(file)?)
            .map_err(fault)?;
        let index = Self { db, unflushed: 0 };
        let form = {
            let txn = index.db.begin_read().map_err(fault)?;
            let meta = txn.open_table(META).map_err(fault)?;
            let form = meta.get("form").map_err(fault)?;
            form.map(|form| form.value())
        };
        if form != Some(FORM) {
            return Err(fault(format!("its form is {form:?}, and not {FORM}")));
        }
        has_every_table(&index.db.begin_read().map_err(fault)?)?;
        Ok(Some(index))
    }

    /// Makes an empty index at `path`, in place of any file there.
    pub fn create(path: &Path, cache: usize) -> Result<Self, Fault> {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(fault(error)),
            _ => {}
        }
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(fault)?;
        let db = Database::builder()
            .set_cache_size(cache)
            .create_with_backend(storage(file)?)
            .map_err(fault)?;
        let index = Self { db, unflushed: 0 };
        let txn = index.write(true)?;
        {
            txn.open_table(META)
                .map_err(fault)?
                .insert("form", FORM)
                .map_err(fault)?;
            // A reader opens every table, so every table is there.
            drop(Tables::open(&txn)?);
            txn.open_table(HEAD).map_err(fault)?;
        }
        txn.commit().map_err(fault)?;
        Ok(index)
    }

    fn write(&self, flushed: bool) -> Result<WriteTransaction, Fault> {
        let mut txn = self.db.begin_write().map_err(fault)?;
        txn.set_durability(if flushed {
            Durability::Immediate
        } else {
            Durability::None
        })
        .map_err(fault)?;
        // A crash then costs no walk of the file at the next open.
        txn.set_quick_repair(flushed);
        Ok(txn)
    }

    /// The number and the entry id the index reaches to, and its chain.
    pub fn head(&self) -> Result<Option<(String, u64, String)>, Fault> {
        let txn = self.db.begin_read().map_err(fault)?;
        let head = txn.open_table(HEAD).map_err(fault)?;
        let text = |name| -> Result<Option<String>, Fault> {
            Ok(head
                .get(name)
                .map_err(fault)?
                .map(|text| text.value().to_owned()))
        };
        let meta = txn.open_table(META).map_err(fault)?;
        let covered = meta.get("covered").map_err(fault)?.map(|at| at.value());
        Ok(match (text("chain")?, covered, text("entry")?) {
            (Some(chain), Some(covered), Some(entry)) => Some((chain, covered, entry)),
            _ => None,
        })
    }

    pub fn view(&self, counts: &Shared) -> Result<View, Fault> {
        let txn = self.db.begin_read().map_err(fault)?;
        Ok(View {
            txn,
            counts: counts.clone(),
        })
    }

    /// The entries that were held without their content when they came.
    pub fn withheld(&self) -> Result<Vec<u64>, Fault> {
        let txn = self.db.begin_read().map_err(fault)?;
        let withheld = txn.open_table(WITHHELD).map_err(fault)?;
        withheld
            .iter()
            .map_err(fault)?
            .map(|found| Ok(found.map_err(fault)?.0.value()))
            .collect()
    }

    /// Takes in the content of entries that the index has without it. One that
    /// it has with its content is passed over.
    pub fn fill(&mut self, records: &[Taken<'_>], positions: Positions<'_>) -> Result<(), Fault> {
        if records.is_empty() {
            return Ok(());
        }
        let txn = self.write(false)?;
        let mut tables = Tables::open(&txn)?;
        for record in records {
            if matches!(record.record.delivery(), Delivery::Full(_))
                && tables.withheld.remove(record.at).map_err(fault)?.is_some()
            {
                tables.take(record, positions)?;
            }
        }
        drop(tables);
        txn.commit().map_err(fault)?;
        // At least one, so that a close stores it.
        self.unflushed = self.unflushed.saturating_add(1);
        Ok(())
    }

    /// Takes in `records`, which are the next entries of the journal whose
    /// node writes the chain `journal`, in the order of their positions. All
    /// of them are in the index when this returns, or none.
    pub fn take(
        &mut self,
        journal: &ChainId,
        records: &[Taken<'_>],
        positions: Positions<'_>,
    ) -> Result<(), Fault> {
        let Some(last) = records.last() else {
            return Ok(());
        };
        let more = u64::try_from(records.len()).unwrap_or(u64::MAX);
        let unflushed = self.unflushed.saturating_add(more);
        let flushes = unflushed >= FLUSH_EVERY;
        let txn = self.write(flushes)?;
        {
            let mut tables = Tables::open(&txn)?;
            for record in records {
                tables.take(record, positions)?;
            }
            drop(tables);
            let mut head = txn.open_table(HEAD).map_err(fault)?;
            head.insert("chain", journal.to_string().as_str())
                .map_err(fault)?;
            head.insert("entry", last.record.header().id().to_string().as_str())
                .map_err(fault)?;
            txn.open_table(META)
                .map_err(fault)?
                .insert("covered", last.at)
                .map_err(fault)?;
        }
        txn.commit().map_err(fault)?;
        self.unflushed = if flushes { 0 } else { unflushed };
        Ok(())
    }

    /// Flushes what the index holds, so the next open reads no entry again.
    pub fn flush(&mut self) -> Result<(), Fault> {
        if self.unflushed > 0 {
            self.write(true)?.commit().map_err(fault)?;
            self.unflushed = 0;
        }
        Ok(())
    }
}

/// The tables a write uses.
struct Tables<'t> {
    rows: Table<'t, RowKey, (u64, bool)>,
    entries: Table<'t, RowEntry, (u64, u8, &'static str, &'static str)>,
    writes: Table<'t, (&'static str, &'static str, &'static str, u64), (u32, u8)>,
    removals: Table<'t, RowEntry, ()>,
    transactions: Table<'t, Pair, Bounds>,
    parts: Table<'t, RowEntry, Pair>,
    receipts: Table<'t, Triple, ()>,
    undid: Table<'t, Triple, ()>,
    open: Table<'t, (&'static str, u64), &'static str>,
    boundaries: Table<'t, &'static str, u64>,
    levels: Table<'t, Level, ()>,
    withheld: Table<'t, u64, ()>,
    commands: Table<'t, [u8; 16], (u64, bool, &'static str, &'static str, &'static str)>,
    command_entries: Table<'t, ([u8; 16], u64), u64>,
    /// The id of each entry, to check what a change names.
    ids: Table<'t, u64, [u8; 32]>,
}

const IDS: TableDefinition<u64, [u8; 32]> = TableDefinition::new("ids");

impl<'t> Tables<'t> {
    fn open(txn: &'t WriteTransaction) -> Result<Self, Fault> {
        Ok(Self {
            rows: txn.open_table(ROWS).map_err(fault)?,
            entries: txn.open_table(ENTRIES).map_err(fault)?,
            writes: txn.open_table(WRITES).map_err(fault)?,
            removals: txn.open_table(REMOVALS).map_err(fault)?,
            transactions: txn.open_table(TRANSACTIONS).map_err(fault)?,
            parts: txn.open_table(PARTS).map_err(fault)?,
            receipts: txn.open_table(RECEIPTS).map_err(fault)?,
            undid: txn.open_table(UNDID).map_err(fault)?,
            open: txn.open_table(OPEN).map_err(fault)?,
            boundaries: txn.open_table(BOUNDARIES).map_err(fault)?,
            levels: txn.open_table(LEVELS).map_err(fault)?,
            withheld: txn.open_table(WITHHELD).map_err(fault)?,
            commands: txn.open_table(COMMANDS).map_err(fault)?,
            command_entries: txn.open_table(COMMAND_ENTRIES).map_err(fault)?,
            ids: txn.open_table(IDS).map_err(fault)?,
        })
    }

    fn take(&mut self, taken: &Taken<'_>, positions: Positions<'_>) -> Result<(), Fault> {
        let Taken {
            at: number,
            root,
            is_own,
            key,
            record,
        } = taken;
        let (number, is_own) = (*number, *is_own);
        let Delivery::Full(entry) = record.delivery() else {
            // This node was refused what another node wrote.
            if is_own {
                return Err(fault(format!("entry {number} is held without its content")));
            }
            self.withheld.insert(number, ()).map_err(fault)?;
            return Ok(());
        };
        let opened = match entry.open() {
            Ok(opened) => opened,
            Err(error) if is_own => return Err(fault(error)),
            // The node keeps it, and says of it that it is refused.
            Err(_) => return Ok(()),
        };
        match opened {
            Opened::Content(Content::Change(change)) if &*change.ty.package == CONTROL => {
                self.level(root, number, &change)
            }
            Opened::Content(Content::Change(change)) => {
                self.ids
                    .insert(number, record.header().id().as_bytes())
                    .map_err(fault)?;
                self.change(root, number, &change, is_own)
            }
            // What another node says of its transactions and its commands is
            // of what was written through it.
            Opened::Content(Content::FinishedTransactions(finished)) if is_own => {
                self.finish(number, &finished)
            }
            Opened::Content(Content::Commands(commands)) if is_own => {
                let chain = record.header().chain();
                self.commands(number, &commands, &|at| positions(&chain, at))?;
                // What a command wrote under the root of another principal
                // is in this node's chain there.
                for part in commands.elsewhere() {
                    let key = key.ok_or_else(|| fault("a statement of this node has no key"))?;
                    let chain = ChainId::of(&key, &part.root);
                    self.command_runs(part.command, &part.entries, &|at| positions(&chain, at))?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// `at` gives the position of an entry of the chain that holds the
    /// statement, which names entries by their numbers there.
    fn commands(
        &mut self,
        number: u64,
        commands: &Commands,
        at: &dyn Fn(u64) -> Result<u64, Fault>,
    ) -> Result<(), Fault> {
        for began in commands.began() {
            let user = began.user.as_deref().unwrap_or_default();
            // A command with entries in several chains is named in each, and
            // began where the first of these statements is.
            let held = self.commands.get(began.command.0).map_err(fault)?;
            let held = held.map(|held| (held.value().0, held.value().1));
            let (first, seen) =
                held.map_or((number, false), |(first, seen)| (first.min(number), seen));
            self.commands
                .insert(
                    began.command.0,
                    (first, seen, &*began.name, &*began.transaction, user),
                )
                .map_err(fault)?;
            self.command_runs(began.command, &began.entries, at)?;
        }
        for Group(ended) in commands.ended() {
            self.commands.remove(*ended).map_err(fault)?;
            self.command_entries
                .retain_in((*ended, 0)..=(*ended, u64::MAX), |_, _| false)
                .map_err(fault)?;
        }
        for Group(seen) in commands.seen() {
            let held = self.commands.get(*seen).map_err(fault)?.map(|held| {
                let (began, _, name, transaction, user) = held.value();
                (
                    began,
                    name.to_owned(),
                    transaction.to_owned(),
                    user.to_owned(),
                )
            });
            if let Some((began, name, transaction, user)) = held {
                self.commands
                    .insert(*seen, (began, true, &*name, &*transaction, &*user))
                    .map_err(fault)?;
            }
        }
        Ok(())
    }

    /// Keeps the entries of a command, which a statement names by their
    /// numbers in a chain, as runs of positions. `at` gives the position of
    /// an entry of that chain.
    fn command_runs(
        &mut self,
        command: Group,
        entries: &[(u64, u64)],
        at: &dyn Fn(u64) -> Result<u64, Fault>,
    ) -> Result<(), Fault> {
        let mut run: Option<(u64, u64)> = None;
        for named in entries.iter().flat_map(|(first, last)| *first..=*last) {
            let next = at(named)?;
            run = match run {
                Some((first, last)) if last.checked_add(1) == Some(next) => Some((first, next)),
                held => {
                    if let Some((first, last)) = held {
                        self.command_entries
                            .insert((command.0, first), last)
                            .map_err(fault)?;
                    }
                    Some((next, next))
                }
            };
        }
        if let Some((first, last)) = run {
            self.command_entries
                .insert((command.0, first), last)
                .map_err(fault)?;
        }
        Ok(())
    }

    fn level(&mut self, root: &Root, number: u64, change: &Change) -> Result<(), Fault> {
        if change.authority.decision().is_some()
            && let Ok(Some(Control::Levels(majors))) = Control::of(change)
        {
            let root = root.to_string();
            for (package, major) in majors.get() {
                self.levels
                    .insert((&*root, &**package, *major, number), ())
                    .map_err(fault)?;
            }
        }
        Ok(())
    }

    fn change(
        &mut self,
        root: &Root,
        number: u64,
        change: &Change,
        is_own: bool,
    ) -> Result<(), Fault> {
        let Subject::Entity(id) = &change.subject else {
            return Ok(());
        };
        let kept = full(&change.ty);
        let (ty, id) = (&*kept, &**id);
        if is_own && self.commands.get(change.group.0).map_err(fault)?.is_some() {
            self.command_entries
                .insert((change.group.0, number), number)
                .map_err(fault)?;
        }
        let migrated = change.migration(root).is_some();
        let removal = matches!(change.edit, Edit::Remove(_));
        let is_decided = change.authority.decision().is_some();
        let origin = change.origin.as_ref().filter(|_| !is_decided && is_own);
        let whose = Whose {
            transaction: origin.map_or("", |origin| &origin.transaction),
            user: origin.and_then(user_of).map_or("", |user| user),
        };
        let held = if migrated || whose.transaction.is_empty() {
            None
        } else {
            self.bounds(whose)?
        };
        let again = held.is_some_and(|(.., end)| end > 0);
        let undoes = origin
            .and_then(|origin| origin.operation.as_ref())
            .is_some_and(|operation| operation.undoes.is_some());

        let (count, tangled) = self
            .rows
            .get((ty, id))
            .map_err(fault)?
            .map_or((0, false), |row| row.value());
        let count = count.saturating_add(u64::from(!migrated));
        // NOTE(ts): only the node's rule knows which decided version stands,
        // so a row with one is always read by that rule.
        // Of the entries of other nodes only some count, and which ones can
        // change.
        let tangled = tangled
            || is_decided
            || !is_own
            || (!migrated && self.passes_over(root, ty, id, change)?);
        self.rows
            .insert((ty, id), (count, tangled))
            .map_err(fault)?;
        let flags = [
            (migrated, MIGRATED),
            (removal, REMOVED),
            (again, AGAIN),
            (undoes, UNDOES),
        ]
        .into_iter()
        .filter(|(is, _)| *is)
        .fold(0, |flags, (_, flag)| flags | flag);
        self.entries
            .insert(
                (ty, id, number),
                (change.time.0, flags, whose.transaction, whose.user),
            )
            .map_err(fault)?;
        match &change.edit {
            Edit::Fields(edits) => {
                for edit in edits.edits() {
                    let removed = if edit.value.is_none() { REMOVED } else { 0 };
                    let flags = removed | if migrated { MIGRATED } else { 0 };
                    self.writes
                        .insert((ty, id, &*edit.field, number), (change.ty.major, flags))
                        .map_err(fault)?;
                }
            }
            Edit::Remove(_) => {
                self.removals.insert((ty, id, number), ()).map_err(fault)?;
            }
        }
        if migrated || again || whose.transaction.is_empty() {
            return Ok(());
        }
        let first = held.map_or(number, |(first, ..)| first);
        let undo = undoes || held.is_some_and(|(_, _, undo, _)| undo);
        self.transactions
            .insert(whose.key(), (first, number, undo, 0))
            .map_err(fault)?;
        self.parts
            .insert((whose.transaction, whose.user, number), (ty, id))
            .map_err(fault)?;
        self.special(number, change, whose, (&change.ty.name, id), removal)
    }

    fn bounds(&self, whose: Whose<'_>) -> Result<Option<(u64, u64, bool, u64)>, Fault> {
        bounds(&self.transactions, whose)
    }

    /// Records what entry `number` means when its row is a receipt or a
    /// boundary.
    fn special(
        &mut self,
        number: u64,
        change: &Change,
        whose: Whose<'_>,
        (ty, id): (&str, &str),
        removal: bool,
    ) -> Result<(), Fault> {
        let operation = change
            .origin
            .as_ref()
            .and_then(|origin| origin.operation.as_ref());
        let undoes = operation.and_then(|operation| operation.undoes.as_deref());
        // NOTE(ts): only the command that undoes can say what it undoes, so an
        // ordinary write of a receipt's row is no receipt.
        if ty == RECEIPT && !removal && undoes == Some(id) {
            self.receipts
                .insert((id, whose.user, whose.transaction), ())
                .map_err(fault)?;
            self.undid
                .insert((whose.transaction, whose.user, id), ())
                .map_err(fault)?;
        }
        if ty == BOUNDARY
            && !removal
            && whose.user.is_empty()
            && operation.is_some_and(|operation| &*operation.command == BOUNDARY_COMMAND)
        {
            self.boundaries.insert(id, number).map_err(fault)?;
        }
        Ok(())
    }

    /// Ends each transaction that `finished` names, has a part, and is not at
    /// its end yet.
    fn finish(&mut self, number: u64, finished: &FinishedTransactions) -> Result<(), Fault> {
        for finish in finished.transactions() {
            let whose = Whose {
                transaction: &finish.transaction,
                user: &finish.user,
            };
            let Some((first, last, undo, 0)) = self.bounds(whose)? else {
                continue;
            };
            if whose.user.is_empty() {
                continue;
            }
            self.transactions
                .insert(whose.key(), (first, last, undo, number))
                .map_err(fault)?;
            if !undo && !is_undone(&self.transactions, &self.receipts, whose)? {
                self.open
                    .insert((whose.user, first), whose.transaction)
                    .map_err(fault)?;
            }
            for undone in thirds(&self.undid, whose)? {
                let undone = Whose {
                    transaction: &undone,
                    ..whose
                };
                if let Some((first, ..)) = self.bounds(undone)? {
                    self.open.remove((whose.user, first)).map_err(fault)?;
                }
            }
        }
        Ok(())
    }

    /// Whether `change` leaves out the change that stands before it in a
    /// field it touches. A row all of whose changes name the one before is
    /// read by number alone.
    fn passes_over(&self, root: &Root, ty: &str, id: &str, change: &Change) -> Result<bool, Fault> {
        let last_removal = last(&self.removals, (ty, id, 0), (ty, id, u64::MAX))?;
        let root = root.to_string();
        let is_decided = |major: u32| -> Result<bool, Fault> {
            let package = &*change.ty.package;
            let mut found = self
                .levels
                .range((&*root, package, major, 0)..=(&*root, package, major, u64::MAX))
                .map_err(fault)?;
            Ok(found.next().transpose().map_err(fault)?.is_some())
        };
        let stands = |field: &str| -> Result<Option<u64>, Fault> {
            let write = written(&self.writes, &is_decided, (ty, id), field, u64::MAX)?;
            Ok(write.map(|(number, _)| number).max(last_removal))
        };
        let named = |number: u64, seen: &myko_entry::Seen| -> Result<bool, Fault> {
            let id = self.ids.get(number).map_err(fault)?;
            Ok(id.is_some_and(|id| {
                seen.entries()
                    .iter()
                    .any(|entry| *entry.as_bytes() == id.value())
            }))
        };
        match &change.edit {
            Edit::Fields(edits) => {
                for edit in edits.edits() {
                    if let Some(number) = stands(&edit.field)?
                        && !named(number, &edit.seen)?
                    {
                        return Ok(true);
                    }
                }
            }
            Edit::Remove(seen) => {
                for field in fields(&self.writes, ty, id)? {
                    if let Some(number) = stands(&field)?
                        && !named(number, seen)?
                    {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
}

/// The number of the last entry of a table whose keys end in one, in a range.
fn last<V: Value + 'static>(
    table: &impl ReadableTable<RowEntry, V>,
    from: (&str, &str, u64),
    to: (&str, &str, u64),
) -> Result<Option<u64>, Fault> {
    table
        .range(from..=to)
        .map_err(fault)?
        .next_back()
        .transpose()
        .map_err(fault)
        .map(|found| found.map(|(key, _)| key.value().2))
}

type Writes = (&'static str, &'static str, &'static str, u64);

/// Every field a row was written in.
fn fields(
    writes: &impl ReadableTable<Writes, (u32, u8)>,
    ty: &str,
    id: &str,
) -> Result<Vec<String>, Fault> {
    let mut fields: Vec<String> = Vec::new();
    loop {
        // NOTE(ts): each step jumps over every write of the field before, so
        // it costs one look for a field however often it was written.
        let from = fields
            .last()
            .map_or(Bound::Included((ty, id, "", 0)), |field| {
                Bound::Excluded((ty, id, &**field, u64::MAX))
            });
        let next = writes
            .range::<(&str, &str, &str, u64)>((from, Bound::Unbounded))
            .map_err(fault)?
            .next()
            .transpose()
            .map_err(fault)?
            .and_then(|(key, _)| {
                let key = key.value();
                (key.0 == ty && key.1 == id).then(|| key.2.to_owned())
            });
        let Some(next) = next else {
            return Ok(fields);
        };
        fields.push(next);
    }
}

/// The last write of `field` up to `until` that takes part, and whether it
/// deletes the field. What a migration wrote for a major that no decision
/// named takes no part.
fn written(
    writes: &impl ReadableTable<Writes, (u32, u8)>,
    is_decided: &impl Fn(u32) -> Result<bool, Fault>,
    (ty, id): (&str, &str),
    field: &str,
    until: u64,
) -> Result<Option<(u64, bool)>, Fault> {
    let range = writes
        .range((ty, id, field, 0)..=(ty, id, field, until))
        .map_err(fault)?;
    for found in range.rev() {
        let (key, value) = found.map_err(fault)?;
        let (major, flags) = value.value();
        if flags & MIGRATED != 0 && !is_decided(major)? {
            continue;
        }
        return Ok(Some((key.value().3, flags & REMOVED != 0)));
    }
    Ok(None)
}

/// The third part of every key that starts with `whose`.
fn thirds(table: &impl ReadableTable<Triple, ()>, whose: Whose<'_>) -> Result<Vec<String>, Fault> {
    let mut found = Vec::new();
    let from = (whose.transaction, whose.user, "");
    for key in table.range(from..).map_err(fault)? {
        let (key, ()) = key.map(|(key, _)| (key, ())).map_err(fault)?;
        let key = key.value();
        if (key.0, key.1) != whose.key() {
            break;
        }
        found.push(key.2.to_owned());
    }
    Ok(found)
}

fn bounds(
    transactions: &impl ReadableTable<Pair, Bounds>,
    whose: Whose<'_>,
) -> Result<Option<(u64, u64, bool, u64)>, Fault> {
    Ok(transactions
        .get(whose.key())
        .map_err(fault)?
        .map(|held| held.value()))
}

/// Whether a statement says that `whose` is at its end.
fn is_complete(
    transactions: &impl ReadableTable<Pair, Bounds>,
    whose: Whose<'_>,
) -> Result<bool, Fault> {
    Ok(bounds(transactions, whose)?.is_some_and(|(.., end)| end > 0))
}

/// Whether its user undid `whose`, in a transaction that is at its end.
fn is_undone(
    transactions: &impl ReadableTable<Pair, Bounds>,
    receipts: &impl ReadableTable<Triple, ()>,
    whose: Whose<'_>,
) -> Result<bool, Fault> {
    for by in thirds(receipts, whose)? {
        let by = Whose {
            transaction: &by,
            ..whose
        };
        if is_complete(transactions, by)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The index as one commit left it, and what counts now.
pub struct View {
    txn: ReadTransaction,
    counts: Shared,
}

fn has_every_table(txn: &ReadTransaction) -> Result<(), Fault> {
    txn.open_table(META).map_err(fault)?;
    txn.open_table(HEAD).map_err(fault)?;
    txn.open_table(ROWS).map_err(fault)?;
    txn.open_table(ENTRIES).map_err(fault)?;
    txn.open_table(WRITES).map_err(fault)?;
    txn.open_table(REMOVALS).map_err(fault)?;
    txn.open_table(TRANSACTIONS).map_err(fault)?;
    txn.open_table(PARTS).map_err(fault)?;
    txn.open_table(RECEIPTS).map_err(fault)?;
    txn.open_table(UNDID).map_err(fault)?;
    txn.open_table(OPEN).map_err(fault)?;
    txn.open_table(BOUNDARIES).map_err(fault)?;
    txn.open_table(LEVELS).map_err(fault)?;
    txn.open_table(WITHHELD).map_err(fault)?;
    txn.open_table(IDS).map_err(fault)?;
    txn.open_table(COMMANDS).map_err(fault)?;
    txn.open_table(COMMAND_ENTRIES).map_err(fault)?;
    Ok(())
}

type ReadOnly<K, V> = redb::ReadOnlyTable<K, V>;

impl View {
    fn table<K: Key + 'static, V: Value + 'static>(
        &self,
        table: TableDefinition<K, V>,
    ) -> Result<ReadOnly<K, V>, Fault> {
        self.txn.open_table(table).map_err(fault)
    }

    /// The number of the last entry the index holds.
    pub fn covered(&self) -> Result<u64, Fault> {
        let meta = self.table(META)?;
        Ok(meta
            .get("covered")
            .map_err(fault)?
            .map_or(0, |covered| covered.value()))
    }

    /// Whether the entry is a change of a row here.
    // NOTE(ts): the lock is taken for each one. A caller of [`View::changes`]
    // reads more of the index before the next.
    pub fn counted(&self, number: u64) -> bool {
        self.counts.read().counts(number)
    }

    /// Whether some change of the row does not count. `ty` is as the tables
    /// have it.
    fn has_uncounted(&self, ty: &str, id: &str) -> bool {
        let name = ty.split_once('/');
        name.is_some_and(|(package, name)| self.counts.read().leaves_out(package, name, id))
    }

    /// Every command without an end that an entry up to `until` names, the
    /// oldest first.
    pub fn commands(&self, until: u64) -> Result<Vec<Unended>, Fault> {
        let mut found = Vec::new();
        for command in self.table(COMMANDS)?.iter().map_err(fault)? {
            let (command, held) = command.map_err(fault)?;
            let (began, seen, name, transaction, user) = held.value();
            if began <= until {
                found.push(Unended {
                    command: Group(command.value()),
                    began,
                    seen,
                    name: name.into(),
                    transaction: transaction.into(),
                    user: Some(user).filter(|user| !user.is_empty()).map(Into::into),
                });
            }
        }
        found.sort_by_key(|found| found.began);
        Ok(found)
    }

    /// The number of each entry of `command`, which has no end.
    pub fn entries_of(&self, command: Group) -> Result<Vec<u64>, Fault> {
        let mut numbers = Vec::new();
        for range in self
            .table(COMMAND_ENTRIES)?
            .range((command.0, 0)..=(command.0, u64::MAX))
            .map_err(fault)?
        {
            let (key, last) = range.map_err(fault)?;
            numbers.extend(key.value().1..=last.value());
        }
        Ok(numbers)
    }

    /// The first entry of `whose`, and the one that says it is at its end.
    pub fn transaction(&self, whose: Whose<'_>) -> Result<Option<(u64, Option<u64>)>, Fault> {
        Ok(bounds(&self.table(TRANSACTIONS)?, whose)?
            .map(|(first, _, _, end)| (first, Some(end).filter(|end| *end > 0))))
    }

    /// Everybody who used the id `transaction`, with the empty name for a
    /// change that no user made.
    pub fn users(&self, transaction: &str) -> Result<Vec<String>, Fault> {
        let mut users = Vec::new();
        for found in self
            .table(TRANSACTIONS)?
            .range((transaction, "")..)
            .map_err(fault)?
        {
            let (key, _) = found.map_err(fault)?;
            let key = key.value();
            if key.0 != transaction {
                break;
            }
            users.push(key.1.to_owned());
        }
        Ok(users)
    }

    /// Each entry of `whose` that counts, with its row.
    pub fn parts(&self, whose: Whose<'_>) -> Result<Vec<(u64, String, String)>, Fault> {
        let (transaction, user) = whose.key();
        self.table(PARTS)?
            .range((transaction, user, 0)..=(transaction, user, u64::MAX))
            .map_err(fault)?
            .map(|part| {
                let (key, row) = part.map_err(fault)?;
                let (ty, id) = row.value();
                Ok((key.value().2, known_as(ty).to_owned(), id.to_owned()))
            })
            .filter(|part| {
                part.as_ref()
                    .map_or(true, |(number, ..)| self.counted(*number))
            })
            .collect()
    }

    pub fn is_part(&self, whose: Whose<'_>, number: u64) -> Result<bool, Fault> {
        let key = (whose.transaction, whose.user, number);
        Ok(self.table(PARTS)?.get(key).map_err(fault)?.is_some())
    }

    pub fn is_undone(&self, whose: Whose<'_>) -> Result<bool, Fault> {
        is_undone(&self.table(TRANSACTIONS)?, &self.table(RECEIPTS)?, whose)
    }

    /// Whether `whose` is an undo that stands.
    pub fn is_undo(&self, whose: Whose<'_>) -> Result<bool, Fault> {
        Ok(is_complete(&self.table(TRANSACTIONS)?, whose)?
            && !thirds(&self.table(UNDID)?, whose)?.is_empty())
    }

    /// Whether the change at `place` cancels out with another, because its
    /// transaction was undone or is an undo that stands. It is then nobody's
    /// newer change. What an undo still does after its end belongs to it too.
    pub fn is_compensated(&self, place: &Place) -> Result<bool, Fault> {
        if place.transaction.is_empty() || (place.again && !place.undoes) {
            return Ok(false);
        }
        Ok(self.is_undo(place.whose())? || (!place.again && self.is_undone(place.whose())?))
    }

    /// Calls `each` with every change of a row that is in the way of an undo of
    /// `whose`, oldest first, until it returns `false`. `first` and `last` are
    /// the entries of `whose` on the row.
    ///
    /// A change of somebody else's between them would be lost by an undo that
    /// puts back what was before the first, so theirs count from the first on.
    /// The user's own do not, because the transaction went over them.
    pub fn in_the_way(
        &self,
        whose: Whose<'_>,
        (ty, id): (&str, &str),
        (first, last): (u64, u64),
        mut each: impl FnMut(Place) -> Result<bool, Fault>,
    ) -> Result<(), Fault> {
        self.changes(ty, id, first, u64::MAX, |place| {
            let own = place.user == whose.user && !whose.user.is_empty();
            if place.is_part_of(whose)
                || (own && place.number < last)
                || self.is_compensated(&place)?
            {
                return Ok(true);
            }
            each(place)
        })
    }

    pub fn has_boundary(&self, id: &str) -> Result<bool, Fault> {
        Ok(self.table(BOUNDARIES)?.get(id).map_err(fault)?.is_some())
    }

    /// The number of the newest undo boundary, or 0.
    pub fn boundary(&self) -> Result<u64, Fault> {
        let mut newest = 0;
        for found in self.table(BOUNDARIES)?.iter().map_err(fault)? {
            newest = newest.max(found.map_err(fault)?.1.value());
        }
        Ok(newest)
    }

    /// What `user` can undo and that began after the boundary, the newest
    /// first, starting below `before`. It stops when `each` says so.
    pub fn open(
        &self,
        user: &str,
        before: u64,
        mut each: impl FnMut(u64, &str) -> Result<bool, Fault>,
    ) -> Result<(), Fault> {
        let boundary = self.boundary()?;
        for found in self
            .table(OPEN)?
            .range((user, 0)..(user, before))
            .map_err(fault)?
            .rev()
        {
            let (key, transaction) = found.map_err(fault)?;
            let first = key.value().1;
            if first <= boundary || !each(first, transaction.value())? {
                break;
            }
        }
        Ok(())
    }

    /// How many changes of the row are not a migration's.
    pub fn count(&self, ty: &str, id: &str) -> Result<u64, Fault> {
        let kept = &*kept_as(ty);
        let row = self.table(ROWS)?.get((kept, id)).map_err(fault)?;
        let (count, tangled) = row.map_or((0, false), |row| row.value());
        if !tangled && !self.has_uncounted(kept, id) {
            return Ok(count);
        }
        let mut count: u64 = 0;
        self.changes(ty, id, 0, u64::MAX, |_| {
            count = count.saturating_add(1);
            Ok(true)
        })?;
        Ok(count)
    }

    /// The changes of the row above `after` and up to `until`, a migration's
    /// left out, the newest first. It stops when `each` says so.
    pub fn changes(
        &self,
        ty: &str,
        id: &str,
        after: u64,
        until: u64,
        mut each: impl FnMut(Place) -> Result<bool, Fault>,
    ) -> Result<(), Fault> {
        if after >= until {
            return Ok(());
        }
        let ty = &*kept_as(ty);
        for found in self
            .table(ENTRIES)?
            .range((ty, id, after.saturating_add(1))..=(ty, id, until))
            .map_err(fault)?
            .rev()
        {
            let (key, value) = found.map_err(fault)?;
            let (time, flags, transaction, user) = value.value();
            if flags & MIGRATED != 0 || !self.counted(key.value().2) {
                continue;
            }
            let place = Place {
                number: key.value().2,
                time,
                removal: flags & REMOVED != 0,
                transaction: transaction.to_owned(),
                user: user.to_owned(),
                again: flags & AGAIN != 0,
                undoes: flags & UNDOES != 0,
            };
            if !each(place)? {
                break;
            }
        }
        Ok(())
    }

    /// The newest change of the row up to `until`.
    pub fn newest(&self, ty: &str, id: &str, until: u64) -> Result<Option<Place>, Fault> {
        let mut newest = None;
        self.changes(ty, id, 0, until, |place| {
            newest = Some(place);
            Ok(false)
        })?;
        Ok(newest)
    }

    /// The entries that change the row, up to `until`, the newest first, each
    /// with whether a migration wrote it. It stops when `each` says so.
    pub fn writers(
        &self,
        (package, ty): (&str, &str),
        id: &str,
        until: u64,
        mut each: impl FnMut(u64, bool) -> Result<bool, Fault>,
    ) -> Result<(), Fault> {
        let ty = &*format!("{package}/{ty}");
        let entries = self.table(ENTRIES)?;
        for found in entries
            .range((ty, id, 0)..=(ty, id, until))
            .map_err(fault)?
            .rev()
        {
            let (key, value) = found.map_err(fault)?;
            let number = key.value().2;
            if self.counted(number) && !each(number, value.value().1 & MIGRATED != 0)? {
                break;
            }
        }
        Ok(())
    }

    /// Every row, by type and id.
    pub fn rows(&self, mut each: impl FnMut(&str, &str) -> Result<(), Fault>) -> Result<(), Fault> {
        for row in self.table(ROWS)?.iter().map_err(fault)? {
            let (key, _) = row.map_err(fault)?;
            let (ty, id) = key.value();
            each(known_as(ty), id)?;
        }
        Ok(())
    }

    /// Where the state of the row at entry `until` comes from. The row is under
    /// `root`.
    pub fn source(
        &self,
        root: &Root,
        (package, ty): (&str, &str),
        id: &str,
        until: u64,
    ) -> Result<Source, Fault> {
        let ty = &*format!("{package}/{ty}");
        let tangled = self
            .table(ROWS)?
            .get((ty, id))
            .map_err(fault)?
            .is_some_and(|row| row.value().1);
        if tangled || self.has_uncounted(ty, id) {
            let mut all = Vec::new();
            for found in self
                .table(ENTRIES)?
                .range((ty, id, 0)..=(ty, id, until))
                .map_err(fault)?
                .rev()
            {
                let number = found.map_err(fault)?.0.value().2;
                if self.counted(number) {
                    all.push(number);
                }
            }
            return Ok(Source::All(all));
        }
        let writes = self.table(WRITES)?;
        let majors = self.majors(root, package)?;
        let mut sources = Vec::new();
        for field in fields(&writes, ty, id)? {
            if let Some(number) = self.field(&majors, (ty, id), &field, until)? {
                sources.push((field, number));
            }
        }
        Ok(Source::Fields(sources))
    }

    /// The entry that wrote the value `field` has at entry `until`. It is
    /// right only for a row whose changes name each other.
    fn field(
        &self,
        majors: &BTreeMap<u32, u64>,
        (ty, id): (&str, &str),
        field: &str,
        until: u64,
    ) -> Result<Option<u64>, Fault> {
        let removed = last(&self.table(REMOVALS)?, (ty, id, 0), (ty, id, until))?;
        let found = written(
            &self.table(WRITES)?,
            &|major| Ok(majors.contains_key(&major)),
            (ty, id),
            field,
            until,
        )?;
        Ok(found
            .filter(|(number, deleted)| !deleted && removed.is_none_or(|removed| *number > removed))
            .map(|(number, _)| number))
    }

    /// Every major that a decision under `root` named for `package`, and the
    /// first entry that did.
    pub fn majors(&self, root: &Root, package: &str) -> Result<BTreeMap<u32, u64>, Fault> {
        let root = &*root.to_string();
        let mut majors = BTreeMap::new();
        for found in self
            .table(LEVELS)?
            .range((root, package, 0, 0)..=(root, package, u32::MAX, u64::MAX))
            .map_err(fault)?
        {
            let (key, ()) = found.map(|(key, _)| (key, ())).map_err(fault)?;
            let (.., major, number) = key.value();
            if self.counted(number) {
                majors.entry(major).or_insert(number);
            }
        }
        Ok(majors)
    }
}
