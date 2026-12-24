//! Undo, history and replay, read from the node's own chain.
//!
//! # The order
//!
//! The row id that [`HistoryReplayProvider`] speaks of is the number of an
//! entry in this node's own chain. One node wrote all of them, one after the
//! other, so of two entries the one with the greater number is the newer one.
//! The clock orders nothing. It only answers what the rows were at a time.
//!
//! A journal that holds the chain of another node has no such order. Every
//! call then refuses. [`crate::reversal`] has the rule for several chains.
//!
//! # What is durable
//!
//! Every answer is from entries on the disk. A write that was accepted and
//! still waits is in none of them. myko's undo flushes the store before it
//! reads, and refuses when the flush fails, so it never decides without a
//! write it accepted.
//!
//! [`HistoryReplayProvider`]: myko::server::HistoryReplayProvider

mod feed;
pub mod index;
mod list;
mod provider;

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard},
};

use myko::{
    identity::UserId,
    item::item_origin,
    server::{EventRecord, HistoryEntityKey, OperationProvenance},
    wire::{MEvent, MEventType},
};
use myko_entry::{
    ChainHead, ChainId, Change, Edit, Operation, Origin, Root, Sequence, Subject, TypeName,
};
use myko_journal::{Journal, Record};
use myko_node::{Build, Shown, shown_by};
use serde_json::{Map, Value};

use self::index::{Index, Source, View, change_of};
pub use self::list::{Live, Made};
pub use self::provider::Provider;
use crate::grouped::{Grouped, Stored};

/// The name of the index file in a data folder.
const INDEX_FILE: &str = "history.redb";

/// Reads one entry of the node's own chain from the disk.
trait Chain: Send + Sync {
    fn at(&self, number: u64) -> Result<Record, String>;
    /// The other chains the journal holds.
    fn others(&self) -> Result<usize, String>;
    fn close(&self);
}

struct Own<J> {
    chain: ChainId,
    journal: Stored<J>,
}

impl<J: Journal + Send> Chain for Own<J> {
    fn at(&self, number: u64) -> Result<Record, String> {
        let at = Sequence::new(number).ok_or("chain numbers start at 1")?;
        self.journal
            .at(&self.chain, at)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("the journal does not give entry {number} of the chain"))
    }

    fn others(&self) -> Result<usize, String> {
        let chains = self.journal.chains().map_err(|error| error.to_string())?;
        Ok(chains.iter().filter(|chain| **chain != self.chain).count())
    }

    fn close(&self) {
        self.journal.close();
    }
}

/// The history of one store: the index, and the chain it points into.
///
/// The node's thread writes the index. Any thread reads it.
pub struct History {
    index: RwLock<Option<Index>>,
    chain: Box<dyn Chain>,
    id: ChainId,
    root: Root,
    build: Build,
    /// The major this build defines each package at.
    packages: BTreeMap<&'static str, u32>,
    host: Arc<str>,
    state: Mutex<State>,
    /// Woken when more is in the index, and when the store closes.
    moved: Condvar,
}

#[derive(Default)]
struct State {
    /// The last entry in the index.
    covered: u64,
    /// Why the index does not hold what the journal holds.
    failure: Option<String>,
    closed: bool,
}

/// What a store knows when it opens its history.
pub struct Opening {
    pub folder: PathBuf,
    pub chain: ChainId,
    pub root: Root,
    pub build: Build,
    pub packages: BTreeMap<&'static str, u32>,
    pub host: Arc<str>,
}

impl Opening {
    /// Opens the history of the chain that `journal` holds up to `newest`.
    pub fn open<J: Journal + Send + 'static>(
        self,
        journal: &Grouped<J>,
        newest: Option<ChainHead>,
    ) -> Result<Arc<History>, String> {
        let head = newest.map_or(0, |head| head.number.get());
        History::open(self, journal.stored(), head).map(Arc::new)
    }
}

/// Entries read in one step while the index catches up.
const STEP: usize = 2048;

const CLOSED: &str = "the node store is closed, and its history with it";

