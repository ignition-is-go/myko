//! The index over the node's own chain: which entries a transaction, a row, a
//! field and a person have, by number.
//!
//! It holds no value. A reader finds the number of an entry here and the
//! value in the journal. It is made from the journal alone, so it can be
//! thrown away: a file that is missing, damaged or of another journal is made
//! again at the next open.
//!
//! The journal's commit comes first and the index follows it, so the index
//! never names an entry that is not on the disk. Most of its own commits are
//! not flushed. A crash takes it back to an earlier number, and the next open
//! reads the entries after that one again.

use std::{collections::BTreeMap, ops::Bound, path::Path};

use myko_entry::{
    Authority, CONTROL, Change, Content, Control, Delivery, Edit, Finished, Opened, Root, Subject,
};
use myko_journal::Record;
use redb::{
    Database, Durability, Key, ReadTransaction, ReadableDatabase, ReadableTable, Table,
    TableDefinition, Value, WriteTransaction,
};

/// Raised when what a table holds changes. A file of another form is made
/// again.
const FORM: u64 = 1;

/// Entries indexed between two flushes of the index. It bounds what a crash
/// makes the next open read again.
const FLUSH_EVERY: u64 = 1 << 16;

pub const RECEIPT: &str = "TransactionUndo";
pub const BOUNDARY: &str = "UndoHistoryBoundary";
pub const BOUNDARY_COMMAND: &str = "myko:undo-history-boundary";

type RowKey = (&'static str, &'static str);
type RowEntry = (&'static str, &'static str, u64);

const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
/// The chain and the entry the index reaches to.
const HEAD: TableDefinition<&str, &str> = TableDefinition::new("head");
/// Each row, how many changes of it are not a migration's, and whether it
/// holds a change that did not name the one before it.
const ROWS: TableDefinition<RowKey, (u64, bool)> = TableDefinition::new("rows");
const ENTRIES: TableDefinition<RowEntry, (u64, u8, &str)> = TableDefinition::new("entries");
/// The major each field was written at, and [`MIGRATED`] and [`REMOVED`].
const WRITES: TableDefinition<(&str, &str, &str, u64), (u32, u8)> = TableDefinition::new("writes");
const REMOVALS: TableDefinition<RowEntry, ()> = TableDefinition::new("removals");
/// The first and the last entry of a transaction, and whether it undoes one.
const TRANSACTIONS: TableDefinition<&str, (u64, u64, bool)> = TableDefinition::new("transactions");
const PARTS: TableDefinition<(&str, u64), (&str, &str)> = TableDefinition::new("parts");
const FINISHED: TableDefinition<&str, (u64, &str)> = TableDefinition::new("finished");
/// Each receipt, by the transaction undone and the one that undid it, with
/// the user it was written for.
const RECEIPTS: TableDefinition<(&str, &str), &str> = TableDefinition::new("receipts");
const UNDID: TableDefinition<(&str, &str), ()> = TableDefinition::new("undid");
/// What each user can undo, by the number of its first entry.
const OPEN: TableDefinition<(&str, u64), &str> = TableDefinition::new("open");
const BOUNDARIES: TableDefinition<&str, u64> = TableDefinition::new("boundaries");
/// Every major that a counted decision named for a package, and the entry
/// that first did.
const LEVELS: TableDefinition<(&str, u32), u64> = TableDefinition::new("levels");

const MIGRATED: u8 = 1;
const REMOVED: u8 = 2;

/// One change of one row, as the index has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub number: u64,
    /// The writer's clock, in milliseconds.
    pub time: u64,
    pub removal: bool,
    pub transaction: String,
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

