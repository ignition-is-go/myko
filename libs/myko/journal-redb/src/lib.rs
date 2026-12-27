//! A [`Journal`] on disk, kept in one redb file.
//!
//! Every commit is one redb write transaction with immediate durability and
//! two-phase commit. Either all of a batch is in the file when `commit`
//! returns, or none of it is.
//!
//! Each table is an index the trait reads through, so no call loads the whole
//! history. Opening the file reads all of it once, to check it for damage.
//!
//! | Table | Key | Value |
//! | --- | --- | --- |
//! | `meta` | name | the format name, the layout version, the start count |
//! | `records` | entry id | shelf byte, then [`Durable::stored_bytes`] |
//! | `places` | chain id, number | entry ids, a sorted set |
//! | `forks` | chain id, number | nothing; a place with two or more ids |
//! | `set_aside` | entry id | nothing; a record off the accepted shelf |
//! | `chains` | chain id | nothing; a chain with a stored entry |
//! | `notes` | name | the note |
//!
//! Ids are stored in their text form. Its prefix is fixed and its hash is
//! lowercase hexadecimal, so text order is id order.

#![forbid(unsafe_code)]

mod checked;
mod header;
mod probe;

use std::{
    fs::{File, OpenOptions},
    io::ErrorKind,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

pub use checked::Checked;
use header::{FLAGS_AT, Header};
use myko_entry::{ChainId, Delivery, Durable, EntryId, Sequence, Starts, stored};
use myko_journal::{Journal, JournalError, Note, NoteEdit, Record, Shelf};
use probe::{Probe, Shared};
pub use redb::StorageBackend;
use redb::{
    Builder, Database, DatabaseError, Durability, MultimapTableDefinition, ReadableDatabase,
    ReadableMultimapTable, ReadableTable, StorageError, TableDefinition, WriteTransaction,
};

const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const RECORDS: TableDefinition<&str, &[u8]> = TableDefinition::new("records");
const PLACES: MultimapTableDefinition<(&str, u64), &str> = MultimapTableDefinition::new("places");
const FORKS: TableDefinition<(&str, u64), ()> = TableDefinition::new("forks");
const SET_ASIDE: TableDefinition<&str, ()> = TableDefinition::new("set_aside");
const CHAINS: TableDefinition<&str, ()> = TableDefinition::new("chains");
const NOTES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("notes");

const FORMAT_KEY: &str = "format";
const LAYOUT_KEY: &str = "layout";
const STARTS_KEY: &str = "starts";
/// Trial builds of browser sign-in used the layout numbers 8, 9 and 10 and
/// wrote no mark. A file with such a number and without the mark is theirs.
const MARK_KEY: &str = "mark";
const MARK: &str = "settled";
/// The first layout number that a trial build gave to a file.
const FIRST_TRIAL: u32 = 8;

/// The name written into every journal this crate makes.
pub const FORMAT: &str = "myko-journal-redb";
/// The table layout this build reads and writes.
///
/// Layout 1 kept each chain's key in its own table, and layout 2 had no
/// notes. Layouts 3 and 4 were given to forms that were built apart, and a
/// node that opened one could miss what a voter or a walk kept there. Layout 5
/// was given to notes that nothing removes, and to changes that do not name
/// their transaction. Layout 6 was given to receipts that name removals and to
/// the notes of walks apart from each other. Layout 7 holds changes and
/// receipts from before browser sign-in. None of them is read.
///
/// Trial builds of browser sign-in gave their files the numbers 8, 9 and 10
/// too. None of those is read either ([`OpenError::TrialLayout`]).
pub const LAYOUT: u32 = 8;

/// The environment variable that sets the bytes of page cache of a journal
/// opened without [`Options::cache_size`].
pub const CACHE_ENV: &str = "MYKO_JOURNAL_CACHE_BYTES";
/// The page cache when nothing sets one. redb's own default of 1 GiB would
/// let one journal hold that much memory for as long as it is open.
pub const DEFAULT_CACHE: usize = 64 << 20;
/// The most page cache the check at open takes. It reads each page a few
/// times and in order, so more only costs memory.
const CHECK_CACHE: usize = 16 << 20;

/// How to open a journal.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Bytes of page cache. `None` takes [`CACHE_ENV`], and
    /// [`DEFAULT_CACHE`] when that is unset.
    pub cache_size: Option<usize>,
}

