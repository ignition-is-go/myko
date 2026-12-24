//! The store: a node on its own thread, and the persister that feeds it.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    num::NonZeroU64,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use myko::{
    item::{item_origin, item_origin_conflicts},
    server::{DurableStore, LogLoad, NotLoaded, PersistError, PersistHealth, Persister},
    wire::{MEvent, MEventType},
};
use myko_entry::{
    Authority, ChainHead, ChainId, Delivery, EntryId, FoundPrincipal, Keypair, Member, Millis,
    NodeId, NodeList, PrincipalId, PublicKey, Roles, Root, Sequence, Signs, Subject, TypeName,
    WallTime,
};
use myko_journal::{Journal, JournalError, Shelf};
use myko_journal_redb::RedbJournal;
use myko_node::{Clock, Draft, Entropy, Env, Identity, Node, WriteError};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    folder::{Born, DataFolder, StartError},
    grouped::{Grouped, Reopen},
    rows::Row,
};

/// How long a flush and a close wait for the disk, in seconds. 0 waits
/// without limit.
pub const FLUSH_TIMEOUT_ENV: &str = "MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS";
const FLUSH_LIMIT_DEFAULT: Duration = Duration::from_secs(10);

/// How many writes may wait for the disk before [`Persister::persist`]
/// blocks until the store catches up. 0 or unset sets no limit.
pub const MAX_PENDING_ENV: &str = "MYKO_NODE_STORE_MAX_PENDING";

/// How long the store waits between tries to reach a disk that failed, in
/// milliseconds. It must be 1 or more, and is 1000 when unset. The number of
/// tries has no limit.
pub const RETRY_DELAY_ENV: &str = "MYKO_NODE_STORE_RETRY_DELAY_MS";
const RETRY_DELAY_DEFAULT: Duration = Duration::from_secs(1);

/// How a store is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreOptions {
    /// Writes that may wait for the disk before a write blocks. `None` sets
    /// no limit. There is no default number.
    pub max_pending: Option<NonZeroU64>,
    /// The wait between tries to reach a disk that failed.
    pub retry_delay: Duration,
    /// How long a flush and a close wait for the disk. `None` sets no limit.
    pub flush_limit: Option<Duration>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            max_pending: None,
            retry_delay: RETRY_DELAY_DEFAULT,
            flush_limit: Some(FLUSH_LIMIT_DEFAULT),
        }
    }
}

impl StoreOptions {
    /// The options [`MAX_PENDING_ENV`], [`RETRY_DELAY_ENV`] and
    /// [`FLUSH_TIMEOUT_ENV`] state.
    ///
    /// # Errors
    ///
    /// Refuses a value that is not a number each variable allows.
    pub fn from_env() -> Result<Self, StartError> {
        let max_pending = number(MAX_PENDING_ENV)
            .map_err(|()| {
                StartError::Option(format!(
                    "{MAX_PENDING_ENV} must be a non-negative integer number of writes (0 sets no \
                     limit)"
                ))
            })?
            .and_then(NonZeroU64::new);
        let retry_delay = match number(RETRY_DELAY_ENV) {
            Ok(None) => RETRY_DELAY_DEFAULT,
            Ok(Some(millis)) if millis > 0 => Duration::from_millis(millis),
            _ => {
                return Err(StartError::Option(format!(
                    "{RETRY_DELAY_ENV} must be a positive integer number of milliseconds"
                )));
            }
        };
        Ok(Self {
            max_pending,
            retry_delay,
            flush_limit: flush_limit()?,
        })
    }
}

/// The number `name` holds, when it is set.
fn number(name: &str) -> Result<Option<u64>, ()> {
    match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(()),
        Ok(text) => text.trim().parse().map(Some).map_err(|_| ()),
    }
}

type Answer = Result<(), String>;

enum Request {
    Write(MEvent),
    /// Answered once everything sent before it is durable.
    Barrier(flume::Sender<Answer>),
    Status(flume::Sender<Status>),
    Stop(flume::Sender<Answer>),
}

/// Where the node's chain stands, and what the store has done since it
/// opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The newest entry of the node's chain, whether or not it is on the
    /// disk yet.
    pub head: Option<ChainHead>,
    /// Entries written. A write that changed nothing wrote none.
    pub entries: u64,
    /// Commits that reached the disk. Each covers every entry that waited.
    pub commits: u64,
    /// Time spent comparing, signing and checking entries.
    pub writing: Duration,
    /// Time spent waiting for the disk.
    pub committing: Duration,
    /// Writes handed over and not yet on the disk.
    pub pending: u64,
    /// Why the store cannot reach the disk. While this is set, writes wait
    /// in memory and the store keeps trying. `None` while it works.
    pub failure: Option<String>,
    /// Rows left in the journal because this server registers no such type,
    /// by type. Empty until a server has loaded the rows.
    pub unregistered: BTreeMap<String, u64>,
    /// Rows left in the journal because they do not decode as their type, by
    /// type. Empty until a server has loaded the rows.
    pub undecodable: BTreeMap<String, u64>,
    /// Rows that hold a collision, by type, as the last load found them.
    /// Empty until a server has loaded the rows.
    pub collisions: BTreeMap<String, u64>,
}

