//! A [`Journal`] on disk, kept in one redb file.
//!
//! Every commit is one redb write transaction with immediate durability and
//! two-phase commit. Either all of a batch is in the file when `commit`
//! returns, or none of it is.
//!
//! Each table is an index the trait reads through, so no call loads the whole
//! history, and neither does opening the file.
//!
//! | Table | Key | Value |
//! | --- | --- | --- |
//! | `meta` | name | the format name, the layout version, the start count |
//! | `records` | entry id | shelf byte, then the delivery's one byte form |
//! | `places` | chain id, number | entry ids, a sorted set |
//! | `forks` | chain id, number | nothing; a place with two or more ids |
//! | `set_aside` | entry id | nothing; a record off the accepted shelf |
//! | `chain_keys` | chain id | the key the chain's first header names |
//!
//! Ids are stored in their text form. Its prefix is fixed and its hash is
//! lowercase hexadecimal, so text order is id order.

#![forbid(unsafe_code)]

use std::{fs::OpenOptions, path::Path};

use myko_entry::{ChainId, Delivery, EntryId, PublicKey, Sequence, Starts, Unverified};
use myko_journal::{Journal, JournalError, Record, Shelf};
use redb::{
    Builder, Database, DatabaseError, Durability, MultimapTableDefinition, ReadableDatabase,
    ReadableMultimapTable, ReadableTable, TableDefinition, WriteTransaction,
};

pub use redb::StorageBackend;

const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const RECORDS: TableDefinition<&str, &[u8]> = TableDefinition::new("records");
const PLACES: MultimapTableDefinition<(&str, u64), &str> = MultimapTableDefinition::new("places");
const FORKS: TableDefinition<(&str, u64), ()> = TableDefinition::new("forks");
const SET_ASIDE: TableDefinition<&str, ()> = TableDefinition::new("set_aside");
const CHAIN_KEYS: TableDefinition<&str, &str> = TableDefinition::new("chain_keys");

const FORMAT_KEY: &str = "format";
const LAYOUT_KEY: &str = "layout";
const STARTS_KEY: &str = "starts";

/// The name written into every journal this crate makes.
pub const FORMAT: &str = "myko-journal-redb";
/// The table layout this build reads and writes.
pub const LAYOUT: u32 = 1;

/// How to open a journal. Anything left `None` takes redb's default.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Bytes of page cache.
    pub cache_size: Option<usize>,
}

/// Why a journal did not open.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("the journal is already open in another process or handle")]
    Locked,
    #[error("the file is not a readable redb database: {0}")]
    Unreadable(String),
    #[error("the file is a redb database that this crate did not write")]
    Foreign,
    #[error("the journal has layout version {found}, and this build knows only {LAYOUT}")]
    UnknownLayout { found: u32 },
    #[error("the journal's metadata is malformed: {0}")]
    BadMeta(&'static str),
    #[error("the journal could not be opened: {0}")]
    Storage(String),
}

/// A journal kept in one redb file or storage backend.
#[derive(Debug)]
pub struct RedbJournal {
    db: Database,
}