impl Options {
    fn cache(self) -> Result<usize, OpenError> {
        if let Some(bytes) = self.cache_size {
            return Ok(bytes);
        }
        match std::env::var(CACHE_ENV) {
            Ok(text) => parse_cache(&text),
            Err(std::env::VarError::NotPresent) => Ok(DEFAULT_CACHE),
            Err(std::env::VarError::NotUnicode(_)) => Err(OpenError::BadCacheSetting),
        }
    }
}

fn parse_cache(text: &str) -> Result<usize, OpenError> {
    text.trim().parse().map_err(|_| OpenError::BadCacheSetting)
}

/// Why a journal did not open. A refused file is left exactly as it was, except
/// that a disk that failed during the open may have taken part of a write.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// Another process or handle holds the journal's lock. Nothing was
    /// changed.
    #[error("the journal is in use: another process or handle holds it open")]
    Locked,
    /// The file could not be read.
    #[error("the file could not be read, and was not changed: {0}")]
    Unreadable(String),
    /// The file does not start as a redb file does.
    #[error("the file is not a redb database, and was not changed: {0}")]
    NotRedb(String),
    /// The file is a redb database, and a checksum in it does not match. It is
    /// never repaired, because a repair would drop entries without a word, and
    /// the node would sign their numbers again.
    #[error("the journal file is damaged and was not changed: {0}")]
    Damaged(String),
    /// The header is not laid out as redb 4.6.0 lays it out, so this build
    /// cannot tell which of its commits is the newer.
    #[error("the file's header is not one this build knows, and was not changed: {0}")]
    UnknownHeader(&'static str),
    /// The disk failed while the journal was made durable. A later open tries
    /// again, and finds every commit that was reported. A commit that returned
    /// an error, or was cut off, can be found by one open and gone at the next
    /// until an open succeeds.
    #[error("the disk failed before the journal was durable, so it was not opened: {0}")]
    NotDurable(String),
    #[error("{CACHE_ENV} is not a number of bytes")]
    BadCacheSetting,
    #[error("the file is empty; a journal file is never empty, so this one was not made here")]
    Empty,
    #[error("the file is a redb database that this crate did not write")]
    Foreign,
    #[error("the journal has layout version {found}, and this build knows only {LAYOUT}")]
    UnknownLayout { found: u32 },
    #[error(
        "the journal was written by a trial build of browser sign-in, with trial layout {found}, \
         and no other build reads it"
    )]
    TrialLayout { found: u32 },
    #[error("the journal's metadata is malformed: {0}")]
    BadMeta(&'static str),
    #[error("the journal could not be opened: {0}")]
    Storage(String),
}

impl OpenError {
    /// Whether the file was read, and is not a whole journal of this build.
    /// Trying again does not help then. Any other failure can pass.
    #[must_use]
    pub const fn is_of_the_file(&self) -> bool {
        matches!(
            self,
            Self::NotRedb(_)
                | Self::Damaged(_)
                | Self::UnknownHeader(_)
                | Self::Empty
                | Self::Foreign
                | Self::UnknownLayout { .. }
                | Self::TrialLayout { .. }
                | Self::BadMeta(_)
        )
    }
}

/// A journal kept in one redb file or storage backend.
#[derive(Debug)]
pub struct RedbJournal(Arc<Opened>);

/// What a journal and its [`Journal::reader`]s share. The file is closed when
/// the last of them is dropped.
#[derive(Debug)]
struct Opened {
    /// `None` only while the journal is dropped.
    db: Option<Database>,
    /// The open lock file, held for the life of the journal. Empty for a
    /// journal opened on a backend, which locks its own storage.
    #[allow(
        dead_code,
        reason = "held only so the lock lasts as long as the journal"
    )]
    lock: OnceLock<Lock>,
    /// Why every later call refuses, once one does.
    broken: OnceLock<&'static str>,
}

/// An exclusive lock on a file, let go of when this is dropped.
#[derive(Debug)]
struct Lock(File);