/// A server's durable store, kept as a node.
///
/// The node has one key and one journal, and lives on a thread of its own.
/// Each durable write of the server becomes one signed entry in the node's
/// chain, holding only the fields that changed. A write that changes nothing
/// makes no entry.
///
/// A write is handed to the node's thread and returns. The thread takes
/// everything that waits and makes it durable in one flush. [`Self::flush`]
/// returns once everything written before it is on the disk.
///
/// # An answered command may not be durable yet
///
/// A command is answered when its writes are handed over, before their
/// commit. The server's Postgres persister does the same: its `persist`
/// returns once the event is queued for its own thread. So a commit can fail
/// after a command was answered Ok, and a process killed in between loses the
/// write. An application that needs certainty calls [`Self::flush`] and
/// answers after it.
///
/// # When the disk fails
///
/// The store goes on accepting writes, keeps them in order, and tries again
/// by itself every [`StoreOptions::retry_delay`] until the journal takes
/// them. Each try opens the journal again, because redb refuses every call
/// after one failure until it is reopened. The server's Postgres persister
/// does the same while its database is away. So the rows a server shows are
/// the rows a restart finds once the disk is back. A process killed before
/// that loses them.
///
/// The failure shows in [`Status::failure`] and in the persister's health,
/// which the server's `GetPersistHealth` report reads: it is not healthy, and
/// names the last error and the writes that wait. A flush tries at once.
///
/// A store with [`StoreOptions::max_pending`] refuses a write at the limit
/// while the disk fails, and blocks it there while the disk is only slow. The
/// server has shown a refused row by then, and a restart does not find it.
///
/// # Stopping
///
/// A server that runs on the store closes it when it stops. Any other holder
/// calls [`Self::close`] before the process ends. Dropping the store does the
/// same, and can only log an error. A process that exits without either, for
/// example by `std::process::exit` or while something still holds the store,
/// loses the writes that no commit had reached.
pub struct NodeStore {
    persister: Arc<NodePersister>,
    node: NodeId,
    owner: PrincipalId,
    chain: ChainId,
    host_id: Uuid,
    /// The rows the node showed at open, until a server takes them.
    held: Mutex<Option<Vec<Held>>>,
    left: Mutex<Left>,
    life: Mutex<Life>,
    folder: DataFolder,
}

/// One row the journal holds changes of.
struct Held {
    ty: TypeName,
    id: Arc<str>,
    /// `None` when no field shows a value.
    row: Option<Result<MEvent, String>>,
    collided: Vec<String>,
}

/// Rows a load left in the journal, by type.
#[derive(Default)]
struct Left {
    unregistered: BTreeMap<String, u64>,
    undecodable: BTreeMap<String, u64>,
    collisions: BTreeMap<String, u64>,
}

enum Life {
    Running(JoinHandle<()>),
    /// What the close returned.
    Closed(Answer),
}

struct NodePersister {
    requests: flume::Sender<Request>,
    health: Arc<PersistHealth>,
    flush_limit: Option<Duration>,
    gate: Arc<Gate>,
    max_pending: Option<NonZeroU64>,
}

/// What the persister and the node's thread share about the disk.
#[derive(Default)]
struct Gate {
    /// Set as a close begins, before it waits for the lock, so writers that
    /// keep taking the lock cannot hold the close off.
    closing: AtomicBool,
    state: Mutex<GateState>,
    moved: Condvar,
}

#[derive(Default)]
struct GateState {
    /// Writes handed over and not yet on the disk.
    pending: u64,
    /// Why the store cannot reach the disk, until it does.
    failure: Option<String>,
    /// Why nothing more is taken in. Requests are sent under this lock, so
    /// none is ever sent after this is set.
    closed: Option<&'static str>,
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lock, for a caller that wants to hand something over.
    fn enter(&self) -> Result<MutexGuard<'_, GateState>, String> {
        if self.closing.load(Ordering::Acquire) {
            return Err(CLOSED.to_owned());
        }
        Ok(self.lock())
    }

    fn committed(&self, writes: u64) {
        let mut state = self.lock();
        state.pending = state.pending.saturating_sub(writes);
        drop(state);
        self.moved.notify_all();
    }

    fn recovered(&self) {
        self.lock().failure = None;
        self.moved.notify_all();
    }

    fn failed(&self, error: String) {
        self.lock().failure = Some(error);
        self.moved.notify_all();
    }

    fn close(&self, why: &'static str) {
        self.lock().closed.get_or_insert(why);
        self.moved.notify_all();
    }
}

/// Ends the intake when the node's thread ends, however it ends, and drops
/// what still waits, so no caller waits for an answer that cannot come.
struct Intake {
    gate: Arc<Gate>,
    waiting: flume::Receiver<Request>,
}

impl Drop for Intake {
    fn drop(&mut self) {
        self.gate.close(STOPPED);
        self.waiting.drain();
    }
}

/// What the node's thread reports once it is open.
struct Report {
    /// The node the journal names.
    node: NodeId,
    key: PublicKey,
    owner: PrincipalId,
    chain: ChainId,
    /// Whether the key file already records the chain.
    marked: bool,
    rows: Vec<Found>,
}

/// One row as the node shows it.
struct Found {
    ty: TypeName,
    id: Arc<str>,
    row: Option<Result<Value, String>>,
    collided: Vec<String>,
}

