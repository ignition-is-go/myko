//! The store: a node on its own thread, and the persister that feeds it.

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    num::NonZeroU64,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use myko::{
    entities::undo::{UndoListChange, UndoPreviewInput},
    identity::UserId,
    item::{item_origin, item_origin_conflicts, registered_entity_types},
    server::{
        CheckedPersistError, DurableStore, End, EventRecord, GroupedWrite, HistoryReplayProvider,
        LogLoad, NotLoaded, NotStored, Operation, OperationId, PersistError, PersistHealth,
        Persister, RevisionGuard, StoresOperations, WhenStored,
    },
    store::RestsOn,
    wire::{MEvent, MEventType},
};
use myko_entry::{
    Authority, CONTROL, ChainHead, ChainId, Content, Delivery, Edit, Entry, EntryId, FieldEdit,
    FieldEdits, Finish, FoundPrincipal, Keypair, Member, Millis, NodeId, NodeList, Opened, Payload,
    PrincipalId, PublicKey, Roles, Root, Seen, Sequence, Signature, Signer, Signs, Subject,
    TypeName, WallTime,
};
use myko_journal::{Journal, JournalError, Record};
use myko_journal_redb::RedbJournal;
use myko_node::{Build, Clock, Draft, Entropy, Env, HeadReading, Identity, Node, WriteError};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    folder::{Born, DataFolder, StartError},
    grouped::{Grouped, Reopen, Shared},
    history::{self, History, Live, Made, Opening, Provider},
    levels::{self, Readers},
    rows::{Collided, Row},
    units::{Rests, Unit, Units},
};

/// How long a flush and a close wait while no write reaches the disk.
///
/// In seconds, and 10 when unset. Each write that is stored starts the time again, so a backlog of
/// any size is stored on a disk that works. 0 waits without limit.
///
/// It must be longer than the slowest commit of the disk. A commit says
/// nothing until it returns, so one that takes longer than this looks the same
/// as a disk that hangs, and a close then gives up what still waits.
pub const FLUSH_TIMEOUT_ENV: &str = "MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS";
const FLUSH_LIMIT_DEFAULT: Duration = Duration::from_secs(10);

/// How many writes may wait for the disk before the store keeps only what it
/// must. 0 or unset sets no limit.
///
/// A write that somebody waits for is always kept, and so is one that a user
/// made. Of the others, such as live values, the store then keeps the last of
/// each row, so their number is bounded by the number of rows. The history
/// lacks those that a later one replaced. No write ever waits for room. See
/// [`StoreOptions::max_pending`].
pub const MAX_PENDING_ENV: &str = "MYKO_NODE_STORE_MAX_PENDING";

/// How long the store waits between tries to reach a disk that failed, in
/// milliseconds. It must be 1 or more, and is 1000 when unset. The number of
/// tries has no limit.
pub const RETRY_DELAY_ENV: &str = "MYKO_NODE_STORE_RETRY_DELAY_MS";
const RETRY_DELAY_DEFAULT: Duration = Duration::from_secs(1);

/// How long writes may wait before the store reports that it is not healthy.
///
/// In seconds, and 10 when unset. It counts while none is stored, as when the
/// disk hangs, and while one waits and others are stored, as when writes arrive
/// faster than the disk takes them. 0 never reports either.
pub const STALL_TIMEOUT_ENV: &str = "MYKO_NODE_STORE_STALL_TIMEOUT_SECS";
const STALL_LIMIT_DEFAULT: Duration = Duration::from_secs(10);

/// How long a close that gave up waits for a try that is under way.
const LAST_WAIT: Duration = Duration::from_secs(1);

/// When a disk that hangs is logged first. Each later line comes after twice
/// the time, up to [`HANG_LOGGED_AT_MOST`].
const HANG_LOGGED_AFTER: Duration = Duration::from_secs(2);
const HANG_LOGGED_AT_MOST: Duration = Duration::from_mins(1);

/// How often a close says how far it is.
const CLOSE_LOGGED_EVERY: Duration = Duration::from_secs(2);

/// How a store is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreOptions {
    /// Writes that may wait for the disk before the store keeps only the last
    /// write of each row that nobody waits for and no user made. A connection
    /// then also waits for its last command before it begins another. `None`
    /// sets no limit. There is no default number.
    pub max_pending: Option<NonZeroU64>,
    /// The wait between tries to reach a disk that failed.
    pub retry_delay: Duration,
    /// How long a flush and a close wait while no write reaches the disk.
    /// `None` sets no limit.
    pub flush_limit: Option<Duration>,
    /// How long writes may wait, with none stored or behind others, before the
    /// store is not healthy. `None` sets no limit.
    pub stall_limit: Option<Duration>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            max_pending: None,
            retry_delay: RETRY_DELAY_DEFAULT,
            flush_limit: Some(FLUSH_LIMIT_DEFAULT),
            stall_limit: Some(STALL_LIMIT_DEFAULT),
        }
    }
}

impl StoreOptions {
    /// The options [`MAX_PENDING_ENV`], [`RETRY_DELAY_ENV`],
    /// [`FLUSH_TIMEOUT_ENV`] and [`STALL_TIMEOUT_ENV`] state.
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
            flush_limit: time_limit(FLUSH_TIMEOUT_ENV, FLUSH_LIMIT_DEFAULT)?,
            stall_limit: time_limit(STALL_TIMEOUT_ENV, STALL_LIMIT_DEFAULT)?,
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
    /// The operation it belongs to, and what to put on the disk.
    Work(Option<OperationId>, Work),
    /// The operation changes this row now, and writes it later.
    Announce(OperationId, Box<EventRecord>),
    /// The operation writes nothing more, and is answered through
    /// [`GateState::waits`].
    End(Box<Ending>),
    /// What the operation wrote so far is a whole of its own.
    Stands(OperationId, Arc<RestsOn>),
    /// The rows as they are now, for a server that loads them.
    Rows(flume::Sender<Result<Vec<Found>, String>>),
    /// Answered once everything sent before it is durable.
    Barrier(flume::Sender<Answer>),
    /// A reader could not read the journal, so the node's thread tries it too.
    Check,
    Stop(flume::Sender<Answer>),
}

/// An operation at its end.
struct Ending {
    id: OperationId,
    rests_on: Arc<RestsOn>,
    asks: Option<Asks>,
}

/// It is no command. Somebody waits for what it rests on.
struct Asks {
    /// The operation that asks. It runs until it has its answer.
    own: Option<OperationId>,
    /// Gets what is not on the disk then, although it was written before.
    lacks: Arc<Mutex<RestsOn>>,
}

/// What the server asks to be put on the disk.
enum Work {
    Write(Box<Write>),
    /// A user's transaction is at its end.
    Finish(Finish),
    /// Writes that reach the disk in one commit, or not at all.
    Whole(Box<Whole>),
    /// What operations wrote, which reaches the disk in one commit. Those that
    /// are at their end with it are answered after that.
    Unit(Unit<OperationId, Self>),
}

impl Work {
    /// The rows it writes and the transactions it belongs to, and what else
    /// an operation can name them by.
    fn names(&self) -> (Vec<UnitKey>, Vec<UnitGroup>) {
        let (mut keys, mut groups) = (Vec::new(), Vec::new());
        let mut add = |write: &Write| name(&write.record, &mut keys, &mut groups);
        match self {
            Self::Write(write) => add(write),
            Self::Whole(whole) => whole.writes.iter().for_each(add),
            Self::Finish(finish) => {
                keys.push(UnitKey::Transaction(Arc::clone(&finish.transaction)));
                groups.push(UnitGroup::User(Arc::clone(&finish.user)));
            }
            // One that is complete waits for nobody any more.
            Self::Unit(_) => {}
        }
        (keys, groups)
    }

    /// How many writes the server handed over for it.
    fn writes(&self) -> u64 {
        match self {
            Self::Write(_) => 1,
            Self::Finish(_) => 0,
            Self::Whole(whole) => u64::try_from(whole.writes.len()).unwrap_or(u64::MAX),
            Self::Unit(unit) => unit.items.iter().map(Self::writes).sum(),
        }
    }
}

/// What two operations cannot both write without one waiting for the other.
#[derive(Clone, PartialEq, Eq, Hash)]
enum UnitKey {
    Row(RowName),
    Transaction(Arc<str>),
}

/// What an operation can rest on as a whole.
#[derive(Clone, PartialEq, Eq, Hash)]
enum UnitGroup {
    Type(Arc<str>),
    User(Arc<str>),
}

/// Adds what the write of `record` is named by.
fn name(record: &EventRecord, keys: &mut Vec<UnitKey>, groups: &mut Vec<UnitGroup>) {
    keys.push(UnitKey::Row(row_of(&record.event)));
    groups.push(UnitGroup::Type(Arc::clone(&record.event.item_type)));
    if let Some(by) = &record.provenance {
        keys.push(UnitKey::Transaction(Arc::clone(&by.request_tx)));
        let user = by.actor_user_id.as_ref();
        groups.extend(user.map(|user| UnitGroup::User(Arc::from(user.as_ref()))));
    }
}

/// `rests_on` as the units name it.
fn rests(rests_on: &RestsOn) -> Rests<UnitKey, UnitGroup> {
    let rows = rests_on.rows.iter().cloned().map(UnitKey::Row);
    let transactions = rests_on.transactions.iter().cloned();
    let types = rests_on.types.iter().cloned().map(UnitGroup::Type);
    let users = rests_on.users.iter().cloned().map(UnitGroup::User);
    Rests {
        everything: rests_on.everything,
        keys: rows.chain(transactions.map(UnitKey::Transaction)).collect(),
        groups: types.chain(users).collect(),
    }
}

struct Whole {
    writes: Vec<Write>,
    /// The transaction that the writes are all of. Its end is in the commit.
    finish: Option<Finish>,
}

struct Write {
    record: EventRecord,
    /// What the undo list shows of the change. It is never stored.
    preview: Option<Arc<UndoPreviewInput>>,
}

impl Write {
    fn row(&self) -> RowName {
        row_of(&self.record.event)
    }
}

/// The type and the id of the row that `event` writes. An event without an id
/// is refused before this matters.
fn row_of(event: &MEvent) -> RowName {
    let id = event.item.get("id").and_then(Value::as_str);
    (Arc::clone(&event.item_type), id.unwrap_or_default().into())
}

/// What the store has put on the disk since it opened, and what waits.
///
/// It names no entry that is not on the disk. A crash can take back one that
/// is not, and the number would then name another entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The newest entry of the node's chain that is on the disk.
    pub head: Option<ChainHead>,
    /// Entries on the disk. A write that changed nothing made none.
    pub entries: u64,
    /// Commits that reached the disk. Each covers every entry that waited.
    pub commits: u64,
    /// Time spent comparing, signing and checking entries, up to the last
    /// commit.
    pub writing: Duration,
    /// Time spent waiting for the disk, up to the last commit.
    pub committing: Duration,
    /// Writes handed over and not yet on the disk.
    pub pending: u64,
    /// Why the store cannot reach the disk. While this is set, writes wait
    /// in memory and the store keeps trying. It is also set while writes wait
    /// for longer than [`StoreOptions::stall_limit`] with none stored. `None`
    /// while it works.
    pub failure: Option<String>,
    /// Rows left in the journal because this server registers no such type,
    /// by type. Empty until a server has loaded the rows.
    pub unregistered: BTreeMap<String, u64>,
    /// Rows left in the journal because they do not decode as their type, by
    /// type. Empty until a server has loaded the rows.
    pub undecodable: BTreeMap<String, u64>,
    /// Rows left in the journal because their package is at a major this
    /// build cannot take them from, by type. Empty until a server has loaded
    /// the rows.
    pub held: BTreeMap<String, u64>,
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
/// # An answered command is on the disk
///
/// The store joins the [`Operation`] of each write it takes. A server answers
/// a command once the store says that all the command wrote is on the disk. One
/// commit serves every command that waits at that moment.
///
/// Others see a change before it is on the disk. So a command is stored with,
/// or after, every change that it can have seen, and its answer waits for that.
/// That holds for one that wrote nothing too, because its answer can rest on
/// such a change: "not found", a count, a refusal. It rests on a single row by
/// its name and on a query, a count, a view and a report by the types they
/// read, see [`RestsOn`]. With nothing waiting it is answered at once. A view
/// can show a change before it is on the disk. If the process
/// is killed then, the change is gone at the next start, and its command had
/// no answer.
///
/// # What has no answer
///
/// A write outside a command, a saga and an event that a client publishes tell
/// nobody when they are stored. Each is in memory when the call returns, and a
/// kill or a disk that fails until the process ends can take it back. It is
/// stored after every earlier write of the same row, and nothing says that two
/// of them are stored together. While the disk is late, only the last of
/// several values of a row that no user made is stored. Code that must know
/// runs its writes in [`Operation::run`] and waits on what that returns.
///
/// A command gets an error when its writes are not known to be on the disk.
/// [`NotStored::Refused`] says that the store has none of them and never will.
/// [`NotStored::Unknown`] says that it may still store them: the disk failed,
/// or nothing reached it for the limit that [`FLUSH_TIMEOUT_ENV`] sets. The
/// rows stay as the command left them in memory in both cases. One that wrote
/// nothing gets [`NotStored::RestsOn`] then.
///
/// # One command is one commit
///
/// The writes of a command are held until it is at its end, and are then in
/// one commit. So a crash leaves all of it or none. Nothing but its author can
/// split it, with [`myko::command::CommandContext::what_i_wrote_stands`]. A
/// command that read what another one wrote is stored with it or after it, and
/// the README says what counts as read. Who rests on a command that runs for
/// longer than the limit that [`FLUSH_TIMEOUT_ENV`] sets gets
/// [`NotStored::Unknown`] or [`NotStored::RestsOn`], which names that command.
/// Nobody else waits for it.
///
/// A flush waits for every command that runs, for as long at most. A close lets
/// them write until then. What one wrote that still runs after that is not
/// stored, and the close says so.
///
/// An undo reads what is on the disk. So it waits for the commands that wrote
/// what it undoes, and for no longer than that limit. It holds no lock
/// meanwhile, and looks again when somebody changed what it had read.
///
/// An undo is answered after its commit. The rows it puts back, its receipt
/// and the end of its transaction are one commit, so a crash leaves all of it
/// or none.
///
/// # When the disk fails
///
/// The store goes on accepting writes, keeps them in order, and tries again
/// by itself every [`StoreOptions::retry_delay`] until the journal takes
/// them. Each try opens the journal again, because redb refuses every call
/// after one failure until it is reopened. That checks the whole file, so on a
/// large journal a try takes longer. The entries that waited are committed as
/// they were signed, also when the commit that failed was stored after all. A
/// node that met the failure itself answers nothing more, and the store opens
/// another on the journal before it builds the writes it held. The server's
/// Postgres persister also goes on by itself while its database is away. So the rows a server shows are
/// the rows a restart finds once the disk is back. A process killed before
/// that loses them.
///
/// The failure shows in [`Status::failure`] and in the persister's health,
/// which the server's `GetPersistHealth` report reads: it is not healthy, and
/// names the last error and the writes that wait. A flush tries at once.
///
/// A disk that hangs returns no error. The store is then not healthy once
/// writes have waited for [`StoreOptions::stall_limit`] with none stored.
/// [`Self::status`] and the health are read from memory, so they answer while
/// the disk hangs.
///
/// Writes that wait take memory. Each caller that waits for its answer bounds
/// what it has there. Once the oldest write has waited as long as
/// [`StoreOptions::flush_limit`], the store keeps only the last value of each
/// row that nobody waits for and no user made. So a disk that hangs costs no
/// more memory than there are such rows. [`StoreOptions::max_pending`] starts
/// that earlier. No write waits for room and none is refused. A disk that hangs
/// is logged for as long as it does.
///
/// A journal that is damaged stops the node. The file is then read again and
/// refused, and every later write, flush, read of the history and close says
/// so. What waited is lost. The rows stay in the server's memory.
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
    history: Arc<Provider>,
    life: Mutex<Life>,
    folder: DataFolder,
}