impl Drop for Lock {
    /// Closing the file is not enough. A program that this process starts at
    /// that moment has a copy of every open file until it runs, and the lock
    /// would stay with the copy.
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

const PANICKED: &str = "an earlier call panicked inside redb; the file is damaged";
const FAILED: &str = "an earlier write failed, and whether it is stored is not known until the \
                      journal is opened again";

fn storage(error: impl std::fmt::Display) -> JournalError {
    JournalError(error.to_string())
}

fn commit_failed(error: impl std::fmt::Display) -> JournalError {
    JournalError(format!(
        "the commit failed, and whether it is stored is not known until the journal is opened \
         again: {error}"
    ))
}

fn open_failed(error: impl std::fmt::Display) -> OpenError {
    OpenError::Storage(error.to_string())
}

const fn shelf_byte(shelf: Shelf) -> u8 {
    match shelf {
        Shelf::Accepted => 0,
        Shelf::Quarantined => 1,
        Shelf::Held => 2,
    }
}

fn shelf_of(byte: u8) -> Result<Shelf, JournalError> {
    match byte {
        0 => Ok(Shelf::Accepted),
        1 => Ok(Shelf::Quarantined),
        2 => Ok(Shelf::Held),
        _ => Err(JournalError(format!(
            "a stored record has shelf byte {byte}"
        ))),
    }
}

/// The text of a caught panic.
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
        .unwrap_or_else(|| "no message".to_owned())
}

/// The name of the lock file kept beside a journal file.
fn lock_path(path: &Path) -> Result<PathBuf, OpenError> {
    sibling(path, ".lock")
}

impl Drop for Opened {
    /// redb commits what it freed when a database is closed, and panics when it
    /// meets a damaged page there. The caller's thread must outlive that. The
    /// next open names the damage.
    fn drop(&mut self) {
        let db = self.db.take();
        // The message of the panic is already on the panic hook.
        drop(catch_unwind(AssertUnwindSafe(move || drop(db))));
    }
}

/// What a probe found in storage.
enum Found {
    Journal,
    Empty,
}

/// The name a new journal file is made under before it is renamed into place.
fn creating_path(path: &Path) -> Result<PathBuf, OpenError> {
    sibling(path, ".creating")
}

/// `.<name><suffix>` in the journal's folder.
fn sibling(path: &Path, suffix: &str) -> Result<PathBuf, OpenError> {
    let name = path
        .file_name()
        .ok_or_else(|| open_failed("the journal path names no file"))?;
    let mut creating = std::ffi::OsString::from(".");
    creating.push(name);
    creating.push(suffix);
    Ok(path.with_file_name(creating))
}

fn folder_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