impl NodeStore {
    /// Opens the node whose data folder is `path`, on the redb journal in
    /// that folder, with the options the environment states. The folder is
    /// made at the first start.
    ///
    /// # Errors
    ///
    /// Returns an error if another process holds the folder, if the key file
    /// and the journal do not belong together, or if the journal cannot be
    /// read into rows.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StartError> {
        Self::open_with(path, StoreOptions::from_env()?)
    }

    /// As [`Self::open`], with `options`.
    ///
    /// # Errors
    ///
    /// See [`Self::open`].
    pub fn open_with(path: impl Into<PathBuf>, options: StoreOptions) -> Result<Self, StartError> {
        let folder = DataFolder::open(path)?;
        let path = folder.journal_file();
        let open = |path: &PathBuf| RedbJournal::open(path, myko_journal_redb::Options::default());
        let journal = open(&path).map_err(|error| StartError::JournalOpen {
            path: path.clone(),
            error,
        })?;
        let reopen = move || {
            // An open makes a journal where none is. This one was there.
            match path.try_exists() {
                Ok(true) => open(&path).map_err(|error| JournalError(error.to_string())),
                Ok(false) => Err(JournalError(format!("{} is gone", path.display()))),
                Err(error) => Err(JournalError(error.to_string())),
            }
        };
        Self::start_reopening(folder, journal, options, Box::new(reopen))
    }

    /// Starts the node of `folder` on `journal`.
    ///
    /// At the first start the node writes its first entry, which founds the
    /// one owner every row sits under and names the node's key, flushes it,
    /// and then marks the key file with that entry's chain. At every start
    /// after that the key file names the chain, and the journal must hold
    /// it, opened by the key.
    ///
    /// # Errors
    ///
    /// See [`Self::open`].
    pub fn start<J: Journal + Send + 'static>(
        folder: DataFolder,
        journal: J,
        options: StoreOptions,
    ) -> Result<Self, StartError> {
        Self::start_until(folder, Grouped::new(journal), options, Step::Marked)
    }

    /// As [`Self::start`], with a way to open the journal again. The store
    /// uses it before each try to reach a disk that failed.
    ///
    /// # Errors
    ///
    /// See [`Self::open`].
    pub fn start_reopening<J: Journal + Send + 'static>(
        folder: DataFolder,
        journal: J,
        options: StoreOptions,
        reopen: Reopen<J>,
    ) -> Result<Self, StartError> {
        let journal = Grouped::reopening(journal, reopen);
        Self::start_until(folder, journal, options, Step::Marked)
    }

    fn start_until<J: Journal + Send + 'static>(
        folder: DataFolder,
        journal: Grouped<J>,
        options: StoreOptions,
        until: Step,
    ) -> Result<Self, StartError> {
        if let Some((name, packages)) = item_origin_conflicts().into_iter().next() {
            return Err(StartError::TypeDefinedTwice {
                name: name.to_owned(),
                packages,
            });
        }
        let (key, born) = folder.identity(&journal)?;
        let mut seed = [0_u8; 32];
        getrandom::fill(&mut seed).map_err(|error| StartError::NoEntropy(error.to_string()))?;

        let health = Arc::new(PersistHealth::default());
        let gate = Arc::new(Gate::default());
        let (requests, waiting) = flume::unbounded();
        let intake = Intake {
            gate: Arc::clone(&gate),
            waiting,
        };
        let (opened, open) = flume::bounded(1);
        let worker_health = Arc::clone(&health);
        let worker = std::thread::Builder::new()
            .name("myko-node-store".to_owned())
            .spawn(move || {
                // NOTE(ts): the node is built here because its clock and
                // random source need not be `Send`. It never leaves this
                // thread.
                let retry_delay = options.retry_delay;
                let gate = Arc::clone(&intake.gate);
                match Worker::open(
                    journal,
                    key,
                    born,
                    seed,
                    worker_health,
                    gate,
                    retry_delay,
                    until,
                ) {
                    Ok((worker, report)) => {
                        if opened.send(Ok(report)).is_ok() {
                            worker.run(&intake.waiting);
                        }
                    }
                    Err(error) => drop(opened.send(Err(error))),
                }
            })
            .map_err(|error| StartError::Thread(error.to_string()))?;
        let report = open
            .recv()
            .map_err(|_| StartError::Thread("it stopped before the node opened".to_owned()))??;
        if !report.marked && until == Step::Marked {
            folder.mark(&report.key, report.chain)?;
        }

        let node = report.node;
        let host_id = host_id_of(&node);
        let source = host_id.to_string();
        let held = report
            .rows
            .into_iter()
            .map(|found| Held {
                row: found
                    .row
                    .map(|row| row.map(|row| MEvent::set_from_value(&found.ty.name, row, &source))),
                ty: found.ty,
                id: found.id,
                collided: found.collided,
            })
            .collect();
        tracing::info!(
            node = %node,
            host_id = %host_id,
            owner = %report.owner,
            folder = %folder.path().display(),
            "node store open"
        );
        Ok(Self {
            persister: Arc::new(NodePersister {
                requests,
                health,
                flush_limit: options.flush_limit,
                gate,
                max_pending: options.max_pending,
            }),
            node,
            owner: report.owner,
            chain: report.chain,
            host_id,
            held: Mutex::new(Some(held)),
            left: Mutex::default(),
            life: Mutex::new(Life::Running(worker)),
            folder,
        })
    }

    /// The node's id, as the journal's first entry establishes it.
    #[must_use]
    pub const fn node_id(&self) -> NodeId {
        self.node
    }

    /// The one owner every row sits under.
    #[must_use]
    pub const fn owner(&self) -> PrincipalId {
        self.owner
    }

    /// The node's own chain under that owner.
    #[must_use]
    pub const fn chain(&self) -> ChainId {
        self.chain
    }

    #[must_use]
    pub const fn folder(&self) -> &DataFolder {
        &self.folder
    }

    /// Where the node's chain stands. It is answered in turn, after every
    /// write handed over before it.
    ///
    /// # Errors
    ///
    /// Returns [`CLOSED`] once [`Self::close`] began, or an error if the
    /// store has stopped.
    pub fn status(&self) -> Result<Status, String> {
        let (reply, answer) = flume::bounded(1);
        self.persister
            .hand_over(&*self.persister.gate.enter()?, Request::Status(reply))?;
        let mut status = answer.recv().map_err(|_| STOPPED.to_owned())?;
        let left = self.left.lock().unwrap_or_else(PoisonError::into_inner);
        status.unregistered.clone_from(&left.unregistered);
        status.undecodable.clone_from(&left.undecodable);
        status.collisions.clone_from(&left.collisions);
        drop(left);
        Ok(status)
    }

    /// Waits until every write handed over before this call is on the disk.
    ///
    /// # Errors
    ///
    /// Returns an error if a write since the last flush cannot be an entry, if
    /// the disk refused the commit, or if the wait passed its limit. Returns
    /// [`CLOSED`] once [`Self::close`] began.
    pub fn flush(&self) -> Result<(), String> {
        self.persister.flush()
    }

    /// Makes every write that returned Ok durable, and stops the node's
    /// thread. When this returns Ok, each of them is on the disk.
    ///
    /// From the moment this begins, a new `persist` or `flush` returns
    /// [`CLOSED`] and does not block. A write that waits at the pending limit
    /// at that moment returns [`CLOSED`] too, and is not written.
    ///
    /// If the disk has failed, this tries it once more. It waits as long as a
    /// flush does, which [`FLUSH_TIMEOUT_ENV`] sets. A later call returns what
    /// the first returned.
    ///
    /// # Errors
    ///
    /// Returns an error if the last commit failed or the wait passed its
    /// limit, with the number of writes that are not on the disk, or if a
    /// write since the last flush was refused. A refusal that a flush already returned is not repeated.
    pub fn close(&self) -> Result<(), String> {
        let mut life = self.life.lock().unwrap_or_else(PoisonError::into_inner);
        let worker = match std::mem::replace(&mut *life, Life::Closed(Err(CLOSED.to_owned()))) {
            Life::Running(worker) => worker,
            Life::Closed(answer) => {
                *life = Life::Closed(answer.clone());
                return answer;
            }
        };
        let (reply, answer) = flume::bounded(1);
        // One lock covers both, so every accepted write is ahead of the stop
        // and nothing is behind it.
        self.persister.gate.closing.store(true, Ordering::Release);
        let mut state = self.persister.gate.lock();
        let sent = self
            .persister
            .hand_over(&state, Request::Stop(reply))
            .map_err(|_| Unanswered::Stopped);
        state.closed.get_or_insert(CLOSED);
        drop(state);
        self.persister.gate.moved.notify_all();
        let answered = sent.and_then(|()| self.persister.wait(&answer));
        let last = match answered {
            // NOTE(ts): the thread is left to the disk it waits on. Its
            // commit can still land, and nothing waits for it.
            Err(Unanswered::Late(why)) => {
                let lost = self.persister.gate.lock().pending;
                Err(not_stored(lost, &why))
            }
            _ if worker.join().is_err() => Err("the node store's thread panicked".to_owned()),
            Err(Unanswered::Stopped) => Err(STOPPED.to_owned()),
            Ok(answer) => answer,
        };
        *life = Life::Closed(last.clone());
        drop(life);
        last
    }
}