fn fault(error: impl std::fmt::Display) -> Fault {
    format!("the history index failed: {error}")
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

pub struct Index {
    db: Database,
    /// Entries indexed since the last flush.
    unflushed: u64,
}

impl Index {
    /// Opens the index at `path`, and makes it when there is none that reads.
    pub fn open(path: &Path) -> Result<Self, Fault> {
        // NOTE(ts): redb panics on some damaged files. The index holds nothing
        // of its own, so any file that does not open is replaced.
        let opened = std::panic::catch_unwind(|| {
            let db = Database::create(path).map_err(fault)?;
            let form = {
                let txn = db.begin_read().map_err(fault)?;
                match txn.open_table(META) {
                    Ok(meta) => meta.get("form").map_err(fault)?.map(|form| form.value()),
                    Err(redb::TableError::TableDoesNotExist(_)) => None,
                    Err(error) => return Err(fault(error)),
                }
            };
            Ok((db, form))
        });
        match opened {
            Ok(Ok((db, Some(FORM)))) => Ok(Self { db, unflushed: 0 }),
            Ok(Ok((db, _))) => {
                drop(db);
                Self::create(path)
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "making the history index again from the journal");
                Self::create(path)
            }
            Err(_) => Self::create(path),
        }
    }

    /// Makes an empty index at `path`, in place of any file there.
    pub fn create(path: &Path) -> Result<Self, Fault> {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(fault(error)),
            _ => {}
        }
        let db = Database::create(path).map_err(fault)?;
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

    pub fn view(&self) -> Result<View, Fault> {
        let txn = self.db.begin_read().map_err(fault)?;
        Ok(View { txn })
    }

    /// Takes in `records`, which are the next entries of the one chain, in
    /// order. All of them are in the index when this returns, or none.
    pub fn take(&mut self, root: &Root, records: &[Record]) -> Result<(), Fault> {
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
                tables.take(root, record)?;
            }
            drop(tables);
            let mut head = txn.open_table(HEAD).map_err(fault)?;
            head.insert("chain", last.header().chain().to_string().as_str())
                .map_err(fault)?;
            head.insert("entry", last.header().id().to_string().as_str())
                .map_err(fault)?;
            txn.open_table(META)
                .map_err(fault)?
                .insert("covered", last.number().get())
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
    entries: Table<'t, RowEntry, (u64, u8, &'static str)>,
    writes: Table<'t, (&'static str, &'static str, &'static str, u64), (u32, u8)>,
    removals: Table<'t, RowEntry, ()>,
    transactions: Table<'t, &'static str, (u64, u64, bool)>,
    parts: Table<'t, (&'static str, u64), (&'static str, &'static str)>,
    finished: Table<'t, &'static str, (u64, &'static str)>,
    receipts: Table<'t, (&'static str, &'static str), &'static str>,
    undid: Table<'t, (&'static str, &'static str), ()>,
    open: Table<'t, (&'static str, u64), &'static str>,
    boundaries: Table<'t, &'static str, u64>,
    levels: Table<'t, (&'static str, u32), u64>,
    /// The id of each entry, to check what a change names.
    ids: Table<'t, u64, &'static str>,
}

const IDS: TableDefinition<u64, &str> = TableDefinition::new("ids");

impl<'t> Tables<'t> {
    fn open(txn: &'t WriteTransaction) -> Result<Self, Fault> {
        Ok(Self {
            rows: txn.open_table(ROWS).map_err(fault)?,
            entries: txn.open_table(ENTRIES).map_err(fault)?,
            writes: txn.open_table(WRITES).map_err(fault)?,
            removals: txn.open_table(REMOVALS).map_err(fault)?,
            transactions: txn.open_table(TRANSACTIONS).map_err(fault)?,
            parts: txn.open_table(PARTS).map_err(fault)?,
            finished: txn.open_table(FINISHED).map_err(fault)?,
            receipts: txn.open_table(RECEIPTS).map_err(fault)?,
            undid: txn.open_table(UNDID).map_err(fault)?,
            open: txn.open_table(OPEN).map_err(fault)?,
            boundaries: txn.open_table(BOUNDARIES).map_err(fault)?,
            levels: txn.open_table(LEVELS).map_err(fault)?,
            ids: txn.open_table(IDS).map_err(fault)?,
        })
    }

    fn take(&mut self, root: &Root, record: &Record) -> Result<(), Fault> {
        let number = record.number().get();
        let Delivery::Full(entry) = record.delivery() else {
            return Err(fault(format!("entry {number} is held without its content")));
        };
        match entry.open().map_err(fault)? {
            Opened::Content(Content::Change(change)) if &*change.ty.package == CONTROL => {
                self.level(number, &change)
            }
            Opened::Content(Content::Change(change)) => {
                self.ids
                    .insert(number, record.header().id().to_string().as_str())
                    .map_err(fault)?;
                self.change(root, number, &change)
            }
            Opened::Content(Content::Finished(finished)) => self.finish(number, &finished),
            _ => Ok(()),
        }
    }

    fn level(&mut self, number: u64, change: &Change) -> Result<(), Fault> {
        if let (Ok(Some(Control::Levels(majors))), Authority::Strict(_)) =
            (Control::of(change), &change.authority)
        {
            for (package, major) in majors.get() {
                let key = (&**package, *major);
                if self.levels.get(key).map_err(fault)?.is_none() {
                    self.levels.insert(key, number).map_err(fault)?;
                }
            }
        }
        Ok(())
    }