impl RedbJournal {
    /// Opens the journal in the file at `path`, making it if no file is there.
    /// The file stays locked until the journal is dropped.
    ///
    /// A new journal is made whole under a temporary name in the same folder
    /// and then linked into place, so a file at `path` is always a complete
    /// journal. A temporary file a killed creation left is removed here.
    ///
    /// Before anything else, `open` takes an exclusive lock on the lock file
    /// `.<name>.lock` beside the journal, and holds it until the journal is
    /// dropped. Cleanup, creation and the link all happen under it, so a
    /// second process never deletes or links another's temporary file. The
    /// operating system releases the lock when its holder dies. The lock file
    /// is never removed.
    ///
    /// # Errors
    ///
    /// Refuses with [`OpenError::Locked`] while another process or handle
    /// holds the lock, without touching anything. Refuses an empty file, a
    /// file that is not redb, a redb file this crate did not write, a layout
    /// this build does not know, and a damaged file ([`OpenError::Damaged`]).
    /// A refused file is not changed.
    ///
    /// Every page is checked, so the time this takes grows with the file.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self, OpenError> {
        let path = path.as_ref();
        let lock = lock(&lock_path(path)?)?;
        let journal = catch_unwind(AssertUnwindSafe(|| Self::open_locked(path, options)))
            .map_err(|panic| {
                OpenError::Damaged(format!(
                    "redb panicked reading it: {}",
                    panic_text(panic.as_ref())
                ))
            })??;
        journal.0.lock.get_or_init(|| lock);
        Ok(journal)
    }

    /// The part of [`Self::open`] done while the lock is held.
    fn open_locked(path: &Path, options: Options) -> Result<Self, OpenError> {
        let creating = creating_path(path)?;
        match std::fs::remove_file(&creating) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(open_failed(error)),
            _ => {}
        }
        if !path.try_exists().map_err(open_failed)? {
            Self::create(path, &creating, options)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(open_failed)?;
        let backend = redb::backends::FileBackend::new(file).map_err(database_error)?;
        Self::open_shared(backend, options, false)?.ok_or(OpenError::Empty)
    }

    /// Makes an empty journal at `creating`, flushes it, links it in at
    /// `path`, and flushes the folder.
    fn create(path: &Path, creating: &Path, options: Options) -> Result<(), OpenError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(creating)
            .map_err(open_failed)?;
        let backend = redb::backends::FileBackend::new(file.try_clone().map_err(open_failed)?)
            .map_err(database_error)?;
        let db = builder(options.cache()?)
            .create_with_backend(backend)
            .map_err(database_error)?;
        Self::new(db).initialize().map_err(open_failed)?;
        file.sync_all().map_err(open_failed)?;
        drop(file);
        // A link fails if something appeared at `path` meanwhile, where a
        // rename would replace it.
        let linked = std::fs::hard_link(creating, path);
        std::fs::remove_file(creating).map_err(open_failed)?;
        match linked {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(open_failed(error)),
        }
        File::open(folder_of(path))
            .and_then(|folder| folder.sync_all())
            .map_err(open_failed)
    }

    /// Opens the journal kept in `backend`, making it in place if the storage
    /// is empty. The backend locks the storage. Unlike [`Self::open`], a kill
    /// while the empty journal is being made can leave storage that does not
    /// open; a backend that needs this guarantee makes its storage whole first.
    ///
    /// # Errors
    ///
    /// As [`Self::open`], except that empty storage is made a journal.
    pub fn open_backend(backend: impl StorageBackend, options: Options) -> Result<Self, OpenError> {
        Self::open_shared(backend, options, true)?
            .ok_or_else(|| open_failed("empty storage was not made a journal"))
    }

    /// Checks the storage through a probe, which changes nothing, and opens it
    /// for real only if it holds this crate's journal undamaged, or is empty
    /// and `make_if_empty` is set. Returns `None` for empty storage otherwise.
    ///
    /// Everything is read through a [`Checked`], so what the check at open saw
    /// is what every later read gives. Making it reads the whole file in order,
    /// so the operating system has it in memory when the check reads the same
    /// pages one at a time and out of order. On a cold file that is most of the
    /// time an open takes.
    fn open_shared(
        backend: impl StorageBackend,
        options: Options,
        make_if_empty: bool,
    ) -> Result<Option<Self>, OpenError> {
        let backend = Arc::new(Checked::new(backend).map_err(open_failed)?);
        if backend.len().map_err(open_failed)? == 0 && !make_if_empty {
            return Ok(None);
        }
        // The file must hold up as it stands before anything else is tried.
        let mut found = inspect(&backend, options, None)?;
        let newer = if backend.len().map_err(open_failed)? == 0 {
            None
        } else {
            Header::read(backend.as_ref())?.flags_of_a_newer_spare()
        };
        if let Some(flags) = newer {
            // A process killed inside a commit, or stopped by a flush that
            // failed, leaves pages that only the kernel holds. If the bit
            // reached the disk before them, a power loss would leave it
            // naming a commit with pages missing. After a failed flush the
            // kernel counts those pages as written, and the next flush skips
            // them, so all of them are written again. That comes before the
            // check, so the check reads what the disk was given.
            write_again(backend.as_ref())
                .and_then(|()| backend.sync_data())
                .map_err(|error| OpenError::NotDurable(error.to_string()))?;
            match inspect(&backend, options, Some(flags)) {
                Ok(Found::Journal) => {
                    backend
                        .write(FLAGS_AT, &[flags])
                        .and_then(|()| backend.sync_data())
                        .map_err(|error| OpenError::NotDurable(error.to_string()))?;
                    found = Found::Journal;
                }
                // The newer commit is not whole, so it never finished and was
                // never reported. Any other failure says nothing about it.
                Ok(Found::Empty) | Err(OpenError::Damaged(_)) => {}
                Err(error) => return Err(error),
            }
        }
        if matches!(found, Found::Empty) && !make_if_empty {
            return Ok(None);
        }
        let db = builder(options.cache()?)
            .create_with_backend(Shared(backend))
            .map_err(|error| match error {
                DatabaseError::Storage(StorageError::Io(error)) if !is_damage(&error) => {
                    OpenError::NotDurable(error.to_string())
                }
                error => database_error(error),
            })?;
        let journal = Self::new(db);
        if matches!(identify(journal.db().map_err(open_failed)?)?, Found::Empty) {
            journal.initialize().map_err(open_failed)?;
        }
        Ok(Some(journal))
    }

    fn new(db: Database) -> Self {
        Self(Arc::new(Opened {
            db: Some(db),
            lock: OnceLock::new(),
            broken: OnceLock::new(),
        }))
    }

    fn db(&self) -> Result<&Database, StorageError> {
        self.0.db.as_ref().ok_or(StorageError::DatabaseClosed)
    }

    /// Runs one journal call, unless an earlier one left the journal in doubt.
    /// A panic inside redb, which a damaged file can cause, becomes an error,
    /// and every later call refuses: redb's state after a panic is not
    /// trusted.
    fn guarded<T>(
        &self,
        call: impl FnOnce() -> Result<T, JournalError>,
    ) -> Result<T, JournalError> {
        if let Some(why) = self.0.broken.get() {
            return Err(JournalError((*why).to_owned()));
        }
        catch_unwind(AssertUnwindSafe(call)).unwrap_or_else(|panic| {
            self.0.broken.get_or_init(|| PANICKED);
            Err(JournalError(format!(
                "redb panicked reading the file, which is damaged: {}",
                panic_text(panic.as_ref())
            )))
        })
    }

    fn initialize(&self) -> Result<(), redb::Error> {
        let txn = self.write()?;
        {
            let mut meta = txn.open_table(META)?;
            meta.insert(FORMAT_KEY, FORMAT.as_bytes())?;
            meta.insert(LAYOUT_KEY, LAYOUT.to_be_bytes().as_slice())?;
            meta.insert(MARK_KEY, MARK.as_bytes())?;
            meta.insert(STARTS_KEY, 0_u32.to_be_bytes().as_slice())?;
            txn.open_table(RECORDS)?;
            txn.open_multimap_table(PLACES)?;
            txn.open_table(FORKS)?;
            txn.open_table(SET_ASIDE)?;
            txn.open_table(CHAINS)?;
            txn.open_table(NOTES)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// A write transaction that is durable once its commit returns.
    fn write(&self) -> Result<WriteTransaction, redb::Error> {
        let mut txn = self.db()?.begin_write()?;
        txn.set_durability(Durability::Immediate)?;
        // Two-phase commit keeps a torn write from passing as a commit, and
        // quick repair keeps recovery after a crash from walking the file.
        txn.set_two_phase_commit(true);
        txn.set_quick_repair(true);
        Ok(txn)
    }

    /// Runs one journal call that writes. A commit that fails may still be in
    /// the file, whole, and a later open then finds it. redb takes no further
    /// write, but goes on answering reads from its cache as if the commit were
    /// not there. A node would take the top from before it and sign a used
    /// number, so every later call refuses once redb has stopped writing.
    ///
    /// A write refused before it reached the disk, for a damaged record it
    /// meets, stops nothing.
    fn writing<T>(
        &self,
        call: impl FnOnce() -> Result<T, JournalError>,
    ) -> Result<T, JournalError> {
        self.guarded(|| {
            call().inspect_err(|_| {
                if self.db().is_ok_and(|db| db.begin_write().is_err()) {
                    self.0.broken.get_or_init(|| FAILED);
                }
            })
        })
    }

    /// Reads the record stored under `id`, and refuses it unless its shelf
    /// byte and the set-aside index agree on its standing. Either one damaged
    /// alone would otherwise serve the entry under another standing.
    fn read_record(
        records: &impl ReadableTable<&'static str, &'static [u8]>,
        set_aside: &impl ReadableTable<&'static str, ()>,
        id: &str,
    ) -> Result<Option<Record>, JournalError> {
        let Some(stored) = records.get(id).map_err(storage)? else {
            return Ok(None);
        };
        let (shelf, durable) = decode_stored(id, stored.value())?;
        let indexed = set_aside.get(id).map_err(storage)?.is_some();
        if indexed == (shelf == Shelf::Accepted) {
            return Err(JournalError(format!(
                "standing disagrees: the record {id} is stored as {shelf:?}, and the set-aside \
                 index {} it",
                if indexed { "holds" } else { "does not hold" }
            )));
        }
        Ok(Some(Record::new(durable, shelf)))
    }
}

/// Opens the lock file at `path` and takes an exclusive lock on it without
/// waiting.
fn lock(path: &Path) -> Result<Lock, OpenError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|error| open_failed(format!("the lock file {}: {error}", path.display())))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock(file)),
        Err(std::fs::TryLockError::WouldBlock) => Err(OpenError::Locked),
        Err(std::fs::TryLockError::Error(error)) => Err(open_failed(format!(
            "the lock file {} cannot be locked, and a journal is never opened unlocked: {error}",
            path.display()
        ))),
    }
}