impl Drop for NodeStore {
    /// As [`NodeStore::close`], with nobody to return an error to.
    fn drop(&mut self) {
        let life = self.life.get_mut().unwrap_or_else(PoisonError::into_inner);
        if matches!(life, Life::Closed(_)) {
            return;
        }
        if let Err(error) = self.close() {
            tracing::error!(%error, "the node store was dropped and did not close cleanly");
        }
    }
}

impl DurableStore for NodeStore {
    fn persister(&self) -> Arc<dyn Persister> {
        let persister: Arc<dyn Persister> = self.persister.clone();
        persister
    }

    fn host_id(&self) -> Uuid {
        self.host_id
    }

    fn load(&self, load: &mut LogLoad) -> Result<(), String> {
        let held = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or("the store's rows were already handed over")?;
        let mut unregistered: BTreeMap<String, u64> = BTreeMap::new();
        let mut undecodable: BTreeMap<String, Undecodable> = BTreeMap::new();
        let mut collisions: BTreeMap<String, Collided> = BTreeMap::new();
        for held in &held {
            let Held {
                ty,
                id,
                row,
                collided,
            } = held;
            if !collided.is_empty() {
                let found = collisions.entry(ty.to_string()).or_default();
                found.count = found.count.saturating_add(1);
                if found.first.len() < IDS_LOGGED {
                    found.first.push((Arc::clone(id), collided));
                }
            }
            let Some(row) = row else {
                continue;
            };
            let outcome = match row {
                Ok(event) => load.try_push(event),
                Err(error) => Err(NotLoaded::Undecodable(error.clone())),
            };
            match outcome {
                Ok(()) => {}
                Err(NotLoaded::Unregistered) => {
                    let count = unregistered.entry(ty.to_string()).or_default();
                    *count = count.saturating_add(1);
                }
                Err(NotLoaded::Undecodable(error)) => {
                    let found = undecodable
                        .entry(ty.to_string())
                        .or_insert_with(|| Undecodable {
                            count: 0,
                            ids: Vec::new(),
                            error,
                        });
                    found.count = found.count.saturating_add(1);
                    if found.ids.len() < IDS_LOGGED {
                        found.ids.push(Arc::clone(id));
                    }
                }
            }
        }
        for (ty, rows) in &unregistered {
            tracing::warn!(
                r#type = %ty,
                rows,
                "this server registers no such entity type; its rows were not loaded and stay in \
                 the journal"
            );
        }
        for (ty, found) in &undecodable {
            tracing::error!(
                r#type = %ty,
                rows = found.count,
                first_ids = ?found.ids,
                first_error = %found.error,
                "rows do not decode as their type; they were not loaded and stay in the journal"
            );
        }
        for (ty, found) in &collisions {
            tracing::error!(
                r#type = %ty,
                rows = found.count,
                first_rows_and_fields = ?found.first,
                "changes made without sight of each other collide in rows of this type; each \
                 field shows the change that states the greatest height, and the others stay in \
                 the journal"
            );
        }
        *self.left.lock().unwrap_or_else(PoisonError::into_inner) = Left {
            unregistered,
            collisions: collisions
                .into_iter()
                .map(|(ty, found)| (ty, found.count))
                .collect(),
            undecodable: undecodable
                .into_iter()
                .map(|(ty, found)| (ty, found.count))
                .collect(),
        };
        Ok(())
    }

    fn close(&self) -> Result<(), String> {
        Self::close(self)
    }
}