impl History {
    /// Opens the index beside the journal, and reads into it what the journal
    /// holds up to entry `head` and it does not.
    fn open<J: Journal + Send + 'static>(
        opening: Opening,
        journal: Stored<J>,
        head: u64,
    ) -> Result<Self, String> {
        let path = opening.folder.join(INDEX_FILE);
        let chain = Own {
            chain: opening.chain,
            journal,
        };
        let mut index = Index::open(&path)?;
        let fits = match index.head()? {
            None => true,
            Some((id, covered, entry)) => {
                id == opening.chain.to_string()
                    && covered <= head
                    && chain.at(covered)?.header().id().to_string() == entry
            }
        };
        if !fits {
            tracing::warn!("the history index is not of this journal; making it again");
            drop(index);
            index = Index::create(&path)?;
        }
        let others = chain.others()?;
        let history = Self {
            index: RwLock::new(Some(index)),
            chain: Box::new(chain),
            id: opening.chain,
            root: opening.root,
            build: opening.build,
            packages: opening.packages,
            host: opening.host,
            state: Mutex::default(),
            moved: Condvar::new(),
        };
        history.catch_up(head)?;
        if others > 0 {
            history.lock().failure = Some(format!(
                "the journal holds {others} chain(s) of other nodes, and undo, history and replay \
                 read one chain"
            ));
        }
        Ok(history)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn index(&self) -> RwLockReadGuard<'_, Option<Index>> {
        self.index.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads what the index lacks up to entry `head` from the journal.
    fn catch_up(&self, head: u64) -> Result<(), String> {
        loop {
            let covered = self
                .index()
                .as_ref()
                .ok_or(CLOSED)?
                .head()?
                .map_or(0, |(_, covered, _)| covered);
            self.lock().covered = covered;
            let numbers: Vec<u64> = (covered.saturating_add(1)..=head).take(STEP).collect();
            if numbers.is_empty() {
                self.moved.notify_all();
                return Ok(());
            }
            let records = numbers
                .into_iter()
                .map(|number| self.chain.at(number))
                .collect::<Result<Vec<_>, _>>()?;
            self.index
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
                .ok_or(CLOSED)?
                .take(&self.root, &records)?;
        }
    }

    /// Takes in `records`, which the journal has just stored and which end at
    /// entry `head`. When the index cannot, every call says why until it can.
    pub(crate) fn stored(&self, records: &[Record], head: u64) {
        let next = self.lock().covered.saturating_add(1);
        let follows = records
            .first()
            .is_some_and(|record| record.number().get() == next);
        let taken = if follows {
            self.index
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
                .ok_or_else(|| CLOSED.to_owned())
                .and_then(|index| index.take(&self.root, records))
        } else {
            self.catch_up(head)
        };
        let mut state = self.lock();
        match taken {
            Ok(()) => {
                state.covered = head;
                state.failure = None;
            }
            Err(error) => {
                tracing::error!(%error, "the history index is behind the journal");
                state.failure = Some(error);
            }
        }
        drop(state);
        self.moved.notify_all();
    }

    pub(crate) fn has_transaction(&self, transaction: &str) -> Result<bool, String> {
        Ok(self.view()?.transaction(transaction)?.is_some())
    }

    /// Flushes the index and lets go of both files.
    pub(crate) fn close(&self) {
        let index = self
            .index
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut index) = index
            && let Err(error) = index.flush()
        {
            tracing::warn!(%error, "the next open reads part of the history index again");
        }
        self.lock().closed = true;
        self.moved.notify_all();
        self.chain.close();
    }

    fn view(&self) -> Result<View, String> {
        if let Some(failure) = &self.lock().failure {
            return Err(format!("history is not available: {failure}"));
        }
        self.index().as_ref().ok_or(CLOSED)?.view()
    }

    /// One consistent read of the history.
    fn read(&self) -> Result<Reading<'_>, String> {
        Ok(Reading {
            history: self,
            view: self.view()?,
            changes: HashMap::new(),
        })
    }
}

/// The history as one commit left it. It keeps the entries it has read.
struct Reading<'h> {
    history: &'h History,
    view: View,
    changes: HashMap<u64, Arc<Change>>,
}

/// One change as the server's events have it.
struct Event {
    number: u64,
    time: u64,
    record: EventRecord,
}