    fn change(&mut self, root: &Root, number: u64, change: &Change) -> Result<(), Fault> {
        let Subject::Entity(id) = &change.subject else {
            return Ok(());
        };
        let (ty, id) = (&*change.ty.name, &**id);
        let migrated = change.migration(root).is_some();
        let removal = matches!(change.edit, Edit::Remove(_));
        let origin = change.origin.as_ref();
        let transaction = origin.map_or("", |origin| &origin.transaction);

        let passes_over = !migrated && self.passes_over(ty, id, change)?;
        let (count, tangled) = self
            .rows
            .get((ty, id))
            .map_err(fault)?
            .map_or((0, false), |row| row.value());
        let count = count.saturating_add(u64::from(!migrated));
        self.rows
            .insert((ty, id), (count, tangled || passes_over))
            .map_err(fault)?;
        let flags = if migrated { MIGRATED } else { 0 } | if removal { REMOVED } else { 0 };
        self.entries
            .insert((ty, id, number), (change.time.0, flags, transaction))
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
        if migrated || transaction.is_empty() {
            return Ok(());
        }
        self.part(number, change, transaction, (ty, id), removal)
    }

    /// Records that entry `number` is part of `transaction`.
    fn part(
        &mut self,
        number: u64,
        change: &Change,
        transaction: &str,
        (ty, id): (&str, &str),
        removal: bool,
    ) -> Result<(), Fault> {
        let operation = change
            .origin
            .as_ref()
            .and_then(|origin| origin.operation.as_ref());
        let undoes = operation.and_then(|operation| operation.undoes.as_deref());
        let user = operation.and_then(|operation| operation.user.as_deref());
        let (first, undo) = self
            .transactions
            .get(transaction)
            .map_err(fault)?
            .map_or((number, false), |held| (held.value().0, held.value().2));
        self.transactions
            .insert(transaction, (first, number, undo || undoes.is_some()))
            .map_err(fault)?;
        self.parts
            .insert((transaction, number), (ty, id))
            .map_err(fault)?;
        // NOTE(ts): only the command that undoes can say what it undoes, so an
        // ordinary write of a receipt's row is no receipt.
        if ty == RECEIPT && !removal && undoes == Some(id) {
            self.receipts
                .insert((id, transaction), user.unwrap_or(""))
                .map_err(fault)?;
            self.undid.insert((transaction, id), ()).map_err(fault)?;
        }
        if ty == BOUNDARY
            && !removal
            && user.is_none()
            && operation.is_some_and(|operation| &*operation.command == BOUNDARY_COMMAND)
        {
            self.boundaries.insert(id, number).map_err(fault)?;
        }
        self.judge_with_undone(transaction)
    }

    fn finish(&mut self, number: u64, finished: &Finished) -> Result<(), Fault> {
        for finish in finished.transactions() {
            let transaction = &*finish.transaction;
            let Some((first, ..)) = self
                .transactions
                .get(transaction)
                .map_err(fault)?
                .map(|held| held.value())
            else {
                continue;
            };
            let before = self
                .finished
                .insert(transaction, (number, &*finish.user))
                .map_err(fault)?
                .map(|held| held.value().1.to_owned());
            if let Some(user) = before {
                self.open.remove((&*user, first)).map_err(fault)?;
            }
            self.judge_with_undone(transaction)?;
        }
        Ok(())
    }