/// How many rows the log names for each type and reason.
const IDS_LOGGED: usize = 5;

/// The rows of one type that hold a collision.
#[derive(Default)]
struct Collided<'a> {
    count: u64,
    /// The first of them, each with the fields that collide.
    first: Vec<(Arc<str>, &'a Vec<String>)>,
}

/// The rows of one type that did not decode.
struct Undecodable {
    count: u64,
    ids: Vec<Arc<str>>,
    /// Why the first of them did not.
    error: String,
}

/// What a write, a flush and a status return once [`NodeStore::close`] began.
pub const CLOSED: &str = "the node store is closed";
const STOPPED: &str = "the node store has stopped";

fn not_stored(writes: u64, why: &str) -> String {
    format!("{writes} accepted write(s) are not on the disk: {why}")
}

/// Why the node's thread gave no answer.
enum Unanswered {
    /// The wait passed its limit.
    Late(String),
    Stopped,
}

impl NodePersister {
    /// Sends `request` to the node's thread, unless the store is closed. The
    /// caller holds the gate, so a close cannot begin in between.
    fn hand_over(&self, state: &GateState, request: Request) -> Result<(), String> {
        if let Some(why) = state.closed {
            return Err(why.to_owned());
        }
        self.requests.send(request).map_err(|_| STOPPED.to_owned())
    }

    /// Waits for an answer of the node's thread, up to the flush limit.
    fn wait(&self, answer: &flume::Receiver<Answer>) -> Result<Answer, Unanswered> {
        let Some(limit) = self.flush_limit else {
            return answer.recv().map_err(|_| Unanswered::Stopped);
        };
        answer.recv_timeout(limit).map_err(|error| match error {
            flume::RecvTimeoutError::Disconnected => Unanswered::Stopped,
            flume::RecvTimeoutError::Timeout => Unanswered::Late(format!(
                "the node store did not reach the disk in {} seconds (raise {FLUSH_TIMEOUT_ENV}, \
                 or set it to 0 to wait without limit)",
                limit.as_secs()
            )),
        })
    }

    fn refuse(&self, event: &MEvent, message: String) -> PersistError {
        self.health.record_dropped(message.clone());
        PersistError {
            entity_type: Arc::clone(&event.item_type),
            message,
        }
    }
}

impl Persister for NodePersister {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        if item_origin(&event.item_type).is_none() {
            return Err(self.refuse(
                &event,
                "the type does not say which package defines it, so its entries cannot name it. \
                 Define it with #[myko_item]."
                    .to_owned(),
            ));
        }
        if event.item.get("id").and_then(Value::as_str).is_none() {
            return Err(self.refuse(&event, "the row has no text id".to_owned()));
        }
        let mut state = match self.gate.enter() {
            Ok(state) => state,
            Err(closed) => return Err(self.refuse(&event, closed)),
        };
        loop {
            if let Some(why) = state.closed {
                drop(state);
                return Err(self.refuse(&event, why.to_owned()));
            }
            match self.max_pending {
                Some(max) if state.pending >= max.get() => {
                    if let Some(failure) = &state.failure {
                        let message = format!(
                            "{} writes wait for a disk that fails, and {MAX_PENDING_ENV} allows \
                             no more. The store keeps trying: {failure}",
                            state.pending
                        );
                        drop(state);
                        return Err(self.refuse(&event, message));
                    }
                    state = self
                        .gate
                        .moved
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                _ => break,
            }
        }
        let entity_type = Arc::clone(&event.item_type);
        self.health.record_enqueue();
        if let Err(message) = self.hand_over(&state, Request::Write(event)) {
            drop(state);
            self.health.record_error(message.clone());
            return Err(PersistError {
                entity_type,
                message,
            });
        }
        state.pending = state.pending.saturating_add(1);
        drop(state);
        Ok(())
    }

    fn flush(&self) -> Result<(), String> {
        let (reply, answer) = flume::bounded(1);
        self.hand_over(&*self.gate.enter()?, Request::Barrier(reply))?;
        match self.wait(&answer) {
            Ok(answer) => answer,
            Err(Unanswered::Late(why)) => Err(why),
            Err(Unanswered::Stopped) => Err(STOPPED.to_owned()),
        }
    }

    fn health(&self) -> Arc<PersistHealth> {
        Arc::clone(&self.health)
    }
}

fn flush_limit() -> Result<Option<Duration>, StartError> {
    match number(FLUSH_TIMEOUT_ENV) {
        Ok(None) => Ok(Some(FLUSH_LIMIT_DEFAULT)),
        Ok(Some(0)) => Ok(None),
        Ok(Some(seconds)) => Ok(Some(Duration::from_secs(seconds))),
        Err(()) => Err(StartError::TimeLimit(format!(
            "{FLUSH_TIMEOUT_ENV} must be a non-negative integer number of seconds (0 disables \
             the limit)"
        ))),
    }
}

/// The server's host id for a node. It is a hash of the node id, so it is
/// the same on every start and shows no part of the id.
fn host_id_of(node: &NodeId) -> Uuid {
    let mut bytes = [0_u8; 16];
    blake3::Hasher::new()
        .update(b"myko/host-id/1\n")
        .update(node.to_string().as_bytes())
        .finalize_xof()
        .fill(&mut bytes);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// How far a start goes. Anything short of [`Step::Marked`] stands in, in
/// tests, for a process killed at that point of a first start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The key file is made, and the first entry is not written.
    KeyFile,
    /// The first entry is on the disk, and the key file is not marked.
    #[cfg(test)]
    Founded,
    /// The whole start.
    Marked,
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> WallTime {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        WallTime(u64::try_from(millis).unwrap_or(u64::MAX))
    }
}

/// Random bytes drawn from one seed the operating system gave at open, so
/// drawing them cannot fail while the node runs.
struct SeededEntropy {
    seed: [u8; 32],
    drawn: u64,
}