/// One row the journal holds changes of.
struct Held {
    ty: TypeName,
    id: Arc<str>,
    /// `None` when no field shows a value.
    row: Option<Result<MEvent, NotLoaded>>,
    /// Each field that collides, as the log names it.
    collided: Vec<String>,
}

impl Held {
    fn of(found: Found, source: &str) -> Self {
        Self {
            row: found
                .row
                .map(|row| row.map(|row| MEvent::set_from_value(&found.ty.name, row, source))),
            ty: found.ty,
            id: found.id,
            collided: found.collided,
        }
    }
}

/// Rows a load left in the journal, by type.
#[derive(Default, Clone)]
struct Left {
    held: BTreeMap<String, u64>,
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
    /// Joins the operations whose writes this takes.
    operations: Arc<dyn StoresOperations>,
    ends: Arc<Operations>,
    /// The name of the history these writes are in.
    history: String,
    health: Arc<PersistHealth>,
    options: StoreOptions,
    gate: Arc<Gate>,
    /// Why each held package takes no write.
    held: BTreeMap<&'static str, String>,
}

/// What the persister and the node's thread share about the disk. Its lock is
/// never held while the disk is used, so a disk that hangs keeps nobody from
/// reading it.
struct Gate {
    health: Arc<PersistHealth>,
    /// Set as a close begins, before it waits for the lock, so writers that
    /// keep taking the lock cannot hold the close off.
    closing: AtomicBool,
    state: Mutex<GateState>,
    moved: Condvar,
    /// Wakes the thread that watches the disk.
    alarm: Condvar,
    /// Where a write that was kept as the last of its row goes on. It is weak,
    /// because the node's thread has the gate and ends with the last sender.
    requests: flume::WeakSender<Request>,
    max_pending: Option<NonZeroU64>,
    /// How long the disk takes in nothing before it is late.
    late_after: Duration,
    /// Whether a wait can end before the thread that watches wakes by itself.
    short: bool,
    lost: Lost,
}

/// Who waits for an operation to be on the disk.
struct Waiting {
    /// When it began to wait. It waits for no operation that runs for longer
    /// than the limit after this.
    since: Instant,
    /// Since when it waits for the disk alone.
    queued: Instant,
    /// The operations it waits for, which ran when it was at its end.
    behind: Option<Vec<OperationId>>,
    /// Whether it wrote something here. If not, it waits for others.
    wrote: bool,
    then: WhenStored,
}

impl Waiting {
    fn new(since: Instant, wrote: bool, then: WhenStored) -> Self {
        Self {
            since,
            queued: Instant::now(),
            behind: None,
            wrote,
            then,
        }
    }

    /// When it gets an answer in any case, if the disk stored something last
    /// at `stored_at`.
    fn until(&self, stored_at: Instant, limit: Option<Duration>) -> Option<Instant> {
        if self.behind.is_some() {
            self.since.checked_add(limit?)
        } else {
            self.queued.max(stored_at).checked_add(limit?)
        }
    }

    /// Answers it. What became of the writes it waited for is not about its
    /// own when it has none.
    fn tell(self, outcome: Result<(), NotStored>) {
        (self.then)(outcome.map_err(|error| match error {
            NotStored::Refused(why) | NotStored::Unknown(why) if !self.wrote => {
                NotStored::RestsOn(why)
            }
            error => error,
        }));
    }
}

/// Why the journal's file is no journal any more, once an open of it said so.
/// The disk works then, and trying again gives nothing back.
type Lost = Arc<OnceLock<String>>;

struct GateState {
    /// Writes handed over and not yet on the disk.
    pending: u64,
    /// Those of them that the node's thread keeps for an operation that still
    /// runs. They wait for no disk.
    parked: u64,
    /// Since when writes wait for the disk with none stored.
    waiting_since: Option<Instant>,
    /// Writes handed over in all.
    accepted: u64,
    /// The last write of each row that came while too many waited, with its
    /// place among them.
    latest: HashMap<RowName, (u64, Box<Write>)>,
    /// Writes that were ever kept so.
    kept: u64,
    /// What to hand over once none is kept so. It must come after them.
    after_latest: Vec<Request>,
    /// The operations that wrote something and are not at their end, each with
    /// its name.
    running: HashMap<OperationId, Option<Arc<str>>>,
    /// The operations that are at their end and not answered.
    waits: HashMap<OperationId, Waiting>,
    /// Whether the thread that watches the disk sleeps until something waits.
    asleep: bool,
    /// Whether the node's thread is gone.
    ended: bool,
    /// Some of the writes that wait, oldest first: which one of all it is, and
    /// when it was handed over. They tell how long writes wait.
    marks: VecDeque<(u64, Instant)>,
    /// When writes last reached the disk, or when the node's thread last worked
    /// on a group that is one commit. Neither is a disk that hangs.
    stored_at: Instant,
    /// What is on the disk.
    stored: Stored,
    /// Set when a close gave up. The node's thread then stops trying.
    abandoned: bool,
    /// Why the store cannot reach the disk, until it does.
    failure: Option<String>,
    /// Why nothing more is taken in. Requests are sent under this lock, so
    /// none is ever sent after this is set.
    closed: Option<Arc<str>>,
}

/// How far apart writes are marked, so a long backlog keeps few marks.
const MARKED_EVERY: Duration = Duration::from_millis(100);

impl GateState {
    /// Marks the newest write, unless one was marked a moment ago.
    fn mark(&mut self, now: Instant) {
        let recent = self
            .marks
            .back()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) < MARKED_EVERY);
        if !recent {
            self.marks.push_back((self.accepted, now));
        }
    }

    fn oldest(&self) -> Option<Instant> {
        self.marks.front().map(|(_, at)| *at)
    }

    /// Whether all that a reader can see is on the disk.
    fn is_settled(&self) -> bool {
        self.pending == 0 && self.latest.is_empty() && self.running.is_empty()
    }

    /// Whether a write that is kept as the last of its row is one that
    /// `rests_on` names.
    fn keeps_one_of(&self, rests_on: &RestsOn) -> bool {
        if self.latest.is_empty() {
            return false;
        }
        rests_on.everything
            || rests_on
                .rows
                .iter()
                .any(|row| self.latest.contains_key(row))
            || !rests_on.types.is_empty()
                && self
                    .latest
                    .keys()
                    .any(|(ty, _)| rests_on.types.contains(ty))
    }

    /// Notes that `operation`, which this thread works for, wrote something.
    fn runs(&mut self, operation: Option<OperationId>) {
        if let Some(operation) = operation {
            self.running
                .entry(operation)
                .or_insert_with(|| Operation::current().and_then(|it| it.name()));
        }
    }

    /// The names of the operations that still run.
    fn names<'a>(&self, running: impl Iterator<Item = &'a OperationId>) -> String {
        let mut names: Vec<&str> = running
            .filter_map(|id| self.running.get(id))
            .map(|name| name.as_deref().unwrap_or("one without a name"))
            .collect();
        names.sort_unstable();
        names.dedup();
        names.join(", ")
    }

    /// Why the wait of `operation` ended with no answer after `limit`.
    fn late(&self, operation: OperationId, limit: Duration) -> String {
        let (mut next, mut behind) = (vec![operation], HashSet::new());
        while let Some(id) = next.pop() {
            let waiting = self.waits.get(&id);
            for id in waiting
                .and_then(|it| it.behind.as_ref())
                .into_iter()
                .flatten()
            {
                if behind.insert(*id) {
                    next.push(*id);
                }
            }
        }
        if behind.is_empty() {
            return nothing_reached(limit, self.failure.as_deref());
        }
        let names = self.names(behind.iter());
        format!(
            "it rests on what another command wrote that has not ended for {limit:?}: {names} \
             ({FLUSH_TIMEOUT_ENV} sets this limit)"
        )
    }

    /// Writes that wait for the disk.
    const fn waiting(&self) -> u64 {
        self.pending.saturating_sub(self.parked)
    }
}

/// What a commit has put on the disk since the store opened.
#[derive(Debug, Clone, Copy)]
struct Stored {
    head: Option<ChainHead>,
    entries: u64,
    commits: u64,
    writing: Duration,
    committing: Duration,
}