impl Reading<'_> {
    fn change(&mut self, number: u64) -> Result<Arc<Change>, String> {
        if let Some(change) = self.changes.get(&number) {
            return Ok(Arc::clone(change));
        }
        let record = self.history.chain.at(number)?;
        let change: Arc<Change> = change_of(&record)
            .ok_or_else(|| format!("entry {number} is not a change"))?
            .into();
        self.changes.insert(number, Arc::clone(&change));
        Ok(change)
    }

    /// The type `name` at the level its rows are at.
    fn ty(&self, name: &str) -> Result<TypeName, String> {
        let origin = item_origin(name)
            .ok_or_else(|| format!("this build does not define the type {name}"))?;
        let level = self.view.majors(origin.package)?.pop_last();
        let reads = self.history.packages.get(origin.package).copied();
        match (level, reads) {
            (Some((level, _)), Some(reads)) if level != reads => Err(format!(
                "the rows of {} are at major {level}, and this build reads {reads}",
                origin.package
            )),
            _ => Ok(TypeName::new(origin.package, name, origin.major)),
        }
    }

    /// `value` of `field` as `to` has it, from the major it was written at.
    fn value(&self, from: u32, to: &TypeName, field: &str, value: &[u8]) -> Result<Value, String> {
        let bytes = if from == to.major {
            value.to_vec()
        } else {
            let from = TypeName {
                major: from,
                ..to.clone()
            };
            self.history
                .build
                .upgrade(&from, field, value, to.major)
                .map_err(|error| {
                    format!("{from} cannot be brought to major {}: {error}", to.major)
                })?
        };
        serde_json::from_slice(&bytes)
            .map_err(|error| format!("field {field} of {to} is not JSON: {error}"))
    }

    /// The row as it was at entry `until`. `None` when it was not there.
    fn row(
        &mut self,
        ty: &TypeName,
        id: &str,
        until: u64,
    ) -> Result<Option<Map<String, Value>>, String> {
        let mut row = Map::new();
        match self.view.source(&ty.package, &ty.name, id, until)? {
            Source::Fields(fields) => {
                for (field, number) in fields {
                    let value = self.field_in(ty, &field, number)?;
                    row.insert(field, value);
                }
            }
            Source::All(numbers) => {
                let records = numbers
                    .into_iter()
                    .map(|number| self.history.chain.at(number))
                    .collect::<Result<Vec<_>, _>>()?;
                let subject = Subject::Entity(id.into());
                let majors = self.view.majors(&ty.package)?.into_keys().collect();
                for (field, shown) in
                    shown_by(self.history.root, ty, &subject, &records, ty.major, &majors)
                {
                    let (value, major) = match shown {
                        Shown::Value(value) => (value, ty.major),
                        Shown::Older { value, major } => (value, major),
                        Shown::Collision(alternates) => {
                            let Some((Some(value), major)) = alternates
                                .into_iter()
                                .next()
                                .map(|first| (first.value, first.major))
                            else {
                                continue;
                            };
                            (value, major)
                        }
                        _ => continue,
                    };
                    let value = self.value(major, ty, &field, &value)?;
                    row.insert(field.into(), value);
                }
            }
        }
        Ok((!row.is_empty()).then_some(row))
    }

    /// The value that entry `number` gives `field`, as `ty` has it.
    fn field_in(&mut self, ty: &TypeName, field: &str, number: u64) -> Result<Value, String> {
        let change = self.change(number)?;
        let value = match &change.edit {
            Edit::Fields(edits) => edits
                .edits()
                .iter()
                .find(|edit| *edit.field == *field)
                .and_then(|edit| edit.value.as_ref()),
            Edit::Remove(_) => None,
        };
        let value = value.ok_or_else(|| format!("entry {number} does not set {field}"))?;
        self.value(change.ty.major, ty, field, value.as_bytes())
    }

    /// Entry `number`, a change of the row `ty` `id`, as an event. A removal
    /// carries the row it removed, as the server's own events do.
    fn event(&mut self, ty: &TypeName, id: &str, number: u64) -> Result<Event, String> {
        let removal = matches!(self.change(number)?.edit, Edit::Remove(_));
        self.event_showing(ty, id, number, number.saturating_sub(u64::from(removal)))
    }

    /// As [`Self::event`], with the row as it was at entry `until`.
    fn event_showing(
        &mut self,
        ty: &TypeName,
        id: &str,
        number: u64,
        until: u64,
    ) -> Result<Event, String> {
        let change = self.change(number)?;
        let change_type = match change.edit {
            Edit::Fields(_) => MEventType::SET,
            Edit::Remove(_) => MEventType::DEL,
        };
        let row = self
            .row(ty, id, until)?
            .unwrap_or_else(|| Map::from_iter([("id".to_owned(), Value::String(id.to_owned()))]));
        let (tx, provenance) = change
            .origin
            .as_ref()
            .map_or_else(|| (Arc::from(""), None), provenance_of);
        Ok(Event {
            number,
            time: change.time.0,
            record: EventRecord {
                event: MEvent {
                    item: Value::Object(row),
                    change_type,
                    item_type: Arc::clone(&ty.name),
                    created_at: written_at(change.time.0),
                    tx,
                    source_id: Some(Arc::clone(&self.history.host)),
                },
                provenance,
            },
        })
    }

    /// For each package some of whose changes this build cannot read: the last
    /// entry that they come before.
    ///
    /// A level's rewrite leaves the older values in the chain, and only their
    /// reader brings them to the new major. A build that no longer has the
    /// reader offers no undo of what came before the rewrite.
    fn unread(&self) -> Result<BTreeMap<&'static str, u64>, String> {
        let mut unread = BTreeMap::new();
        for (package, reads) in &self.history.packages {
            let majors = self.view.majors(package)?;
            let Some(level) = majors.keys().next_back().copied() else {
                continue;
            };
            if level != *reads {
                unread.insert(*package, u64::MAX);
                continue;
            }
            for (from, to) in majors.keys().zip(majors.keys().skip(1)) {
                if (*from..*to).any(|major| !self.history.build.upgrades(package, major))
                    && let Some(number) = majors.get(to)
                {
                    unread.insert(*package, *number);
                }
            }
        }
        Ok(unread)
    }

    /// What `user` can undo and this build can read, the newest first,
    /// starting below `before`. It stops when `each` says so.
    fn open(
        &self,
        user: &str,
        before: u64,
        mut each: impl FnMut(u64, &str) -> Result<bool, String>,
    ) -> Result<(), String> {
        let unread = self.unread()?;
        self.view.open(user, before, |first, transaction| {
            for (_, ty, _) in self.view.parts(transaction, usize::MAX)? {
                let package = item_origin(&ty).map(|origin| origin.package);
                let reads = package.is_some_and(|package| {
                    unread.get(package).is_none_or(|before| first > *before)
                });
                if !reads {
                    return Ok(true);
                }
            }
            each(first, transaction)
        })
    }

    /// Forgets the entries read so far, so a long read holds few of them.
    fn forget(&mut self) {
        self.changes.clear();
    }
}