impl Entropy for SeededEntropy {
    fn fill(&mut self, bytes: &mut [u8]) {
        blake3::Hasher::new_keyed(&self.seed)
            .update(&self.drawn.to_le_bytes())
            .finalize_xof()
            .fill(bytes);
        self.drawn = self.drawn.wrapping_add(1);
    }
}

struct Worker<J> {
    node: Node<Grouped<J>, Keypair>,
    owner: PrincipalId,
    names: HashMap<Arc<str>, TypeName>,
    health: Arc<PersistHealth>,
    gate: Arc<Gate>,
    /// The newest entry of the node's chain.
    head: Option<ChainHead>,
    /// The newest entry known to be on the disk.
    durable: Option<EntryId>,
    retry_delay: Duration,
    /// When to try the disk again. `None` while it works.
    retry_at: Option<Instant>,
    /// Writes accepted while the disk fails, oldest first. They are built
    /// into entries once the journal can be read again.
    held: VecDeque<MEvent>,
    /// Writes taken in since the last commit that reached the disk.
    uncommitted: u64,
    /// Writes taken in, refused or not, since the last commit that reached
    /// the disk.
    taken: u64,
    /// The first write refused since a flush last reported one, and how many.
    refused: Option<(String, u64)>,
    entries: u64,
    commits: u64,
    writing: Duration,
    committing: Duration,
}

/// Entries in one commit while the store catches up after a failure. Each
/// write looks through the entries that wait, so an outage's worth of them in
/// one group would cost their number squared.
const CATCH_UP_GROUP: usize = 1024;

/// Why one write failed.
enum Fault {
    /// This write cannot be an entry. Others can.
    Refused(String),
    /// The journal failed, so no write can be one until it works again.
    Journal {
        error: String,
        /// The entry was made before the journal failed. It waits for the
        /// disk like any other, and the write is done.
        landed: bool,
    },
}

impl From<String> for Fault {
    fn from(error: String) -> Self {
        Self::Refused(error)
    }
}

impl<J: Journal> Worker<J> {
    #[allow(clippy::too_many_arguments, reason = "called once, by the start")]
    fn open(
        journal: Grouped<J>,
        key: Keypair,
        born: Born,
        seed: [u8; 32],
        health: Arc<PersistHealth>,
        gate: Arc<Gate>,
        retry_delay: Duration,
        until: Step,
    ) -> Result<(Self, Report), StartError> {
        let env = Env {
            clock: Box::new(SystemClock),
            entropy: Box::new(SeededEntropy { seed, drawn: 0 }),
        };
        let mut node = Node::open(Identity::first(key), journal, env)?;
        let (owner, marked) = match born {
            Born::Founded {
                chain,
                owner,
                marked,
            } => {
                if chain != ChainId::of(&node.key(), &Root::Principal(owner)) {
                    return Err(StartError::Chain(format!(
                        "chain {chain} is not the chain the node's key opens for {owner}"
                    )));
                }
                (owner, marked)
            }
            Born::Unborn => {
                if until == Step::KeyFile {
                    return Err(StartError::Founding(
                        "stopped before the first entry".to_owned(),
                    ));
                }
                let (owner, _) = node
                    .found_principal(FoundPrincipal {
                        nodes: NodeList::new(vec![Member {
                            node: node.id(),
                            key: node.key(),
                            roles: Roles {
                                signs: Signs::Votes,
                                hosts_proof_page: false,
                            },
                        }])
                        .map_err(|error| StartError::Founding(error.to_string()))?,
                        recovery: Vec::new(),
                        undo_window: Millis(0),
                    })
                    .map_err(|error| StartError::Founding(error.to_string()))?;
                node.journal().flush()?;
                (owner, false)
            }
        };
        let chain = ChainId::of(&node.key(), &Root::Principal(owner));
        let (id, key) = (node.id(), node.key());
        let head = walk(node.journal(), &chain)?;
        let rows = rows(&node, Root::Principal(owner))?;
        Ok((
            Self {
                node,
                owner,
                names: HashMap::new(),
                health,
                gate,
                head,
                durable: head.map(|head| head.entry),
                retry_delay,
                retry_at: None,
                held: VecDeque::new(),
                uncommitted: 0,
                taken: 0,
                refused: None,
                entries: 0,
                commits: 0,
                writing: Duration::ZERO,
                committing: Duration::ZERO,
            },
            Report {
                node: id,
                key,
                owner,
                chain,
                marked,
                rows,
            },
        ))
    }

    /// The root a row sits under. Every row sits under the one owner for
    /// now. A row that belongs to a project will sit under that project.
    const fn root_of(&self, _ty: &TypeName, _id: &str) -> Root {
        Root::Principal(self.owner)
    }

    fn name(&mut self, entity_type: &Arc<str>) -> Result<TypeName, String> {
        if let Some(name) = self.names.get(entity_type) {
            return Ok(name.clone());
        }
        let origin = item_origin(entity_type)
            .ok_or_else(|| format!("{entity_type} does not say which package defines it"))?;
        let name = TypeName::new(origin.package, entity_type, origin.major);
        self.names.insert(Arc::clone(entity_type), name.clone());
        Ok(name)
    }

