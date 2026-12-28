//! Undo, history and replay, read from the journal of the node.
//!
//! # The order
//!
//! The row id that [`HistoryReplayProvider`] speaks of is the position of an
//! entry in the order in which this node stored its entries: its own under
//! every root, and those of other nodes. The journal keeps that order, see
//! [`myko_journal::Position`]. Of two entries the one with the greater
//! position is the newer one here. The clock orders nothing. It only answers
//! what the rows were at a time.
//!
//! An undo takes back what its person wrote through this node. What another
//! node wrote later on the same row is a later edit, as a change of anybody
//! else is.
//!
//! # What is durable
//!
//! Every answer is from entries on the disk. A write that was accepted and
//! still waits is in none of them. myko's undo flushes the store before it
//! reads, and refuses when the flush fails, so it never decides without a
//! write it accepted.
//!
//! # When the index is damaged
//!
//! A start checks the whole index file and makes a bad one again before it
//! ends. An index that fails while the store runs is made again on a thread of
//! its own. Until that is done every call says so and answers nothing else.
//! Writes go on.
//!
//! [`HistoryReplayProvider`]: myko::server::HistoryReplayProvider

mod feed;
pub mod index;
mod interrupted;
mod list;
mod provider;

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard,
        RwLockWriteGuard,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use myko::{
    identity::UserId,
    item::{TypeKind, item_origin, type_kind},
    server::{EventRecord, HistoryEntityKey, OperationProvenance},
    stored,
    wire::{MEvent, MEventType},
};
use myko_entry::{
    ChainId, Change, Edit, Operation, Origin, PublicKey, Root, Sequence, Subject, TypeName,
};
use myko_journal::{Journal, Position, Record};
use myko_node::{Build, Shown, shown_by};
use serde_json::{Map, Value};

use self::index::{Index, Source, Taken, View, Whose, change_of, name_of};
use self::interrupted::Interrupted;
pub use self::{
    index::user_of,
    list::{Live, Made},
    provider::Provider,
};
use crate::{
    counts,
    forms::Forms,
    grouped::{Grouped, Stored},
    moves,
    store::LetGo,
};

/// The name of the index file in a data folder.
const INDEX_FILE: &str = "history.redb";

/// The most memory the pages of the index take, in bytes. 64 MiB when unset.
pub const CACHE_ENV: &str = "MYKO_NODE_STORE_HISTORY_CACHE_BYTES";
const CACHE_DEFAULT: usize = 64 << 20;

fn cache() -> Result<usize, String> {
    match std::env::var(CACHE_ENV) {
        Err(std::env::VarError::NotPresent) => Ok(CACHE_DEFAULT),
        text => text
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .ok_or_else(|| format!("{CACHE_ENV} is not a number of bytes")),
    }
}

/// Reads the entries of the journal from the disk.
trait Entries: Send + Sync {
    /// The entry at a position.
    fn at(&self, position: u64) -> Result<Record, String>;
    /// The position of the entry that came first to a number of a chain.
    fn position(&self, chain: &ChainId, number: u64) -> Result<u64, String>;
    /// The key that writes a chain, and the root it sits under. `None` when the
    /// journal has no first entry of it.
    fn opening(&self, chain: &ChainId) -> Result<Option<(PublicKey, Root)>, String>;
    fn close(&self);
}

struct OnDisk<J> {
    journal: Stored<J>,
    /// What the first entry of each chain says. It never changes.
    openings: Mutex<HashMap<ChainId, (PublicKey, Root)>>,
}

impl<J: Journal + Send> Entries for OnDisk<J> {
    fn at(&self, position: u64) -> Result<Record, String> {
        let at = Position::new(position).ok_or("positions start at 1")?;
        self.journal
            .at(at)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("the journal does not give the entry at position {position}"))
    }

    fn position(&self, chain: &ChainId, number: u64) -> Result<u64, String> {
        let at = Sequence::new(number).ok_or("chain numbers start at 1")?;
        self.journal
            .position_at(chain, at)
            .map_err(|error| error.to_string())?
            .map(Position::get)
            .ok_or_else(|| format!("the journal has no position for entry {number} of {chain}"))
    }

    fn opening(&self, chain: &ChainId) -> Result<Option<(PublicKey, Root)>, String> {
        let mut openings = self.openings.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(opening) = openings.get(chain) {
            return Ok(Some(*opening));
        }
        let first = self
            .journal
            .first_of(chain)
            .map_err(|error| error.to_string())?;
        let opening = first.and_then(|first| first.header().opening());
        if let Some(opening) = opening {
            openings.insert(*chain, opening);
        }
        drop(openings);
        Ok(opening)
    }

    fn close(&self) {
        self.journal.close();
    }
}