fn key(ty: &str, id: &str) -> HistoryEntityKey {
    HistoryEntityKey::new(ty, id)
}

/// A writer's clock as an event states it.
pub fn written_at(millis: u64) -> Arc<str> {
    time(millis)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        .into()
}

fn time(millis: u64) -> chrono::DateTime<chrono::Utc> {
    i64::try_from(millis)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .unwrap_or_default()
}

/// A row id of the server's interface. Chain numbers count from 1, so one
/// that does not fit cannot be reached.
fn row_id(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
}

/// What an entry says of where `record` came from. `None` when the server
/// says nothing of it.
///
/// # Errors
///
/// Refuses a record whose command names another transaction than its event.
pub fn origin_of(record: &EventRecord) -> Result<Option<Origin>, String> {
    let transaction = Arc::clone(&record.event.tx);
    let Some(provenance) = &record.provenance else {
        return Ok((!transaction.is_empty()).then_some(Origin {
            transaction,
            operation: None,
        }));
    };
    if provenance.request_tx != transaction || transaction.is_empty() {
        return Err(format!(
            "the write names the transaction {transaction:?}, and its command {:?}",
            provenance.request_tx
        ));
    }
    Ok(Some(Origin {
        transaction,
        operation: Some(Operation {
            command: Arc::clone(&provenance.command_id),
            user: provenance
                .actor_user_id
                .as_ref()
                .map(|user| Arc::from(user.as_ref())),
            undoes: provenance.undo_of_tx.clone(),
            client: provenance.unverified_client_id.clone(),
            lineage: provenance.lineage.clone(),
        }),
    }))
}

fn provenance_of(origin: &Origin) -> (Arc<str>, Option<OperationProvenance>) {
    let provenance = origin
        .operation
        .as_ref()
        .map(|operation| OperationProvenance {
            request_tx: Arc::clone(&origin.transaction),
            actor_user_id: operation.user.as_deref().map(user_id),
            undo_of_tx: operation.undoes.clone(),
            unverified_client_id: operation.client.clone(),
            command_id: Arc::clone(&operation.command),
            lineage: operation.lineage.clone(),
        });
    (Arc::clone(&origin.transaction), provenance)
}

fn user_id(user: &str) -> UserId {
    UserId::from(user)
}