/// Opens the storage through a probe, which changes nothing, checks every page
/// of it, and says what it holds. `flags` stands in for the stored flags.
///
/// redb verifies the checksum of every page it can reach before it reads what
/// the page says. A plain open trusts the pages instead. A damaged index page
/// can then hide the top of a chain, and the node would sign a used number, or
/// make redb panic inside a drop, which ends the process.
fn inspect<B: StorageBackend>(
    backend: &Arc<B>,
    options: Options,
    flags: Option<u8>,
) -> Result<Found, OpenError> {
    let cache = options.cache()?.min(CHECK_CACHE);
    catch_unwind(AssertUnwindSafe(|| {
        let probe = Probe::new(Arc::clone(backend)).map_err(open_failed)?;
        if let Some(byte) = flags {
            probe.write(FLAGS_AT, &[byte]).map_err(open_failed)?;
        }
        let db = builder(cache)
            .set_check_integrity_on_open(true)
            .create_with_backend(probe)
            .map_err(database_error)?;
        identify(&db)
    }))
    .unwrap_or_else(|panic| {
        Err(OpenError::Damaged(format!(
            "redb panicked reading it: {}",
            panic_text(panic.as_ref())
        )))
    })
}

/// Writes the storage over itself, byte for byte.
fn write_again(backend: &impl StorageBackend) -> std::io::Result<()> {
    let len = backend.len()?;
    let mut buffer = vec![0; 1 << 20];
    let mut at = 0;
    while at < len {
        let left = usize::try_from(len.saturating_sub(at)).unwrap_or(usize::MAX);
        let take = left.min(buffer.len());
        let part = buffer.get_mut(..take).unwrap_or_default();
        backend.read(at, part)?;
        backend.write(at, part)?;
        at = at.saturating_add(u64::try_from(take).unwrap_or(u64::MAX));
    }
    Ok(())
}