/// The history of one store: the index, and the journal it points into.
///
/// The node's thread writes the index. Any thread reads it.
pub struct History {
    index: RwLock<Option<Index>>,
    path: PathBuf,
    /// The bytes of page cache of the index.
    cache: usize,
    entries: Box<dyn Entries>,
    /// The chain of the node under its own root, which names the journal.
    id: ChainId,
    /// The key of the node. An entry of another key is another node's.
    key: PublicKey,
    build: Build,
    /// The major this build defines each package at.
    packages: BTreeMap<&'static str, u32>,
    forms: Forms,
    host: Arc<str>,
    counts: counts::Shared,
    state: Mutex<State>,
    interrupted: Interrupted,
    /// Woken when more is in the index, and when the store closes.
    moved: Condvar,
    /// Each is called once the index is there again.
    remade: RwLock<Vec<Box<dyn Fn() + Send + Sync>>>,
    /// Called when the journal does not give an entry it holds.
    unreadable: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct State {
    /// The position of the last entry in the index.
    covered: u64,
    /// The position of the last entry in the journal.
    head: u64,
    /// Why the index does not hold what the journal holds.
    failure: Option<String>,
    /// Makes the index again. `None` when no thread does.
    remaking: Option<JoinHandle<()>>,
    closed: bool,
}

/// What a store knows when it opens its history.
pub struct Opening {
    pub folder: PathBuf,
    pub chain: ChainId,
    pub key: PublicKey,
    pub build: Build,
    pub packages: BTreeMap<&'static str, u32>,
    pub forms: Forms,
    pub host: Arc<str>,
    pub counts: counts::Shared,
}

impl Opening {
    /// Opens the history of what `journal` holds on the disk.
    pub fn open<J: Journal + Send + 'static>(
        self,
        journal: &Grouped<J>,
    ) -> Result<Arc<History>, String> {
        let end = journal.end().map_err(|error| error.to_string())?;
        History::open(self, journal.stored(), end.map_or(0, Position::get))
    }
}

/// Entries read in one step while the index catches up.
const STEP: usize = 2048;

const CLOSED: &str = "the node store is closed, and its history with it";