impl Gate {
    fn new(
        health: Arc<PersistHealth>,
        requests: flume::WeakSender<Request>,
        options: &StoreOptions,
        lost: Lost,
    ) -> Self {
        Self {
            health,
            requests,
            lost,
            max_pending: options.max_pending,
            late_after: options.flush_limit.unwrap_or(FLUSH_LIMIT_DEFAULT),
            short: options
                .flush_limit
                .is_some_and(|limit| limit < HANG_LOGGED_AFTER),
            alarm: Condvar::new(),
            closing: AtomicBool::new(false),
            state: Mutex::new(GateState {
                pending: 0,
                parked: 0,
                waiting_since: None,
                accepted: 0,
                latest: HashMap::new(),
                kept: 0,
                after_latest: Vec::new(),
                running: HashMap::new(),
                waits: HashMap::new(),
                asleep: false,
                ended: false,
                marks: VecDeque::new(),
                stored_at: Instant::now(),
                stored: Stored {
                    head: None,
                    entries: 0,
                    commits: 0,
                    writing: Duration::ZERO,
                    committing: Duration::ZERO,
                },
                abandoned: false,
                failure: None,
                closed: None,
            }),
            moved: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lock, for a caller that wants to hand something over. While a close
    /// waits, only an `operation` that runs can.
    fn enter(&self, operation: Option<OperationId>) -> Result<MutexGuard<'_, GateState>, String> {
        let closing = self.closing.load(Ordering::Acquire);
        if closing && operation.is_none() {
            return Err(CLOSED.to_owned());
        }
        let state = self.lock();
        if closing && operation.is_none_or(|it| !state.running.contains_key(&it)) {
            return Err(CLOSED.to_owned());
        }
        Ok(state)
    }

    /// Counts a write that was handed over.
    fn accepted(&self, state: &mut GateState) {
        let now = Instant::now();
        state.pending = state.pending.saturating_add(1);
        state.accepted = state.accepted.saturating_add(1);
        if state.waiting_since.is_none() {
            self.waits_since(state, Some(now));
        }
        state.mark(now);
        self.health.set_oldest_since(state.oldest());
        self.wake(state);
    }

    fn waits_since(&self, state: &mut GateState, since: Option<Instant>) {
        state.waiting_since = since;
        self.health.set_waiting_since(since);
    }

    /// Has the disk watched, now that something waits for it.
    fn wake(&self, state: &mut GateState) {
        if std::mem::take(&mut state.asleep) || self.short {
            self.alarm.notify_one();
        }
    }

    /// Whether so many writes wait that only what must be kept is.
    fn is_crowded(&self, state: &GateState) -> bool {
        self.max_pending
            .is_some_and(|max| state.pending >= max.get())
    }

    /// Whether only what must be kept is. That is so while too many writes
    /// wait, and while the disk is late.
    fn keeps_the_last(&self, state: &GateState, now: Instant) -> bool {
        self.is_crowded(state)
            || state
                .waiting_since
                .is_some_and(|since| now.saturating_duration_since(since) >= self.late_after)
    }

    /// Hands `request` over once no write is kept as the last of its row. A
    /// disk that is late gets those later, all at once, so what follows them
    /// does not make it take them now.
    fn hand_over_after_latest(
        &self,
        state: &mut GateState,
        request: Request,
    ) -> Result<(), String> {
        if let Some(why) = &state.closed {
            return Err(why.to_string());
        }
        if state.latest.is_empty() {
            let requests = self.requests.upgrade().ok_or(STOPPED)?;
            requests.send(request).map_err(|_| STOPPED)?;
        } else {
            state.after_latest.push(request);
            self.go_on_when_nothing_waits(state);
        }
        Ok(())
    }

    /// Hands over what is kept when somebody waits for that, and no commit is
    /// to come that would do so.
    fn go_on_when_nothing_waits(&self, state: &mut GateState) {
        if state.waiting() == 0 && !state.after_latest.is_empty() {
            self.go_on_with_latest(state, None);
        }
    }

    /// Hands over the kept write of the row `of`, or every one.
    fn go_on_with_latest(&self, state: &mut GateState, of: Option<&RowName>) {
        let mut kept: Vec<_> = match of {
            Some(row) => state.latest.remove(row).into_iter().collect(),
            None => std::mem::take(&mut state.latest).into_values().collect(),
        };
        kept.sort_by_key(|(place, _)| *place);
        let after = if state.latest.is_empty() {
            std::mem::take(&mut state.after_latest)
        } else {
            Vec::new()
        };
        if kept.is_empty() && after.is_empty() {
            return;
        }
        // Without a sender the store is gone.
        let Some(requests) = self.requests.upgrade() else {
            return;
        };
        for (_, write) in kept {
            if requests
                .send(Request::Work(None, Work::Write(write)))
                .is_ok()
            {
                self.accepted(state);
            }
        }
        for request in after {
            drop(requests.send(request));
        }
    }

    /// Records how many writes the node's thread keeps for operations that
    /// still run.
    fn parked(&self, parked: u64) {
        self.go_on(parked, &[]);
    }

    /// As [`Self::parked`], when `ended` wait for no other operation any more.
    fn go_on(&self, parked: u64, ended: &[OperationId]) {
        let mut state = self.lock();
        for operation in ended {
            if let Some(waiting) = state.waits.get_mut(operation)
                && waiting.behind.take().is_some()
            {
                waiting.queued = Instant::now();
            }
        }
        if state.parked != parked {
            state.parked = parked;
            self.wait_or_rest(&mut state, Instant::now());
            self.go_on_when_nothing_waits(&mut state);
        }
        drop(state);
    }

    /// Records that `operation` waits for `running`.
    fn waits_behind(&self, operation: OperationId, running: Vec<OperationId>) {
        let mut state = self.lock();
        if let Some(waiting) = state.waits.get_mut(&operation) {
            waiting.behind = Some(running);
        }
        self.wake(&mut state);
        drop(state);
    }

    /// Notes since when writes wait, once their number changed. `last` is when
    /// one was last stored.
    fn wait_or_rest(&self, state: &mut GateState, last: Instant) {
        if state.waiting() == 0 {
            self.waits_since(state, None);
            state.marks.clear();
        } else {
            if state.waiting_since.is_none_or(|since| since < last) {
                self.waits_since(state, Some(last));
            }
            if state.marks.is_empty() {
                state.mark(Instant::now());
            }
            self.wake(state);
        }
        self.health.set_oldest_since(state.oldest());
    }

    /// Records that `writes` more are done with, how many are parked, and what
    /// the disk now holds.
    fn committed(&self, writes: u64, parked: u64, stored: Stored) {
        let mut state = self.lock();
        state.pending = state.pending.saturating_sub(writes);
        state.parked = parked;
        state.stored = stored;
        if writes > 0 {
            state.stored_at = Instant::now();
        }
        let done = state.accepted.saturating_sub(state.waiting());
        while state.marks.front().is_some_and(|(write, _)| *write <= done) {
            state.marks.pop_front();
        }
        let last = state.stored_at;
        self.wait_or_rest(&mut state, last);
        // Whoever follows them would wait for as long as too many come.
        if !state.latest.is_empty() && (!self.is_crowded(&state) || !state.after_latest.is_empty())
        {
            self.go_on_with_latest(&mut state, None);
        }
        drop(state);
        self.moved.notify_all();
    }

    /// Answers those who wait for `operations`. One that was answered before
    /// hears nothing more.
    fn answer(
        &self,
        operations: impl IntoIterator<Item = OperationId>,
        outcome: &Result<(), NotStored>,
    ) {
        let mut state = self.lock();
        let answered: Vec<_> = operations
            .into_iter()
            .filter_map(|operation| state.waits.remove(&operation))
            .collect();
        drop(state);
        for waiting in answered {
            waiting.tell(outcome.clone());
        }
    }

    /// Waits for `delay` before a close tries the disk again. Returns whether
    /// it still should.
    fn rest(&self, delay: Duration) -> bool {
        let (state, _) = self
            .moved
            .wait_timeout_while(self.lock(), delay, |state| !state.abandoned)
            .unwrap_or_else(PoisonError::into_inner);
        !state.abandoned
    }

    fn recovered(&self) {
        self.lock().failure = None;
        self.moved.notify_all();
    }

    fn failed(&self, error: String) {
        self.lock().failure = Some(error);
        self.moved.notify_all();
    }

    fn close(&self, why: &str) {
        self.lock().closed.get_or_insert_with(|| why.into());
        self.moved.notify_all();
    }

    /// Says that the node's thread is gone, to everybody who waits for it.
    fn end(&self) {
        let mut state = self.lock();
        state.ended = true;
        let waits = std::mem::take(&mut state.waits);
        drop(state);
        let why = self.why_stopped();
        self.alarm.notify_all();
        for waiting in waits.into_values() {
            waiting.tell(Err(NotStored::Unknown(why.clone())));
        }
    }

    /// Why the node stopped, when it did because its journal is lost.
    fn lost(&self) -> Option<String> {
        self.lost.get().map(|why| {
            format!(
                "the node stopped, because its journal cannot be read any more. Restore the data \
                 folder and start again: {why}"
            )
        })
    }

    fn why_stopped(&self) -> String {
        self.lost().unwrap_or_else(|| STOPPED.to_owned())
    }

    fn start_watch(gate: &Arc<Self>, limit: Option<Duration>) -> Result<(), StartError> {
        let watched = Arc::clone(gate);
        std::thread::Builder::new()
            .name("myko-node-watch".to_owned())
            .spawn(move || watched.watch(limit))
            .map(drop)
            .map_err(|error| StartError::Thread(error.to_string()))
    }

    /// Watches the disk until the node's thread is gone: ends the wait of an
    /// operation when nothing was stored for `limit`, and logs a disk that
    /// hangs for as long as it does.
    fn watch(&self, limit: Option<Duration>) {
        let mut logs_after = HANG_LOGGED_AFTER;
        let mut state = self.lock();
        while !state.ended {
            let now = Instant::now();
            let idle = state.waiting_since.map_or(Duration::ZERO, |since| {
                now.saturating_duration_since(since.max(state.stored_at))
            });
            if idle < HANG_LOGGED_AFTER && logs_after > HANG_LOGGED_AFTER {
                logs_after = HANG_LOGGED_AFTER;
                drop(state);
                tracing::info!("writes reach the disk of the node store again");
                state = self.lock();
                continue;
            }
            if state.waiting_since.is_none() && state.waits.is_empty() {
                state.asleep = true;
                state = self
                    .alarm
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            if idle >= logs_after {
                let (writes, operations) = (state.waiting(), state.waits.len());
                let failure = state.failure.clone();
                drop(state);
                // A disk that answers with errors is logged at each try.
                if failure.is_none() {
                    tracing::warn!(
                        writes,
                        operations,
                        nothing_stored_for = ?idle,
                        gives_up_after = ?limit,
                        "no write is reaching the disk of the node store, and it returns no error"
                    );
                }
                logs_after = idle
                    .saturating_mul(2)
                    .min(idle.saturating_add(HANG_LOGGED_AT_MOST));
                state = self.lock();
                continue;
            }
            // As the health counts it, so that no error comes before that says
            // the same.
            let stored_at = state
                .stored_at
                .max(state.waiting_since.unwrap_or(state.stored_at));
            let until = |waiting: &Waiting| waiting.until(stored_at, limit);
            let late: Vec<_> = state
                .waits
                .iter()
                .filter(|(_, waiting)| until(waiting).is_some_and(|until| until <= now))
                .map(|(operation, _)| *operation)
                .collect();
            if let Some(limit) = limit
                && !late.is_empty()
            {
                let why = |id| (id, state.late(id, limit));
                let late: Vec<_> = late.into_iter().map(why).collect();
                drop(state);
                for (operation, why) in late {
                    self.answer([operation], &Err(NotStored::Unknown(why)));
                }
                state = self.lock();
                continue;
            }
            let logs_in = logs_after.saturating_sub(idle);
            let rests = state
                .waits
                .values()
                .filter_map(until)
                .map(|until| until.saturating_duration_since(now))
                .chain([logs_in])
                .min()
                .unwrap_or(logs_in);
            state = self
                .alarm
                .wait_timeout(state, rests)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(state);
    }
}

/// Why a wait for the disk ended with no answer.
fn nothing_reached(limit: Duration, failure: Option<&str>) -> String {
    let failure = failure.map_or_else(
        || {
            ". The disk returned no error. It may hang, or one commit may take longer than the \
             limit: the store cannot tell which"
                .to_owned()
        },
        |why| format!(". The disk: {why}"),
    );
    format!(
        "nothing reached the disk for {limit:?} (raise {FLUSH_TIMEOUT_ENV}, or set it to 0 to \
         wait without limit){failure}"
    )
}

/// Has the node's thread end the operations that wrote to the store.
struct Operations {
    requests: flume::Sender<Request>,
    gate: Arc<Gate>,
}

impl Operations {
    fn end(&self, ending: Ending, waiting: Waiting) {
        let id = ending.id;
        let mut state = self.gate.lock();
        state.running.remove(&id);
        if self.gate.closing.load(Ordering::Acquire) {
            self.gate.moved.notify_all();
        }
        // The end of a transaction is no write and is not counted. Who reads
        // the history needs it there, so the node's thread answers that.
        if !waiting.wrote && ending.asks.is_none() && state.is_settled() {
            drop(state);
            waiting.tell(Ok(()));
            return;
        }
        let later = if ending.asks.is_some() {
            // A flush, a load and an undo have the disk tried now.
            self.gate.go_on_with_latest(&mut state, None);
            false
        } else {
            state.keeps_one_of(&ending.rests_on)
        };
        let request = Request::End(Box::new(ending));
        let sent = if later {
            self.gate.hand_over_after_latest(&mut state, request)
        } else {
            self.send(&state, request)
        };
        if let Err(why) = sent {
            drop(state);
            waiting.tell(Err(NotStored::Unknown(why)));
            return;
        }
        state.waits.insert(id, waiting);
        self.gate.wake(&mut state);
        drop(state);
    }

    fn send(&self, state: &GateState, request: Request) -> Result<(), String> {
        if let Some(why) = &state.closed {
            return Err(why.to_string());
        }
        self.requests.send(request).map_err(|_| STOPPED.to_owned())
    }

    /// Waits for what `rests_on` names, and for no operation for longer than
    /// the limit after `since`. Returns what else is not on the disk.
    fn settle(&self, rests_on: RestsOn, since: Instant) -> Result<RestsOn, String> {
        let own = Operation::current().map(|operation| operation.id());
        drop(self.gate.enter(own)?);
        let lacks = Arc::<Mutex<RestsOn>>::default();
        let (told, tell) = flume::bounded(1);
        self.end(
            Ending {
                id: OperationId::fresh(),
                rests_on: Arc::new(rests_on),
                asks: Some(Asks {
                    own,
                    lacks: Arc::clone(&lacks),
                }),
            },
            Waiting::new(
                since,
                false,
                Box::new(move |stored| drop(told.send(stored))),
            ),
        );
        match tell.recv() {
            Ok(Ok(())) => {}
            Ok(Err(NotStored::RestsOn(why))) => return Err(why),
            Ok(Err(why)) => return Err(why.to_string()),
            Err(_) => return Err(self.gate.why_stopped()),
        }
        let mut lacks = lacks.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(std::mem::take(&mut lacks))
    }
}

impl StoresOperations for Operations {
    fn ended(&self, id: OperationId, end: End, then: WhenStored) {
        let ending = Ending {
            id,
            rests_on: end.rests_on,
            asks: None,
        };
        self.end(ending, Waiting::new(Instant::now(), end.wrote, then));
    }

    fn stands(&self, id: OperationId, end: End) {
        let mut state = self.gate.lock();
        // Now and not later: what it writes next is no part of this.
        if state.keeps_one_of(&end.rests_on) {
            self.gate.go_on_with_latest(&mut state, None);
        }
        // A store that is closed says so to what follows.
        drop(self.send(&state, Request::Stands(id, end.rests_on)));
        drop(state);
    }

    fn is_settled(&self) -> bool {
        self.gate.lock().is_settled()
    }

    fn is_crowded(&self) -> bool {
        self.gate.is_crowded(&self.gate.lock())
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
        self.gate.end();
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
    held: BTreeMap<&'static str, String>,
    rows: Vec<Found>,
    history: Arc<History>,
    live: Arc<Live>,
}

/// One row as the node shows it.
struct Found {
    ty: TypeName,
    id: Arc<str>,
    row: Option<Result<Value, NotLoaded>>,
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
        Self::open_reading(path, options, Readers::default())
    }

    /// As [`Self::open_with`], with what reads the rows of an older major of a
    /// package. If the store holds such rows and `readers` reads all of them,
    /// they are rewritten and the package's level is raised, once and for
    /// good. If not, the store holds the package: its rows stay as they are,
    /// the server does not get them, and writes of its types are refused.
    ///
    /// # Errors
    ///
    /// See [`Self::open`].
    pub fn open_reading(
        path: impl Into<PathBuf>,
        options: StoreOptions,
        readers: Readers,
    ) -> Result<Self, StartError> {
        let folder = DataFolder::open(path)?;
        folder.journal_not_gone()?;
        let path = folder.journal_file();
        let open = |path: &PathBuf| RedbJournal::open(path, myko_journal_redb::Options::default());
        let journal = open(&path).map_err(|error| StartError::JournalOpen {
            path: path.clone(),
            error,
        })?;
        let lost = Lost::default();
        let found = Arc::clone(&lost);
        let reopen = move || {
            // An open makes a journal where none is. This one was there.
            match path.try_exists() {
                Ok(true) => open(&path).map_err(|error| {
                    let text = error.to_string();
                    if error.is_of_the_file() {
                        found.get_or_init(|| text.clone());
                    }
                    JournalError(text)
                }),
                Ok(false) => Err(JournalError(format!("{} is gone", path.display()))),
                Err(error) => Err(JournalError(error.to_string())),
            }
        };
        let journal = Grouped::reopening(journal, Box::new(reopen));
        Self::start_until(folder, journal, options, readers, Step::Marked, lost)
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
        let journal = Grouped::new(journal);
        Self::start_until(
            folder,
            journal,
            options,
            Readers::default(),
            Step::Marked,
            Lost::default(),
        )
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
        Self::start_until(
            folder,
            journal,
            options,
            Readers::default(),
            Step::Marked,
            Lost::default(),
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the thread, what it opened and what watches it are put together in one place"
    )]
    fn start_until<J: Journal + Send + 'static>(
        folder: DataFolder,
        journal: Grouped<J>,
        options: StoreOptions,
        readers: Readers,
        until: Step,
        lost: Lost,
    ) -> Result<Self, StartError> {
        if let Some((name, packages)) = item_origin_conflicts().into_iter().next() {
            return Err(StartError::TypeDefinedTwice {
                name: name.to_owned(),
                packages,
            });
        }
        let packages = levels::packages()?;
        let (key, born) = folder.identity(&journal)?;
        let mut seed = [0_u8; 32];
        getrandom::fill(&mut seed).map_err(|error| StartError::NoEntropy(error.to_string()))?;

        let health = Arc::new(PersistHealth::with_stall_limit(options.stall_limit));
        let (requests, waiting) = flume::unbounded();
        let gate = Arc::new(Gate::new(
            Arc::clone(&health),
            requests.downgrade(),
            &options,
            lost,
        ));
        let intake = Intake {
            gate: Arc::clone(&gate),
            waiting,
        };
        let (opened, open) = flume::bounded(1);
        let worker_health = Arc::clone(&health);
        let path = folder.path().to_owned();
        let worker = std::thread::Builder::new()
            .name("myko-node-store".to_owned())
            .spawn(move || {
                // NOTE(ts): the node is built here because its clock and
                // random source need not be `Send`. It never leaves this
                // thread.
                let gate = Arc::clone(&intake.gate);
                match Worker::open(
                    journal,
                    key,
                    born,
                    seed,
                    readers.build(&packages),
                    &packages,
                    worker_health,
                    gate,
                    options,
                    until,
                    path,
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
        Gate::start_watch(&gate, options.flush_limit)?;
        if !report.marked && until == Step::Marked {
            folder.mark(&report.key, report.chain)?;
        }

        // In the health for as long as the store is open: the log line of a
        // start scrolls away, and the rows stay out of sight.
        health.set_limited(limited(&report.held));

        let node = report.node;
        let host_id = host_id_of(&node);
        let source = host_id.to_string();
        let held = report
            .rows
            .into_iter()
            .map(|found| Held::of(found, &source))
            .collect();
        tracing::info!(
            node = %node,
            host_id = %host_id,
            owner = %report.owner,
            folder = %folder.path().display(),
            "node store open"
        );
        Operation::expect_stores();
        let ends = Arc::new(Operations {
            requests: requests.clone(),
            gate: Arc::clone(&gate),
        });
        let operations: Arc<dyn StoresOperations> = ends.clone();
        let persister = Arc::new(NodePersister {
            operations,
            ends,
            requests,
            history: report.history.identity(),
            health,
            options,
            gate,
            held: report.held,
        });
        persister.check_what_is_unreadable(&report.history);
        Ok(Self {
            persister,
            node,
            owner: report.owner,
            chain: report.chain,
            host_id,
            held: Mutex::new(Some(held)),
            left: Mutex::default(),
            history: Arc::new(Provider::new(report.history, report.live)),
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

    /// What is on the disk and what waits. It is read from memory, so it
    /// answers at once while the disk hangs, and while and after the store
    /// closes.
    #[must_use]
    pub fn status(&self) -> Status {
        let state = self.persister.gate.lock();
        let kept = u64::try_from(state.latest.len()).unwrap_or(u64::MAX);
        let pending = state.pending.saturating_add(kept);
        let (stored, failure) = (state.stored, state.failure.clone());
        drop(state);
        let left = self
            .left
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Status {
            head: stored.head,
            entries: stored.entries,
            commits: stored.commits,
            writing: stored.writing,
            committing: stored.committing,
            pending,
            failure: failure.or_else(|| self.persister.health.stalled()),
            held: left.held,
            unregistered: left.unregistered,
            undecodable: left.undecodable,
            collisions: left.collisions,
        }
    }

    /// Waits until every write handed over before this call is on the disk. A
    /// command is stored as a whole, so this waits for every one that runs, for
    /// the limit that [`FLUSH_TIMEOUT_ENV`] sets at most. A command that wrote
    /// something cannot flush, because it would wait for itself.
    ///
    /// # Errors
    ///
    /// Returns an error if a write since the last flush cannot be an entry, if
    /// the disk refused the commit, or if nothing reached the disk for the
    /// limit that [`FLUSH_TIMEOUT_ENV`] sets. Returns
    /// [`CLOSED`] once [`Self::close`] began.
    pub fn flush(&self) -> Result<(), String> {
        self.persister.flush()
    }

    /// Makes every write that returned Ok durable, and stops the node's
    /// thread. When this returns Ok, each of them is on the disk.
    ///
    /// From the moment this begins, a new `persist` or `flush` returns
    /// [`CLOSED`] and does not block. A command that wrote something before can
    /// go on, and this waits for its end, for the limit that
    /// [`FLUSH_TIMEOUT_ENV`] sets at most. After that nothing of it is stored,
    /// nor of what rests on it, and this returns an error.
    ///
    /// It goes on for as long as writes reach the disk, and logs how far it
    /// is. A disk that fails is tried again after each
    /// [`StoreOptions::retry_delay`]. When nothing was stored for the limit
    /// that [`FLUSH_TIMEOUT_ENV`] sets, it gives up. A later call returns what
    /// the first returned.
    ///
    /// # Errors
    ///
    /// Returns an error if it gave up, with the number of writes that are not
    /// on the disk, or if a
    /// write since the last flush was refused. A refusal that a flush already
    /// returned is not repeated.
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
        let mut state = self.persister.until_commands_ended();
        if state.closed.is_none() {
            self.persister.gate.go_on_with_latest(&mut state, None);
        }
        let sent = self
            .persister
            .hand_over(&state, Request::Stop(reply))
            .map_err(|_| Unanswered::Stopped);
        state.closed.get_or_insert_with(|| CLOSED.into());
        let backlog = state.pending;
        drop(state);
        self.persister.gate.moved.notify_all();
        if backlog > 0 {
            tracing::info!(
                writes = backlog,
                "closing the node store; accepted writes still wait for the disk"
            );
        }
        let mut answered = sent.and_then(|()| self.persister.wait(&answer, Some(backlog)));
        if matches!(answered, Err(Unanswered::Late(_))) {
            self.persister.gate.lock().abandoned = true;
            self.persister.gate.moved.notify_all();
            // A disk that fails answers now, and the thread ends with it. Only
            // one that hangs does not.
            if let Ok(last) = answer.recv_timeout(LAST_WAIT) {
                answered = Ok(last);
            }
        }
        let last = match answered {
            // NOTE(ts): the thread is left to the disk it hangs in. Its
            // commit can still land, and nothing waits for it.
            Err(Unanswered::Late(why)) => {
                let lost = self.persister.gate.lock().pending;
                Err(not_stored(lost, &why))
            }
            _ if worker.join().is_err() => Err("the node store's thread panicked".to_owned()),
            Err(Unanswered::Stopped) => {
                let lost = self.persister.gate.lock().pending;
                let why = self.persister.gate.why_stopped();
                Err(if lost > 0 {
                    not_stored(lost, &why)
                } else {
                    why
                })
            }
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
        // What was written since the store opened is not in what it held then.
        let held = if self.persister.gate.lock().accepted > 0 {
            let source = self.host_id.to_string();
            let rows = self.persister.rows()?.into_iter();
            rows.map(|found| Held::of(found, &source)).collect()
        } else {
            held
        };
        let mut kept: BTreeMap<String, u64> = BTreeMap::new();
        let mut unregistered: BTreeMap<String, u64> = BTreeMap::new();
        let mut undecodable: BTreeMap<String, Undecodable> = BTreeMap::new();
        let mut collisions: BTreeMap<String, CollidedRows> = BTreeMap::new();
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
                Err(why) => Err(why.clone()),
            };
            if let Err(why) = &outcome {
                load.leave(&ty.name, id, why);
            }
            match outcome {
                Ok(()) => {}
                Err(NotLoaded::Held) => {
                    let count = kept.entry(ty.to_string()).or_default();
                    *count = count.saturating_add(1);
                }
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
        for ty in registered_entity_types() {
            if item_origin(ty).is_some_and(|here| self.persister.held.contains_key(here.package)) {
                load.hold_type(ty);
            }
        }
        log_left(&kept, &unregistered, &undecodable, &collisions);
        *self.left.lock().unwrap_or_else(PoisonError::into_inner) = Left {
            held: kept,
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

    fn history(&self) -> Option<Arc<dyn HistoryReplayProvider>> {
        let provider: Arc<dyn HistoryReplayProvider> = self.history.clone();
        Some(provider)
    }
}

/// How many rows the log names for each type and reason.
const IDS_LOGGED: usize = 5;

/// The rows of one type that hold a collision.
#[derive(Default)]
struct CollidedRows<'a> {
    count: u64,
    /// The first of them, each with the fields that collide, the entry of
    /// each value and its writer.
    first: Vec<(Arc<str>, &'a Vec<String>)>,
}

/// The rows of one type that did not decode.
struct Undecodable {
    count: u64,
    ids: Vec<Arc<str>>,
    /// Why the first of them did not.
    error: String,
}

/// Logs what the server did not get, and what collides.
fn log_left(
    kept: &BTreeMap<String, u64>,
    unregistered: &BTreeMap<String, u64>,
    undecodable: &BTreeMap<String, Undecodable>,
    collisions: &BTreeMap<String, CollidedRows>,
) {
    for (ty, rows) in kept {
        tracing::error!(
            r#type = %ty,
            rows,
            "the type's package is held; its rows were not loaded and stay in the journal"
        );
    }
    for (ty, rows) in unregistered {
        tracing::warn!(
            r#type = %ty,
            rows,
            "this server registers no such entity type; its rows were not loaded and stay in \
             the journal"
        );
    }
    for (ty, found) in undecodable {
        tracing::error!(
            r#type = %ty,
            rows = found.count,
            first_ids = ?found.ids,
            first_error = %found.error,
            "rows do not decode as their type; they were not loaded and stay in the journal"
        );
    }
    for (ty, found) in collisions {
        tracing::error!(
            r#type = %ty,
            rows = found.count,
            first_rows = ?found.first,
            "changes made without sight of each other collide in rows of this type; each \
             field shows its first entry, and the next local write that changes the field, or \
             removes the row, replaces them all"
        );
    }
}

/// What a write and a flush return once [`NodeStore::close`] began.
pub const CLOSED: &str = "the node store is closed";
const STOPPED: &str = "the node store has stopped";

/// What a command hears that flushes, or undoes what it wrote itself.
const OWN_WRITES: &str = "the command that asks wrote some of it itself, and what a command wrote \
                          is stored at its end";

fn not_stored(writes: u64, why: &str) -> String {
    format!("{writes} accepted write(s) are not on the disk: {why}")
}

fn part_refused(why: &str) -> NotStored {
    NotStored::Unknown(format!("a part of it was refused: {why}"))
}

/// Why the node's thread gave no answer.
enum Unanswered {
    /// The wait passed its limit.
    Late(String),
    Stopped,
}

impl NodePersister {
    /// Waits for the commands that wrote something and still run, until the
    /// limit. Nothing more comes in from others.
    fn until_commands_ended(&self) -> MutexGuard<'_, GateState> {
        let own = Operation::current().map(|operation| operation.id());
        let runs = |state: &mut GateState| {
            state.closed.is_none() && state.running.keys().any(|id| Some(*id) != own)
        };
        let mut state = self.gate.lock();
        if runs(&mut state) {
            let names = state.names(state.running.keys());
            tracing::info!(commands = %names, "closing the node store; it waits for their end");
        }
        let moved = &self.gate.moved;
        match self.options.flush_limit {
            Some(limit) => {
                moved
                    .wait_timeout_while(state, limit, runs)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => moved
                .wait_while(state, runs)
                .unwrap_or_else(PoisonError::into_inner),
        }
    }

    /// Sends `request` to the node's thread, unless the store is closed. The
    /// caller holds the gate, so a close cannot begin in between.
    fn hand_over(&self, state: &GateState, request: Request) -> Result<(), String> {
        if let Some(why) = &state.closed {
            return Err(why.to_string());
        }
        self.requests.send(request).map_err(|_| STOPPED.to_owned())
    }

    /// Waits for an answer of the node's thread, until nothing has reached the
    /// disk for the flush limit. `closing` is what waited when a close began,
    /// and makes this log how far it is.
    fn wait<T>(&self, answer: &flume::Receiver<T>, closing: Option<u64>) -> Result<T, Unanswered> {
        let began = Instant::now();
        let mut logged = began;
        loop {
            let stored_at = self.gate.lock().stored_at.max(began);
            let gives_up = self
                .options
                .flush_limit
                .and_then(|limit| stored_at.checked_add(limit));
            let logs = closing.and_then(|_| logged.checked_add(CLOSE_LOGGED_EVERY));
            let answered = gives_up.into_iter().chain(logs).min().map_or_else(
                || {
                    answer
                        .recv()
                        .map_err(|_| flume::RecvTimeoutError::Disconnected)
                },
                |until| answer.recv_deadline(until),
            );
            match answered {
                Ok(answer) => return Ok(answer),
                Err(flume::RecvTimeoutError::Disconnected) => return Err(Unanswered::Stopped),
                Err(flume::RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            let state = self.gate.lock();
            let stored_at = state.stored_at.max(began);
            let idle = now.saturating_duration_since(stored_at);
            if let Some(limit) = self.options.flush_limit
                && idle >= limit
            {
                return Err(Unanswered::Late(nothing_reached(
                    limit,
                    state.failure.as_deref(),
                )));
            }
            let (left, failure) = (state.pending, state.failure.clone());
            drop(state);
            if let Some(backlog) = closing
                && logs.is_some_and(|at| at <= now)
            {
                let stored = backlog.saturating_sub(left);
                if stored_at > logged {
                    tracing::info!(
                        stored,
                        left,
                        "closing the node store; writes are reaching the disk"
                    );
                } else {
                    tracing::warn!(
                        stored,
                        left,
                        nothing_stored_for = ?idle,
                        gives_up_after = ?self.options.flush_limit,
                        failure,
                        "closing the node store; no write is reaching the disk"
                    );
                }
                logged = now;
            }
        }
    }

    /// Has the node's thread try the journal when `history` cannot read it.
    fn check_what_is_unreadable(self: &Arc<Self>, history: &History) {
        let persister = Arc::downgrade(self);
        history.when_unreadable(move || {
            if let Some(persister) = persister.upgrade()
                && let Ok(state) = persister.gate.enter(None)
            {
                drop(persister.hand_over(&state, Request::Check));
            }
        });
    }

    /// What the node's thread answers, once it does.
    fn answer<T>(&self, answer: &flume::Receiver<Result<T, String>>) -> Result<T, String> {
        match self.wait(answer, None) {
            Ok(answer) => answer,
            Err(Unanswered::Late(why)) => Err(why),
            Err(Unanswered::Stopped) => Err(self.gate.why_stopped()),
        }
    }

    /// Every row as the node shows it, with all that was handed over so far.
    fn rows(&self) -> Result<Vec<Found>, String> {
        self.ends.settle(RestsOn::everything(), Instant::now())?;
        let (reply, answer) = flume::bounded(1);
        let state = self.gate.enter(None)?;
        self.hand_over(&state, Request::Rows(reply))?;
        drop(state);
        self.answer(&answer)
    }

    /// The operation this thread works for, which then waits for the store.
    fn operation(&self) -> Option<OperationId> {
        let operation = Operation::current()?;
        operation.join(&self.operations);
        Some(operation.id())
    }

    /// Queues `whole` as one commit, or as a part of the commit of `operation`.
    fn accept_whole(
        &self,
        operation: Option<OperationId>,
        whole: Whole,
    ) -> Result<(), PersistError> {
        let Some(first) = whole.writes.first() else {
            return Ok(());
        };
        for write in &whole.writes {
            self.can_be_stored(&write.record)?;
        }
        let entity_type = Arc::clone(&first.record.event.item_type);
        let mut state = self
            .gate
            .enter(operation)
            .map_err(|closed| self.refuse(&first.record.event, closed))?;
        if !state.latest.is_empty() {
            for write in &whole.writes {
                self.gate.go_on_with_latest(&mut state, Some(&write.row()));
            }
        }
        let count = whole.writes.len();
        self.hand_over(
            &state,
            Request::Work(operation, Work::Whole(Box::new(whole))),
        )
        .map_err(|message| PersistError {
            entity_type,
            message,
        })?;
        state.runs(operation);
        for _ in 0..count {
            self.health.record_enqueue();
            self.gate.accepted(&mut state);
        }
        drop(state);
        Ok(())
    }

    /// Refuses a write that no entry can say.
    fn can_be_stored(&self, record: &EventRecord) -> Result<(), PersistError> {
        let event = &record.event;
        let Some(origin) = item_origin(&event.item_type) else {
            return Err(self.refuse(event, NO_ORIGIN.to_owned()));
        };
        if let Some(why) = self.held.get(origin.package) {
            return Err(self.refuse(event, why.clone()));
        }
        if event.item.get("id").and_then(Value::as_str).is_none() {
            return Err(self.refuse(event, "the row has no text id".to_owned()));
        }
        history::origin_of(record)
            .map(drop)
            .map_err(|why| self.refuse(event, why))
    }

    fn refuse(&self, event: &MEvent, message: String) -> PersistError {
        self.health.record_dropped(message.clone());
        PersistError {
            entity_type: Arc::clone(&event.item_type),
            message,
        }
    }
}

/// Why a type that lacks an `ItemOriginRegistration` is refused.
const NO_ORIGIN: &str = "the type does not say which package defines it, so its entries cannot \
                         name it. Define it with #[myko_item].";

impl Persister for NodePersister {
    fn refuses_type(&self, entity_type: &str) -> Option<String> {
        item_origin(entity_type)
            .is_none()
            .then(|| NO_ORIGIN.to_owned())
    }

    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.persist_record(EventRecord {
            event,
            provenance: None,
        })
    }

    fn persist_record(&self, record: EventRecord) -> Result<(), PersistError> {
        self.persist_record_with_preview(record, None)
    }

    fn wants_undo_preview(&self) -> bool {
        true
    }

    fn supports_provenance(&self) -> bool {
        true
    }

    fn history_identity(&self) -> Option<String> {
        Some(self.history.clone())
    }

    fn complete_transaction(&self, tx: &str, user: &UserId) -> Result<(), String> {
        let work = Work::Finish(finish_of(tx, user));
        let operation = self.operation();
        let mut state = self.gate.enter(operation)?;
        self.hand_over(&state, Request::Work(operation, work))?;
        state.runs(operation);
        drop(state);
        Ok(())
    }

    fn persist_record_with_preview(
        &self,
        record: EventRecord,
        preview: Option<Arc<UndoPreviewInput>>,
    ) -> Result<(), PersistError> {
        self.can_be_stored(&record)?;
        let operation = self.operation();
        let entity_type = Arc::clone(&record.event.item_type);
        let is_users = record
            .provenance
            .as_ref()
            .is_some_and(|by| by.actor_user_id.is_some());
        let write = Box::new(Write { record, preview });
        let mut state = match self.gate.enter(operation) {
            Ok(state) => state,
            Err(closed) => return Err(self.refuse(&write.record.event, closed)),
        };
        if let Some(why) = &state.closed {
            let why = why.to_string();
            drop(state);
            return Err(self.refuse(&write.record.event, why));
        }
        let crowded = self.gate.keeps_the_last(&state, Instant::now());
        if crowded || !state.latest.is_empty() {
            let row = write.row();
            if operation.is_some() || is_users {
                self.gate.go_on_with_latest(&mut state, Some(&row));
            } else if crowded || state.latest.contains_key(&row) {
                state.kept = state.kept.saturating_add(1);
                let place = state.kept;
                if state.latest.insert(row, (place, write)).is_none() {
                    self.health.record_enqueue();
                }
                return Ok(());
            }
        }
        self.health.record_enqueue();
        if let Err(message) = self.hand_over(&state, Request::Work(operation, Work::Write(write))) {
            drop(state);
            self.health.record_error(message.clone());
            return Err(PersistError {
                entity_type,
                message,
            });
        }
        state.runs(operation);
        self.gate.accepted(&mut state);
        drop(state);
        Ok(())
    }

    fn settle(&self, rests_on: &RestsOn, since: Instant) -> Result<RestsOn, String> {
        self.ends.settle(rests_on.clone(), since)
    }

    fn announce(&self, record: &EventRecord) {
        let operation = self.operation();
        if let Some(id) = operation
            && let Ok(mut state) = self.gate.enter(operation)
            && self
                .hand_over(&state, Request::Announce(id, Box::new(record.clone())))
                .is_ok()
        {
            state.runs(operation);
        }
    }

    fn persist_whole(
        &self,
        writes: Vec<GroupedWrite>,
        finished: Option<(&str, &UserId)>,
    ) -> Result<(), String> {
        if writes.is_empty() {
            return Ok(());
        }
        let operation = self.operation();
        if operation.is_none() {
            // Nobody else waits for it, so this does.
            let (taken, unstored) = Operation::run(|| self.persist_whole(writes, finished));
            taken?;
            return unstored.wait().map_err(|why| why.to_string());
        }
        let whole = Whole {
            writes: writes
                .into_iter()
                .map(|GroupedWrite { record, preview }| Write { record, preview })
                .collect(),
            finish: finished.map(|(tx, user)| finish_of(tx, user)),
        };
        self.accept_whole(operation, whole)
            .map_err(|error| error.to_string())
    }

    /// Queues the batch as one commit, and returns before it is on the disk.
    /// The answer to the command that made it waits for the disk, as for every
    /// other write. Only this server writes the journal, so the guard holds. A
    /// crash leaves the whole batch or none of it.
    // NOTE(ts): a batch that waited here and then failed would still be stored
    // once the disk is back, while the caller had applied nothing of it.
    fn persist_checked(
        &self,
        records: Vec<EventRecord>,
        _guard: &RevisionGuard,
    ) -> Result<(), CheckedPersistError> {
        let writes = records.into_iter().map(|record| Write {
            record,
            preview: None,
        });
        let whole = Whole {
            writes: writes.collect(),
            finish: None,
        };
        self.accept_whole(self.operation(), whole)
            .map_err(CheckedPersistError::Failed)
    }

    fn flush(&self) -> Result<(), String> {
        self.ends.settle(RestsOn::everything(), Instant::now())?;
        let (reply, answer) = flume::bounded(1);
        let state = self.gate.enter(None)?;
        self.hand_over(&state, Request::Barrier(reply))?;
        drop(state);
        self.answer(&answer)
    }

    fn operations(&self) -> Option<Arc<dyn StoresOperations>> {
        Some(Arc::clone(&self.operations))
    }

    fn closed(&self) -> bool {
        self.gate.closing.load(Ordering::Acquire)
    }

    fn health(&self) -> Arc<PersistHealth> {
        Arc::clone(&self.health)
    }
}

fn pair_of(finish: &Finish) -> (Arc<str>, Arc<str>) {
    (Arc::clone(&finish.transaction), Arc::clone(&finish.user))
}

fn finish_of(tx: &str, user: &UserId) -> Finish {
    Finish {
        transaction: tx.into(),
        user: Arc::from(user.as_ref()),
    }
}

/// The time limit the variable `name` states, in seconds.
fn time_limit(name: &str, default: Duration) -> Result<Option<Duration>, StartError> {
    match number(name) {
        Ok(None) => Ok(Some(default)),
        Ok(Some(0)) => Ok(None),
        Ok(Some(seconds)) => Ok(Some(Duration::from_secs(seconds))),
        Err(()) => Err(StartError::TimeLimit(format!(
            "{name} must be a non-negative integer number of seconds (0 disables \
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

/// The system's clock. It keeps the time it gave last, which is the time in
/// the entry the node wrote last.
struct SystemClock {
    gave: Rc<Cell<u64>>,
}

impl Clock for SystemClock {
    fn now(&self) -> WallTime {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let millis = u64::try_from(millis).unwrap_or(u64::MAX);
        self.gave.set(millis);
        WallTime(millis)
    }
}

/// Random bytes drawn from one seed the operating system gave at open, so
/// drawing them cannot fail while the node runs.
struct SeededEntropy {
    seed: [u8; 32],
    /// How many times bytes were drawn. Every node this store opens shares
    /// it, so a later one never draws what an earlier one drew.
    drawn: Rc<Cell<u64>>,
}

impl Entropy for SeededEntropy {
    fn fill(&mut self, bytes: &mut [u8]) {
        blake3::Hasher::new_keyed(&self.seed)
            .update(&self.drawn.get().to_le_bytes())
            .finalize_xof()
            .fill(bytes);
        self.drawn.set(self.drawn.get().wrapping_add(1));
    }
}

/// The node's key, which every node this store opens signs with.
#[derive(Clone)]
struct NodeKey(Rc<Keypair>);

impl Signer for NodeKey {
    fn public(&self) -> PublicKey {
        self.0.public()
    }

    fn sign(&self, message: &[u8]) -> Signature {
        self.0.sign(message)
    }
}

type StoreNode<J> = Node<Shared<J>, NodeKey>;

/// What the store opens its node with. A node whose journal failed answers
/// nothing more, so the store opens another on the same journal.
struct Opener<J> {
    key: NodeKey,
    journal: Shared<J>,
    build: Build,
    seed: [u8; 32],
    drawn: Rc<Cell<u64>>,
    /// The time the node's clock gave last.
    gave: Rc<Cell<u64>>,
}

impl<J: Journal> Opener<J> {
    fn open(&self) -> Result<StoreNode<J>, JournalError> {
        Node::open(
            Identity::first(self.key.clone()),
            self.journal.clone(),
            self.build.clone(),
            Env {
                clock: Box::new(SystemClock {
                    gave: Rc::clone(&self.gave),
                }),
                entropy: Box::new(SeededEntropy {
                    seed: self.seed,
                    drawn: Rc::clone(&self.drawn),
                }),
            },
        )
    }
}

struct Worker<J> {
    node: StoreNode<J>,
    opener: Opener<J>,
    owner: PrincipalId,
    names: HashMap<Arc<str>, TypeName>,
    health: Arc<PersistHealth>,
    gate: Arc<Gate>,
    /// The newest entry of the node's chain, which may still wait. Only
    /// `stored` leaves this thread.
    head: Option<ChainHead>,
    /// What is on the disk.
    stored: Stored,
    retry_delay: Duration,
    /// What operations that still run wrote.
    units: Units<OperationId, UnitKey, UnitGroup, Work>,
    /// How many writes that is.
    parked: u64,
    /// Operations at their end whose entries wait for the disk.
    ended_with: Vec<OperationId>,
    /// Operations of which a part went on before, with why one was refused.
    parted: HashMap<OperationId, Option<String>>,
    /// Whether somebody waits who is to have the disk tried at once.
    urgent: bool,
    /// Why each held package takes no write.
    packages_held: BTreeMap<&'static str, String>,
    /// When to try the disk again. `None` while it works.
    retry_at: Option<Instant>,
    /// Writes accepted while the disk fails, oldest first. They are built
    /// into entries once the journal can be read again.
    held: VecDeque<Work>,
    /// Transactions at their end that no entry says yet. One entry says it of
    /// all of them, before the commit.
    finishing: Vec<Finish>,
    /// The transactions of the entries that wait, each with its user.
    transactions: HashSet<(Arc<str>, Arc<str>)>,
    /// The transactions that an entry that waits says are at their end.
    ended: HashSet<(Arc<str>, Arc<str>)>,
    /// Who wrote each row last, of the entries that wait.
    writers: HashMap<RowName, Option<Arc<str>>>,
    /// The node holds entries that were taken back, so another is opened
    /// before anything is written.
    stale: bool,
    /// What the entries that wait mean for the undo lists.
    made: Vec<Made>,
    /// The time in the entry the node wrote last.
    clock: Rc<Cell<u64>>,
    /// The host id, which every event names as its source.
    source: Arc<str>,
    history: Arc<History>,
    live: Arc<Live>,
    /// Writes taken in since the last commit that reached the disk.
    uncommitted: u64,
    /// Writes taken in, refused or not, since the last commit that reached
    /// the disk.
    taken: u64,
    /// When the first of them was taken in.
    gathering: Instant,
    /// Bytes of values in the entries that wait.
    bytes: usize,
    /// Collisions that entries since the last commit replaced. Each is logged
    /// once its entry is on the disk.
    settled: Vec<Settled>,
    /// The first write refused since a flush last reported one, and how many.
    refused: Option<(String, u64)>,
    entries: u64,
    commits: u64,
    writing: Duration,
    committing: Duration,
}

/// The most entries one commit holds. A backlog reaches the disk in steps, so
/// a close that runs out of time has stored what it could. Each write also
/// looks through the entries that wait, which this bounds. A write that makes
/// no entry counts too, so a run of them shows as progress.
const GROUP: usize = 2048;

/// The most bytes of values one commit gathers before it goes to the disk, so
/// that rows of any size reach it in steps as well.
const GROUP_BYTES: usize = 8 << 20;

/// How long one commit gathers writes. A busy machine can take many seconds
/// to sign a full group, and a disk that works must not look like one that
/// hangs.
const GROUP_TIME: Duration = Duration::from_millis(200);

/// A row's type and its id.
type RowName = (Arc<str>, Arc<str>);

/// How far the worker was before it began a group.
struct Before {
    waiting: usize,
    head: Option<ChainHead>,
    entries: u64,
    bytes: usize,
    settled: usize,
    made: usize,
    /// How many transactions were at their end with no entry that says so.
    finishing: usize,
}

/// A collision that a local write replaced.
struct Settled {
    ty: TypeName,
    id: Arc<str>,
    fields: Vec<Collided>,
    /// The entry that replaced it.
    by: ChainHead,
}

/// Why one write failed.
enum Fault {
    /// This write cannot be an entry. Others can.
    Refused(String),
    /// The journal failed, so no write can be one until it works again.
    Journal(String),
}

impl From<JournalError> for Fault {
    fn from(error: JournalError) -> Self {
        Self::Journal(error.to_string())
    }
}

impl From<String> for Fault {
    fn from(error: String) -> Self {
        Self::Refused(error)
    }
}

impl<J: Journal + Send + 'static> Worker<J> {
    #[allow(clippy::too_many_arguments, reason = "called once, by the start")]
    fn open(
        journal: Grouped<J>,
        key: Keypair,
        born: Born,
        seed: [u8; 32],
        build: Build,
        packages: &BTreeMap<&'static str, u32>,
        health: Arc<PersistHealth>,
        gate: Arc<Gate>,
        options: StoreOptions,
        until: Step,
        folder: PathBuf,
    ) -> Result<(Self, Report), StartError> {
        let clock = Rc::new(Cell::new(0));
        let opener = Opener {
            key: NodeKey(Rc::new(key)),
            journal: Shared::new(journal),
            build: build.clone(),
            seed,
            drawn: Rc::default(),
            gave: Rc::clone(&clock),
        };
        if let Born::Founded { chain, .. } = born {
            // A node counts its start in the journal as it opens. So a chain
            // of another build is refused before.
            reads_newest(&opener.journal, &chain)?;
        }
        let mut node = opener.open()?;
        let (owner, marked) = owner(&mut node, born, until)?;
        let chain = ChainId::of(&node.key(), &Root::Principal(owner));
        let (id, key) = (node.id(), node.key());
        let root = Root::Principal(owner);
        node.journal().spill_at(Some(GROUP));
        let held = levels::settle(&mut node, root, packages)?;
        node.journal().spill_at(None);
        let newest = head_of(&node, &chain)?;
        let rows = rows(&node, root, &held)?;
        let source: Arc<str> = host_id_of(&id).to_string().into();
        let opening = Opening {
            folder,
            chain,
            root,
            build,
            packages: packages.clone(),
            host: Arc::clone(&source),
        };
        let history = opening
            .open(node.journal(), newest)
            .map_err(StartError::History)?;
        let live = Live::start(Arc::clone(&history))
            .map_err(|error| StartError::Thread(error.to_string()))?;
        let stored = Stored {
            head: newest,
            entries: 0,
            commits: 0,
            writing: Duration::ZERO,
            committing: Duration::ZERO,
        };
        gate.committed(0, 0, stored);
        Ok((
            Self {
                node,
                opener,
                owner,
                names: HashMap::new(),
                health,
                gate,
                head: newest,
                stored,
                retry_delay: options.retry_delay,
                units: Units::new(),
                parked: 0,
                ended_with: Vec::new(),
                parted: HashMap::new(),
                urgent: false,
                packages_held: held.clone(),
                retry_at: None,
                held: VecDeque::new(),
                finishing: Vec::new(),
                transactions: HashSet::new(),
                ended: HashSet::new(),
                writers: HashMap::new(),
                stale: false,
                made: Vec::new(),
                clock,
                source,
                history: Arc::clone(&history),
                live: Arc::clone(&live),
                uncommitted: 0,
                taken: 0,
                gathering: Instant::now(),
                bytes: 0,
                settled: Vec::new(),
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
                held,
                rows,
                history,
                live,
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

    /// Writes the entry for one event. An event that changes nothing makes
    /// one only when somebody else than the row's last writer made it: that
    /// one then relies on the row as it is, and an undo of an earlier change
    /// must not pass over it.
    fn write(&mut self, write: &Write) -> Result<(), Fault> {
        let event = &write.record.event;
        let ty = self.name(&event.item_type)?;
        let value = event.item.get("id");
        let id: Arc<str> = value
            .and_then(Value::as_str)
            .ok_or_else(|| format!("a row of {ty} has no text id"))?
            .into();
        let origin = history::origin_of(&write.record)?;
        let user = origin.as_ref().and_then(history::user_of).cloned();
        let root = self.root_of(&ty, &id);
        let subject = Subject::Entity(Arc::clone(&id));
        if let Some(origin) = &origin
            && self.finishing.iter().any(|finish| {
                finish.transaction == origin.transaction && user.as_ref() == Some(&finish.user)
            })
        {
            // A statement covers what is before it, and this comes after.
            self.finish()?;
        }
        let held = Row::of(self.node.fields(root, &ty, &subject)?, ty.major);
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
        let edit = match edit {
            Some(edit) => edit,
            None if self.wrote_last(&ty.name, &id, user.as_ref()) => return Ok(()),
            None if event.change_type == MEventType::DEL => Edit::Remove(Seen::default()),
            None => same_id(&id)?,
        };
        let settled = held.settled_by(&edit);
        let bytes = match &edit {
            Edit::Fields(edits) => edits
                .edits()
                .iter()
                .filter_map(|edit| Some(edit.value.as_ref()?.as_bytes().len()))
                .sum(),
            Edit::Remove(_) => 0,
        };
        let draft = Draft {
            ty: ty.clone(),
            subject,
            edit,
            authority: Authority::Relaxed,
        };
        let (made, written) = self.append(|node| node.write_seen_from(root, draft, origin.clone()));
        if let Some(by) = made {
            self.bytes = self.bytes.saturating_add(bytes);
            if !settled.is_empty() {
                self.settled.push(Settled {
                    ty: ty.clone(),
                    id: Arc::clone(&id),
                    fields: settled,
                    by,
                });
            }
            if let (Some(origin), Some(user)) = (&origin, &user) {
                self.transactions
                    .insert((Arc::clone(&origin.transaction), Arc::clone(user)));
            }
            self.writers
                .insert((Arc::clone(&ty.name), id.clone()), user);
            self.made.push(self.listed(write, by.number.get()));
        }
        written.map(drop).map_err(|error| match error {
            WriteError::Journal(error) => error.into(),
            error => Fault::Refused(format!("{ty} {id}: {error}")),
        })
    }

    /// Whether `user` made the last change of the row, or nobody made one. No
    /// user is a writer of its own. When the history cannot say, it is not so,
    /// and an entry more does no harm.
    fn wrote_last(&self, ty: &Arc<str>, id: &Arc<str>, user: Option<&Arc<str>>) -> bool {
        if let Some(last) = self.writers.get(&(Arc::clone(ty), Arc::clone(id))) {
            return last.as_ref() == user;
        }
        self.history
            .last_writer(ty, id)
            .is_ok_and(|last| last.is_none_or(|last| last == user.map_or("", |user| user)))
    }

    /// The change in entry `number` as the undo lists take it, with the time
    /// and the source the entry gives it at a later start.
    fn listed(&self, write: &Write, number: u64) -> Made {
        let mut record = write.record.clone();
        record.event.created_at = history::written_at(self.clock.get());
        record.event.source_id = Some(Arc::clone(&self.source));
        let number = i64::try_from(number).unwrap_or(i64::MAX);
        let mut change = UndoListChange::from_record(number, &record);
        change.preview.clone_from(&write.preview);
        Made::Change(Box::new(change))
    }

    /// Has the node write one entry, and gives its place.
    ///
    /// The node reads its journal once more after it hands the entry over, so
    /// a write that failed there has its entry all the same. The state holds
    /// it too, so a plain write changes nothing when it is built again.
    fn append(
        &mut self,
        write: impl FnOnce(&mut StoreNode<J>) -> Result<Entry, WriteError>,
    ) -> (Option<ChainHead>, Result<Entry, WriteError>) {
        let waiting = self.node.journal().waiting();
        let written = write(&mut self.node);
        if self.node.journal().waiting() == waiting {
            return (None, written);
        }
        self.head = self.node.journal().newest();
        self.entries = self.entries.saturating_add(1);
        (self.head, written)
    }

    /// Writes the entry that says which transactions are at their end.
    fn finish(&mut self) -> Result<(), Fault> {
        if self.finishing.is_empty() {
            return Ok(());
        }
        let root = Root::Principal(self.owner);
        let finishing = self.finishing.clone();
        let (made, written) = self.append(|node| node.finish_transactions(root, finishing));
        if let Some(made) = made {
            self.ended.extend(self.finishing.iter().map(pair_of));
            self.made.push(Made::Finished(
                made.number.get(),
                std::mem::take(&mut self.finishing),
            ));
        }
        written.map(drop).map_err(|error| match error {
            WriteError::Journal(error) => Fault::Journal(error.to_string()),
            error => {
                // It would be refused again, and nothing may wait behind it.
                self.finishing.clear();
                Fault::Refused(format!("the end of transactions: {error}"))
            }
        })
    }

    /// Notes that a transaction is at its end. One with no entry has nothing
    /// that could be undone, and one that is at its end stays there, so
    /// nothing is said of either.
    fn end(&mut self, finish: Finish) {
        let Finish { transaction, user } = &finish;
        let pair = (Arc::clone(transaction), Arc::clone(user));
        if self.ended.contains(&pair) {
            return;
        }
        // A second end changes nothing, so it is said when nobody knows.
        let known = match self.history.is_ended(transaction, user) {
            Ok(Some(ended)) => !ended,
            Ok(None) => self.transactions.contains(&pair),
            Err(_) => true,
        };
        if known && !self.finishing.contains(&finish) {
            self.finishing.push(finish);
        }
    }

    /// Writes the entries of a group, and the end of its transaction. When one
    /// of them cannot be written, none is left waiting.
    fn write_whole(&mut self, whole: &Whole) -> Result<(), Fault> {
        // What ended before the group is no part of it.
        match self.finish() {
            Err(Fault::Refused(error)) => self.refuse(error),
            finished => finished?,
        }
        let before = self.so_far();
        let written = whole
            .writes
            .iter()
            .try_for_each(|write| {
                self.gate.lock().stored_at = Instant::now();
                self.write(write)
            })
            .and_then(|()| {
                self.finishing.extend(whole.finish.clone());
                self.finish()
            });
        written.or_else(|fault| {
            self.take_back(&before)?;
            if matches!(fault, Fault::Refused(_)) {
                self.reopen()?;
            }
            Err(fault)
        })
    }

    fn so_far(&self) -> Before {
        Before {
            waiting: self.node.journal().waiting(),
            head: self.head,
            entries: self.entries,
            bytes: self.bytes,
            settled: self.settled.len(),
            made: self.made.len(),
            finishing: self.finishing.len(),
        }
    }

    /// Writes the entries of a unit. When one of them cannot be written, none
    /// is left waiting. The end of its transactions is said together with that
    /// of others, before the same commit.
    fn write_unit(&mut self, unit: &Unit<OperationId, Work>) -> Result<(), Fault> {
        let before = self.so_far();
        let written = unit.items.iter().try_for_each(|work| {
            self.gate.lock().stored_at = Instant::now();
            match work {
                Work::Write(write) => self.write(write),
                Work::Whole(whole) => {
                    // Each one shows that this goes on, as in a group that
                    // is alone.
                    let written = whole.writes.iter().try_for_each(|write| {
                        self.gate.lock().stored_at = Instant::now();
                        self.write(write)
                    });
                    if let (Ok(()), Some(finish)) = (&written, &whole.finish) {
                        self.end(finish.clone());
                    }
                    written
                }
                Work::Finish(finish) => {
                    self.end(finish.clone());
                    Ok(())
                }
                Work::Unit(unit) => self.write_unit(unit),
            }
        });
        written.or_else(|fault| {
            if self.node.journal().waiting() == before.waiting {
                self.finishing.truncate(before.finishing);
                return Err(fault);
            }
            self.take_back(&before)?;
            if matches!(fault, Fault::Refused(_)) {
                self.reopen()?;
            }
            Err(fault)
        })
    }

    /// Takes back what was built since `before`. None of it was in a flush.
    fn take_back(&mut self, before: &Before) -> Result<(), JournalError> {
        self.stale = true;
        // An entry since then may say the end of transactions from before it.
        let said = self.made.iter().skip(before.made).find_map(|made| {
            let Made::Finished(_, finishes) = made else {
                return None;
            };
            Some(finishes.clone())
        });
        if let Some(said) = said {
            self.finishing = said;
        }
        self.finishing.truncate(before.finishing);
        self.head = before.head;
        self.entries = before.entries;
        self.bytes = before.bytes;
        self.settled.truncate(before.settled);
        self.made.truncate(before.made);
        self.writers.clear();
        self.transactions.clear();
        self.ended.clear();
        for made in &self.made {
            let change = match made {
                Made::Change(change) => change,
                Made::Finished(_, finishes) => {
                    self.ended.extend(finishes.iter().map(pair_of));
                    continue;
                }
            };
            let user = change.user_id.clone();
            if let Some(user) = &user {
                self.transactions.insert((
                    Arc::clone(&change.transaction.transaction_id),
                    Arc::clone(user),
                ));
            }
            let key = &change.key;
            self.writers
                .insert((Arc::clone(&key.item_type), Arc::clone(&key.item_id)), user);
        }
        self.node.journal().take_back(before.waiting)
    }

    /// Opens another node on the journal when this one can go no further.
    fn reopen(&mut self) -> Result<(), JournalError> {
        if self.stale || self.node.failure().is_some() {
            self.node = self.opener.open()?;
            self.stale = false;
        }
        Ok(())
    }

    /// Takes in what was accepted: builds its entry, or holds it while the
    /// journal fails.
    fn take(&mut self, work: Work) {
        if self.retry_at.is_some() {
            self.held.push_back(work);
        } else if let Err(error) = self.build(work) {
            self.stall(error);
        } else if self.is_full() {
            // A failure is recorded, and the entries keep waiting.
            drop(self.settle());
        }
    }

    /// Reads from the disk, so a journal that fails is opened again also when
    /// nobody writes.
    fn check(&mut self) {
        if self.retry_at.is_none()
            && let Some(head) = self.stored.head
            && let Err(error) = self.node.journal().entry(&head.entry)
        {
            self.stall(error.to_string());
        }
    }

    /// Whether what waits is enough for a commit of its own.
    fn is_full(&self) -> bool {
        self.node.journal().waiting() >= GROUP
            || self.finishing.len() >= GROUP
            || self.bytes >= GROUP_BYTES
            || usize::try_from(self.taken).is_ok_and(|taken| taken >= GROUP)
            || self.gathering.elapsed() >= GROUP_TIME
    }

    /// Builds the entry of one write. A write that cannot be an entry is
    /// refused and counted.
    ///
    /// # Errors
    ///
    /// Returns the journal's error. The write is then the first one held.
    fn build(&mut self, work: Work) -> Answer {
        let started = Instant::now();
        if self.taken == 0 {
            self.gathering = started;
        }
        let (outcome, writes) = match &work {
            Work::Write(write) => (self.write(write), 1),
            Work::Whole(whole) => (
                self.write_whole(whole),
                u64::try_from(whole.writes.len()).unwrap_or(u64::MAX),
            ),
            Work::Unit(unit) => (self.write_unit(unit), work.writes()),
            Work::Finish(finish) => {
                self.end(finish.clone());
                return Ok(());
            }
        };
        self.writing = self.writing.saturating_add(started.elapsed());
        match outcome {
            Ok(()) => {
                self.uncommitted = self.uncommitted.saturating_add(writes);
                if let Work::Unit(unit) = work {
                    for operation in unit.parts {
                        self.parted.entry(operation).or_default();
                    }
                    self.stored_with_next(unit.ended);
                }
            }
            Err(Fault::Refused(error)) => {
                for _ in 0..writes {
                    self.health.record_error(error.clone());
                }
                if let Work::Unit(unit) = work {
                    self.refuse_unit(unit, &error);
                } else {
                    self.refuse(error);
                }
            }
            Err(Fault::Journal(error)) => {
                self.held.push_front(work);
                return Err(error);
            }
        }
        self.taken = self.taken.saturating_add(writes);
        Ok(())
    }

    /// Has `operations` answered with the next commit. One that had a part
    /// refused before is answered now.
    fn stored_with_next(&mut self, operations: Vec<OperationId>) {
        for operation in operations {
            if let Some(Some(why)) = self.parted.remove(&operation) {
                self.gate.answer([operation], &Err(part_refused(&why)));
            } else {
                self.ended_with.push(operation);
            }
        }
    }

    /// Tells the operations of `unit` that nothing of it is stored.
    fn refuse_unit(&mut self, unit: Unit<OperationId, Work>, error: &str) {
        // It can hold writes that belong to no operation, so a flush says it too.
        self.refuse(error.to_owned());
        for operation in unit.parts {
            self.parted.insert(operation, Some(error.to_owned()));
        }
        for operation in unit.ended {
            let why = if self.parted.remove(&operation).is_some() {
                part_refused(error)
            } else {
                NotStored::Refused(error.to_owned())
            };
            self.gate.answer([operation], &Err(why));
        }
    }

    /// Takes in what one thread of the server wrote.
    fn arrive(&mut self, operation: Option<OperationId>, work: Work) {
        if operation.is_none() && self.units.is_empty() {
            self.take(work);
        } else {
            let writes = work.writes();
            let (mut keys, groups) = work.names();
            if operation.is_some()
                && let Work::Write(write) = &work
                && write.record.provenance.is_none()
            {
                // What a saga does because of it names it by this.
                keys.push(UnitKey::Transaction(Arc::clone(&write.record.event.tx)));
            }
            match self.units.add(operation, keys, groups, vec![work]) {
                Some(works) => works.into_iter().for_each(|work| self.take(work)),
                None => self.parked = self.parked.saturating_add(writes),
            }
        }
    }

    /// Takes in a unit that is complete, or is not to wait.
    fn go_on(&mut self, unit: Unit<OperationId, Work>) {
        let work = Work::Unit(unit);
        self.parked = self.parked.saturating_sub(work.writes());
        // Before its entries are built, which takes long for a large one: it
        // waits for no command any more.
        if let Work::Unit(unit) = &work {
            self.gate.go_on(self.parked, &unit.ended);
        }
        self.take(work);
    }

    /// An operation is at its end, or somebody asks for what it names.
    fn ends(&mut self, ending: Ending) {
        let Ending { id, rests_on, asks } = ending;
        let rests = if self.units.is_empty() {
            rests(&RestsOn::default())
        } else {
            rests(&rests_on)
        };
        let own = asks.as_ref().and_then(|asks| asks.own);
        if let Some(own) = own {
            // All that its user wrote does not include what it writes itself.
            let of_others = Rests {
                everything: rests.everything,
                keys: rests.keys.clone(),
                groups: rests
                    .groups
                    .iter()
                    .filter(|group| matches!(group, UnitGroup::Type(_)))
                    .cloned()
                    .collect(),
            };
            if self.units.is_named(own, &of_others) {
                let why = NotStored::RestsOn(OWN_WRITES.to_owned());
                self.gate.answer([id], &Err(why));
                return;
            }
        }
        let unit = self.units.end(id, &rests, own);
        if let Some(asks) = asks {
            self.urgent = true;
            let mut lacks = asks.lacks.lock().unwrap_or_else(PoisonError::into_inner);
            for key in self.units.keys_not_before(id) {
                match key.clone() {
                    UnitKey::Row(row) => lacks.rows.insert(row),
                    UnitKey::Transaction(id) => lacks.transactions.insert(id),
                };
            }
        }
        if let Some(unit) = unit {
            self.go_on(unit);
        } else {
            let running = self.units.running_before(id);
            self.gate.waits_behind(id, running);
        }
    }

    /// Gives up what operations wrote that still run, and what rests on that.
    /// Returns how many writes that is.
    fn give_up(&mut self) -> u64 {
        let unit = self.units.give_up();
        let state = self.gate.lock();
        let names = state.names(state.running.keys());
        drop(state);
        let why = format!("the store closed before a command ended that it rests on: {names}");
        let refused = Err(NotStored::Refused(why));
        self.gate.answer(unit.ended.iter().copied(), &refused);
        Work::Unit(unit).writes()
    }

    /// Whether a commit would store nothing and answer nobody.
    fn is_idle(&self) -> bool {
        self.retry_at.is_none()
            && self.taken == 0
            && self.ended_with.is_empty()
            && self.finishing.is_empty()
            && self.node.journal().waiting() == 0
    }

    /// Answers the operations whose entries were in the last commit. What the
    /// disk did not take stays held, and is stored later.
    fn tell(&mut self, answer: &Answer) {
        let held = self.held.iter_mut().filter_map(|work| match work {
            Work::Unit(unit) => Some(std::mem::take(&mut unit.ended)),
            _ => None,
        });
        let ended = self
            .ended_with
            .drain(..)
            .chain(held.flatten())
            .collect::<Vec<_>>();
        if !ended.is_empty() {
            let outcome = answer.clone().map_err(NotStored::Unknown);
            self.gate.answer(ended, &outcome);
        }
    }

    /// Counts what cannot be an entry, for the next flush to report.
    fn refuse(&mut self, error: String) {
        tracing::error!(%error, "the node store refused a write");
        let (first, count) = self.refused.take().unwrap_or((error, 0));
        self.refused = Some((first, count.saturating_add(1)));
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
    /// the journal again, commits the entries that waited as they were signed,
    /// and builds the entries of the writes held since.
    ///
    /// A commit that failed may be stored all the same. Its entries are then
    /// committed once more, which changes nothing, since each is stored under
    /// its id. None is signed again, so no number gets a second entry.
    fn settle(&mut self) -> Answer {
        // Before the disk is used, which can hang: what no longer waits for an
        // operation waits for the disk.
        self.gate.parked(self.parked);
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
        if let Some(why) = self.gate.lost() {
            // Before anybody is answered, so no write is accepted after.
            self.gate.close(&why);
            let outcome = Err(why);
            self.tell(&outcome);
            return outcome;
        }
        self.tell(&outcome);
        outcome
    }

    fn try_settle(&mut self) -> Answer {
        if self.retry_at.is_some() {
            self.node
                .journal()
                .reopen(self.stored.head.map(|head| head.entry).as_ref())
                .map_err(|error| error.to_string())?;
            // A node that stopped writes no more, so what ended is said by the
            // one that follows it.
            self.store()?;
            self.reopen().map_err(|error| error.to_string())?;
            while let Some(work) = self.held.pop_front() {
                self.build(work)?;
                if self.is_full() {
                    self.commit()?;
                }
            }
        }
        self.commit()
    }

    /// Makes every entry that waits durable in one flush.
    fn commit(&mut self) -> Answer {
        match self.finish() {
            Ok(()) => {}
            Err(Fault::Refused(error)) => self.refuse(error),
            Err(Fault::Journal(error)) => return Err(error),
        }
        self.store()
    }

    /// Makes the entries that wait durable.
    fn store(&mut self) -> Answer {
        let started = Instant::now();
        let flushed = self.node.journal().flush_records();
        self.committing = self.committing.saturating_add(started.elapsed());
        let records = flushed.map_err(|error| error.to_string())?;
        if !records.is_empty() {
            self.commits = self.commits.saturating_add(1);
            // Before any flush is answered, so whoever flushed reads its own
            // writes in the history.
            let head = self.head.map_or(0, |head| head.number.get());
            self.history.stored(records, head);
            self.live.stored(head, std::mem::take(&mut self.made));
        }
        self.transactions.clear();
        self.ended.clear();
        self.writers.clear();
        // Nothing waits now, so everything counted is on the disk.
        self.bytes = 0;
        self.stored = Stored {
            head: self.head,
            entries: self.entries,
            commits: self.commits,
            writing: self.writing,
            committing: self.committing,
        };
        if self.uncommitted > 0 {
            self.health.record_success_batch(self.uncommitted);
            self.uncommitted = 0;
        }
        self.gate.committed(self.taken, self.parked, self.stored);
        self.taken = 0;
        for settled in std::mem::take(&mut self.settled) {
            let replaced: Vec<_> = settled
                .fields
                .iter()
                .map(|collided| named(self.node.journal(), collided))
                .collect();
            tracing::warn!(
                r#type = %settled.ty,
                id = %settled.id,
                ?replaced,
                by = %settled.by.entry,
                number = settled.by.number.get(),
                "a local write replaced every value of a collision; those values are now only in \
                 the journal's history"
            );
        }
        Ok(())
    }

    /// The next request, or `None` when it is time to try the disk again.
    fn next(
        &self,
        waiting: &flume::Receiver<Request>,
    ) -> Result<Option<Request>, flume::RecvError> {
        let Some(until) = self.retry_at else {
            return waiting.recv().map(Some);
        };
        match waiting.recv_deadline(until) {
            Ok(request) => Ok(Some(request)),
            Err(flume::RecvTimeoutError::Timeout) => Ok(None),
            Err(flume::RecvTimeoutError::Disconnected) => Err(flume::RecvError::Disconnected),
        }
    }

    /// Every row as the node shows it, also when its entry still waits.
    fn rows(&mut self) -> Result<Vec<Found>, String> {
        if self.retry_at.is_some() {
            self.settle()?;
        }
        let root = Root::Principal(self.owner);
        rows(&self.node, root, &self.packages_held).map_err(|error| error.to_string())
    }

    fn run(mut self, waiting: &flume::Receiver<Request>) {
        self.serve(waiting);
        if let Some(why) = self.gate.lost() {
            let writes = self.gate.lock().pending;
            tracing::error!(writes, %why, "accepted writes are lost with the journal");
            self.gate.failed(why.clone());
            self.history.stop(&why);
        }
        // Nobody reads the history of a closed store, and its files are free.
        self.history.close();
    }

    fn serve(&mut self, waiting: &flume::Receiver<Request>) {
        while let Ok(first) = self.next(waiting) {
            let mut barriers = Vec::new();
            let mut stop = None;
            let mut given_up = 0;
            // Only what waited when this group began. Writes that keep
            // arriving would otherwise hold its commit off without end.
            let group = waiting.len();
            for request in first.into_iter().chain(waiting.try_iter().take(group)) {
                match request {
                    Request::Work(operation, work) => self.arrive(operation, work),
                    Request::Announce(operation, record) => {
                        let (mut keys, mut groups) = (Vec::new(), Vec::new());
                        name(&record, &mut keys, &mut groups);
                        self.units.add(Some(operation), keys, groups, Vec::new());
                    }
                    Request::End(ending) => self.ends(*ending),
                    Request::Stands(operation, rests_on) => {
                        if let Some(unit) = self.units.stands(operation, &rests(&rests_on)) {
                            self.go_on(unit);
                        }
                    }
                    Request::Barrier(reply) => barriers.push(reply),
                    Request::Rows(reply) => drop(reply.send(self.rows())),
                    Request::Check => self.check(),
                    Request::Stop(reply) => {
                        given_up = self.give_up();
                        stop = Some(reply);
                        break;
                    }
                }
            }
            let reports = !barriers.is_empty() || stop.is_some();
            let asked = reports || std::mem::take(&mut self.urgent);
            if !asked && self.retry_at.is_some_and(|at| Instant::now() < at) {
                self.gate.parked(self.parked);
                continue;
            }
            if !asked && self.is_idle() {
                self.gate.parked(self.parked);
                continue;
            }
            let mut answer = self.settle();
            // Nothing more comes in, so a close tries a failed disk again
            // until it is reached or the close gives up.
            while stop.is_some()
                && answer.is_err()
                && self.gate.lost.get().is_none()
                && self.gate.rest(self.retry_delay)
            {
                answer = self.settle();
            }
            if answer.is_ok()
                && reports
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
                    let why = answer.err().unwrap_or_else(|| {
                        format!("{given_up} of them are of commands that had not ended")
                    });
                    answer = Err(not_stored(lost, &why));
                }
                drop(reply.send(answer));
                return;
            }
            if self.gate.lost.get().is_some() {
                return;
            }
        }
        if let Err(error) = self.settle() {
            tracing::error!(%error, "the node store stopped with writes that are not on the disk");
        }
    }
}

/// An edit that sets the id of a row to the id it has. Its entry says that a
/// command wrote the row and changed nothing.
fn same_id(id: &str) -> Result<Edit, String> {
    let value = serde_json::to_vec(id).map_err(|error| error.to_string())?;
    FieldEdits::new(vec![FieldEdit {
        field: "id".into(),
        value: Some(Payload::new(value)),
        seen: Seen::default(),
    }])
    .map(Edit::Fields)
    .ok_or_else(|| "one field is a field edit".to_owned())
}

/// Every row `node` holds a change of under `root`, as it shows them. `held`
/// names the packages whose rows this build cannot read.
fn rows<J: Journal>(
    node: &StoreNode<J>,
    root: Root,
    held: &BTreeMap<&'static str, String>,
) -> Result<Vec<Found>, StartError> {
    let mut rows = Vec::new();
    for (plain, subject) in node.subjects(root)? {
        let Subject::Entity(id) = subject else {
            continue;
        };
        if &*plain.package == CONTROL {
            continue;
        }
        let Some(ty) = levels::at_level(node, &root, plain)? else {
            // No decision names the package, so the node shows nothing of it.
            rows.push(Found {
                ty: plain.clone(),
                id: Arc::clone(id),
                row: Some(Err(NotLoaded::Unregistered)),
                collided: Vec::new(),
            });
            continue;
        };
        let shown = Row::of(node.fields(root, &ty, subject)?, ty.major);
        let is_here = item_origin(&ty.name).is_some_and(|here| here.package == &*ty.package);
        let row = shown.value().map(|row| {
            if held.contains_key(&*ty.package) {
                Err(NotLoaded::Held)
            } else if is_here {
                row.map_err(NotLoaded::Undecodable)
            } else {
                Err(NotLoaded::Unregistered)
            }
        });
        let collided = shown.collided();
        rows.push(Found {
            row,
            collided: collided
                .iter()
                .map(|collided| named(node.journal(), collided))
                .collect(),
            ty,
            id: Arc::clone(id),
        });
    }
    Ok(rows)
}

/// A collision as the log names it: the field, and the entry and the writer
/// of each value, the one displayed first.
fn named<J: Journal>(journal: &J, collided: &Collided) -> String {
    let values: Vec<_> = collided
        .entries
        .iter()
        .map(|id| {
            writer_of(journal, id).map_or_else(
                || format!("{id} by an unknown writer"),
                |writer| format!("{id} by {writer}"),
            )
        })
        .collect();
    format!("{}: {}", collided.field, values.join(", "))
}

/// The node that wrote the change in entry `id`. `None` when the journal does
/// not give it, which the next commit reports if the journal failed.
fn writer_of<J: Journal>(journal: &J, id: &EntryId) -> Option<NodeId> {
    let record = journal.entry(id).ok()??;
    let Delivery::Full(entry) = record.delivery() else {
        return None;
    };
    match entry.open().ok()? {
        Opened::Content(Content::Change(change)) => Some(change.writer),
        _ => None,
    }
}

/// The owner of every row, founded now when the journal is new, and whether
/// the folder is marked as one with an owner.
fn owner<J: Journal>(
    node: &mut StoreNode<J>,
    born: Born,
    until: Step,
) -> Result<(PrincipalId, bool), StartError> {
    match born {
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
            Ok((owner, marked))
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
            Ok((owner, false))
        }
    }
}

/// What the health says while the store holds packages back.
fn limited(held: &BTreeMap<&'static str, String>) -> Option<String> {
    if held.is_empty() {
        return None;
    }
    let why: Vec<_> = held.values().map(String::as_str).collect();
    Some(format!(
        "the store holds rows back and refuses writes of their types: {}",
        why.join("; ")
    ))
}

/// Refuses `chain` when this build does not read its newest entry, before a
/// node is opened on it. It changes nothing.
fn reads_newest<J: Journal>(journal: &J, chain: &ChainId) -> Result<(), StartError> {
    let Some(top) = journal.top(chain)? else {
        return Ok(());
    };
    journal.at(chain, top)?.iter().try_for_each(readable)
}

/// Refuses an entry of a kind, or in a form, that this build does not read.
fn readable(record: &Record) -> Result<(), StartError> {
    if let Delivery::Full(entry) = record.delivery()
        && let Ok(Opened::UnknownKind(kind)) = entry.open()
    {
        return Err(StartError::OtherBuild {
            number: record.number().get(),
            kind,
        });
    }
    Ok(())
}

/// The newest entry of the node's own `chain`, once the chain is whole and
/// unforked and the node accepts every entry of it with its content.
///
/// The node judges each entry again as it opens. One that it does not accept
/// shows nothing, and it reads none past a number that is missing, so rows
/// would be absent without a word. What the node corrected in the journal
/// waits for a flush, so a refusal here leaves the entries on the disk alone.
fn head_of<J: Journal>(
    node: &StoreNode<J>,
    chain: &ChainId,
) -> Result<Option<ChainHead>, StartError> {
    let broken = |number: Sequence, what: &str| {
        StartError::Chain(format!("entry {} of {chain} {what}", number.get()))
    };
    let journal = node.journal();
    if let Some((_, number)) = journal.forks()?.iter().find(|(forked, _)| forked == chain) {
        return Err(broken(*number, "is forked"));
    }
    if let Some(number) = node.first_withheld(chain)? {
        return Err(broken(number, "is held without its content"));
    }
    let mut aside = journal.set_aside()?;
    aside.retain(|record| record.header().chain() == *chain);
    aside.sort_by_key(Record::number);
    let head = match node.head(chain)? {
        HeadReading::Current(head) => Some(head),
        HeadReading::Unknown => None,
        HeadReading::Behind { copy, .. } => return Err(broken(copy.number, "is not the newest")),
        HeadReading::Forked(fork) => return Err(broken(fork.number, "is forked")),
    };
    let reached = head.map(|head| head.number);
    let next = reached.map_or(Some(Sequence::FIRST), Sequence::next);
    if journal.top(chain)? > reached
        && let Some(next) = next
        && journal.at(chain, next)?.is_empty()
    {
        return Err(broken(next, "is missing"));
    }
    if let Some(record) = aside.first() {
        readable(record)?;
        let standing = node.standing_of(&record.header().id())?;
        let verdict = standing.map(|standing| standing.verdict);
        return Err(broken(
            record.number(),
            &format!("is not accepted: {verdict:?}"),
        ));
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

    use myko_entry::Signer as _;
    use myko_journal_redb::{Options, RedbJournal};

    use super::{
        End, EventRecord, Lost, NodeStore, NotStored, Operation, Persister as _, Readers, Request,
        Step, StoreOptions, Work, Write,
    };
    use crate::{folder::DataFolder, grouped::Grouped};

    /// The persister refuses such a row before it is queued. Whatever the node
    /// refuses later is handled as this one is.
    fn write_without_an_id(store: &NodeStore) {
        let persister = &store.persister;
        let operation = persister.operation();
        let event = myko::wire::MEvent::set_from_value(
            "Server",
            serde_json::json!({ "version": "no id" }),
            "test",
        );
        let record = EventRecord {
            event,
            provenance: None,
        };
        let write = Box::new(Write {
            record,
            preview: None,
        });
        let mut state = persister.gate.enter(None).unwrap();
        persister
            .hand_over(&state, Request::Work(operation, Work::Write(write)))
            .unwrap();
        persister.gate.accepted(&mut state);
    }

    fn write_with_an_id(store: &NodeStore, id: &str) {
        let row = serde_json::json!({ "id": id, "version": "1" });
        let event = myko::wire::MEvent::set_from_value("Server", row, "test");
        store.persister.persist(event).unwrap();
    }

    #[test]
    fn an_operation_with_a_write_that_is_refused_stores_nothing_and_says_so() {
        let path = std::env::temp_dir().join(format!("myko-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let store = NodeStore::open(&path).unwrap();
        let founding = store.status().entries;
        let refused = |answer| matches!(answer, Err(NotStored::Refused(_)));

        let ((), stored) = Operation::run(|| {
            write_with_an_id(&store, "a");
            write_without_an_id(&store);
        });
        let answer = stored.wait();
        assert!(refused(answer.clone()), "{answer:?}");
        store.flush().unwrap_err();
        assert_eq!(store.status().entries, founding);

        // A part of it stood before, so nobody can say that nothing is stored,
        // whichever part is refused.
        for first in [true, false] {
            let ((), stored) = Operation::run(|| {
                let write = |bad| {
                    if bad {
                        write_without_an_id(&store);
                    } else {
                        write_with_an_id(&store, &format!("b{first}"));
                    }
                };
                write(first);
                let so_far = End {
                    wrote: true,
                    rests_on: std::sync::Arc::default(),
                };
                let id = Operation::current().unwrap().id();
                store.persister.operations.stands(id, so_far);
                write(!first);
            });
            let answer = stored.wait();
            assert!(matches!(answer, Err(NotStored::Unknown(_))), "{answer:?}");
        }
        drop(store.flush());
        assert_eq!(store.status().entries, founding + 2);

        // The store goes on.
        let ((), stored) = Operation::run(|| write_with_an_id(&store, "c"));
        stored.wait().unwrap();
        assert_eq!(store.status().entries, founding + 3);
        assert!(!store.persister.operations.is_crowded());
        store.close().unwrap();
        drop(store);
        std::fs::remove_dir_all(&path).unwrap();
    }

    /// Runs a first start in `path` that stops at `until`, as a process
    /// killed there would, and drops everything it held.
    fn first_start_until(path: &std::path::Path, until: Step) {
        let folder = DataFolder::open(path).unwrap();
        let journal = RedbJournal::open(folder.journal_file(), Options::default()).unwrap();
        let journal = Grouped::new(journal);
        match NodeStore::start_until(
            folder,
            journal,
            StoreOptions::default(),
            Readers::default(),
            until,
            Lost::default(),
        ) {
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