fn builder(cache: usize) -> Builder {
    let mut builder = Builder::new();
    builder.set_cache_size(cache);
    builder
}

/// Whether `db` is empty, this crate's journal, or something to refuse.
fn identify(db: &Database) -> Result<Found, OpenError> {
    let read = db.begin_read().map_err(open_failed)?;
    let empty = read.list_tables().map_err(open_failed)?.next().is_none()
        && read
            .list_multimap_tables()
            .map_err(open_failed)?
            .next()
            .is_none();
    if empty {
        return Ok(Found::Empty);
    }
    let meta = match read.open_table(META) {
        Ok(meta) => meta,
        Err(
            redb::TableError::TableDoesNotExist(_) | redb::TableError::TableTypeMismatch { .. },
        ) => {
            return Err(OpenError::Foreign);
        }
        Err(error) => return Err(open_failed(error)),
    };
    let format = meta.get(FORMAT_KEY).map_err(open_failed)?;
    if format.as_ref().map(redb::AccessGuard::value) != Some(FORMAT.as_bytes()) {
        return Err(OpenError::Foreign);
    }
    let layout = meta
        .get(LAYOUT_KEY)
        .map_err(open_failed)?
        .ok_or(OpenError::BadMeta("no layout version"))?;
    let found = u32::from_be_bytes(
        layout
            .value()
            .try_into()
            .map_err(|_| OpenError::BadMeta("the layout version is not four bytes"))?,
    );
    let mark = meta.get(MARK_KEY).map_err(open_failed)?;
    let is_marked = mark.as_ref().map(redb::AccessGuard::value) == Some(MARK.as_bytes());
    if found >= FIRST_TRIAL && !is_marked {
        Err(OpenError::TrialLayout { found })
    } else if found == LAYOUT {
        Ok(Found::Journal)
    } else {
        Err(OpenError::UnknownLayout { found })
    }
}

/// Reads back a record this journal stored under `id`. Bytes that are not
/// the entry with that id are damage on disk, and are refused rather than
/// served.
fn decode_stored(id: &str, value: &[u8]) -> Result<(Shelf, Durable), JournalError> {
    let damaged = |why: &dyn std::fmt::Display| {
        JournalError(format!("the record {id} is damaged on disk: {why}"))
    };
    let (&shelf, bytes) = value.split_first().ok_or_else(|| damaged(&"it is empty"))?;
    let shelf = shelf_of(shelf)?;
    let expected = EntryId::parse(id).map_err(|error| damaged(&error))?;
    let durable = stored::read_own_committed(&expected, bytes).map_err(|why| damaged(&why))?;
    Ok((shelf, durable))
}

/// Whether the storage answered, and with less or with other bytes than it held.
fn is_damage(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::UnexpectedEof
        || error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<checked::Changed>())
            .is_some()
}