impl History {
    /// Opens the index beside the journal, and reads into it what the journal
    /// holds up to entry `head` and it does not. An index that is not whole or
    /// not of this journal is made again.
    fn open<J: Journal + Send + 'static>(
        opening: Opening,
        journal: Stored<J>,
        head: u64,
    ) -> Result<Arc<Self>, String> {
        let entries = OnDisk {
            journal,
            openings: Mutex::default(),
        };
        let history = Arc::new(Self {
            index: RwLock::new(None),
            path: opening.folder.join(INDEX_FILE),
            cache: cache()?,
            entries: Box::new(entries),
            id: opening.chain,
            key: opening.key,
            build: opening.build,
            packages: opening.packages,
            forms: opening.forms,
            host: opening.host,
            counts: opening.counts,
            state: Mutex::new(State {
                head,
                ..State::default()
            }),
            moved: Condvar::new(),
            interrupted: Interrupted::until(head),
            remade: RwLock::default(),
            unreadable: OnceLock::new(),
        });
        let (index, failed) = index::guarded(|| history.open_index(head));
        let index = match index {
            Ok(index) => index,
            Err(error) if failed => {
                tracing::warn!(%error, "making the history index again from the journal");
                let (index, failed) = index::guarded(|| history.make_index());
                match index {
                    Ok(index) => index,
                    // The rows are all there, so the store serves them.
                    Err(error) if failed => {
                        history.remake(&error);
                        return Ok(history);
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        *history.index_mut() = Some(index);
        history.lock().covered = head;
        Ok(history)
    }

    /// The index in its file, checked and up to entry `head`.
    fn open_index(&self, head: u64) -> Result<Index, String> {
        let Some(mut index) = Index::open(&self.path, self.cache)? else {
            if head > 0 {
                tracing::info!("making the history index from the journal: there is none");
            }
            return self.make_index();
        };
        if let Some((chain, covered, entry)) = index.head()? {
            let is_ours = chain == self.id.to_string()
                && covered <= head
                && self.record(covered)?.header().id().to_string() == entry;
            if !is_ours {
                return Err(index::fault("it is not of this journal"));
            }
        }
        while self.step(&mut index, head)? {}
        // A crash can come after the journal got the content of an entry and
        // before the index did.
        for step in index.withheld()?.chunks(STEP) {
            let records = step
                .iter()
                .map(|at| Ok((*at, self.record(*at)?)))
                .collect::<Result<Vec<_>, String>>()?;
            self.fill(&mut index, &records)?;
        }
        Ok(index)
    }

    /// A new index of everything the journal holds.
    fn make_index(&self) -> Result<Index, String> {
        let mut index = Index::create(&self.path, self.cache)?;
        loop {
            let (head, closed) = {
                let state = self.lock();
                (state.head, state.closed)
            };
            if closed {
                return Err(CLOSED.to_owned());
            }
            if !self.step(&mut index, head)? {
                return Ok(index);
            }
        }
    }

    /// Reads into `index` some of what it lacks up to entry `head`. Returns
    /// whether it lacked anything.
    fn step(&self, index: &mut Index, head: u64) -> Result<bool, String> {
        let covered = index.head()?.map_or(0, |(_, covered, _)| covered);
        let records = (covered.saturating_add(1)..=head)
            .take(STEP)
            .map(|number| Ok((number, self.record(number)?)))
            .collect::<Result<Vec<_>, String>>()?;
        self.take(index, &records)?;
        Ok(!records.is_empty())
    }

    /// Puts `records` into `index`, each with its position.
    fn take(&self, index: &mut Index, records: &[(u64, Record)]) -> Result<(), String> {
        index.take(&self.id, &self.taken(records)?, &|chain, number| {
            self.entries.position(chain, number)
        })
    }

    /// Puts the content of `records` into `index`, which has them without it.
    fn fill(&self, index: &mut Index, records: &[(u64, Record)]) -> Result<(), String> {
        index.fill(&self.taken(records)?, &|chain, number| {
            self.entries.position(chain, number)
        })
    }

    fn taken<'r>(&self, records: &'r [(u64, Record)]) -> Result<Vec<Taken<'r>>, String> {
        let private = self.counts.read().private();
        records
            .iter()
            .map(|(at, record)| {
                let opening = self.entries.opening(&record.header().chain())?;
                Ok(Taken {
                    at: *at,
                    // The node writes no chain without a first entry.
                    root: opening.map_or(private, |(_, root)| root),
                    is_own: opening.is_some_and(|(key, _)| key == self.key),
                    key: opening.map(|(key, _)| key),
                    record,
                })
            })
            .collect()
    }

    /// The root that the chain of `record` sits under.
    fn root_of(&self, record: &Record) -> Result<Root, String> {
        let chain = record.header().chain();
        let opening = self.entries.opening(&chain)?;
        opening
            .map(|(_, root)| root)
            .ok_or_else(|| format!("the journal does not give the first entry of {chain}"))
    }

    fn private(&self) -> Root {
        self.counts.read().private()
    }

    /// The root that a row is under. `name` is the name of its type outside the
    /// index.
    fn home_of(&self, name: &str, id: &str) -> Root {
        let earlier = name
            .split_once('/')
            .and_then(|(package, name)| moves::now(package, name));
        let now = earlier.map_or(name, |(_, now)| now);
        let counts = self.counts.read();
        let home = counts.home(&(now.into(), id.into()));
        let home = home.unwrap_or_else(|| counts.private());
        drop(counts);
        home
    }

    /// Has the index made again on a thread of its own, unless one does. Every
    /// call refuses until it is there.
    fn remake(self: &Arc<Self>, why: &str) {
        let mut state = self.lock();
        if state.closed || state.remaking.is_some() {
            return;
        }
        tracing::error!(
            error = why,
            "making the history index again from the journal"
        );
        state.failure = Some(format!("its index is made again: {why}"));
        let history = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("myko-node-index".to_owned())
            .spawn(move || history.make_again());
        match spawned {
            Ok(thread) => state.remaking = Some(thread),
            Err(error) => {
                tracing::error!(%error, "no thread makes the history index again");
            }
        }
    }

    fn make_again(&self) {
        // A damaged file can make redb panic as it is closed.
        let old = self.index_mut().take();
        drop(index::guarded(|| {
            drop(old);
            Ok(())
        }));
        loop {
            let started = Instant::now();
            // Nobody else would begin again if this thread ended.
            let (made, _) =
                index::guarded(|| self.make_index().and_then(|index| self.put_in_place(index)));
            match made {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => {
                    // It takes at most a tenth of a processor while it cannot.
                    let rest = started
                        .elapsed()
                        .saturating_mul(10)
                        .max(Duration::from_secs(1));
                    let mut state = self.lock();
                    if state.closed {
                        return;
                    }
                    tracing::error!(%error, retry_in = ?rest, "the history index was not made");
                    state.failure = Some(error);
                    drop(
                        self.moved
                            .wait_timeout_while(state, rest, |state| !state.closed)
                            .unwrap_or_else(PoisonError::into_inner),
                    );
                }
            }
            if self.lock().closed {
                return;
            }
        }
        tracing::info!("the history index is there again");
        self.moved.notify_all();
        let remade = self.remade.read().unwrap_or_else(PoisonError::into_inner);
        remade.iter().for_each(|remade| remade());
        drop(remade);
    }

    /// Puts a new index in use, once it holds everything that is stored. While
    /// it is not in use, the store only says how far the journal is.
    fn put_in_place(&self, mut index: Index) -> Result<bool, String> {
        loop {
            let mut state = self.lock();
            if state.closed {
                return Ok(false);
            }
            let head = state.head;
            let covered = index.head()?.map_or(0, |(_, covered, _)| covered);
            if covered == head {
                *self.index_mut() = Some(index);
                state.covered = head;
                state.failure = None;
                state.remaking = None;
                return Ok(true);
            }
            drop(state);
            self.step(&mut index, head)?;
        }
    }

    /// Calls `then` each time the journal does not give an entry it holds.
    pub(crate) fn when_unreadable(&self, then: impl Fn() + Send + Sync + 'static) {
        drop(self.unreadable.set(Box::new(then)));
    }

    /// The entry at position `number`.
    fn record(&self, number: u64) -> Result<Record, String> {
        self.entries.at(number).inspect_err(|_| {
            if let Some(unreadable) = self.unreadable.get() {
                unreadable();
            }
        })
    }

    /// Calls `then` each time the index was made again while the store runs.
    pub(crate) fn when_remade(&self, then: impl Fn() + Send + Sync + 'static) {
        let mut remade = self.remade.write().unwrap_or_else(PoisonError::into_inner);
        remade.push(Box::new(then));
    }

    /// Runs `read`. When the index fails in it, nothing it found is trusted,
    /// and the index is made again.
    fn checked<T>(self: &Arc<Self>, read: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let (found, failed) = index::guarded(read);
        if !failed {
            return found;
        }
        let why = found
            .err()
            .unwrap_or_else(|| "a read of it failed".to_owned());
        self.remake(&why);
        Err(format!("history is not available: {why}"))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn index(&self) -> RwLockReadGuard<'_, Option<Index>> {
        self.index.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn index_mut(&self) -> RwLockWriteGuard<'_, Option<Index>> {
        self.index.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes in `records`, which the journal has just stored, each with its
    /// position. When the index cannot, it is made again.
    ///
    /// A commit can hold an entry twice, and one that has its position from
    /// before, on another shelf or with the content that it came without.
    pub(crate) fn stored(self: &Arc<Self>, records: Vec<(Position, Record)>) {
        let next = {
            let state = self.lock();
            state.head.saturating_add(1)
        };
        let records: BTreeMap<u64, Record> = records
            .into_iter()
            .map(|(at, record)| (at.get(), record))
            .collect();
        let (records, again): (Vec<_>, Vec<_>) =
            records.into_iter().partition(|(at, _)| *at >= next);
        let head = records
            .last()
            .map_or_else(|| next.saturating_sub(1), |(at, _)| *at);
        let covered = {
            let mut state = self.lock();
            state.head = head;
            if state.failure.is_some() {
                return;
            }
            state.covered
        };
        let (taken, _) = index::guarded(|| {
            let follow = (covered.saturating_add(1)..).zip(&records);
            if covered.saturating_add(1) != next || follow.clone().any(|(at, (is, _))| at != *is) {
                return Err(index::fault(format!("it ends at entry {covered}")));
            }
            let mut guard = self.index_mut();
            let index = guard.as_mut().ok_or(CLOSED)?;
            self.fill(index, &again)?;
            let taken = self.take(index, &records);
            drop(guard);
            taken
        });
        match taken {
            Ok(()) => self.lock().covered = head,
            Err(error) => self.remake(&error),
        }
        self.moved.notify_all();
    }

    /// Whether an entry says that the transaction `transaction` of `user` is
    /// at its end. `None` when no change of it is stored.
    pub(crate) fn is_ended(
        self: &Arc<Self>,
        transaction: &str,
        user: &str,
    ) -> Result<Option<bool>, String> {
        let whose = Whose { transaction, user };
        let found = self.checked(|| self.view()?.transaction(whose))?;
        Ok(found.map(|(_, end)| end.is_some()))
    }

    /// Who made the last change of a row, with the empty name for no user.
    /// `None` when nobody changed it.
    pub(crate) fn last_writer(
        self: &Arc<Self>,
        ty: &str,
        id: &str,
    ) -> Result<Option<String>, String> {
        self.checked(|| {
            let last = self.view()?.newest(ty, id, u64::MAX)?;
            Ok(last.map(|place| place.user))
        })
    }

    /// Has every later call refuse with `why`.
    pub(crate) fn stop(&self, why: &str) {
        self.lock().failure = Some(why.to_owned());
    }

    /// Flushes the index and lets go of both files. Says what it is done with
    /// as it goes, because a disk can hang in each.
    pub(crate) fn close(&self, done: impl Fn(LetGo)) {
        let remaking = {
            let mut state = self.lock();
            state.closed = true;
            state.remaking.take()
        };
        self.moved.notify_all();
        if let Some(thread) = remaking {
            drop(thread.join());
        }
        done(LetGo::Remake);
        let index = self.index_mut().take();
        let (flushed, _) = index::guarded(|| index.map_or(Ok(()), |mut index| index.flush()));
        if let Err(error) = flushed {
            tracing::warn!(%error, "the next open reads part of the history index again");
        }
        done(LetGo::Index);
        self.entries.close();
        done(LetGo::Journal);
    }

    fn view(&self) -> Result<View, String> {
        if let Some(failure) = &self.lock().failure {
            return Err(format!("history is not available: {failure}"));
        }
        let index = self.index();
        index.as_ref().ok_or(CLOSED)?.view(&self.counts)
    }

    /// One consistent read of the history. Use it inside [`Self::checked`].
    fn read(&self) -> Result<Reading<'_>, String> {
        Ok(self.reading(self.view()?))
    }

    fn reading(&self, view: View) -> Reading<'_> {
        Reading {
            history: self,
            view,
            changes: HashMap::new(),
            is_cut_off: Cell::new(false),
        }
    }
}