    /// Writes the entry for one event, when the event changes anything.
    fn write(&mut self, event: &MEvent) -> Result<(), Fault> {
        let ty = self.name(&event.item_type)?;
        let id: Arc<str> = event
            .item
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("a row of {ty} has no text id"))?
            .into();
        let root = self.root_of(&ty, &id);
        let subject = Subject::Entity(Arc::clone(&id));
        let held = Row::of(self.node.fields(root, &ty, &subject));
        let edit = match event.change_type {
            MEventType::SET => {
                let row = event
                    .item
                    .as_object()
                    .ok_or_else(|| format!("{ty} {id} is not an object"))?;
                held.set(row)
                    .map_err(|error| format!("a field of {ty} {id} is not JSON: {error}"))?
            }
            MEventType::DEL => held.remove(),
        };
        let Some(edit) = edit else {
            return Ok(());
        };
        let waiting = self.node.journal().waiting();
        let written = self.node.write_seen(
            root,
            Draft {
                ty: ty.clone(),
                subject,
                edit,
                authority: Authority::Relaxed,
            },
        );
        // The node checks its journal once more after it hands the entry
        // over, so a write that failed there has its entry all the same.
        let landed = self.node.journal().waiting() > waiting;
        if landed {
            self.head = self.node.journal().newest();
            self.entries = self.entries.saturating_add(1);
        }
        written.map(drop).map_err(|error| match error {
            WriteError::Journal(error) => Fault::Journal {
                error: error.to_string(),
                landed,
            },
            error => Fault::Refused(format!("{ty} {id}: {error}")),
        })
    }

    /// Takes in one accepted write: builds its entry, or holds it while the
    /// journal fails.
    fn take(&mut self, event: MEvent) {
        if self.retry_at.is_some() {
            self.held.push_back(event);
        } else if let Err(error) = self.build(event) {
            self.stall(error);
        }
    }

    /// Builds the entry of one write. A write that cannot be an entry is
    /// refused and counted.
    ///
    /// # Errors
    ///
    /// Returns the journal's error. A write that made no entry is then the
    /// first one held.
    fn build(&mut self, event: MEvent) -> Answer {
        let started = Instant::now();
        let outcome = self.write(&event);
        self.writing = self.writing.saturating_add(started.elapsed());
        let mut answer = Ok(());
        match outcome {
            Ok(()) => self.uncommitted = self.uncommitted.saturating_add(1),
            Err(Fault::Refused(error)) => {
                tracing::error!(%error, "the node store refused a write");
                self.health.record_error(error.clone());
                let (first, count) = self.refused.take().unwrap_or((error, 0));
                self.refused = Some((first, count.saturating_add(1)));
            }
            Err(Fault::Journal {
                error,
                landed: false,
            }) => {
                self.held.push_front(event);
                return Err(error);
            }
            Err(Fault::Journal {
                error,
                landed: true,
            }) => {
                self.uncommitted = self.uncommitted.saturating_add(1);
                answer = Err(error);
            }
        }
        self.taken = self.taken.saturating_add(1);
        answer
    }

    /// Records that the journal failed, and sets the time of the next try.
    fn stall(&mut self, error: String) {
        tracing::error!(
            %error,
            retry_in = ?self.retry_delay,
            "the node store could not reach the disk; it keeps the writes it takes and tries again"
        );
        self.retry_at = Some(
            Instant::now()
                .checked_add(self.retry_delay)
                .unwrap_or_else(Instant::now),
        );
        self.health.record_error_no_dequeue(error.clone());
        self.gate.failed(error);
    }

    /// Makes every accepted write durable. After a failure it first opens
    /// the journal again, and builds the entries of the writes held since.
    fn settle(&mut self) -> Answer {
        let outcome = self.try_settle();
        match &outcome {
            Ok(()) => {
                if self.retry_at.take().is_some() {
                    tracing::info!("the node store reached the disk again");
                }
                self.gate.recovered();
            }
            Err(error) => self.stall(error.clone()),
        }
        outcome
    }

    fn try_settle(&mut self) -> Answer {
        if self.retry_at.is_some() {
            self.node
                .journal()
                .reopen(self.durable.as_ref())
                .map_err(|error| error.to_string())?;
            self.commit()?;
            while let Some(event) = self.held.pop_front() {
                self.build(event)?;
                if self.node.journal().waiting() >= CATCH_UP_GROUP {
                    self.commit()?;
                }
            }
        }
        self.commit()
    }

    /// Makes every entry that waits durable in one flush.
    fn commit(&mut self) -> Answer {
        let started = Instant::now();
        let flushed = self.node.journal().flush();
        self.committing = self.committing.saturating_add(started.elapsed());
        if flushed.map_err(|error| error.to_string())? > 0 {
            self.commits = self.commits.saturating_add(1);
            self.durable = self.head.map(|head| head.entry);
        }
        if self.uncommitted > 0 {
            self.health.record_success_batch(self.uncommitted);
            self.uncommitted = 0;
        }
        self.gate.committed(self.taken);
        self.taken = 0;
        Ok(())
    }

    fn status(&self) -> Status {
        let state = self.gate.lock();
        Status {
            head: self.head,
            entries: self.entries,
            commits: self.commits,
            writing: self.writing,
            committing: self.committing,
            pending: state.pending,
            failure: state.failure.clone(),
            unregistered: BTreeMap::new(),
            undecodable: BTreeMap::new(),
            collisions: BTreeMap::new(),
        }
    }

    /// The next request, or `None` when it is time to try the disk again.
    fn next(
        &self,
        waiting: &flume::Receiver<Request>,
    ) -> Result<Option<Request>, flume::RecvError> {
        let Some(retry_at) = self.retry_at else {
            return waiting.recv().map(Some);
        };
        match waiting.recv_deadline(retry_at) {
            Ok(request) => Ok(Some(request)),
            Err(flume::RecvTimeoutError::Timeout) => Ok(None),
            Err(flume::RecvTimeoutError::Disconnected) => Err(flume::RecvError::Disconnected),
        }
    }

    fn run(mut self, waiting: &flume::Receiver<Request>) {
        while let Ok(first) = self.next(waiting) {
            let mut barriers = Vec::new();
            let mut stop = None;
            // Only what waited when this group began. Writes that keep
            // arriving would otherwise hold its commit off without end.
            let group = waiting.len();
            for request in first.into_iter().chain(waiting.try_iter().take(group)) {
                match request {
                    Request::Write(event) => self.take(event),
                    Request::Barrier(reply) => barriers.push(reply),
                    Request::Status(reply) => drop(reply.send(self.status())),
                    Request::Stop(reply) => {
                        stop = Some(reply);
                        break;
                    }
                }
            }
            let asked = !barriers.is_empty() || stop.is_some();
            if !asked && self.retry_at.is_some_and(|at| Instant::now() < at) {
                continue;
            }
            let mut answer = self.settle();
            if answer.is_ok()
                && asked
                && let Some((first, count)) = self.refused.take()
            {
                answer = Err(format!(
                    "{count} write(s) since the last flush were refused, the first with: {first}"
                ));
            }
            for reply in barriers {
                drop(reply.send(answer.clone()));
            }
            if let Some(reply) = stop {
                let lost = self.gate.lock().pending;
                if lost > 0 {
                    answer = answer.map_err(|error| not_stored(lost, &error));
                }
                drop(reply.send(answer));
                return;
            }
        }
        if let Err(error) = self.settle() {
            tracing::error!(%error, "the node store stopped with writes that are not on the disk");
        }
    }
}