fn database_error(error: DatabaseError) -> OpenError {
    match error {
        DatabaseError::DatabaseAlreadyOpen => OpenError::Locked,
        DatabaseError::Storage(StorageError::Corrupted(why)) => OpenError::Damaged(why),
        DatabaseError::Storage(StorageError::Io(error)) if is_damage(&error) => {
            OpenError::Damaged(error.to_string())
        }
        // redb says so of a file that does not start as its files do.
        DatabaseError::Storage(StorageError::Io(error))
            if error.kind() == ErrorKind::InvalidData =>
        {
            OpenError::NotRedb(error.to_string())
        }
        DatabaseError::Storage(storage) => OpenError::Unreadable(storage.to_string()),
        DatabaseError::UpgradeRequired(version) => OpenError::Damaged(format!(
            "it names redb file format {version}, which this crate never writes"
        )),
        other => OpenError::Storage(other.to_string()),
    }
}

fn parse_chain(text: &str) -> Result<ChainId, JournalError> {
    ChainId::parse(text).map_err(|error| JournalError(format!("a stored chain id: {error}")))
}

fn parse_number(number: u64) -> Result<Sequence, JournalError> {
    Sequence::new(number).ok_or_else(|| JournalError("a stored number is zero".to_owned()))
}

impl Journal for RedbJournal {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.writing(|| self.start_unguarded())
    }

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        self.writing(|| self.commit_unguarded(&batch, &notes))
    }

    /// redb serves reads from the commit before while one is on its way. They
    /// wait only while redb makes the file longer, which it does under a lock
    /// that reads take.
    fn reader(&self) -> Option<Self> {
        Some(Self(Arc::clone(&self.0)))
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.guarded(|| self.notes_unguarded())
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.guarded(|| self.entry_unguarded(id))
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.guarded(|| self.at_unguarded(chain, number))
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.guarded(|| self.top_unguarded(chain))
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.guarded(|| self.chains_unguarded())
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.guarded(|| self.forks_unguarded())
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.guarded(|| self.set_aside_unguarded())
    }
}

/// The journal calls, each run under [`RedbJournal::guarded`].
impl RedbJournal {
    fn start_unguarded(&self) -> Result<Starts, JournalError> {
        let txn = self.write().map_err(storage)?;
        let starts = {
            let mut meta = txn.open_table(META).map_err(storage)?;
            let previous = meta
                .get(STARTS_KEY)
                .map_err(storage)?
                .ok_or_else(|| JournalError("the start count is missing".to_owned()))?
                .value()
                .try_into()
                .map(u32::from_be_bytes)
                .map_err(|_| JournalError("the start count is not four bytes".to_owned()))?;
            let starts = previous
                .checked_add(1)
                .ok_or_else(|| JournalError("the start count is used up".to_owned()))?;
            meta.insert(STARTS_KEY, starts.to_be_bytes().as_slice())
                .map_err(storage)?;
            starts
        };
        txn.commit().map_err(commit_failed)?;
        Ok(Starts(starts))
    }

    fn commit_unguarded(&self, batch: &[Record], notes: &[NoteEdit]) -> Result<(), JournalError> {
        let txn = self.write().map_err(storage)?;
        {
            let mut records = txn.open_table(RECORDS).map_err(storage)?;
            let mut places = txn.open_multimap_table(PLACES).map_err(storage)?;
            let mut forks = txn.open_table(FORKS).map_err(storage)?;
            let mut set_aside = txn.open_table(SET_ASIDE).map_err(storage)?;
            let mut chains = txn.open_table(CHAINS).map_err(storage)?;
            for record in batch {
                let header = record.header();
                let id = header.id().to_string();
                let chain = header.chain().to_string();
                let place = (chain.as_str(), record.number().get());
                // A header alone never replaces the whole entry: the content
                // stays, and only the shelf changes.
                let kept = match record.delivery() {
                    Delivery::Withheld(_) => records
                        .get(id.as_str())
                        .map_err(storage)?
                        .map(|stored| decode_stored(&id, stored.value()))
                        .transpose()?
                        .map(|(_, durable)| durable)
                        .filter(|durable| matches!(durable.delivery(), Delivery::Full(_))),
                    Delivery::Full(_) => None,
                };
                let durable = kept.as_ref().unwrap_or_else(|| record.durable());
                let mut stored = vec![shelf_byte(record.shelf)];
                stored.extend(durable.stored_bytes());
                records
                    .insert(id.as_str(), stored.as_slice())
                    .map_err(storage)?;
                chains.insert(chain.as_str(), ()).map_err(storage)?;
                places.insert(place, id.as_str()).map_err(storage)?;
                if places.get(place).map_err(storage)?.len() > 1 {
                    forks.insert(place, ()).map_err(storage)?;
                }
                if record.shelf == Shelf::Accepted {
                    set_aside.remove(id.as_str()).map_err(storage)?;
                } else {
                    set_aside.insert(id.as_str(), ()).map_err(storage)?;
                }
            }
            let mut kept = txn.open_table(NOTES).map_err(storage)?;
            for edit in notes {
                match edit {
                    NoteEdit::Keep(Note { name, value }) => {
                        kept.insert(name.as_slice(), value.as_slice())
                    }
                    NoteEdit::Remove(name) => kept.remove(name.as_slice()),
                }
                .map_err(storage)?;
            }
        }
        // Returning early above drops the transaction, which aborts it.
        txn.commit().map_err(commit_failed)
    }