/// A row from under an earlier name of its type, and the name it has now.
type Earlier = (&'static str, Map<String, Value>);

/// A field, the major its value is in, and the value.
type Written = (String, u32, Vec<u8>);

/// The history as one commit left it. It keeps the entries it has read.
struct Reading<'h> {
    history: &'h History,
    view: View,
    changes: HashMap<u64, Arc<Change>>,
    /// Whether the journal did not give an entry. An error is then not about
    /// what the entries say.
    is_cut_off: Cell<bool>,
}

/// One change as the server's events have it.
struct Event {
    number: u64,
    time: u64,
    record: EventRecord,
}

impl Reading<'_> {
    fn record(&self, number: u64) -> Result<Record, String> {
        let record = self.history.record(number);
        self.is_cut_off
            .set(self.is_cut_off.get() || record.is_err());
        record
    }

    fn change(&mut self, number: u64) -> Result<Arc<Change>, String> {
        if let Some(change) = self.changes.get(&number) {
            return Ok(Arc::clone(change));
        }
        let record = self.record(number)?;
        let change: Arc<Change> = change_of(&record)
            .ok_or_else(|| format!("entry {number} is not a change"))?
            .into();
        self.changes.insert(number, Arc::clone(&change));
        Ok(change)
    }

    /// The type `name` at the level that the row `id` of it is at.
    fn ty(&self, name: &str, id: &str) -> Result<TypeName, String> {
        let origin = item_origin(name).ok_or_else(|| {
            let now = name
                .split_once('/')
                .and_then(|(package, name)| moves::now(package, name));
            now.map_or_else(
                || format!("this build does not define the type {name}"),
                |(package, now)| {
                    format!(
                        "{name} is {package}/{now} now, and a change from before that cannot be \
                         undone"
                    )
                },
            )
        })?;
        let root = self.history.home_of(name, id);
        let level = self.view.majors(&root, origin.package)?.pop_last();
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
    /// `None` when a major since then removed the field.
    fn value(
        &self,
        from: u32,
        to: &TypeName,
        field: &str,
        value: &[u8],
    ) -> Result<Option<Value>, String> {
        let bytes = if from == to.major {
            Some(value.to_vec())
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
        bytes
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()
            .map_err(|error| format!("field {field} of {to} is not JSON: {error}"))
    }

    /// Each field that a row under `ty` had at entry `until`, with the value
    /// and the major it is in. `ty` is at the level of its package there.
    fn values(&mut self, ty: &TypeName, id: &str, until: u64) -> Result<Vec<Written>, String> {
        let mut values = Vec::new();
        let root = self.history.home_of(&name_of(ty), id);
        let source = self
            .view
            .source(&root, (&ty.package, &ty.name), id, until)?;
        match source {
            Source::Fields(fields) => {
                for (field, number) in fields {
                    let change = self.change(number)?;
                    let value = match &change.edit {
                        Edit::Fields(edits) => edits
                            .edits()
                            .iter()
                            .find(|edit| *edit.field == *field)
                            .and_then(|edit| edit.value.as_ref()),
                        Edit::Remove(_) => None,
                    }
                    .ok_or_else(|| format!("entry {number} does not set {field}"))?;
                    values.push((field, change.ty.major, value.as_bytes().to_vec()));
                }
            }
            Source::All(numbers) => {
                let records = numbers
                    .into_iter()
                    .map(|number| self.record(number))
                    .collect::<Result<Vec<_>, _>>()?;
                let subject = Subject::Entity(id.into());
                let majors = self.view.majors(&root, &ty.package)?.into_keys().collect();
                for (field, shown) in shown_by(root, ty, &subject, &records, ty.major, &majors) {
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
                    values.push((field.into(), major, value));
                }
            }
        }
        Ok(values)
    }

    /// Why this build does not read exactly what a row had at entry `until`.
    /// `None` when it does, or when the store has no note of its form.
    fn misread(
        &mut self,
        ty: &TypeName,
        id: &str,
        until: u64,
        values: &[Written],
    ) -> Result<Option<String>, String> {
        let (package, name) = (&*ty.package, &*ty.name);
        if values.is_empty() || !self.history.forms.has_others(package, name) {
            return Ok(None);
        }
        let mut writers = Vec::new();
        self.view
            .writers((package, name), id, until, |number, migrated| {
                writers.push((number, migrated));
                Ok(migrated)
            })?;
        let root = self.history.home_of(&name_of(ty), id);
        let majors = self.view.majors(&root, package)?;
        let mut last = None;
        for (number, migrated) in writers {
            let major = self.change(number)?.ty.major;
            // What a migration wrote counts once its level is decided.
            if !migrated || majors.contains_key(&major) {
                last = Some((number, major));
                break;
            }
        }
        let Some((number, major)) = last else {
            return Ok(None);
        };
        let mut row = Map::new();
        for (field, _, value) in values {
            // One that is no JSON is said to be so where it is read.
            if let Ok(value) = serde_json::from_slice(value) {
                row.insert(field.clone(), value);
            }
        }
        let forms = &self.history.forms;
        Ok(forms.misread((package, name), (number, major), &row))
    }

    /// As [`Self::misread`], for a row under `name`. `ty` is the type of that
    /// name here, if there is one.
    fn is_of_another_form(
        &mut self,
        ty: Option<&TypeName>,
        name: &str,
        id: &str,
        until: u64,
    ) -> Result<bool, String> {
        let earlier = name.split_once('/');
        let ty = match (ty, earlier) {
            (Some(ty), _) => ty.clone(),
            (None, Some((package, plain))) if self.history.forms.has_others(package, plain) => {
                self.earlier_type((name, id), (package, plain), until)?
            }
            _ => return Ok(false),
        };
        if !self.history.forms.has_others(&ty.package, &ty.name) {
            return Ok(false);
        }
        let values = self.values(&ty, id, until)?;
        Ok(self.misread(&ty, id, until, &values)?.is_some())
    }

    /// The type `package` and `plain` at the level that a row of it had at entry
    /// `until`.
    fn earlier_type(
        &self,
        (name, id): (&str, &str),
        (package, plain): (&str, &str),
        until: u64,
    ) -> Result<TypeName, String> {
        let root = self.history.home_of(name, id);
        let majors = self.view.majors(&root, package)?;
        let level = majors
            .iter()
            .filter(|(_, by)| **by <= until)
            .map(|(major, _)| *major);
        Ok(TypeName::new(
            package,
            plain,
            level.max().unwrap_or_default(),
        ))
    }

    /// The row as it was at entry `until`. `None` when it was not there.
    fn row(
        &mut self,
        ty: &TypeName,
        id: &str,
        until: u64,
    ) -> Result<Option<Map<String, Value>>, String> {
        let values = self.values(ty, id, until)?;
        if let Some(why) = self.misread(ty, id, until, &values)? {
            return Err(format!(
                "{} {id} had another form at entry {until}, which this build does not read \
                 exactly: {why}",
                ty.name
            ));
        }
        let mut row = Map::new();
        for (field, major, value) in values {
            if let Some(value) = self.value(major, ty, &field, &value)? {
                row.insert(field, value);
            }
        }
        Ok((!row.is_empty()).then_some(row))
    }

    /// The row that was under an earlier name of its type at entry `until`, as
    /// the type has it now, and the name of that. `None` when no type was
    /// `name`, or the row was not there.
    fn earlier_row(&mut self, name: &str, id: &str, until: u64) -> Result<Option<Earlier>, String> {
        let Some((package, plain)) = name.split_once('/') else {
            return Ok(None);
        };
        let taken =
            stored::sources().find(|(_, source)| source.package == package && source.name == plain);
        let Some((linked, source)) =
            taken.and_then(|(package, source)| Some((stored::linked().get(package)?, source)))
        else {
            return Ok(None);
        };
        let ty = self.earlier_type((name, id), (package, plain), until)?;
        let mut row = Map::new();
        let values = self.values(&ty, id, until)?;
        if let Some(why) = self.misread(&ty, id, until, &values)? {
            return Err(format!("{name} {id} had another form: {why}"));
        }
        for (field, major, value) in values {
            if let Some(value) = linked.bring(&source, major, &field, &value)? {
                let value = serde_json::from_slice(&value)
                    .map_err(|error| format!("field {field} of {ty} is not JSON: {error}"))?;
                row.insert(field, value);
            }
        }
        Ok((!row.is_empty()).then_some((source.now, row)))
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
        if change.ty.name != ty.name
            || change.ty.package != ty.package
            || !matches!(&change.subject, Subject::Entity(held) if **held == *id)
        {
            return Err(index::fault(format!("entry {number} is not of {ty} {id}")));
        }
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

    /// When this build cannot read some changes of `package` under `root`: the
    /// last entry that they come before.
    ///
    /// A level's rewrite leaves the older values in the chain, and only their
    /// reader brings them to the new major. A build that no longer has the
    /// reader offers no undo of what came before the rewrite.
    fn unread(&self, root: &Root, package: &str) -> Result<Option<u64>, String> {
        let majors = self.view.majors(root, package)?;
        let (Some(level), Some(reads)) = (
            majors.keys().next_back(),
            self.history.packages.get(package),
        ) else {
            return Ok(None);
        };
        if level != reads {
            return Ok(Some(u64::MAX));
        }
        let mut unread = None;
        for (from, to) in majors.keys().zip(majors.keys().skip(1)) {
            if (*from..*to).any(|major| !self.history.build.upgrades(package, major)) {
                unread = majors.get(to).copied();
            }
        }
        Ok(unread)
    }

    /// `None` for a type that this program does not have.
    fn of_type(&self, ty: &str) -> Result<Option<OfType>, String> {
        let Some(package) = item_origin(ty).map(|origin| origin.package) else {
            return Ok(None);
        };
        let unread = match type_kind(ty) {
            TypeKind::Shared(_) => Unread::ByRoot,
            TypeKind::Local | TypeKind::Transient => {
                let private = self.history.counts.read().private();
                Unread::OfAll(self.unread(&private, package)?)
            }
        };
        Ok(Some(OfType {
            package,
            unread,
            has_others: self.history.forms.has_others(package, ty),
        }))
    }

    /// What `user` can undo and this build can read, the newest first,
    /// starting below `before`. It stops when `each` says so.
    fn open(
        &self,
        user: &str,
        before: u64,
        mut each: impl FnMut(u64, Whose<'_>) -> Result<bool, String>,
    ) -> Result<(), String> {
        let mut unread: HashMap<(Root, &str), Option<u64>> = HashMap::new();
        // NOTE(ts): a person can have changed thousands of rows in one go, and a
        // page reads all of them. So what is the same for a whole type is asked
        // once.
        let mut types: HashMap<String, Option<OfType>> = HashMap::new();
        self.view.open(user, before, |first, transaction| {
            let whose = Whose { transaction, user };
            let mut of_other_forms = Vec::new();
            let parts = self.view.parts(whose)?;
            if parts.is_empty() {
                // Nothing of it changes a row here any more.
                return Ok(true);
            }
            for (number, ty, id) in parts {
                let of_type = if let Some(known) = types.get(&ty) {
                    *known
                } else {
                    let of_type = self.of_type(&ty)?;
                    *types.entry(ty.clone()).or_insert(of_type)
                };
                let Some(of_type) = of_type else {
                    return Ok(true);
                };
                let before = match of_type.unread {
                    Unread::OfAll(before) => before,
                    Unread::ByRoot => {
                        let root = self.history.home_of(&ty, &id);
                        let package = of_type.package;
                        if let Some(before) = unread.get(&(root, package)) {
                            *before
                        } else {
                            let before = self.unread(&root, package)?;
                            *unread.entry((root, package)).or_insert(before)
                        }
                    }
                };
                if before.is_some_and(|before| first <= before) {
                    return Ok(true);
                }
                if of_type.has_others {
                    of_other_forms.push((number, ty, id));
                }
            }
            if !of_other_forms.is_empty() && !self.history.read()?.reads(of_other_forms)? {
                return Ok(true);
            }
            each(first, whose)
        })
    }

    /// Whether this build reads exactly each of these rows as it was before
    /// the change and after it. What it does not read, an undo cannot put back.
    fn reads(&mut self, changes: Vec<(u64, String, String)>) -> Result<bool, String> {
        for (number, name, id) in changes {
            let ty = self.ty(&name, &id)?;
            for until in [number.saturating_sub(1), number] {
                let values = self.values(&ty, &id, until)?;
                if self.misread(&ty, &id, until, &values)?.is_some() {
                    return Ok(false);
                }
            }
            self.forget();
        }
        Ok(true)
    }

    /// Forgets the entries read so far, so a long read holds few of them.
    fn forget(&mut self) {
        self.changes.clear();
    }
}

/// What a page of transactions asks of each row, as far as its type tells.
#[derive(Clone, Copy)]
struct OfType {
    package: &'static str,
    unread: Unread,
    /// See [`Forms::has_others`].
    has_others: bool,
}

/// Up to which entry this build cannot read the changes of a type, see
/// [`Reading::unread`].
#[derive(Clone, Copy)]
enum Unread {
    /// Every row of the type is under the private root.
    OfAll(Option<u64>),
    /// It depends on the root of each row.
    ByRoot,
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