    /// Whether `change` leaves out the change that stands before it in a
    /// field it touches. A row all of whose changes name the one before is
    /// read by number alone.
    fn passes_over(&self, ty: &str, id: &str, change: &Change) -> Result<bool, Fault> {
        let last_removal = last(&self.removals, (ty, id, 0), (ty, id, u64::MAX))?;
        let stands = |field: &str| -> Result<Option<u64>, Fault> {
            let write = standing(&self.writes, &self.levels, change, field)?;
            Ok(write.max(last_removal))
        };
        let named = |number: u64, seen: &myko_entry::Seen| -> Result<bool, Fault> {
            let id = self.ids.get(number).map_err(fault)?;
            Ok(id.is_some_and(|id| {
                seen.entries()
                    .iter()
                    .any(|entry| entry.to_string() == id.value())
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

    /// Settles whether `transaction` can be undone, and each one it undid.
    fn judge_with_undone(&mut self, transaction: &str) -> Result<(), Fault> {
        self.judge(transaction)?;
        for undone in pairs(&self.undid, transaction)? {
            self.judge(&undone)?;
        }
        Ok(())
    }

    fn judge(&mut self, transaction: &str) -> Result<(), Fault> {
        let Some((first, _, undo)) = self
            .transactions
            .get(transaction)
            .map_err(fault)?
            .map(|held| held.value())
        else {
            return Ok(());
        };
        let Some(user) = self
            .finished
            .get(transaction)
            .map_err(fault)?
            .map(|held| held.value().1.to_owned())
        else {
            return Ok(());
        };
        let open = !undo
            && is_complete(&self.transactions, &self.finished, transaction)?
            && !is_undone(
                &self.transactions,
                &self.finished,
                &self.receipts,
                transaction,
            )?;
        if open {
            self.open
                .insert((&*user, first), transaction)
                .map_err(fault)?;
        } else {
            self.open.remove((&*user, first)).map_err(fault)?;
        }
        Ok(())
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

/// The last write of `field` that takes part in `change`'s row.
fn standing(
    writes: &impl ReadableTable<Writes, (u32, u8)>,
    levels: &impl ReadableTable<(&'static str, u32), u64>,
    change: &Change,
    field: &str,
) -> Result<Option<u64>, Fault> {
    let Subject::Entity(id) = &change.subject else {
        return Ok(None);
    };
    let row = (&*change.ty.name, &**id);
    Ok(written(writes, levels, &change.ty.package, row, field, u64::MAX)?.map(|found| found.0))
}

/// The last write of `field` up to `until` that takes part, and whether it
/// deletes the field. What a migration wrote for a major that no decision
/// named takes no part.
fn written(
    writes: &impl ReadableTable<Writes, (u32, u8)>,
    levels: &impl ReadableTable<(&'static str, u32), u64>,
    package: &str,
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
        if flags & MIGRATED != 0 && levels.get((package, major)).map_err(fault)?.is_none() {
            continue;
        }
        return Ok(Some((key.value().3, flags & REMOVED != 0)));
    }
    Ok(None)
}

/// The second part of every key that starts with `first`.
fn pairs<V: Value + 'static>(
    table: &impl ReadableTable<(&'static str, &'static str), V>,
    first: &str,
) -> Result<Vec<String>, Fault> {
    let mut found = Vec::new();
    for pair in table.range((first, "")..).map_err(fault)? {
        let (key, _) = pair.map_err(fault)?;
        let key = key.value();
        if key.0 != first {
            break;
        }
        found.push(key.1.to_owned());
    }
    Ok(found)
}

/// Whether a statement covers every entry of `transaction`.
fn is_complete(
    transactions: &impl ReadableTable<&'static str, (u64, u64, bool)>,
    finished: &impl ReadableTable<&'static str, (u64, &'static str)>,
    transaction: &str,
) -> Result<bool, Fault> {
    let last = transactions
        .get(transaction)
        .map_err(fault)?
        .map(|held| held.value().1);
    let at = finished
        .get(transaction)
        .map_err(fault)?
        .map(|held| held.value().0);
    Ok(matches!((last, at), (Some(last), Some(at)) if at > last))
}

/// Whether the receipt that `by` wrote stands: `by` is at its end, and the
/// receipt was written for the user it was finished for.
fn receipt_stands(
    transactions: &impl ReadableTable<&'static str, (u64, u64, bool)>,
    finished: &impl ReadableTable<&'static str, (u64, &'static str)>,
    receipts: &impl ReadableTable<(&'static str, &'static str), &'static str>,
    undone: &str,
    by: &str,
) -> Result<bool, Fault> {
    if !is_complete(transactions, finished, by)? {
        return Ok(false);
    }
    let actor = receipts.get((undone, by)).map_err(fault)?;
    let user = finished.get(by).map_err(fault)?;
    Ok(matches!((actor, user), (Some(actor), Some(user)) if actor.value() == user.value().1))
}

fn is_undone(
    transactions: &impl ReadableTable<&'static str, (u64, u64, bool)>,
    finished: &impl ReadableTable<&'static str, (u64, &'static str)>,
    receipts: &impl ReadableTable<(&'static str, &'static str), &'static str>,
    transaction: &str,
) -> Result<bool, Fault> {
    for by in pairs(receipts, transaction)? {
        if receipt_stands(transactions, finished, receipts, transaction, &by)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The index as one commit left it.
pub struct View {
    txn: ReadTransaction,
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

    /// The first and the last entry of `transaction`.
    pub fn transaction(&self, transaction: &str) -> Result<Option<(u64, u64)>, Fault> {
        Ok(self
            .table(TRANSACTIONS)?
            .get(transaction)
            .map_err(fault)?
            .map(|held| (held.value().0, held.value().1)))
    }

    /// The first `limit` entries of `transaction`, each with its row.
    pub fn parts(
        &self,
        transaction: &str,
        limit: usize,
    ) -> Result<Vec<(u64, String, String)>, Fault> {
        self.table(PARTS)?
            .range((transaction, 0)..=(transaction, u64::MAX))
            .map_err(fault)?
            .take(limit)
            .map(|part| {
                let (key, row) = part.map_err(fault)?;
                let (ty, id) = row.value();
                Ok((key.value().1, ty.to_owned(), id.to_owned()))
            })
            .collect()
    }

    pub fn is_complete(&self, transaction: &str) -> Result<bool, Fault> {
        is_complete(
            &self.table(TRANSACTIONS)?,
            &self.table(FINISHED)?,
            transaction,
        )
    }

    pub fn is_undone(&self, transaction: &str) -> Result<bool, Fault> {
        is_undone(
            &self.table(TRANSACTIONS)?,
            &self.table(FINISHED)?,
            &self.table(RECEIPTS)?,
            transaction,
        )
    }

    /// Whether `transaction` was undone, or is an undo that stands. Its
    /// changes then cancel out and are nobody's newer change.
    pub fn is_compensated(&self, transaction: &str) -> Result<bool, Fault> {
        if transaction.is_empty() {
            return Ok(false);
        }
        if self.is_undone(transaction)? {
            return Ok(true);
        }
        let (transactions, finished, receipts) = (
            self.table(TRANSACTIONS)?,
            self.table(FINISHED)?,
            self.table(RECEIPTS)?,
        );
        for undone in pairs(&self.table(UNDID)?, transaction)? {
            if receipt_stands(&transactions, &finished, &receipts, &undone, transaction)? {
                return Ok(true);
            }
        }
        Ok(false)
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
        Ok(self
            .table(ROWS)?
            .get((ty, id))
            .map_err(fault)?
            .map_or(0, |row| row.value().0))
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
        for found in self
            .table(ENTRIES)?
            .range((ty, id, after.saturating_add(1))..=(ty, id, until))
            .map_err(fault)?
            .rev()
        {
            let (key, value) = found.map_err(fault)?;
            let (time, flags, transaction) = value.value();
            if flags & MIGRATED != 0 {
                continue;
            }
            let place = Place {
                number: key.value().2,
                time,
                removal: flags & REMOVED != 0,
                transaction: transaction.to_owned(),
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

    /// Every row, by type and id.
    pub fn rows(&self, mut each: impl FnMut(&str, &str) -> Result<(), Fault>) -> Result<(), Fault> {
        for row in self.table(ROWS)?.iter().map_err(fault)? {
            let (key, _) = row.map_err(fault)?;
            let (ty, id) = key.value();
            each(ty, id)?;
        }
        Ok(())
    }

    /// Where the state of the row at entry `until` comes from.
    pub fn source(&self, package: &str, ty: &str, id: &str, until: u64) -> Result<Source, Fault> {
        let tangled = self
            .table(ROWS)?
            .get((ty, id))
            .map_err(fault)?
            .is_some_and(|row| row.value().1);
        if tangled {
            let mut all = Vec::new();
            for found in self
                .table(ENTRIES)?
                .range((ty, id, 0)..=(ty, id, until))
                .map_err(fault)?
                .rev()
            {
                all.push(found.map_err(fault)?.0.value().2);
            }
            return Ok(Source::All(all));
        }
        let writes = self.table(WRITES)?;
        let mut sources = Vec::new();
        for field in fields(&writes, ty, id)? {
            if let Some(number) = self.field(package, ty, id, &field, until)? {
                sources.push((field, number));
            }
        }
        Ok(Source::Fields(sources))
    }

    /// The entry that wrote the value `field` has at entry `until`. It is
    /// right only for a row whose changes name each other.
    pub fn field(
        &self,
        package: &str,
        ty: &str,
        id: &str,
        field: &str,
        until: u64,
    ) -> Result<Option<u64>, Fault> {
        let removed = last(&self.table(REMOVALS)?, (ty, id, 0), (ty, id, until))?;
        let found = written(
            &self.table(WRITES)?,
            &self.table(LEVELS)?,
            package,
            (ty, id),
            field,
            until,
        )?;
        Ok(found
            .filter(|(number, deleted)| !deleted && removed.is_none_or(|removed| *number > removed))
            .map(|(number, _)| number))
    }

    /// Every major a decision named for `package`, and the entry that did.
    pub fn majors(&self, package: &str) -> Result<BTreeMap<u32, u64>, Fault> {
        self.table(LEVELS)?
            .range((package, 0)..=(package, u32::MAX))
            .map_err(fault)?
            .map(|found| {
                let (key, number) = found.map_err(fault)?;
                Ok((key.value().1, number.value()))
            })
            .collect()
    }
}