/// Every row `node` holds a change of under `root`, as it shows them.
///
/// # Errors
///
/// Refuses rows of a type that another package or major now defines.
fn rows<J: Journal>(
    node: &Node<Grouped<J>, Keypair>,
    root: Root,
) -> Result<Vec<Found>, StartError> {
    let mut rows = Vec::new();
    let mut last = None;
    for (ty, subject) in node.subjects(root) {
        if last.replace(ty) != Some(ty)
            && let Some(origin) = item_origin(&ty.name)
            && (origin.package != ty.package.as_ref() || origin.major != ty.major)
        {
            return Err(StartError::TypeMoved {
                journal: ty.clone(),
                package: origin.package,
                name: ty.name.to_string(),
                major: origin.major,
            });
        }
        let Subject::Entity(id) = subject else {
            continue;
        };
        let shown = Row::of(node.fields(root, ty, subject));
        rows.push(Found {
            ty: ty.clone(),
            id: Arc::clone(id),
            row: shown.value(),
            collided: shown.collided(),
        });
    }
    Ok(rows)
}

/// Checks that `chain` is whole, accepted and unforked from its first entry
/// to its newest, and returns the newest.
fn walk<J: Journal>(journal: &J, chain: &ChainId) -> Result<Option<ChainHead>, StartError> {
    let mut head = None;
    let Some(top) = journal.top(chain)? else {
        return Ok(head);
    };
    let mut at = Some(Sequence::FIRST);
    while let Some(number) = at.filter(|number| *number <= top) {
        let broken =
            |what: &str| StartError::Chain(format!("entry {} of {chain} {what}", number.get()));
        let records = journal.at(chain, number)?;
        let record = match records.as_slice() {
            [record] if record.shelf == Shelf::Accepted => record,
            [] => return Err(broken("is missing")),
            [_] => return Err(broken("is not accepted")),
            _ => return Err(broken("is forked")),
        };
        let Delivery::Full(entry) = record.delivery() else {
            return Err(broken("is held without its content"));
        };
        entry
            .open()
            .map_err(|error| broken(&format!("does not read: {error}")))?;
        head = record.header().head();
        at = number.next();
    }
    Ok(head)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::panic,
        clippy::arithmetic_side_effects,
        clippy::string_slice
    )]

    use myko_journal_redb::{Options, RedbJournal};

    use myko_entry::Signer as _;

    use super::{NodeStore, Step, StoreOptions};
    use crate::{folder::DataFolder, grouped::Grouped};

    /// Runs a first start in `path` that stops at `until`, as a process
    /// killed there would, and drops everything it held.
    fn first_start_until(path: &std::path::Path, until: Step) {
        let folder = DataFolder::open(path).unwrap();
        let journal = RedbJournal::open(folder.journal_file(), Options::default()).unwrap();
        let journal = Grouped::new(journal);
        match NodeStore::start_until(folder, journal, StoreOptions::default(), until) {
            Ok(store) => store.close().unwrap(),
            Err(error) => assert_eq!(until, Step::KeyFile, "{error}"),
        }
    }

    fn reopen_twice(path: &std::path::Path) -> (myko_entry::NodeId, String) {
        let store = NodeStore::open(path).unwrap();
        let node = store.node_id();
        let chain = store.chain();
        store.close().unwrap();
        drop(store);
        let again = NodeStore::open(path).unwrap();
        assert_eq!(again.node_id(), node, "the id changed on a second open");
        again.close().unwrap();
        drop(again);
        let key = std::fs::read_to_string(path.join("node.key")).unwrap();
        assert!(
            key.ends_with(&format!("\n{chain}\n")),
            "the key file is not marked: {key}"
        );
        (node, key)
    }

    #[test]
    fn a_first_start_killed_at_any_step_reopens_as_one_node_with_one_id() {
        for until in [Step::KeyFile, Step::Founded, Step::Marked] {
            let path = crate::test_folder(&format!("killed-{until:?}")).unwrap();
            first_start_until(&path, until);
            let seed = std::fs::read_to_string(path.join("node.key")).unwrap();
            let seed = seed.lines().next().unwrap().to_owned();
            let (node, key) = reopen_twice(&path);
            assert!(key.starts_with(&seed), "{until:?}: a new key was made");
            assert_eq!(
                node,
                myko_entry::NodeId::of_first_key(
                    &myko_entry::Keypair::from_seed(&hex32(&seed)).public()
                ),
                "{until:?}"
            );
            std::fs::remove_dir_all(&path).unwrap();
        }
    }

    fn hex32(text: &str) -> [u8; 32] {
        let mut seed = [0_u8; 32];
        for (index, byte) in seed.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).unwrap();
        }
        seed
    }
}