fn storage(error: impl std::fmt::Display) -> JournalError {
    JournalError(error.to_string())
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

impl RedbJournal {
    /// Opens the journal in the file at `path`, making it if the file is
    /// missing or empty. The file stays locked until the journal is dropped.
    ///
    /// # Errors
    ///
    /// Refuses a file that another handle holds, a file that is not redb, a
    /// redb file this crate did not write, and a layout this build does not
    /// know.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self, OpenError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(open_failed)?;
        let backend = redb::backends::FileBackend::new(file).map_err(database_error)?;
        Self::open_backend(backend, options)
    }

    /// Opens the journal kept in `backend`, making it if the storage is
    /// empty. The backend locks the storage.
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    pub fn open_backend(backend: impl StorageBackend, options: Options) -> Result<Self, OpenError> {
        let mut builder = Builder::new();
        if let Some(bytes) = options.cache_size {
            builder.set_cache_size(bytes);
        }
        let db = builder
            .create_with_backend(backend)
            .map_err(database_error)?;
        let journal = Self { db };
        journal.check_or_initialize()?;
        Ok(journal)
    }

    fn check_or_initialize(&self) -> Result<(), OpenError> {
        let read = self.db.begin_read().map_err(open_failed)?;
        let fresh = read.list_tables().map_err(open_failed)?.next().is_none()
            && read
                .list_multimap_tables()
                .map_err(open_failed)?
                .next()
                .is_none();
        if fresh {
            drop(read);
            return self.initialize().map_err(open_failed);
        }
        let meta = match read.open_table(META) {
            Ok(meta) => meta,
            Err(redb::TableError::TableDoesNotExist(_)) => return Err(OpenError::Foreign),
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
        if found == LAYOUT {
            Ok(())
        } else {
            Err(OpenError::UnknownLayout { found })
        }
    }

    fn initialize(&self) -> Result<(), redb::Error> {
        let txn = self.write()?;
        {
            let mut meta = txn.open_table(META)?;
            meta.insert(FORMAT_KEY, FORMAT.as_bytes())?;
            meta.insert(LAYOUT_KEY, LAYOUT.to_be_bytes().as_slice())?;
            meta.insert(STARTS_KEY, 0_u32.to_be_bytes().as_slice())?;
            txn.open_table(RECORDS)?;
            txn.open_multimap_table(PLACES)?;
            txn.open_table(FORKS)?;
            txn.open_table(SET_ASIDE)?;
            txn.open_table(CHAIN_KEYS)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// A write transaction that is durable once its commit returns.
    fn write(&self) -> Result<WriteTransaction, redb::Error> {
        let mut txn = self.db.begin_write()?;
        txn.set_durability(Durability::Immediate)?;
        // Two-phase commit keeps a torn write from passing as a commit, and
        // quick repair keeps recovery after a crash from walking the file.
        txn.set_two_phase_commit(true);
        txn.set_quick_repair(true);
        Ok(txn)
    }

    fn read_record(
        records: &impl ReadableTable<&'static str, &'static [u8]>,
        keys: &impl ReadableTable<&'static str, &'static str>,
        id: &str,
    ) -> Result<Option<Record>, JournalError> {
        let Some(stored) = records.get(id).map_err(storage)? else {
            return Ok(None);
        };
        let stored = stored.value();
        let (&shelf, bytes) = stored
            .split_first()
            .ok_or_else(|| JournalError(format!("the record {id} is empty")))?;
        let shelf = shelf_of(shelf)?;
        let unverified = Unverified::decode(bytes)
            .map_err(|error| JournalError(format!("the record {id} is malformed: {error}")))?;
        let header = unverified.header();
        let key = if let Some((key, _)) = header.opening() {
            key
        } else {
            let chain = header.chain().to_string();
            let text = keys
                .get(chain.as_str())
                .map_err(storage)?
                .ok_or_else(|| JournalError(format!("the chain {chain} has no key")))?;
            PublicKey::parse(text.value()).map_err(|error| {
                JournalError(format!("the key of chain {chain} is malformed: {error}"))
            })?
        };
        // The entry crate turns bytes into a delivery only through a check,
        // so a read checks the signature and content hash again. It also
        // catches a record that changed on disk.
        let delivery = unverified
            .verify(&key)
            .map_err(|error| JournalError(format!("the record {id} fails its check: {error}")))?;
        if header_id(&delivery) != id {
            return Err(JournalError(format!(
                "the record {id} is stored under another id"
            )));
        }
        Record::new(delivery, shelf)
            .map(Some)
            .ok_or_else(|| JournalError(format!("the record {id} is transient")))
    }
}

fn header_id(delivery: &Delivery) -> String {
    delivery.header().id().to_string()
}

fn database_error(error: DatabaseError) -> OpenError {
    match error {
        DatabaseError::DatabaseAlreadyOpen => OpenError::Locked,
        DatabaseError::Storage(storage) => OpenError::Unreadable(storage.to_string()),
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
        txn.commit().map_err(storage)?;
        Ok(Starts(starts))
    }

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        let txn = self.write().map_err(storage)?;
        {
            let mut records = txn.open_table(RECORDS).map_err(storage)?;
            let mut places = txn.open_multimap_table(PLACES).map_err(storage)?;
            let mut forks = txn.open_table(FORKS).map_err(storage)?;
            let mut set_aside = txn.open_table(SET_ASIDE).map_err(storage)?;
            let mut keys = txn.open_table(CHAIN_KEYS).map_err(storage)?;
            for record in &batch {
                let header = record.header();
                let id = header.id().to_string();
                let chain = header.chain().to_string();
                let place = (chain.as_str(), record.number().get());
                match header.opening() {
                    Some((key, _)) => {
                        keys.insert(chain.as_str(), key.to_string().as_str())
                            .map_err(storage)?;
                    }
                    // A record is read back through its chain's key, so a
                    // chain's later entries wait for its first.
                    None if keys.get(chain.as_str()).map_err(storage)?.is_none() => {
                        return Err(JournalError(format!(
                            "the record {id} comes before the first entry of chain {chain}"
                        )));
                    }
                    None => {}
                }
                let mut stored = vec![shelf_byte(record.shelf)];
                stored.extend(record.delivery().encode());
                records
                    .insert(id.as_str(), stored.as_slice())
                    .map_err(storage)?;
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
        }
        // Returning early above drops the transaction, which aborts it.
        txn.commit().map_err(storage)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        let read = self.db.begin_read().map_err(storage)?;
        let records = read.open_table(RECORDS).map_err(storage)?;
        let keys = read.open_table(CHAIN_KEYS).map_err(storage)?;
        Self::read_record(&records, &keys, &id.to_string())
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        let read = self.db.begin_read().map_err(storage)?;
        let records = read.open_table(RECORDS).map_err(storage)?;
        let keys = read.open_table(CHAIN_KEYS).map_err(storage)?;
        let places = read.open_multimap_table(PLACES).map_err(storage)?;
        let chain = chain.to_string();
        let mut found = Vec::new();
        for id in places
            .get((chain.as_str(), number.get()))
            .map_err(storage)?
        {
            let id = id.map_err(storage)?;
            let record = Self::read_record(&records, &keys, id.value())?.ok_or_else(|| {
                JournalError(format!(
                    "the place index names a missing record {}",
                    id.value()
                ))
            })?;
            found.push(record);
        }
        Ok(found)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        let read = self.db.begin_read().map_err(storage)?;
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

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        let read = self.db.begin_read().map_err(storage)?;
        let keys = read.open_table(CHAIN_KEYS).map_err(storage)?;
        keys.iter()
            .map_err(storage)?
            .map(|item| parse_chain(item.map_err(storage)?.0.value()))
            .collect()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        let read = self.db.begin_read().map_err(storage)?;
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

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        let read = self.db.begin_read().map_err(storage)?;
        let records = read.open_table(RECORDS).map_err(storage)?;
        let keys = read.open_table(CHAIN_KEYS).map_err(storage)?;
        let set_aside = read.open_table(SET_ASIDE).map_err(storage)?;
        set_aside
            .iter()
            .map_err(storage)?
            .map(|item| {
                let id = item.map_err(storage)?.0;
                Self::read_record(&records, &keys, id.value())?.ok_or_else(|| {
                    JournalError(format!(
                        "the set-aside index names a missing record {}",
                        id.value()
                    ))
                })
            })
            .collect()
    }
}