    fn notes_unguarded(&self) -> Result<Vec<Note>, JournalError> {
        let read = self.db().map_err(storage)?.begin_read().map_err(storage)?;
        let notes = read.open_table(NOTES).map_err(storage)?;
        notes
            .iter()
            .map_err(storage)?
            .map(|item| {
                let (name, value) = item.map_err(storage)?;
                Ok(Note {
                    name: name.value().to_vec(),
                    value: value.value().to_vec(),
                })
            })
            .collect()
    }

    fn entry_unguarded(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        let read = self.db().map_err(storage)?.begin_read().map_err(storage)?;
        let records = read.open_table(RECORDS).map_err(storage)?;
        let set_aside = read.open_table(SET_ASIDE).map_err(storage)?;
        Self::read_record(&records, &set_aside, &id.to_string())
    }

    fn at_unguarded(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        let read = self.db().map_err(storage)?.begin_read().map_err(storage)?;
        let records = read.open_table(RECORDS).map_err(storage)?;
        let set_aside = read.open_table(SET_ASIDE).map_err(storage)?;
        let places = read.open_multimap_table(PLACES).map_err(storage)?;
        let chain = chain.to_string();
        let mut found = Vec::new();
        for id in places
            .get((chain.as_str(), number.get()))
            .map_err(storage)?
        {
            let id = id.map_err(storage)?;
            let record = Self::read_record(&records, &set_aside, id.value())?.ok_or_else(|| {
                JournalError(format!(
                    "the place index names a missing record {}",
                    id.value()
                ))
            })?;
            found.push(record);
        }
        Ok(found)
    }

    fn top_unguarded(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        let read = self.db().map_err(storage)?.begin_read().map_err(storage)?;
        let places = read.open_multimap_table(PLACES).map_err(storage)?;
        let chain = chain.to_string();
        let last = places
            .range((chain.as_str(), 1)..=(chain.as_str(), u64::MAX))
            .map_err(storage)?
            .next_back()
            .transpose()
            .map_err(storage)?;
        last.map(|(place, _)| parse_number(place.value().1))
            .transpose()
    }

    fn chains_unguarded(&self) -> Result<Vec<ChainId>, JournalError> {
        let read = self.db().map_err(storage)?.begin_read().map_err(storage)?;
        let chains = read.open_table(CHAINS).map_err(storage)?;
        chains
            .iter()
            .map_err(storage)?
            .map(|item| parse_chain(item.map_err(storage)?.0.value()))
            .collect()
    }

    fn forks_unguarded(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        let read = self.db().map_err(storage)?.begin_read().map_err(storage)?;
        let forks = read.open_table(FORKS).map_err(storage)?;
        forks
            .iter()
            .map_err(storage)?
            .map(|item| {
                let (place, _) = item.map_err(storage)?;
                let (chain, number) = place.value();
                Ok((parse_chain(chain)?, parse_number(number)?))
            })
            .collect()
    }

    fn set_aside_unguarded(&self) -> Result<Vec<Record>, JournalError> {
        let read = self.db().map_err(storage)?.begin_read().map_err(storage)?;
        let records = read.open_table(RECORDS).map_err(storage)?;
        let set_aside = read.open_table(SET_ASIDE).map_err(storage)?;
        set_aside
            .iter()
            .map_err(storage)?
            .map(|item| {
                let id = item.map_err(storage)?.0;
                Self::read_record(&records, &set_aside, id.value())?.ok_or_else(|| {
                    JournalError(format!(
                        "the set-aside index names a missing record {}",
                        id.value()
                    ))
                })
            })
            .collect()
    }
}

// A test fails by panicking.
#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_setting_is_a_number_or_refused() {
        assert_eq!(parse_cache(" 1048576 ").ok(), Some(1 << 20));
        for text in ["", "64MB", "-1"] {
            assert!(matches!(parse_cache(text), Err(OpenError::BadCacheSetting)));
        }
    }
}
