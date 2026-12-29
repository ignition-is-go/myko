//! The store: a node on its own thread, and the persister that feeds it.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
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
    item::{TypeKind, item_origin, item_origin_conflicts, registered_entity_types, type_kind},
    server::{
        CheckedPersistError, DurableStore, EventRecord, GroupedWrite, HistoryReplayProvider,
        InterruptedCommand, InterruptedDelete, LogLoad, NetworkHealth, NotLoaded, NotStored,
        Operation, OperationId, PersistError, PersistHealth, Persister, RevisionGuard,
        StoresOperations, WhenStored,
    },
    wire::{MEvent, MEventType},
};
use myko_entry::{
    Authority, Began, CONTROL, ChainHead, ChainId, Content, Delivery, Edit, Elsewhere, Entry,
    EntryId, FieldEdit, FieldEdits, Finish, FoundPrincipal, Group, Keypair, Member, Millis, NodeId,
    NodeList, Opened, Payload, PrincipalId, PublicKey, Roles, Root, Seen, Sequence, Signature,
    Signer, Signs, Subject, ThingId, TypeName, Unverified, WallTime,
};
use myko_journal::{Journal, JournalError, NoteEdit, Position, Record};
use myko_journal_redb::RedbJournal;
use myko_node::{
    Build, Clock, Draft, Entropy, Env, HeadReading, Identity, Node, Verdict, WriteError,
};
use myko_peer::{Held as HubJournal, Hub};
use serde_json::Value;
use uuid::Uuid;

mod joined;

use crate::{
    counts::{self, Turned},
    folder::{Born, DataFolder, StartError},
    forms::{self, Forms, Kept, Mark},
    grouped::{Grouped, Reopen, Shared},
    history::{self, History, Live, Made, Opening, Provider},
    levels::{self, HeldPackages, Readers},
    limits::Limits,
    moves,
    net::{self, Net},
    offers::Offers,
    places::{Placement, Places, Under},
    queue::{Backlog, Batch, By, Cut, Hole, Item, Queue, Request, RowName, Write},
    rows::{Collided, Row},
};

/// How long a flush and a close wait while no write reaches the disk.
///
/// In seconds, and 10 when unset. Each write that is stored starts the time again, so a backlog of
/// any size is stored on a disk that works. 0 waits without limit.
///
/// It must be longer than the slowest commit of the disk. A commit says
/// nothing until it returns, so one that takes longer than this looks the same
/// as a disk that hangs, and a close then gives up what still waits. The same
/// holds for the history index and for the journal, which a close lets go of
/// one after the other after the last commit.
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

/// How often a start says how far it is while it raises a package's level.
///
/// In seconds, and 10 when unset. 0 never says it. How many rows are ahead and
/// that they are done is said in any case.
pub const RAISE_LOG_ENV: &str = "MYKO_NODE_STORE_RAISE_LOG_SECS";
const RAISE_LOGGED_EVERY_DEFAULT: Duration = Duration::from_secs(10);

/// How long a flush looks for a place where no command is open, in
/// milliseconds, and 5 when unset.
///
/// A flush that ends there leaves every command whole after a crash. Without
/// one for this long, it goes through the commands that run, and they are
/// listed as interrupted if the process then ends before they do. 0 does not
/// wait. A larger number keeps longer commands whole, and an answer that comes
/// while such a command runs can be that much later. It is so once for each
/// command, because one that is in parts already holds up nothing.
///
/// Short commands alone are answered as soon with any number. Where others have
/// a command open all the time, each answer comes later by about this much. An
/// answer took 2.3 ms with 0 then, 6.9 ms with 5 and 21 ms with 20 (measured,
/// medians on a busy machine). 5 costs about two commits, and most commands
/// that wait for nothing are shorter. One that is not, on a machine with too
/// much to do, is in parts on the disk. That shows only when a crash comes
/// before its end, and it is listed then.
pub const GAP_ENV: &str = "MYKO_NODE_STORE_GAP_MS";
const GAP_DEFAULT: Duration = Duration::from_millis(5);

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
    /// How often a raise of a package's level says how far it is. `None` never
    /// does.
    pub raise_logged_every: Option<Duration>,
    /// How long a flush looks for a place where no command is open. See
    /// [`GAP_ENV`].
    pub gap: Duration,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            max_pending: None,
            retry_delay: RETRY_DELAY_DEFAULT,
            flush_limit: Some(FLUSH_LIMIT_DEFAULT),
            stall_limit: Some(STALL_LIMIT_DEFAULT),
            raise_logged_every: Some(RAISE_LOGGED_EVERY_DEFAULT),
            gap: GAP_DEFAULT,
        }
    }
}

impl StoreOptions {
    /// The options [`MAX_PENDING_ENV`], [`RETRY_DELAY_ENV`],
    /// [`FLUSH_TIMEOUT_ENV`], [`STALL_TIMEOUT_ENV`], [`RAISE_LOG_ENV`] and
    /// [`GAP_ENV`] state.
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
        let gap = number(GAP_ENV).map_err(|()| {
            StartError::Option(format!(
                "{GAP_ENV} must be a non-negative integer number of milliseconds"
            ))
        })?;
        Ok(Self {
            gap: gap.map_or(GAP_DEFAULT, Duration::from_millis),
            max_pending,
            retry_delay,
            flush_limit: time_limit(FLUSH_TIMEOUT_ENV, FLUSH_LIMIT_DEFAULT)?,
            stall_limit: time_limit(STALL_TIMEOUT_ENV, STALL_LIMIT_DEFAULT)?,
            raise_logged_every: time_limit(RAISE_LOG_ENV, RAISE_LOGGED_EVERY_DEFAULT)?,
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
    /// build cannot take them from, or because this build does not read them
    /// exactly, by type. Empty until a server has loaded
    /// the rows.
    pub held: BTreeMap<String, u64>,
    /// Rows left in the journal because their type is transient now, by type.
    /// An earlier build stored them. Empty until a server has loaded the rows.
    pub transient: BTreeMap<String, u64>,
    /// Rows that are securable rows or name a parent under the root of one,
    /// and that are under the private root of the node all the same, by type.
    /// A build from before the roots wrote them, or they were written before
    /// their parent or without it. They stay there, so no node of another
    /// principal gets them. Empty until a server has loaded the rows.
    pub not_copied: BTreeMap<String, u64>,
    /// Rows that hold a collision, by type, as the last load found them.
    /// Empty until a server has loaded the rows.
    pub collisions: BTreeMap<String, u64>,
    /// Entries that the store keeps and that change no row here, by the
    /// reason. Most are of other nodes. Each is handed on as it is, and none is
    /// in the way of an undo.
    pub outside: BTreeMap<&'static str, u64>,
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
/// # One order
///
/// Every write gets its place in one order before anybody sees it, and a batch
/// is one item of it. The journal always holds a beginning of that order. So
/// what is on the disk never lacks something that somebody saw who wrote it.
///
/// # An answered command is on the disk
///
/// The store joins the [`Operation`] of each write it takes. A server answers
/// a command once all that has a place before its end is on the disk. That
/// holds for "not found", a count and a refusal too, since each can rest on a
/// change of somebody else. With nothing waiting the answer comes at once. One
/// commit serves every command that waits at that moment.
///
/// Others see a change before it is on the disk. If the process is killed
/// then, the change is gone at the next start, and nobody who built on it had
/// an answer.
///
/// A write outside a command, a saga and an event that a client publishes tell
/// nobody when they are stored. Code that must know runs its writes in
/// [`Operation::run`] and waits on what that returns.
///
/// A command gets an error when that is not known to be on the disk: the disk
/// failed, or nothing reached it for the limit that [`FLUSH_TIMEOUT_ENV`] sets.
/// The rows stay as the command left them in memory, and the store may still
/// store them, see [`NotStored::Unknown`]. One that wrote nothing gets
/// [`NotStored::Before`].
///
/// # A command that a crash interrupts
///
/// A flush ends where no command is open, when there is such a place soon, see
/// [`GAP_ENV`]. A crash then leaves all of a command or nothing. Otherwise the
/// flush goes through the commands that run, so a long one holds up nobody.
/// The commit names them, and their end is stored with the rest of them. One
/// that has no end when the store opens was interrupted. The log, the health
/// and [`Persister::interrupted`] name it with what it wrote. It is not taken
/// back. The person who ran it can undo it, and the health is good again once
/// an operator has seen it.
///
/// A batch and an undo are never cut. An undo is its rows, its receipt and the
/// end of its transaction.
///
/// A write is refused before the store takes it. If the node refuses one all the
/// same, its command ends with the reason, the health names it, and the store
/// goes on.
///
/// # What other nodes write
///
/// The store takes entries of other nodes with [`Self::receive`] and keeps
/// what its node keeps. Such an entry changes a row of this server only when its
/// type is shared, and only under the root of that row. No other one changes
/// anything here, is in the way of an undo or keeps the store from opening.
/// [`Status::outside`] counts them by their reasons.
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
/// more memory than there are such rows. No flush ends between a value that
/// was replaced and the one that replaced it. [`StoreOptions::max_pending`] starts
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
    key: PublicKey,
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
    /// The name of its type now, for a row under an earlier one.
    now: Option<&'static str>,
    /// `None` when no field shows a value.
    row: Option<Result<MEvent, NotLoaded>>,
    /// Each field that collides, as the log names it.
    collided: Vec<String>,
    /// Whether the row is under the private root.
    is_private: bool,
}

impl Held {
    fn of(found: Found, source: &str) -> Self {
        Self {
            row: found
                .row
                .map(|row| row.map(|row| MEvent::set_from_value(&found.ty.name, row, source))),
            ty: found.ty,
            id: found.id,
            now: found.now,
            collided: found.collided,
            is_private: found.is_private,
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
    transient: BTreeMap<String, u64>,
}

enum Life {
    Running(Thread),
    /// What the close returned.
    Closed(Answer),
}

/// The node's thread, and what it lets go of at its end.
struct Thread {
    handle: JoinHandle<()>,
    files: flume::Receiver<LetGo>,
}

/// What the node's thread is done with, in this order. A disk can hang in each
/// as it can in a commit. All that is left after the last is to free memory,
/// which can take longer than all of them.
pub enum LetGo {
    /// An index that was being made again.
    Remake,
    Index,
    Journal,
}

impl Thread {
    /// Waits until both files are free, for as long as the thread is done with
    /// one thing after the other within `limit`.
    fn lets_go(self, limit: Option<Duration>) -> Answer {
        let mut holds = "history index";
        loop {
            let next = match limit {
                Some(limit) => self.files.recv_timeout(limit),
                None => self.files.recv().map_err(Into::into),
            };
            match (next, limit) {
                (Ok(LetGo::Remake), _) => {}
                (Ok(LetGo::Index), _) => holds = "journal",
                (Ok(LetGo::Journal), _) => return Ok(()),
                (Err(flume::RecvTimeoutError::Timeout), Some(limit)) => {
                    return Err(format!(
                        "the disk did not let go of the {holds} for {limit:?} (raise \
                         {FLUSH_TIMEOUT_ENV}, or set it to 0 to wait without limit)"
                    ));
                }
                (Err(_), _) => {
                    drop(self.handle.join());
                    return Err("the node store's thread panicked".to_owned());
                }
            }
        }
    }
}

struct NodePersister {
    /// Joins the operations whose writes this takes.
    operations: Arc<dyn StoresOperations>,
    /// The history these writes are in.
    history: Arc<History>,
    health: Arc<PersistHealth>,
    options: StoreOptions,
    gate: Arc<Gate>,
    /// Why each held package takes no write.
    held: Arc<HeldPackages>,
    /// The rows that take none, by the name of their type.
    kept: BTreeMap<String, BTreeSet<Arc<str>>>,
    limits: Arc<Limits>,
    /// Under which root the rows are whose writes wait. A write gets its root
    /// here, before it has its place.
    places: Arc<Mutex<Places>>,
    counts: counts::Shared,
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
    /// Wakes the node's thread.
    work: Condvar,
    max_pending: Option<NonZeroU64>,
    /// How long the disk takes in nothing before it is late.
    late_after: Duration,
    /// Whether a wait can end before the thread that watches wakes by itself.
    short: bool,
    lost: Lost,
    /// What the store's thread says of the network, and the rows of peers.
    net: net::Shared,
}

/// Who waits for an operation to be on the disk.
struct Waiting {
    since: Instant,
    /// Whether it wrote something here. If not, it waits for others.
    wrote: bool,
    then: WhenStored,
}

impl Waiting {
    /// When it gets an answer in any case, if the disk stored something last
    /// at `stored_at`.
    fn until(&self, stored_at: Instant, limit: Option<Duration>) -> Option<Instant> {
        self.since.max(stored_at).checked_add(limit?)
    }

    /// Answers it. What became of the writes it waited for is not about its
    /// own when it has none.
    fn tell(self, outcome: Result<(), NotStored>) {
        (self.then)(outcome.map_err(|error| match error {
            NotStored::Refused(why) | NotStored::Unknown(why) if !self.wrote => {
                NotStored::Before(why)
            }
            error => error,
        }));
    }
}

/// Why the journal's file is no journal any more, once an open of it said so.
/// The disk works then, and trying again gives nothing back.
type Lost = Arc<OnceLock<String>>;

#[allow(clippy::struct_excessive_bools)]
struct GateState {
    /// What has its place and is not with the node's thread.
    queue: Queue,
    /// The place of the last request that changes what the disk holds.
    last_work: u64,
    /// The disk holds everything up to this place.
    done: u64,
    /// Whether somebody waits who is to have the disk tried at once.
    urgent: bool,
    /// Set when a close wants the thread to end.
    stop: Option<flume::Sender<Answer>>,
    /// Writes handed over and not yet on the disk.
    pending: u64,
    /// Since when writes wait for the disk with none stored.
    waiting_since: Option<Instant>,
    /// Writes handed over in all.
    accepted: u64,
    /// The operations that wrote something and are not at their end, each with
    /// its name.
    running: HashMap<OperationId, Option<Arc<str>>>,
    /// Why a write of each operation got no place, the first one of each.
    turned_away: HashMap<OperationId, String>,
    /// Why the node refused a write of each operation, the first one of each.
    refused: HashMap<OperationId, String>,
    /// The operations that are at their end and not answered.
    waits: HashMap<OperationId, Waiting>,
    /// Whether the thread that watches the disk sleeps until something waits.
    asleep: bool,
    /// Whether the node's thread is gone.
    ended: bool,
    /// Some of the writes that wait, oldest first: which one of all it is, and
    /// when it was handed over. They tell how long writes wait.
    marks: VecDeque<(u64, Instant)>,
    /// When writes last reached the disk, or when the node's thread last built
    /// an entry. Neither is a disk that hangs.
    stored_at: Instant,
    /// What is on the disk.
    stored: Stored,
    /// Set when a close gave up. The node's thread then stops trying.
    abandoned: bool,
    /// What other threads ask of the node's thread about the network.
    net: net::Asks,
    /// Why the store cannot reach the disk, until it does.
    failure: Option<String>,
    /// Why nothing more is taken in. Requests are queued under this lock, so
    /// none is ever queued after this is set.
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
    const fn is_settled(&self) -> bool {
        self.last_work <= self.done
    }

    fn may_queue(&self) -> Result<(), String> {
        self.closed
            .as_ref()
            .map_or(Ok(()), |why| Err(why.to_string()))
    }

    /// Notes that `by` wrote something.
    fn runs(&mut self, by: Option<&By>) {
        if let Some(by) = by {
            self.running.entry(by.id).or_insert_with(|| by.name.clone());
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
    fn new(health: Arc<PersistHealth>, options: &StoreOptions, lost: Lost) -> Self {
        Self {
            health,
            work: Condvar::new(),
            lost,
            max_pending: options.max_pending,
            late_after: options.flush_limit.unwrap_or(FLUSH_LIMIT_DEFAULT),
            short: options
                .flush_limit
                .is_some_and(|limit| limit < HANG_LOGGED_AFTER),
            alarm: Condvar::new(),
            closing: AtomicBool::new(false),
            state: Mutex::new(GateState {
                queue: Queue::default(),
                last_work: 0,
                done: 0,
                urgent: false,
                stop: None,
                pending: 0,
                waiting_since: None,
                accepted: 0,
                running: HashMap::new(),
                turned_away: HashMap::new(),
                refused: HashMap::new(),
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
                net: net::Asks::default(),
                failure: None,
                closed: None,
            }),
            moved: Condvar::new(),
            net: net::Shared::default(),
        }
    }

    /// Ends the sleep of the node's thread, since a peer sent something.
    fn net_woke(&self) {
        self.lock().net.woken = true;
        self.work.notify_one();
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

    /// Has the node's thread take what was queued. `changes` says whether that
    /// changes what the disk holds.
    fn queued(&self, state: &mut GateState, changes: bool) {
        if changes {
            state.last_work = state.queue.newest();
        }
        self.work.notify_one();
    }

    /// Notes that the node's thread works, so nobody takes it for a disk that
    /// hangs.
    fn works(&self) {
        self.lock().stored_at = Instant::now();
    }

    /// Waits until something is queued, somebody is in a hurry, the store
    /// closes, or it is `until`. While the disk fails, what is queued stays
    /// there and wakes nobody.
    fn sleep(&self, until: Option<Instant>, fails: bool) -> MutexGuard<'_, GateState> {
        let mut state = self.lock();
        loop {
            let now = Instant::now();
            let wakes = if fails {
                state.urgent
            } else {
                !state.queue.is_empty() || state.net.is_pending()
            };
            if wakes || state.stop.is_some() || until.is_some_and(|until| until <= now) {
                return state;
            }
            state = match until {
                None => self
                    .work
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(until) => {
                    self.work
                        .wait_timeout(state, until.saturating_duration_since(now))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }

    /// Notes since when writes wait, once their number changed. `last` is when
    /// one was last stored.
    fn wait_or_rest(&self, state: &mut GateState, last: Instant) {
        if state.pending == 0 {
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

    /// Records that `writes` more are done with, that everything up to the
    /// place `done` is, and what the disk now holds.
    fn committed(&self, writes: u64, done: u64, stored: Stored) {
        let mut state = self.lock();
        state.pending = state.pending.saturating_sub(writes);
        state.done = state.done.max(done);
        state.stored = stored;
        if writes > 0 {
            state.stored_at = Instant::now();
        }
        let stored = state.accepted.saturating_sub(state.pending);
        while state
            .marks
            .front()
            .is_some_and(|(write, _)| *write <= stored)
        {
            state.marks.pop_front();
        }
        let last = state.stored_at;
        self.wait_or_rest(&mut state, last);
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

    /// Tells everybody who waits why nobody knows what is stored, or only who
    /// did so already at `before`.
    fn answer_all(&self, before: Option<Instant>, why: &str) {
        let mut state = self.lock();
        let (told, wait) = std::mem::take(&mut state.waits)
            .into_iter()
            .partition(|(_, waiting)| before.is_none_or(|before| waiting.since <= before));
        state.waits = wait;
        drop(state);
        let told: HashMap<_, _> = told;
        for waiting in told.into_values() {
            waiting.tell(Err(NotStored::Unknown(why.to_owned())));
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
        self.lock().ended = true;
        self.alarm.notify_all();
        self.answer_all(None, &self.why_stopped());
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
                let (writes, operations) = (state.pending, state.waits.len());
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
                let why = nothing_reached(limit, state.failure.as_deref());
                drop(state);
                self.answer(late, &Err(NotStored::Unknown(why)));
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
struct Operations(Arc<Gate>);

impl Operations {
    fn end(&self, id: OperationId, wrote: bool, then: WhenStored) {
        let gate = &self.0;
        let mut state = gate.lock();
        let has_a_place = state.running.remove(&id).is_some();
        let turned_away = state.turned_away.remove(&id);
        if gate.closing.load(Ordering::Acquire) {
            gate.moved.notify_all();
        }
        if wrote && !has_a_place {
            // It tried, and each of its writes was refused at the call.
            let why = state.may_queue().err().or(turned_away);
            drop(state);
            let why = why.unwrap_or_else(|| CLOSED.to_owned());
            then(Err(NotStored::Refused(why)));
            return;
        }
        if !wrote && state.is_settled() {
            drop(state);
            then(Ok(()));
            return;
        }
        let waiting = Waiting {
            since: Instant::now(),
            wrote,
            then,
        };
        if let Err(why) = state.may_queue() {
            drop(state);
            waiting.tell(Err(NotStored::Unknown(why)));
            return;
        }
        state.queue.push(Request::End(id));
        state.waits.insert(id, waiting);
        gate.queued(&mut state, false);
        gate.wake(&mut state);
        drop(state);
    }
}

impl StoresOperations for Operations {
    fn ended(&self, id: OperationId, then: WhenStored) {
        self.end(id, true, then);
    }

    fn ended_without_a_write(&self, id: OperationId, then: WhenStored) {
        self.end(id, false, then);
    }

    fn is_settled(&self) -> bool {
        self.0.lock().is_settled()
    }

    fn is_crowded(&self) -> bool {
        self.0.is_crowded(&self.0.lock())
    }
}

/// Ends the intake when the node's thread ends, however it ends, so no caller
/// waits for an answer that cannot come.
struct Intake(Arc<Gate>);

impl Drop for Intake {
    fn drop(&mut self) {
        self.0.close(STOPPED);
        let mut state = self.0.lock();
        // A close that waits for the thread hears that it is gone.
        let left = (state.queue.take(), state.stop.take());
        drop(state);
        drop(left);
        self.0.end();
    }
}

/// Ends the node's thread when the rest of a start fails.
struct Starting(Option<Arc<Gate>>);

impl Drop for Starting {
    fn drop(&mut self) {
        if let Some(gate) = self.0.take() {
            gate.lock().stop = Some(flume::bounded(1).0);
            gate.work.notify_one();
        }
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
    held: Arc<HeldPackages>,
    kept: Arc<Kept>,
    rows: Vec<Found>,
    limits: Arc<Limits>,
    history: Arc<History>,
    live: Arc<Live>,
    places: Arc<Mutex<Places>>,
    counts: counts::Shared,
}

/// One row as the node shows it.
pub struct Found {
    ty: TypeName,
    id: Arc<str>,
    now: Option<&'static str>,
    row: Option<Result<Value, NotLoaded>>,
    collided: Vec<String>,
    is_private: bool,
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
        let gate = Arc::new(Gate::new(Arc::clone(&health), &options, lost));
        let intake = Intake(Arc::clone(&gate));
        let (opened, open) = flume::bounded(1);
        let (done, files) = flume::unbounded();
        let worker_health = Arc::clone(&health);
        let path = folder.path().to_owned();
        let handle = std::thread::Builder::new()
            .name("myko-node-store".to_owned())
            .spawn(move || {
                // NOTE(ts): the node is built here because its clock and
                // random source need not be `Send`. It never leaves this
                // thread.
                let gate = Arc::clone(&intake.0);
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
                            worker.run(&done);
                        }
                    }
                    Err(error) => drop(opened.send(Err(error))),
                }
            })
            .map_err(|error| StartError::Thread(error.to_string()))?;
        let thread = Thread { handle, files };
        let report = open
            .recv()
            .map_err(|_| StartError::Thread("it stopped before the node opened".to_owned()))??;
        let mut starting = Starting(Some(Arc::clone(&gate)));
        Gate::start_watch(&gate, options.flush_limit)?;
        if !report.marked && until == Step::Marked {
            folder.mark(&report.key, report.chain)?;
        }

        starting.0 = None;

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
        let persister = Arc::new(NodePersister {
            operations: Arc::new(Operations(Arc::clone(&gate))),
            history: Arc::clone(&report.history),
            health,
            options,
            gate,
            held: report.held,
            kept: report.kept.refused(),
            limits: report.limits,
            places: report.places,
            counts: report.counts,
        });
        for command in persister.interrupted().iter().filter(|it| !it.seen) {
            let first: Vec<_> = command.rows.iter().take(IDS_LOGGED).collect();
            tracing::error!(
                command = %command.command,
                id = %command.id,
                transaction = %command.transaction_id,
                user = command.user_id.as_deref(),
                rows = command.rows.len(),
                first_rows = ?first,
                "the last run ended in the middle of this command. What it wrote until then is \
                 stored, and nobody was told that it was done"
            );
        }
        let again = Arc::downgrade(&persister.limits);
        report.history.when_remade(move || {
            if let Some(limits) = again.upgrade() {
                limits.say();
            }
        });
        persister.check_what_is_unreadable(&report.history);
        Ok(Self {
            persister,
            node,
            key: report.key,
            owner: report.owner,
            chain: report.chain,
            host_id,
            held: Mutex::new(Some(held)),
            left: Mutex::default(),
            history: Arc::new(Provider::new(report.history, report.live)),
            life: Mutex::new(Life::Running(thread)),
            folder,
        })
    }

    /// The key of the node whose data folder is `path`, as other nodes name
    /// it. The folder and the key are made when they are not there, so the
    /// key can be handed out before the first start.
    ///
    /// # Errors
    ///
    /// Returns an error if the folder is in use, cannot be made, or holds a
    /// journal and no key.
    pub fn key_of(path: impl Into<PathBuf>) -> Result<PublicKey, String> {
        let folder = DataFolder::open(path).map_err(|error| error.to_string())?;
        folder.key().map_err(|error| error.to_string())
    }

    /// The key that this node signs with, as other nodes name it.
    #[must_use]
    pub const fn key(&self) -> PublicKey {
        self.key
    }

    /// Hands the node of this store to a network, which connects it with
    /// other nodes. `J` is the journal that the store was opened on. The
    /// store goes on as before when the network does not start.
    ///
    /// # Errors
    ///
    /// Returns why the network did not start, or that the store is closed.
    pub fn join<J: Journal + Send + 'static, N: net::Join>(
        &self,
        network: N,
    ) -> Result<(), String> {
        let network: Box<dyn net::JoinFor<Shared<J>, NodeKey>> = Box::new(net::Typed(network));
        let (reply, answer) = flume::bounded(1);
        let gate = &self.persister.gate;
        let mut state = gate.lock();
        if state.ended || state.net.join.is_some() {
            return Err("the store takes no network now".to_owned());
        }
        state.net.join = Some((Box::new(network), reply));
        drop(state);
        gate.work.notify_one();
        answer
            .recv()
            .map_err(|_| "the store closed before it joined".to_owned())?
    }

    /// What the node knows of its peers and of the roots it copies.
    #[must_use]
    pub fn network_health(&self) -> NetworkHealth {
        let mut health = self.persister.gate.net.health();
        let not_copied = locked(&self.persister.places).not_copied();
        health.not_copied = not_copied
            .into_iter()
            .map(|(item_type, rows)| myko::server::NotCopied {
                item_type,
                rows,
                reason: crate::places::NOT_COPIED.to_owned(),
            })
            .collect();
        health
    }

    /// The next rows that other nodes changed, each as the node shows it now,
    /// for [`myko::server::PeerRows::show`]. It waits for them for `wait`.
    #[must_use]
    pub fn next_peer_rows(&self, wait: Duration) -> Option<Vec<MEvent>> {
        self.persister.gate.net.next_rows(wait)
    }

    /// Whether a write of the row is with this store and not yet an entry of
    /// the node. A row of a peer is not shown over it.
    #[must_use]
    pub fn newer_here(&self, entity_type: &str, id: &str) -> bool {
        locked(&self.persister.places).waits(&(entity_type.into(), id.into()))
    }

    /// Asks for rows of peers once more, which were passed over while a local
    /// write of them waited.
    pub fn show_again(&self, rows: impl IntoIterator<Item = (Arc<str>, Arc<str>)>) {
        let gate = &self.persister.gate;
        gate.lock().net.again.extend(rows);
        gate.work.notify_one();
    }

    /// Gives or takes access to a root, and waits until that is stored.
    ///
    /// # Errors
    ///
    /// Returns why nothing was changed.
    pub fn change_access(&self, change: net::AccessChange) -> Result<(), String> {
        let (reply, answer) = flume::bounded(1);
        let gate = &self.persister.gate;
        let mut state = gate.lock();
        if state.ended {
            return Err(CLOSED.to_owned());
        }
        state.net.access.push((change, reply));
        drop(state);
        gate.work.notify_one();
        answer
            .recv()
            .map_err(|_| "the store closed before it was stored".to_owned())?
    }

    /// The node's id, as the journal's first entry establishes it.
    #[must_use]
    pub const fn node_id(&self) -> NodeId {
        self.node
    }

    /// The private root of the node, which every row of a local type sits
    /// under. No peer is told of it.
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
        let pending = state.pending;
        let (stored, failure) = (state.stored, state.failure.clone());
        drop(state);
        let left = locked(&self.left).clone();
        let counts = self.persister.counts.read();
        let outside = counts.reasons().iter().filter(|(_, count)| **count > 0);
        let outside = outside.map(|(reason, count)| (reason.text(), *count));
        let outside = outside.collect();
        drop(counts);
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
            transient: left.transient,
            not_copied: locked(&self.persister.places).not_copied(),
            outside,
        }
    }

    /// Waits until every write handed over before this call is on the disk.
    /// One that the node refused is not. Its command and the health say so.
    ///
    /// # Errors
    ///
    /// Returns an error if the disk refused the commit, or if nothing reached the disk for the
    /// limit that [`FLUSH_TIMEOUT_ENV`] sets. Returns
    /// [`CLOSED`] once [`Self::close`] began.
    pub fn flush(&self) -> Result<(), String> {
        self.persister.flush()
    }

    /// Takes entries that other nodes wrote, each as its bytes, and returns
    /// what the node made of each. They are stored with the next commit, in
    /// the order of the journal after every write that was handed over before
    /// this call. [`Self::flush`] waits for them.
    ///
    /// Whether one changes a row here is in [`Self`] under "What other nodes
    /// write". The history shows such a change as a later edit of its row,
    /// which no undo of this store takes back. A server that has loaded the
    /// rows does not see the change before its next start.
    ///
    /// An entry that this store's own key signed and that the store does not
    /// have is not taken. Only another copy of the folder can have written it.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails, or once [`Self::close`] began.
    pub fn receive(&self, entries: Vec<Vec<u8>>) -> Result<Vec<Verdict>, String> {
        self.persister.receive(entries)
    }

    /// Makes every write that returned Ok durable, and stops the node's
    /// thread. When this returns Ok, each of them is on the disk.
    ///
    /// From the moment this begins, a new `persist` or `flush` returns
    /// [`CLOSED`] and does not block. A command that wrote something before can
    /// go on, and this waits for its end, for the limit that
    /// [`FLUSH_TIMEOUT_ENV`] sets at most. After that it is stored in part, and
    /// the next start lists it as interrupted.
    ///
    /// It goes on for as long as writes reach the disk, and logs how far it
    /// is. A disk that fails is tried again after each
    /// [`StoreOptions::retry_delay`]. When nothing was stored for the limit
    /// that [`FLUSH_TIMEOUT_ENV`] sets, it gives up. The history index and the
    /// journal are closed after the last write, and the same limit is there
    /// for each. It does not wait until the thread has freed its memory. A
    /// later call returns what the first returned.
    ///
    /// From the moment this begins, a read of the history returns that the
    /// store is closed, also one that the disk blocks.
    ///
    /// # Errors
    ///
    /// Returns all that went wrong in one error: how many writes are not on the
    /// disk, why the store or the disk stopped, what the node refused of the
    /// writes that the store had taken, and which file the disk hangs in.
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
        // A reader that the disk blocks would keep its command, and with it
        // this close. After the close it would keep its thread, and with it a
        // runtime that is dropped.
        self.history.release();
        let mut state = self.persister.until_commands_ended();
        let sent = state.may_queue().map_err(|_| Unanswered::Stopped);
        if sent.is_ok() {
            state.stop = Some(reply);
            self.persister.gate.work.notify_one();
        }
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
        let limit = self.persister.options.flush_limit;
        let (stored, hangs) = match answered {
            // NOTE(ts): the thread is left to the disk it hangs in. Its
            // commit can still land, and nothing waits for it.
            Err(Unanswered::Late(why)) => (Err(why), None),
            Ok(answer) => (answer, worker.lets_go(limit).err()),
            Err(Unanswered::Stopped) => (
                Err(self.persister.gate.why_stopped()),
                worker.lets_go(limit).err(),
            ),
        };
        let lost = self.persister.gate.lock().pending;
        let answer = went_wrong(lost, stored.err(), self.persister.limits.refusal(), hangs);
        *life = Life::Closed(answer.clone());
        drop(life);
        answer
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

impl NodeStore {
    /// The rows to hand over. What was written since the store opened is not
    /// in `held`, which is what it held then.
    fn held_now(&self, held: Vec<Held>) -> Result<Vec<Held>, String> {
        if self.persister.gate.lock().accepted == 0 {
            return Ok(held);
        }
        let source = self.host_id.to_string();
        let rows = self.persister.rows()?.into_iter();
        Ok(rows.map(|found| Held::of(found, &source)).collect())
    }
}

impl NodeStore {
    /// Says of which types no row can be written.
    fn hold_types(&self, load: &mut LogLoad) {
        let private = Root::Principal(self.owner);
        for ty in registered_entity_types() {
            let Some(here) = item_origin(ty) else {
                continue;
            };
            // A shared type is held under one root and not under another, and
            // each of its rows is asked for, see [`Persister::takes_no`].
            let is_shared = matches!(type_kind(ty), TypeKind::Shared(_));
            let why = if is_shared {
                self.persister.held.anywhere(here.package)
            } else {
                self.persister.held.under(&private, here.package)
            };
            if why.is_some() {
                load.hold_type(ty);
            }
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
        let held = self.held_now(held)?;
        let mut kept: BTreeMap<String, u64> = BTreeMap::new();
        let mut unregistered: BTreeMap<String, u64> = BTreeMap::new();
        let mut newer: BTreeMap<String, u64> = BTreeMap::new();
        let mut undecodable: BTreeMap<String, Undecodable> = BTreeMap::new();
        let mut collisions: BTreeMap<String, CollidedRows> = BTreeMap::new();
        let mut transient: BTreeMap<String, u64> = BTreeMap::new();
        for held in &held {
            let Held {
                ty,
                id,
                now,
                row,
                collided,
                is_private,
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
            let outcome = hand_over(load, ty, id, *now, row);
            if let Ok(event) = row
                && outcome.is_ok()
                && *is_private
                && matches!(type_kind(&ty.name), TypeKind::Shared(_))
            {
                let row = (Arc::clone(&ty.name), Arc::clone(id));
                let mut places = locked(&self.persister.places);
                places.loaded(&self.persister.counts.read(), row, &event.item);
            }
            match outcome {
                // A load has a place for rows of partitioned types.
                Ok(()) | Err(NotLoaded::Partitioned) => {}
                Err(NotLoaded::Transient) => {
                    one_more(&mut transient, ty);
                }
                Err(NotLoaded::Held) => {
                    one_more(&mut kept, ty);
                }
                Err(NotLoaded::Unregistered) => {
                    let count = one_more(&mut unregistered, ty);
                    let linked = myko::stored::linked().get(&*ty.package);
                    if linked.is_some_and(|linked| !linked.knows(&ty.name)) {
                        newer.insert(ty.to_string(), count);
                    }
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
        self.hold_types(load);
        log_left(&kept, &unregistered, &undecodable, &collisions);
        log_transient(&transient);
        let not_loaded = not_known(&newer)
            .into_iter()
            .chain(not_decoded(&undecodable));
        self.persister
            .limits
            .loaded(not_loaded.collect(), now_transient(&transient));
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
            transient,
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

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

/// Gives one stored row to the load, and says there that a row which is not
/// loaded exists. Of a transient type it does not say so.
fn hand_over(
    load: &mut LogLoad,
    ty: &TypeName,
    id: &Arc<str>,
    now: Option<&'static str>,
    row: &Result<MEvent, NotLoaded>,
) -> Result<(), NotLoaded> {
    let outcome = match row {
        Ok(event) => load.try_push(event),
        Err(NotLoaded::Undecodable(_)) if type_kind(&ty.name) == TypeKind::Transient => {
            Err(NotLoaded::Transient)
        }
        Err(why) => Err(why.clone()),
    };
    if let Err(why) = &outcome
        && *why != NotLoaded::Transient
    {
        load.leave(&ty.name, id, why);
        if let Some(now) = now {
            // Rows name their parent by its type's name now.
            load.leave(now, id, why);
        }
    }
    outcome
}

/// Counts one more row of `ty`, and returns how many that makes.
fn one_more(counts: &mut BTreeMap<String, u64>, ty: &TypeName) -> u64 {
    let count = counts.entry(ty.to_string()).or_default();
    *count = count.saturating_add(1);
    *count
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

/// What the health says of rows of types that a newer build added to a
/// package this one has.
fn not_known(newer: &BTreeMap<String, u64>) -> Option<String> {
    let rows: Vec<_> = newer
        .iter()
        .map(|(ty, rows)| format!("{rows} of {ty}"))
        .collect();
    (!rows.is_empty()).then(|| {
        format!(
            "a newer build wrote rows of types that this one does not have. They stay in the store \
             as they are, and the server does not have them: {}. Start that build to have them",
            rows.join(", ")
        )
    })
}

/// What the health says of rows that nobody reads and that are in no held
/// package. Their values stay in the journal as they are.
fn not_decoded(undecodable: &BTreeMap<String, Undecodable>) -> Option<String> {
    let rows: Vec<_> = undecodable
        .iter()
        .map(|(ty, found)| format!("{} of {ty} ({})", found.count, found.error))
        .collect();
    (!rows.is_empty()).then(|| {
        format!(
            "rows do not decode as their type, and the server does not have them: {}. They are as \
             they were stored. Start a build that reads them",
            rows.join(", ")
        )
    })
}

/// What the health says of rows that an earlier build stored, of types that
/// are transient now.
fn now_transient(transient: &BTreeMap<String, u64>) -> Option<String> {
    let rows: Vec<_> = transient
        .iter()
        .map(|(ty, rows)| format!("{rows} of {ty}"))
        .collect();
    (!rows.is_empty()).then(|| {
        format!(
            "an earlier build stored rows of types that are transient now. They stay in the store \
             as they are, and the server does not have them: {}. Make the type local to have them",
            rows.join(", ")
        )
    })
}

/// Logs the rows of transient types that are stored.
fn log_transient(transient: &BTreeMap<String, u64>) {
    for (ty, rows) in transient {
        tracing::warn!(
            r#type = %ty,
            rows,
            "the type is transient and an earlier build stored rows of it; they were not loaded \
             and stay in the journal"
        );
    }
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
            "rows are held; they were not loaded and stay in the journal"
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

fn not_stored(writes: u64, why: &str) -> String {
    format!("{writes} accepted write(s) are not on the disk: {why}")
}

/// All that a close has to say: how many writes are `lost`, `why` the store
/// did not reach its end, what the node `refused`, and what the disk hangs in.
fn went_wrong(
    lost: u64,
    why: Option<String>,
    refused: Option<String>,
    hangs: Option<String>,
) -> Answer {
    let mut all = Vec::new();
    if lost > 0 {
        let why = why.as_deref().unwrap_or("the store gave no reason");
        all.push(not_stored(lost, why));
    } else if why.is_none() && refused.is_none() && hangs.is_some() {
        all.push("every accepted write is on the disk".to_owned());
    } else {
        all.extend(why);
    }
    all.extend(refused);
    all.extend(hangs);
    if all.is_empty() {
        return Ok(());
    }
    Err(all.join("; "))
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
                && let Ok(mut state) = persister.gate.enter(None)
                && state.may_queue().is_ok()
            {
                state.queue.push(Request::Check);
                persister.gate.queued(&mut state, false);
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

    /// Every row as the node shows it, with all that has its place so far.
    fn rows(&self) -> Result<Vec<Found>, String> {
        let (reply, answer) = flume::bounded(1);
        let mut state = self.gate.enter(None)?;
        state.may_queue()?;
        state.queue.push(Request::Rows(reply));
        self.gate.queued(&mut state, false);
        drop(state);
        self.answer(&answer)
    }

    /// Hands entries of other nodes to the node, after all that has its place
    /// so far.
    fn receive(&self, entries: Vec<Vec<u8>>) -> Result<Vec<Verdict>, String> {
        let (reply, answer) = flume::bounded(1);
        let mut state = self.gate.enter(None)?;
        state.may_queue()?;
        state.queue.push(Request::Receive(entries, reply));
        self.gate.queued(&mut state, true);
        drop(state);
        self.answer(&answer)
    }

    /// The operation this thread works for, which then waits for the store.
    fn operation(&self) -> Option<By> {
        let operation = Operation::current()?;
        operation.join(&self.operations);
        Some(By {
            id: operation.id(),
            name: operation.name(),
        })
    }

    /// Queues what `request` makes of the operation of this thread.
    fn queue(&self, request: impl FnOnce(Option<By>) -> Request) -> Result<(), String> {
        let by = self.operation();
        let mut state = self.gate.enter(by.as_ref().map(|by| by.id))?;
        state.may_queue()?;
        state.runs(by.as_ref());
        state.queue.push(request(by));
        self.gate.queued(&mut state, true);
        drop(state);
        Ok(())
    }

    /// Gives `writes` one place in the order.
    fn accept(&self, mut writes: Vec<Write>) -> Result<(), PersistError> {
        let Some(first) = writes.first() else {
            return Ok(());
        };
        for write in &writes {
            self.can_be_stored(&write.record)?;
        }
        // The one write of a live value, which a later one can replace.
        let live = match writes.as_slice() {
            [write]
                if write
                    .record
                    .provenance
                    .as_ref()
                    .is_none_or(|by| by.actor_user_id.is_none()) =>
            {
                Some(write)
            }
            _ => None,
        };
        let part_of = PART_OF.get();
        let by = self.operation();
        let mut state = match self.gate.enter(by.as_ref().map(|by| by.id)) {
            Ok(state) => state,
            Err(closed) => return Err(self.refuse(&first.record.event, closed)),
        };
        if let Err(why) = state.may_queue() {
            drop(state);
            return Err(self.refuse(&first.record.event, why));
        }
        // Under the lock that gives the place, so two writers of a parent and
        // its child are placed in the order they are queued in.
        let events: Vec<&MEvent> = writes.iter().map(|write| &write.record.event).collect();
        let mut places = locked(&self.places);
        let placement = match self.look(&places, &events) {
            Ok(placement) => placement,
            Err((at, why)) => {
                drop(places);
                if let Some(by) = &by {
                    let first = state.turned_away.entry(by.id);
                    first.or_insert_with(|| why.clone());
                }
                drop(state);
                let event = events.get(at).copied().unwrap_or(&first.record.event);
                return Err(self.refuse(event, why));
            }
        };
        let under = placement.under.clone();
        places.take(placement, state.queue.newest().saturating_add(1));
        drop(places);
        let live = live.is_some();
        for (write, under) in writes.iter_mut().zip(under) {
            write.under = under;
        }
        state.runs(by.as_ref());
        let count = writes.len();
        let replaced = if by.is_none()
            && part_of.is_none()
            && live
            && let Some(row) = writes.first().map(Write::row)
            && self.gate.keeps_the_last(&state, Instant::now())
        {
            let batch = Batch { writes, part_of };
            state.queue.push_live(row, Request::Write(None, batch))
        } else {
            state.queue.written(&writes);
            state
                .queue
                .push(Request::Write(by, Batch { writes, part_of }));
            false
        };
        if !replaced {
            for _ in 0..count {
                self.health.record_enqueue();
                self.gate.accepted(&mut state);
            }
        }
        self.gate.queued(&mut state, true);
        drop(state);
        Ok(())
    }

    /// Where the writes of a batch go, or which one has no place and why.
    fn look(&self, places: &Places, events: &[&MEvent]) -> Result<Placement, (usize, String)> {
        let placement = places.look(&self.counts.read(), events)?;
        for (at, (event, under)) in events.iter().zip(&placement.under).enumerate() {
            let Some(origin) = item_origin(&event.item_type) else {
                continue;
            };
            let root = match under {
                Under::Private => self.held.private(),
                Under::Thing(thing) => Root::Thing(*thing),
                Under::New(_) => continue,
            };
            if let Some(why) = self.held.under(&root, origin.package) {
                return Err((at, why.clone()));
            }
        }
        Ok(placement)
    }

    /// Refuses a write that no entry can say.
    fn can_be_stored(&self, record: &EventRecord) -> Result<(), PersistError> {
        self.can_be_said(&record.event)
            .and_then(|()| history::origin_of(record).map(drop))
            .map_err(|why| self.refuse(&record.event, why))
    }

    /// Whether a change of this row can be an entry under some root.
    fn can_be_said(&self, event: &MEvent) -> Result<(), String> {
        let Some(origin) = item_origin(&event.item_type) else {
            return Err(NO_ORIGIN.to_owned());
        };
        if type_kind(&event.item_type) == TypeKind::Transient {
            return Err(TRANSIENT.to_owned());
        }
        if let Some(why) = self.held.anywhere(origin.package) {
            return Err(why.clone());
        }
        let Some(id) = event.item.get("id").and_then(Value::as_str) else {
            return Err("the row has no text id".to_owned());
        };
        let kept = self.kept.get(&*event.item_type);
        if kept.is_some_and(|kept| kept.contains(id)) {
            return Err(format!(
                "the store keeps a row {} {id} that this build does not read exactly, and \
                 does not write over it. The health report says why",
                event.item_type
            ));
        }
        Ok(())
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

/// Why a transient type is refused. A server hands no write of one to its
/// default store, so only an override for the type brings it here.
const TRANSIENT: &str = "the type is transient, and this store would keep its rows. Remove the \
                         persister override, or make the type local.";

impl Persister for NodePersister {
    fn refuses_type(&self, entity_type: &str) -> Option<String> {
        if type_kind(entity_type) == TypeKind::Transient {
            return Some(TRANSIENT.to_owned());
        }
        item_origin(entity_type)
            .is_none()
            .then(|| NO_ORIGIN.to_owned())
    }

    fn takes_no(&self, row: &MEvent) -> Option<String> {
        if let Err(why) = self.can_be_said(row) {
            return Some(why);
        }
        self.look(&locked(&self.places), &[row])
            .err()
            .map(|(_, why)| why)
    }

    fn goes_along(&self, with: Option<(&str, &str)>, row: (&str, &str)) -> bool {
        if !matches!(type_kind(row.0), TypeKind::Shared(_)) {
            return true;
        }
        let places = locked(&self.places);
        let counts = self.counts.read();
        let under = places.home(&counts, &(row.0.into(), row.1.into()));
        drop(places);
        let Some(under) = under else {
            return true;
        };
        // A relation removes a row with its parent wherever each of them is,
        // as long as this store writes the row. A row that names a parent
        // which is not there is removed only under a root of this store's
        // owner: a node that copies a part of a root can lack the parent.
        let is_ours = match under {
            Under::Private | Under::New(_) => true,
            Under::Thing(thing) => counts.is_ours(&thing),
        };
        let is_closed = Places::is_closed(&counts, under, row.0);
        drop(counts);
        (with.is_some() || is_ours) && !is_closed
    }

    fn is_gone(&self, missing: (&str, &str), named_by: (&str, &str)) -> bool {
        // With the network off, and for a row that no other server gets, a
        // row that is not there is gone, as in a store of one server.
        let is_shared = |ty: &str| matches!(type_kind(ty), TypeKind::Shared(_));
        if !self.gate.net.is_on() || !is_shared(named_by.0) {
            return true;
        }
        // No store holds a row of a transient type, so none comes later.
        if type_kind(missing.0) == TypeKind::Transient {
            return true;
        }
        // A row of another server can come after the rows that name it. Only
        // a removal that this store holds says that it is gone.
        let missing = (missing.0.into(), missing.1.into());
        self.counts.read().is_removed(&missing)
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
        Some(self.history.identity())
    }

    fn complete_transaction(&self, tx: &str, user: &UserId) -> Result<(), String> {
        self.queue(|by| Request::Finish(by, finish_of(tx, user)))
    }

    fn persist_record_with_preview(
        &self,
        record: EventRecord,
        preview: Option<Arc<UndoPreviewInput>>,
    ) -> Result<(), PersistError> {
        self.accept(vec![Write {
            record,
            preview,
            under: Under::Private,
        }])
    }

    fn persist_batch(&self, writes: Vec<GroupedWrite>) -> Result<(), PersistError> {
        let writes = writes
            .into_iter()
            .map(|GroupedWrite { record, preview }| Write {
                record,
                preview,
                under: Under::Private,
            });
        self.accept(writes.collect())
    }

    fn begin_whole(&self) {
        if let Some(by) = self.operation() {
            // A store that is closed says so to what follows.
            drop(self.queue(|_| Request::WholeBegins(by.id)));
        }
    }

    fn end_whole(&self, finished: Option<(&str, &UserId)>) -> Result<(), String> {
        let Some(by) = self.operation() else {
            return Ok(());
        };
        let finish = finished.map(|(tx, user)| finish_of(tx, user));
        self.queue(|_| Request::WholeEnds(by.id, finish))
    }

    fn interrupted(&self) -> Vec<InterruptedCommand> {
        self.history
            .interrupted()
            .unwrap_or_else(|error| {
                tracing::error!(%error, "the interrupted commands cannot be read");
                Arc::default()
            })
            .to_vec()
    }

    fn see_interrupted(&self, ids: &[Arc<str>]) -> Result<(), String> {
        let known = self.history.interrupted()?;
        let mut groups = ids
            .iter()
            .map(|id| {
                known
                    .iter()
                    .find(|command| command.id == *id)
                    .and_then(|_| group_named(id))
                    .ok_or_else(|| format!("{id} is not an interrupted command"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        groups.sort_unstable();
        groups.dedup();
        if groups.is_empty() {
            return Ok(());
        }
        self.queue(|_| Request::Seen(groups))
    }

    fn see_form_notes(&self, types: &[Arc<str>]) -> Result<(), String> {
        let marks = self.limits.marks(types)?;
        if marks.is_empty() {
            return Ok(());
        }
        self.queue(|_| Request::SeenForms(marks))
    }

    fn interrupted_deletes(&self) -> Result<Vec<InterruptedDelete>, String> {
        self.history.interrupted_deletes()
    }

    fn as_part_of(&self, id: &str, work: &mut dyn FnMut()) {
        /// Puts back what was there, also when the work panics.
        struct Restore(Option<Group>);
        impl Drop for Restore {
            fn drop(&mut self) {
                PART_OF.set(self.0);
            }
        }
        let _restore = Restore(PART_OF.replace(group_named(id)));
        work();
    }

    fn end_interrupted(&self) -> Result<(), String> {
        let interrupted = self.history.interrupted()?;
        for command in interrupted.iter() {
            if let Some(user) = &command.user_id {
                let user = UserId::from(&**user);
                self.complete_transaction(&command.transaction_id, &user)?;
            }
        }
        if interrupted.iter().all(|command| command.seen) {
            return Ok(());
        }
        // The list has what the start added from here on.
        self.flush()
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
            under: Under::Private,
        });
        self.accept(writes.collect())
            .map_err(CheckedPersistError::Failed)
    }

    fn flush(&self) -> Result<(), String> {
        let own = Operation::current().map(|operation| operation.id());
        self.gate.enter(own)?.may_queue()?;
        let (told, tell) = flume::bounded(1);
        let then: WhenStored = Box::new(move |stored| drop(told.send(stored)));
        self.operations
            .ended_without_a_write(OperationId::fresh(), then);
        // After it waits, so the try that this wakes is one that answers it.
        self.gate.lock().urgent = true;
        self.gate.work.notify_one();
        match tell.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(NotStored::Before(why))) => Err(why),
            Ok(Err(why)) => Err(why.to_string()),
            Err(_) => Err(self.gate.why_stopped()),
        }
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

thread_local! {
    /// The interrupted command that this thread writes the rest of.
    static PART_OF: Cell<Option<Group>> = const { Cell::new(None) };
}

/// The command that `id` names, as [`InterruptedCommand::id`] does.
fn group_named(id: &str) -> Option<Group> {
    Uuid::parse_str(id).ok().map(|id| Group(id.into_bytes()))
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
            "{name} must be a non-negative integer number of seconds (0 turns it off)"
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

type StoreNode<J> = Node<HubJournal<Shared<J>>, NodeKey>;
type StoreHub<J> = Hub<Shared<J>, NodeKey>;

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
    fn open(&self) -> Result<StoreHub<J>, JournalError> {
        let mut run = [0; 16];
        getrandom::fill(&mut run)
            .map_err(|error| JournalError(format!("no random bytes: {error}")))?;
        Hub::open(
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
            myko_peer::Options::default(),
            run,
        )
    }
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "each says one thing that the next commit or the next sleep asks, and none follows \
              from another"
)]
struct Worker<J: Journal> {
    net: Net<Shared<J>, NodeKey>,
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
    /// How long a flush looks for a place where no command is open.
    gap: Duration,
    /// What has its place and no entry.
    backlog: Backlog,
    /// When the store opened, which the hub counts its time from.
    began: Instant,
    /// When it last had all that was queued.
    taken_over: Instant,
    /// How many items of it the flush that is under way takes.
    target: usize,
    /// How many writes of its first item have their entries.
    built: usize,
    /// The place of the last item that has its entries.
    reached: u64,
    /// The commands that have entries and are not at their end.
    begun: HashMap<OperationId, Begun>,
    /// The commands in parts that are at their end, and no entry says so.
    ends: Vec<Group>,
    /// The interrupted commands that were seen, and no entry says so.
    seen: Vec<Group>,
    /// What was seen of the forms of types, and no note says so.
    seen_forms: Vec<Mark>,
    /// Whether the entries that wait change what is said of interrupted
    /// commands.
    relists: bool,
    /// Operations at their end whose entries wait for the disk.
    ended_with: Vec<OperationId>,
    /// Why each held package takes no write.
    packages_held: Arc<HeldPackages>,
    /// The major this build writes each package at.
    packages: BTreeMap<&'static str, u32>,
    counting: Counting,
    /// What peers let this node read, and what it lets them read.
    offers: Offers,
    /// Whether the next commit comes at once, also when nothing is queued.
    round_due: bool,
    /// Whether the peers are to have another round soon, since the last one
    /// left something to say.
    soon: bool,
    /// Rows of peers that the server passed over and asks for again.
    again: Vec<counts::RowKey>,
    /// Rows with a write that the node refused after the server took it. The
    /// server is handed each as the store holds it, so that it shows nothing
    /// that is not stored.
    taken_back: BTreeSet<counts::RowKey>,
    /// Those rows, until a later write of the row is stored. The server asks
    /// for one again when it passed it over.
    refused_rows: BTreeSet<counts::RowKey>,
    /// The roots that their owners let this node read no more, each with the
    /// number of the last entry of this node there that the owner's node
    /// took. It is kept in notes, so a start knows it before any peer speaks.
    gone: BTreeMap<Root, u64>,
    /// The notes of it that the next commit stores.
    gone_notes: Vec<NoteEdit>,
    /// Roots of which everything shown is read again.
    reshown: BTreeSet<Root>,
    /// Changes of access that wait for the next commit, and who asked.
    access: Vec<(net::AccessChange, flume::Sender<Result<(), String>>)>,
    /// Who is answered once the commit under way is stored.
    access_asked: Vec<flume::Sender<Result<(), String>>>,
    /// Removals of access that wait until the peer has heard of them.
    parting: Vec<joined::Parting>,
    /// Whether what the health says of the roots can be other now.
    health_due: bool,
    /// Whether the undo lists have to be read again once what waits is on the
    /// disk, because of what other nodes wrote.
    changes_lists: bool,
    places: Arc<Mutex<Places>>,
    /// The roots that were new when a write got its place, and are founded.
    founded: HashMap<u64, ThingId>,
    /// The rows it keeps back one by one.
    kept: Arc<Kept>,
    limits: Arc<Limits>,
    /// When to try the disk again. `None` while it works.
    retry_at: Option<Instant>,
    /// Transactions at their end that no entry says yet. One entry says it of
    /// all of them, before the commit.
    finishing: Vec<Finish>,
    /// The transactions of the entries that wait, each with its user.
    transactions: HashSet<(Arc<str>, Arc<str>)>,
    /// The transactions that an entry that waits says are at their end.
    ended: HashSet<(Arc<str>, Arc<str>)>,
    /// Who wrote each row last, of the entries that wait.
    writers: HashMap<RowName, Option<Arc<str>>>,
    /// What the entries that wait mean for the undo lists, each with its
    /// entry. The flush says where the entry is in the order of the journal.
    made: Vec<(EntryId, Made)>,
    /// The time in the entry the node wrote last.
    clock: Rc<Cell<u64>>,
    /// The host id, which every event names as its source.
    source: Arc<str>,
    history: Arc<History>,
    live: Arc<Live>,
    /// Writes taken in since the last commit that reached the disk.
    taken: u64,
    /// When the first of them was taken in.
    gathering: Instant,
    /// Bytes of values in the entries that wait.
    bytes: usize,
    /// Collisions that entries since the last commit replaced. Each is logged
    /// once its entry is on the disk.
    settled: Vec<Settled>,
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

/// Why the statement about commands stored in parts was not written, or not
/// all of it. It is another thing than a row that is not stored.
enum Unstated {
    /// The node refused it. The rows of the commands are stored all the same.
    Refused(String),
    Journal(String),
}

/// A command that has entries and is not at its end.
struct Begun {
    group: Group,
    name: Arc<str>,
    transaction: Arc<str>,
    user: Option<Arc<str>>,
    /// Its entries under each root, as ranges of numbers in the node's chain
    /// there, until an entry names it.
    entries: Vec<(Root, Vec<(u64, u64)>)>,
    /// Whether an entry says that it began.
    in_parts: bool,
}

/// What a command is called that gave no name.
const UNNAMED: &str = "a command without a name";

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
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "called once, by the start"
    )]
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
        forms::is_known(&opener.journal)?;
        let mut hub = opener.open()?;
        let (owner, marked) = owner(hub.node_mut(), born, until)?;
        let chain = ChainId::of(&hub.node().key(), &Root::Principal(owner));
        let (id, key) = (hub.node().id(), hub.node().key());
        let root = Root::Principal(owner);
        let roots = roots_of(hub.node(), root)?;
        let counts = counts::Shared::new(root);
        // The roots that this node decides the levels of and writes under.
        let mut own = Vec::new();
        let mut things = HashMap::new();
        for root in &roots {
            let owned_by = hub.node().owner_of(root)?;
            let is_ours = owned_by == Some(owner);
            if is_ours {
                own.push(*root);
            }
            if let Root::Thing(thing) = root {
                let ty = hub.node().thing_type(root)?;
                things.insert(*thing, ty.is_some());
                counts.write().thing(*thing, ty, owned_by);
                if is_ours {
                    let is_lent = hub.node().is_held_outside(root)?;
                    counts.write().lend(*thing, is_lent);
                } else {
                    // No peer has said anything yet, so the statements alone
                    // say it until one does.
                    let grants = write_grants(hub.node(), root)?.into_iter();
                    let scopes: Vec<_> = grants.map(|(_, scope)| scope).collect();
                    let unopened = unopened(hub.node(), root, packages.keys().copied());
                    counts.write().grant(*thing, &scopes, unopened);
                }
            }
        }
        // Before anything reads a row.
        opener.journal.take_fresh();
        let turned = count_all(hub.node(), &counts)?;
        hub.node_mut().leave_out(turned)?;
        opener.journal.spill_at(Some(GROUP));
        let mut forms = Forms::load(&opener.journal, &chain)?;
        let kept = forms.judge(hub.node_mut(), &own)?;
        let every = options.raise_logged_every;
        let held = levels::settle(hub.node_mut(), &own, packages, (&mut forms, &kept), every)?;
        let held = Arc::new(held);
        opener.journal.spill_at(None);
        let uncounted = opener.journal.take_fresh().into();
        let newest = heads_of(hub.node(), &own)?;
        let places = Arc::new(Mutex::new(Places::default()));
        let source: Arc<str> = host_id_of(&id).to_string().into();
        let opening = Opening {
            folder,
            chain,
            key,
            build,
            packages: packages.clone(),
            forms,
            host: Arc::clone(&source),
            counts: counts.clone(),
        };
        let mut counting = Counting {
            roots,
            things,
            uncounted,
            owner,
            counts: counts.clone(),
            touched: BTreeSet::new(),
            stated: false,
            packages: packages.keys().copied().collect(),
            refused_own: Vec::new(),
            told: BTreeMap::new(),
        };
        counting.count(hub.node_mut())?;
        let gone = forms::gone(&opener.journal)?;
        let history = opening.open(&opener.journal).map_err(StartError::History)?;
        let rows = rows(hub.node(), &counting.roots, packages, &held, &kept)?;
        let left_out = left_out(&held, &kept, &rows);
        // In the health for as long as the store is open: the log line of a
        // start scrolls away, and the rows stay out of sight.
        let served = kept.served.clone();
        let limits = Limits::new(Arc::clone(&health), Arc::clone(&history), left_out, served);
        let limits = Arc::new(limits);
        let kept = Arc::new(kept);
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
        // What the start wrote is noted for peers, and there are none yet.
        drop(hub.release(0));
        // Entries of other nodes that the journal held are shown by the load.
        counting.touched.clear();
        Ok((
            Self {
                net: Net::Alone(Box::new(hub)),
                began: Instant::now(),
                opener,
                owner,
                names: HashMap::new(),
                health,
                gate,
                head: newest,
                stored,
                retry_delay: options.retry_delay,
                gap: options.gap,
                backlog: Backlog::default(),
                taken_over: Instant::now(),
                target: 0,
                built: 0,
                reached: 0,
                begun: HashMap::new(),
                ends: Vec::new(),
                seen: Vec::new(),
                seen_forms: Vec::new(),
                relists: false,
                ended_with: Vec::new(),
                packages_held: Arc::clone(&held),
                packages: packages.clone(),
                counting,
                offers: Offers::default(),
                round_due: false,
                soon: false,
                again: Vec::new(),
                taken_back: BTreeSet::new(),
                refused_rows: BTreeSet::new(),
                gone,
                gone_notes: Vec::new(),
                reshown: BTreeSet::new(),
                access: Vec::new(),
                access_asked: Vec::new(),
                parting: Vec::new(),
                health_due: false,
                changes_lists: false,
                places: Arc::clone(&places),
                founded: HashMap::new(),
                kept: Arc::clone(&kept),
                limits: Arc::clone(&limits),
                retry_at: None,
                finishing: Vec::new(),
                transactions: HashSet::new(),
                ended: HashSet::new(),
                writers: HashMap::new(),
                made: Vec::new(),
                clock,
                source,
                history: Arc::clone(&history),
                live: Arc::clone(&live),
                taken: 0,
                gathering: Instant::now(),
                bytes: 0,
                settled: Vec::new(),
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
                kept,
                rows,
                limits,
                history,
                live,
                places,
                counts,
            },
        ))
    }

    /// The root that a write goes under. One that was new when the write got
    /// its place is founded here, by the first write under it.
    fn root_of(&mut self, write: &Write, ty: &TypeName) -> Result<Root, Fault> {
        let private = Root::Principal(self.owner);
        // The founding gives the package of the root's type its level, and a
        // holder cannot open the root for another. So a new root is opened
        // for every package of this build at once.
        let mut is_new = false;
        let root = match write.under {
            Under::Private => return Ok(private),
            Under::Thing(thing) => Root::Thing(thing),
            Under::New(new) => match self.founded.get(&new) {
                Some(thing) => Root::Thing(*thing),
                // A removal of a row that never had an entry founds nothing.
                None if write.record.event.change_type == MEventType::DEL => return Ok(private),
                None => {
                    is_new = true;
                    Root::Thing(self.found(new, ty)?)
                }
            },
        };
        let level = self.net.node().level(&root, &ty.package);
        if is_new || matches!(level, myko_node::LevelReading::Unrecorded) {
            if !is_new && !self.counting.counts.read().writes_under(&root) {
                return Err(Fault::Refused(format!(
                    "{ty} would be under a root that another principal owns, and its owner has \
                     not opened the root for the package {}. Only the owner does that",
                    ty.package
                )));
            }
            // A root that was founded before a journal failed lacks them too.
            let waiting = self.opener.journal.waiting();
            let opened = levels::open_root(
                self.net.node_mut(),
                root,
                &self.packages,
                self.packages_held.of(&root),
            );
            self.count(waiting);
            if let Err(error) = opened {
                return Err(self.net.node().failure().map_or_else(
                    || Fault::Refused(format!("the levels of a new root: {error}")),
                    |failure| Fault::Journal(failure.to_string()),
                ));
            }
        }
        Ok(root)
    }

    /// Founds the thing that the rows placed under `new` sit under. `ty` is
    /// the type of the first row written there.
    fn found(&mut self, new: u64, ty: &TypeName) -> Result<ThingId, Fault> {
        // A row below the one that the root is for can be written first.
        let of_root = locked(&self.places).new_type(new);
        let of_root = of_root.ok_or_else(|| {
            format!("a write placed {ty} under a new root, and no row of a root type is with it")
        })?;
        let of_root = self.name(&of_root)?;
        let owner = self.owner;
        let waiting = self.opener.journal.waiting();
        let written = self.net.node_mut().found_thing(owner, of_root);
        let made = self.count(waiting);
        let thing = match (&written, made) {
            (Ok((thing, _)), _) => Some(*thing),
            // The journal failed after it took the entry, which is the newest.
            (Err(_), Some(head)) => match self.opener.journal.entry(&head.entry) {
                Ok(Some(record)) => match record.header().founds() {
                    Some(Root::Thing(thing)) => Some(thing),
                    _ => None,
                },
                _ => None,
            },
            (Err(_), None) => None,
        };
        if let Some(thing) = thing {
            self.founded.insert(new, thing);
            self.counting.notice(self.net.node(), Root::Thing(thing))?;
            locked(&self.places).founded(new, thing);
        }
        match (written, thing) {
            (Ok(_), Some(thing)) => Ok(thing),
            (Err(WriteError::Journal(error)), _) => Err(error.into()),
            (Err(error), _) => Err(Fault::Refused(format!("a new root for {ty}: {error}"))),
            (Ok(_), None) => Err(Fault::Refused(format!("a new root for {ty} has no id"))),
        }
    }

    /// Counts the entries that the node wrote since `waiting` of them waited,
    /// and gives the newest when there is one.
    fn count(&mut self, waiting: usize) -> Option<ChainHead> {
        let more = self.opener.journal.waiting().saturating_sub(waiting);
        if more == 0 {
            return None;
        }
        self.head = self.opener.journal.newest();
        self.entries = self
            .entries
            .saturating_add(u64::try_from(more).unwrap_or(u64::MAX));
        self.head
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

    /// The grant that an entry under `root` rests on: none under a root of
    /// this store's owner, and under a root of another principal the grant
    /// that lets this node write the row of `draft`.
    ///
    /// The word of the owner's node can be ahead of the statements, in both
    /// directions. So the entry rests on a grant that the word names and
    /// that this node holds, and on no other.
    fn resting(&self, root: &Root, draft: &Draft, id: &str) -> Result<Option<EntryId>, Fault> {
        if self.counting.counts.read().writes_under(root) {
            return Ok(None);
        }
        let (ty, subject) = (&draft.ty, &draft.subject);
        let node = self.net.node();
        let own = NodeId::of_first_key(&node.key());
        let named = self.offers.writes_by(self.net.hub(), root, ty, subject);
        let held = if node.copies(root)? {
            node.write_grants_of(root, &own)?
        } else {
            Vec::new()
        };
        let grant = held.into_iter().find(|(grant, scope)| {
            scope.covers(ty, subject) && named.as_ref().is_none_or(|named| named.contains(grant))
        });
        let Some((grant, _)) = grant else {
            return Err(format!(
                "{ty} {id} is under a root that another principal owns, and no grant lets this \
                 node write it there now"
            )
            .into());
        };
        Ok(Some(grant))
    }

    /// Writes the entry for one event. An event that changes nothing makes
    /// one only when somebody else than the row's last writer made it: that
    /// one then relies on the row as it is, and an undo of an earlier change
    /// must not pass over it.
    fn write(&mut self, write: &Write, by: Option<&By>, group: Option<Group>) -> Result<(), Fault> {
        let event = &write.record.event;
        let ty = self.name(&event.item_type)?;
        let value = event.item.get("id");
        let id: Arc<str> = value
            .and_then(Value::as_str)
            .ok_or_else(|| format!("a row of {ty} has no text id"))?
            .into();
        let origin = history::origin_of(&write.record)?;
        let user = origin.as_ref().and_then(history::user_of).cloned();
        let root = self.root_of(write, &ty)?;
        let subject = Subject::Entity(Arc::clone(&id));
        if let Some(origin) = &origin
            && self.finishing.iter().any(|finish| {
                finish.transaction == origin.transaction && user.as_ref() == Some(&finish.user)
            })
        {
            // A statement covers what is before it, and this comes after.
            let finished = self.finish();
            self.or_refused(finished, by)?;
        }
        let held = Row::of(self.net.node().fields(root, &ty, &subject)?, ty.major);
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
        let resting = self.resting(&root, &draft, &id)?;
        let (made, written) = self.append(|node| match resting {
            None => node.write_seen_from(root, draft, origin.clone(), group),
            Some(grant) => node.write_seen_under(root, grant, draft, origin.clone(), group),
        });
        // A failure is the journal's, and what was not counted is counted once
        // that is open again.
        let counted = self.take_in();
        if let Some(made) = made {
            self.belongs(by, group, (root, made.number.get()), &write.record);
            self.bytes = self.bytes.saturating_add(bytes);
            if !settled.is_empty() {
                self.settled.push(Settled {
                    ty: ty.clone(),
                    id: Arc::clone(&id),
                    fields: settled,
                    by: made,
                });
            }
            if let (Some(origin), Some(user)) = (&origin, &user) {
                self.transactions
                    .insert((Arc::clone(&origin.transaction), Arc::clone(user)));
            }
            self.writers
                .insert((Arc::clone(&ty.name), id.clone()), user);
            self.made.push((made.entry, self.listed(write)));
        }
        written.map_err(|error| match error {
            WriteError::Journal(error) => error.into(),
            error => Fault::Refused(format!("{ty} {id}: {error}")),
        })?;
        Ok(counted?)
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

    /// The change in the entry that was written last as the undo lists take
    /// it, with the time and the source the entry gives it at a later start.
    /// Its row id is the position of the entry, which [`Self::store`] puts in.
    fn listed(&self, write: &Write) -> Made {
        let mut record = write.record.clone();
        record.event.created_at = history::written_at(self.clock.get());
        record.event.source_id = Some(Arc::clone(&self.source));
        let mut change = UndoListChange::from_record(0, &record);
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
        let waiting = self.opener.journal.waiting();
        let written = write(self.net.node_mut());
        if self.opener.journal.waiting() == waiting {
            return (None, written);
        }
        self.head = self.opener.journal.newest();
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
            let finished = Made::Finished(0, std::mem::take(&mut self.finishing));
            self.made.push((made.entry, finished));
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

    /// The command wrote all of what it began. What it writes later is another
    /// part, with an end of its own.
    fn wrote_all(&mut self, id: OperationId) {
        if let Some(begun) = self.begun.remove(&id)
            && begun.in_parts
        {
            self.ends.push(begun.group);
        }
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

    /// Notes that entry `number` of the node's chain under `root` is of the
    /// command `by`.
    fn belongs(
        &mut self,
        by: Option<&By>,
        group: Option<Group>,
        (root, number): (Root, u64),
        record: &EventRecord,
    ) {
        let (Some(by), Some(group)) = (by, group) else {
            return;
        };
        let author = record.provenance.as_ref();
        let begun = self.begun.entry(by.id).or_insert_with(|| Begun {
            group,
            name: by.name.clone().unwrap_or_else(|| UNNAMED.into()),
            transaction: Arc::clone(&record.event.tx),
            user: None,
            entries: Vec::new(),
            in_parts: false,
        });
        // The first write that a person is named by says whose it is.
        if begun.user.is_none()
            && let Some(author) = author
            && let Some(user) = &author.actor_user_id
        {
            begun.user = Some(Arc::from(user.as_ref()));
            begun.transaction = Arc::clone(&author.request_tx);
        }
        if begun.in_parts {
            return;
        }
        let at = begun.entries.iter().position(|(under, _)| *under == root);
        let at = at.unwrap_or_else(|| {
            begun.entries.push((root, Vec::new()));
            begun.entries.len().saturating_sub(1)
        });
        let Some((_, entries)) = begun.entries.get_mut(at) else {
            return;
        };
        match entries.last_mut() {
            Some((_, last)) if last.checked_add(1) == Some(number) => *last = number,
            _ => entries.push((number, number)),
        }
    }

    /// The name that the entries of `by` have in common.
    fn group_of(&self, by: &By) -> Group {
        self.begun.get(&by.id).map_or_else(
            || {
                let mut group = [0; 16];
                SeededEntropy {
                    seed: self.opener.seed,
                    drawn: Rc::clone(&self.opener.drawn),
                }
                .fill(&mut group);
                Group(group)
            },
            |begun| begun.group,
        )
    }

    /// Writes the entries that say which commands are stored in parts, and
    /// which of those are at their end.
    ///
    /// A statement names entries by their numbers in a chain of this node. So
    /// a command with entries under several roots of this store's owner is
    /// named under each of them, and all of these statements are in the one
    /// commit. The one under the private root is the last, and says what is
    /// at its end and what was seen.
    ///
    /// Under the root of another principal only its designated nodes state
    /// commands. What a command wrote there is named in the statement under
    /// the private root, with the root.
    fn state(&mut self) -> Result<(), Unstated> {
        let private = Root::Principal(self.owner);
        let mut began: Vec<(Root, Vec<Began>)> = Vec::new();
        let mut elsewhere = Vec::new();
        {
            let counts = self.counting.counts.read();
            for begun in self.begun.values().filter(|begun| !begun.in_parts) {
                let named = |entries: &[(u64, u64)]| Began {
                    command: begun.group,
                    name: Arc::clone(&begun.name),
                    transaction: Arc::clone(&begun.transaction),
                    user: begun.user.clone(),
                    entries: entries.to_vec(),
                };
                let mut under = |root: Root, entries: &[(u64, u64)]| {
                    let at = began.iter().position(|(under, _)| *under == root);
                    match at.and_then(|at| began.get_mut(at)) {
                        Some((_, began)) => began.push(named(entries)),
                        None => began.push((root, vec![named(entries)])),
                    }
                };
                let mut is_elsewhere = false;
                for (root, entries) in &begun.entries {
                    if counts.writes_under(root) {
                        under(*root, entries);
                    } else {
                        is_elsewhere = true;
                        elsewhere.push(Elsewhere {
                            command: begun.group,
                            root: *root,
                            entries: entries.clone(),
                        });
                    }
                }
                // What is named elsewhere is of a command that begins in the
                // same statement.
                if is_elsewhere && !begun.entries.iter().any(|(root, _)| *root == private) {
                    under(private, &[]);
                }
            }
        }
        if began.is_empty() && self.ends.is_empty() && self.seen.is_empty() {
            return Ok(());
        }
        let goes_through = !began.is_empty();
        let has_private = !self.ends.is_empty()
            || !self.seen.is_empty()
            || began.iter().any(|(root, _)| *root == private);
        // The private root comes last.
        began.sort_by_key(|(root, _)| *root == private);
        if has_private && !began.iter().any(|(root, _)| *root == private) {
            began.push((private, Vec::new()));
        }
        let mut stated = Ok(());
        for (root, began) in began {
            let is_private = root == private;
            let (ends, seen, elsewhere) = if is_private {
                let elsewhere = std::mem::take(&mut elsewhere);
                (self.ends.clone(), self.seen.clone(), elsewhere)
            } else {
                (Vec::new(), Vec::new(), Vec::new())
            };
            let named: Vec<Group> = began.iter().map(|began| began.command).collect();
            let (made, written) = self
                .append(|node| node.state_commands_elsewhere(root, began, ends, seen, elsewhere));
            if made.is_some() {
                if is_private {
                    self.ends.clear();
                    self.seen.clear();
                }
                // What an entry names is not named again when the next one
                // of these fails.
                for begun in self.begun.values_mut() {
                    if named.contains(&begun.group) {
                        begun.entries.retain(|(under, _)| *under != root);
                    }
                }
            }
            match written {
                Err(WriteError::Journal(error)) => {
                    stated = Err(Unstated::Journal(error.to_string()));
                    break;
                }
                // One that is refused under one root does not keep the
                // others from being stated, the private one least of all.
                Err(error) if stated.is_ok() => {
                    stated = Err(Unstated::Refused(format!("under {root}: {error}")));
                }
                Ok(_) | Err(_) => {}
            }
        }
        if matches!(stated, Err(Unstated::Refused(_))) {
            // It would be refused again, and nothing may wait behind it.
            self.ends.clear();
            self.seen.clear();
        }
        if !matches!(stated, Err(Unstated::Journal(_))) {
            for begun in self.begun.values_mut() {
                begun.in_parts = true;
                begun.entries = Vec::new();
            }
            if goes_through {
                let commands = &self.begun;
                self.backlog.judge_again(|id| is_in_parts(commands, id));
                self.weigh();
            }
        }
        stated
    }

    /// Goes on after the node refused a statement about commands. The rows
    /// that the commands wrote are entries of their own and are stored with
    /// the commit, so no command is answered with it. What is lost is the
    /// note that a command was stored in parts, which a start after a cut
    /// would read.
    fn or_unstated(&self, stated: Result<(), Unstated>) -> Result<(), Fault> {
        match stated {
            Ok(()) => Ok(()),
            Err(Unstated::Journal(error)) => Err(Fault::Journal(error)),
            Err(Unstated::Refused(why)) => {
                tracing::error!(
                    %why,
                    "the node refused the statement that names the entries of commands stored \
                     in parts. The rows that these commands wrote are stored. The store goes on"
                );
                self.health.record_error_no_dequeue(format!(
                    "a statement about commands stored in parts was refused, and the rows \
                     they wrote are stored: {why}"
                ));
                Ok(())
            }
        }
    }

    /// Hands entries of other nodes to the node. They wait with the node's own
    /// entries for the next commit, and have their place in the order there.
    fn receive(&mut self, entries: &[Vec<u8>]) -> Result<Vec<Verdict>, JournalError> {
        let mut verdicts = Vec::with_capacity(entries.len());
        let mut roots = BTreeSet::new();
        for bytes in entries {
            verdicts.push(match self.forged(bytes)? {
                Some(verdict) => verdict,
                None => self.net.node_mut().receive(bytes)?,
            });
            if let Ok(unverified) = Unverified::decode(bytes) {
                roots.extend(self.net.node().root_of(&unverified.header().chain())?);
            }
        }
        // Whoever hands the store an entry has it copy the root that the entry
        // is under. A store that peers hand entries copies what they offer.
        for root in roots {
            if matches!(root, Root::Thing(_)) && !self.net.node().copies(&root)? {
                self.net.hub_mut().own(|node| node.want(root, []))?;
            }
        }
        self.take_in()?;
        Ok(verdicts)
    }

    /// See [`Counting::count`].
    fn take_in(&mut self) -> Result<(), JournalError> {
        let changed = self.counting.count(self.net.node_mut())?;
        self.changes_lists |= changed;
        let late = self.counting.counts.write().take_late();
        if !late.is_empty() {
            locked(&self.places).came_late(late);
        }
        for out in std::mem::take(&mut self.counting.refused_own) {
            let (ty, id) = &out.row;
            tracing::warn!(
                r#type = %ty,
                %id,
                root = %out.root,
                why = %self.why_out(&out.entry),
                "a change that this node wrote under a root of somebody else does not count. \
                 The change stays in the journal, and the row is shown as it counts"
            );
            self.taken_back.insert(out.row);
            self.health_due = true;
        }
        Ok(())
    }

    /// Why the node does not accept an entry that this store wrote.
    fn why_out(&self, entry: &EntryId) -> String {
        use myko_node::{Lapse, Verdict};
        let standing = self.net.node().standing_of(entry).ok().flatten();
        match standing.map(|standing| standing.verdict) {
            Some(Verdict::NotInForce(Lapse::Removed { .. })) => {
                "the owner of the root took the right to write it away before a node of the \
                 owner had it"
                    .to_owned()
            }
            Some(Verdict::NotInForce(Lapse::Expired { .. })) => {
                "the right to write it had ended".to_owned()
            }
            Some(verdict) => format!("the node says {verdict:?}"),
            None => "the node does not know the entry".to_owned(),
        }
    }

    /// The answer to an entry that has the key of this node and that the node
    /// did not write in this journal. One such entry would fork the chain that
    /// the node writes, for good.
    fn forged(&self, bytes: &[u8]) -> Result<Option<Verdict>, JournalError> {
        let Ok(unverified) = Unverified::decode(bytes) else {
            return Ok(None);
        };
        let header = unverified.header();
        let key = self.net.node().key();
        let root = match header.opening() {
            Some((by, root)) => (by == key).then_some(root),
            None => self
                .net
                .node()
                .root_of(&header.chain())?
                .filter(|root| ChainId::of(&key, root) == header.chain()),
        };
        let Some(root) = root else {
            return Ok(None);
        };
        let held = self.opener.journal.entry(&header.id())?;
        Ok(held.is_none().then_some(Verdict::NotCopied(root)))
    }

    /// Opens another node on the journal when this one can go no further.
    fn reopen(&mut self) -> Result<(), JournalError> {
        if self.net.node().failure().is_some() || self.net.hub().stopped().is_some() {
            let hub = self.opener.open()?;
            self.net.replace(hub);
            if self.net.is_joined() {
                self.offers.listen(self.net.hub_mut());
            }
            let left_out = self.counting.counts.read().left_out();
            self.net.node_mut().leave_out(left_out)?;
        }
        // What the node made of its entries as it opened, and what was not
        // counted before it failed.
        self.take_in()
    }

    /// Reads from the disk, and opens a journal that fails again, also when
    /// nobody writes. Whoever writes next then hears what is wrong with the
    /// disk, and not that an earlier call failed.
    fn check(&mut self) -> Result<(), Fault> {
        if let Some(head) = self.stored.head
            && self.opener.journal.entry(&head.entry).is_err()
        {
            self.open_again()?;
        }
        Ok(())
    }

    fn open_again(&mut self) -> Result<(), JournalError> {
        let last = self.stored.head.map(|head| head.entry);
        self.opener.journal.reopen(last.as_ref())?;
        self.reopen()
    }

    /// Whether what waits is enough for a commit of its own.
    fn is_full(&self) -> bool {
        self.opener.journal.waiting() >= GROUP
            || self.finishing.len() >= GROUP
            || self.bytes >= GROUP_BYTES
            || usize::try_from(self.taken).is_ok_and(|taken| taken >= GROUP)
            || self.gathering.elapsed() >= GROUP_TIME
    }

    /// Builds the entries of the first item. When the journal fails, the item
    /// stays the first, and what it lacks is built after the next try.
    fn build(&mut self) -> Result<(Cut, Instant), Fault> {
        let started = Instant::now();
        let Some((mut item, cut)) = self.backlog.pop() else {
            return Ok((Cut::Never, started));
        };
        let at = item.at;
        if self.taken == 0 {
            self.gathering = started;
        }
        let outcome = match &mut item.request {
            Request::Write(by, batch) => self.build_batch(by.as_ref(), batch, item.place),
            Request::Finish(_, finish) => {
                self.end(finish.clone());
                Ok(())
            }
            Request::WholeBegins(_) => Ok(()),
            Request::WholeEnds(id, finish) => {
                if let Some(finish) = finish.take() {
                    self.wrote_all(*id);
                    self.end(finish);
                }
                Ok(())
            }
            Request::End(id) => {
                if self.begun.contains_key(id)
                    && let Some(why) = self.gate.lock().refused.get_mut(id)
                {
                    why.push_str(". The rest of the command is stored");
                }
                self.wrote_all(*id);
                self.ended_with.push(*id);
                Ok(())
            }
            Request::Seen(groups) => {
                self.relists = true;
                self.seen.append(groups);
                self.seen.sort_unstable();
                self.seen.dedup();
                Ok(())
            }
            Request::SeenForms(marks) => {
                self.seen_forms.append(marks);
                Ok(())
            }
            Request::Rows(reply) => {
                let rows = rows(
                    self.net.node(),
                    &self.counting.roots,
                    &self.packages,
                    &self.packages_held,
                    &self.kept,
                );
                drop(reply.send(rows.map_err(|error| error.to_string())));
                Ok(())
            }
            Request::Receive(entries, reply) => {
                let verdicts = self.receive(entries);
                let failed = verdicts.as_ref().err().cloned();
                drop(reply.send(verdicts.map_err(|error| error.to_string())));
                failed.map_or(Ok(()), |error| Err(error.into()))
            }
            Request::Check => self.check(),
        };
        self.writing = self.writing.saturating_add(started.elapsed());
        if let Err(fault) = outcome {
            self.backlog.put_back((item, cut));
            return Err(fault);
        }
        self.built = 0;
        self.reached = item.place;
        Ok((cut, at))
    }

    fn build_batch(&mut self, by: Option<&By>, batch: &Batch, place: u64) -> Result<(), Fault> {
        let group = batch.part_of.or_else(|| by.map(|by| self.group_of(by)));
        self.relists |= batch.part_of.is_some();
        for write in batch.writes.iter().skip(self.built) {
            self.gate.works();
            let written = self.write(write, by, group);
            if let Some(row) = row_of(&write.record.event) {
                if matches!(written, Err(Fault::Refused(_))) {
                    self.taken_back.insert(row.clone());
                    self.refused_rows.insert(row);
                } else if written.is_ok() && !self.refused_rows.is_empty() {
                    self.refused_rows.remove(&row);
                }
            }
            self.or_refused(written, by)?;
            self.built = self.built.saturating_add(1);
            self.taken = self.taken.saturating_add(1);
        }
        // The rows are in the journal now, which says where they are.
        locked(&self.places).release(place);
        Ok(())
    }

    /// Goes on after the node refused something that the store took. The
    /// command it is of ends with the reason, and the health keeps it.
    fn or_refused(&self, done: Result<(), Fault>, by: Option<&By>) -> Result<(), Fault> {
        let Err(Fault::Refused(why)) = done else {
            return done;
        };
        tracing::error!(
            %why,
            command = by.and_then(|by| by.name.as_deref()),
            "the node refused a change that the store had taken. It is not stored, and the store \
             goes on"
        );
        if let Some(by) = by {
            let refused = &mut self.gate.lock().refused;
            refused.entry(by.id).or_insert_with(|| why.clone());
        }
        self.health.record_error_no_dequeue(why.clone());
        self.limits.refused(why);
        Ok(())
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

    /// Makes durable what the flush under way takes. After a failure it first
    /// opens the journal again. The entries that waited are committed as they
    /// were signed, together with those that the flush still lacked.
    ///
    /// A commit that failed may be stored all the same. Its entries are then
    /// committed once more, which changes nothing, since each is stored under
    /// its id. None is signed again, so no number gets a second entry.
    fn settle(&mut self) -> Answer {
        let began = Instant::now();
        let why = match self.try_settle() {
            Ok(()) => {
                if self.retry_at.take().is_some() {
                    tracing::info!("the node store reached the disk again");
                }
                self.gate.recovered();
                return Ok(());
            }
            // Each refusal is dealt with where it comes up.
            Err(Fault::Refused(why) | Fault::Journal(why)) => {
                self.stall(why.clone());
                let lost = self.gate.lost();
                if let Some(why) = &lost {
                    // Before anybody is answered, so no write is accepted after.
                    self.gate.close(why);
                }
                lost.unwrap_or(why)
            }
        };
        for id in self.ended_with.drain(..) {
            self.gate.lock().refused.remove(&id);
        }
        // Who came after the try began waits for the next one.
        self.gate.answer_all(Some(began), &why);
        Err(why)
    }

    fn try_settle(&mut self) -> Result<(), Fault> {
        if self.retry_at.is_some() {
            self.open_again()?;
        }
        // How many more items the group takes, once it is full.
        let mut more = None;
        while self.target > 0 {
            let (cut, at) = self.build()?;
            self.target = self.target.saturating_sub(1);
            more = match more {
                Some(more) => Some(usize::saturating_sub(more, 1)),
                None if cut != Cut::Never && self.is_full() => {
                    Some(self.backlog.until_better(cut, at, self.gap, self.target))
                }
                None => None,
            };
            if more == Some(0) && self.target > 0 {
                self.commit()?;
                more = None;
            }
        }
        self.commit()
    }

    /// Makes every entry that waits durable in one flush. The caller sees to
    /// it that the last item is one that a flush can end after.
    fn commit(&mut self) -> Result<(), Fault> {
        let finished = self.finish();
        self.or_refused(finished, None)?;
        let stated = self.state();
        self.or_unstated(stated)?;
        self.store()
    }

    /// Makes the entries that wait durable.
    fn store(&mut self) -> Result<(), Fault> {
        let started = Instant::now();
        let notes = self.seen_forms.iter().map(Mark::note);
        let mut notes = match notes.collect::<Result<Vec<_>, String>>() {
            Ok(notes) => notes,
            Err(why) => {
                self.seen_forms.clear();
                self.or_refused(Err(Fault::Refused(why)), None)?;
                Vec::new()
            }
        };
        // What peers sent goes into the same commit.
        let peers = self.hear();
        if peers.is_err() {
            self.answer_access(&Err("the store could not write it".to_owned()));
        }
        peers?;
        notes.extend(self.gone_notes.iter().cloned());
        let flushed = self.opener.journal.flush_records(notes);
        self.committing = self.committing.saturating_add(started.elapsed());
        if flushed.is_err() {
            self.answer_access(&Err("the store could not reach its disk".to_owned()));
        }
        let records = flushed?;
        self.gone_notes.clear();
        // Everything that waited is on the disk, so what rests on it may leave.
        self.answer_access(&Ok(()));
        self.send()?;
        if !records.is_empty() {
            self.commits = self.commits.saturating_add(1);
            // Before any flush is answered, so whoever flushed reads its own
            // writes in the history.
            let places: HashMap<EntryId, Position> = records
                .iter()
                .map(|(position, record)| (record.header().id(), *position))
                .collect();
            let head = records.iter().map(|(position, _)| position.get()).max();
            self.history.stored(records);
            let made = std::mem::take(&mut self.made).into_iter();
            let made = made.filter_map(|(entry, made)| {
                let at = places.get(&entry)?.get();
                Some(match made {
                    Made::Change(mut change) => {
                        change.row_id = i64::try_from(at).unwrap_or(i64::MAX);
                        Made::Change(change)
                    }
                    Made::Finished(_, finishes) => Made::Finished(at, finishes),
                })
            });
            self.live.stored(head.unwrap_or_default(), made.collect());
        }
        if std::mem::take(&mut self.changes_lists) {
            self.live.read_again();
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
        if self.taken > 0 {
            self.health.record_success_batch(self.taken);
        }
        self.gate.committed(self.taken, self.reached, self.stored);
        self.taken = 0;
        self.show_peer_rows()?;
        if std::mem::take(&mut self.relists) {
            self.history.list_interrupted_again();
            self.limits.say();
        }
        if !self.seen_forms.is_empty() {
            self.limits.see(std::mem::take(&mut self.seen_forms));
        }
        let ended = std::mem::take(&mut self.ended_with);
        for id in ended {
            let refused = self.gate.lock().refused.remove(&id);
            let answer = refused.map_or(Ok(()), |why| Err(NotStored::Refused(why)));
            self.gate.answer([id], &answer);
        }
        for settled in std::mem::take(&mut self.settled) {
            let replaced: Vec<_> = settled
                .fields
                .iter()
                .map(|collided| named(&self.opener.journal, collided))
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

    fn run(mut self, done: &flume::Sender<LetGo>) {
        loop {
            match self.serve() {
                Served::Closed(reply) => {
                    let answer = self.settle_all();
                    drop(reply.send(answer));
                    break;
                }
                Served::Lost => {
                    // A close that came while the store broke down waits for
                    // this.
                    drop(self.gate.lock().stop.take());
                    break;
                }
                Served::Join(network, reply) => {
                    // NOTE(ts): the hub moves into what drives it, so `self` is
                    // without it until the line that puts one back. Nothing in
                    // between calls a method of the worker.
                    let start = joined::start(&self.opener.key, &self.gate);
                    let (net, answer) = match self.net {
                        Net::Joined(driver) => (
                            Some(Net::Joined(driver)),
                            Err("the store is joined already".to_owned()),
                        ),
                        Net::Alone(hub) => match joined::join(network, *hub, start) {
                            Ok(driver) => (Some(Net::Joined(driver)), Ok(())),
                            Err((Some(hub), why)) => (Some(Net::Alone(hub)), Err(why)),
                            Err((None, why)) => match self.opener.open() {
                                Ok(hub) => (Some(Net::Alone(Box::new(hub))), Err(why)),
                                Err(error) => (None, Err(format!("{why}, and then {error}"))),
                            },
                        },
                    };
                    let Some(net) = net else {
                        let why = answer.clone().err().unwrap_or_default();
                        drop(reply.send(answer));
                        tracing::error!(%why, "the node store has no node any more");
                        self.gate.close(&why);
                        self.gate.failed(why.clone());
                        self.history.stop(&why);
                        self.history.close(|what| drop(done.send(what)));
                        return;
                    };
                    self.net = net;
                    self.after_join(&answer);
                    drop(reply.send(answer));
                }
            }
        }
        if let Some(why) = self.gate.lost() {
            let writes = self.gate.lock().pending;
            tracing::error!(writes, %why, "accepted writes are lost");
            self.gate.failed(why.clone());
            self.history.stop(&why);
        }
        // Nobody reads the history of a closed store, and its files are free.
        self.history.close(|what| drop(done.send(what)));
    }

    /// Stores what comes in, until the store closes, can go no further or is
    /// to join a network.
    fn serve(&mut self) -> Served {
        while self.gate.lost().is_none() {
            let fails = self.retry_at.is_some();
            let mut until = self.retry_at;
            if !fails {
                self.target = self.backlog.until(Cut::Clean);
                if self.target > 0 {
                    self.weigh();
                } else if let Some(since) = self.backlog.could_end_since() {
                    until = since.checked_add(self.gap);
                    // What was queued while the last flush ran can hold the end
                    // of a command, so it is taken over before a flush goes
                    // through one.
                    if until.is_none_or(|until| until <= self.taken_over) {
                        self.weigh();
                        self.target = match self.backlog.until(Cut::Long) {
                            0 => self.backlog.until(Cut::Through),
                            long => long,
                        };
                    }
                }
                if self.target > 0 || self.round_due {
                    self.round_due = false;
                    // A failure is recorded, and is tried again.
                    drop(self.settle());
                    continue;
                }
                // The peers are heard again when the network says so.
                if let Some(rest) = self.rest() {
                    let next = Instant::now().checked_add(rest);
                    until = match (until, next) {
                        (Some(until), Some(next)) => Some(until.min(next)),
                        (until, next) => until.or(next),
                    };
                }
            }
            let mut state = self.gate.sleep(until, fails);
            if let Some(reply) = state.stop.take() {
                return Served::Closed(reply);
            }
            state.urgent = false;
            if fails {
                drop(state);
                drop(self.settle());
            } else {
                self.taken_over = Instant::now();
                let queued = state.queue.take();
                let asks = std::mem::take(&mut state.net);
                drop(state);
                self.take_over(queued);
                // A store that is joined hears its peers each time it wakes.
                self.round_due = self.net.is_joined() || asks.is_pending();
                if let Some((network, reply)) = self.asked(asks) {
                    return Served::Join(network, reply);
                }
            }
        }
        Served::Lost
    }

    fn take_over(&mut self, queued: (BTreeMap<u64, Item>, Option<Hole>)) {
        let begun = &self.begun;
        self.backlog.take_over(queued, |id| is_in_parts(begun, id));
    }

    fn weigh(&mut self) {
        let begun = &self.begun;
        let in_parts = |id| is_in_parts(begun, id);
        self.backlog.weigh(self.gap, self.taken_over, in_parts);
    }

    /// Stores all that a closed store still has. Nothing more comes in, so it
    /// tries a disk that fails until that is reached or the close gives up.
    fn settle_all(&mut self) -> Answer {
        self.taken_over = Instant::now();
        let queued = self.gate.lock().queue.take();
        self.take_over(queued);
        self.weigh();
        self.target = self.target.max(self.backlog.until(Cut::Through));
        let mut answer = self.settle();
        while answer.is_err() && self.gate.lost().is_none() && self.gate.rest(self.retry_delay) {
            answer = self.settle();
        }
        if answer.is_ok() && self.gate.lock().pending > 0 {
            return Err("they are a part of an undo that did not end".to_owned());
        }
        answer
    }
}

/// Why the node's thread no longer waits for what comes in.
enum Served {
    /// The store closes, and this is answered when all is stored.
    Closed(flume::Sender<Answer>),
    /// The store can go no further.
    Lost,
    /// The store is to join a network. The thread goes on after that.
    Join(net::Asked, flume::Sender<Result<(), String>>),
}

fn is_in_parts(begun: &HashMap<OperationId, Begun>, id: OperationId) -> bool {
    begun.get(&id).is_some_and(|begun| begun.in_parts)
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

/// The roots whose rows the store shows: `private`, and each thing that the
/// journal holds a chain under, whoever wrote it.
fn roots_of<J: Journal>(node: &StoreNode<J>, private: Root) -> Result<Vec<Root>, StartError> {
    let mut things = BTreeSet::new();
    for chain in node.journal().below().chains()? {
        if let Some(root @ Root::Thing(_)) = node.root_of(&chain)? {
            things.insert(root);
        }
    }
    Ok(std::iter::once(private).chain(things).collect())
}

/// What the node holds and what of it changes a row here, as entries come.
struct Counting {
    /// The roots whose rows the store shows: the private one first, then
    /// each thing that the journal holds a chain under.
    roots: Vec<Root>,
    /// Those that are things, and whether the type of each is known.
    things: HashMap<ThingId, bool>,
    /// Entries that the node has and `counts` does not.
    uncounted: VecDeque<Record>,
    owner: PrincipalId,
    counts: counts::Shared,
    /// The rows that entries of other nodes changed since they were last
    /// taken, each with its root.
    touched: BTreeSet<(Root, TypeName, Arc<str>)>,
    /// Whether a statement or a decision about levels came since this was
    /// last asked. What a node may read or write can be other after one.
    stated: bool,
    /// The packages of this build.
    packages: Vec<&'static str>,
    /// The changes of this store that ceased to count since they were last
    /// taken: a statement of the owner of their root took them out of force.
    refused_own: Vec<counts::OwnOut>,
    /// What the peers of the settings let this store write under the roots
    /// that they offer, with the grants that they name. It writes there by
    /// those grants alone.
    told: BTreeMap<Root, Vec<crate::offers::Told>>,
}

impl Counting {
    /// Notes a root, and whose it is.
    fn notice<J: Journal>(&mut self, node: &StoreNode<J>, root: Root) -> Result<(), JournalError> {
        let Root::Thing(thing) = root else {
            return Ok(());
        };
        let known = self.things.get(&thing);
        if known == Some(&true) {
            return Ok(());
        }
        if known.is_none() {
            self.roots.push(root);
        }
        let ty = node.thing_type(&root)?;
        self.things.insert(thing, ty.is_some());
        let owner = node.owner_of(&root)?;
        self.counts.write().thing(thing, ty, owner);
        Ok(())
    }

    /// Notes for each thing of this store's owner whether a node of another
    /// principal may hold something of it now, and for each thing that
    /// another principal owns what the statements let this store write under
    /// it. It writes under none that it does not
    /// copy: the owner tells nobody of the removal of their last grant, so
    /// the grant that this node holds can be one that stands no more.
    fn regrant<J: Journal>(&self, node: &StoreNode<J>) -> Result<(), JournalError> {
        for thing in self.things.keys() {
            let root = Root::Thing(*thing);
            if node.owner_of(&root)? == Some(self.owner) {
                let is_lent = node.is_held_outside(&root)?;
                self.counts.write().lend(*thing, is_lent);
            } else {
                let mut grants = write_grants(node, &root)?;
                if let Some(told) = self.told.get(&root) {
                    // A grant that the peers name and this node does not hold
                    // yet lets it write nothing, and so does one that it
                    // holds and they name no more.
                    grants.retain(|(id, _)| told.iter().any(|(named, _)| named == id));
                }
                let scopes: Vec<_> = grants.into_iter().map(|(_, scope)| scope).collect();
                let unopened = unopened(node, &root, self.packages.iter().copied());
                self.counts.write().grant(*thing, &scopes, unopened);
            }
        }
        Ok(())
    }

    /// Takes in every entry that the node took since the last call, and has it
    /// leave out what does not count. When the journal fails, the next call
    /// goes on from there.
    ///
    /// Returns whether an entry of another node is a change of a row here, or an
    /// entry from before began or ceased to be one.
    fn count<J: Journal>(&mut self, node: &mut StoreNode<J>) -> Result<bool, JournalError> {
        self.uncounted.extend(node.journal().below().take_fresh());
        let key = node.key();
        let mut turned = Turned::new();
        let mut taken = HashSet::new();
        let mut changed = false;
        while let Some(record) = self.uncounted.front() {
            let (chain, id) = (record.header().chain(), record.header().id());
            let (number, record) = (record.number(), record.clone());
            if let Some(root) = node.root_of(&chain)? {
                self.notice(node, root)?;
                let position = node.journal().below().position_of(&chain, number, &id)?;
                let position = position.ok_or_else(|| unplaced(&id))?.get();
                let is_own = ChainId::of(&key, &root) == chain;
                let mut counts = self.counts.write();
                let said = counts.of_record(&record, (position, root, is_own));
                if let Some(said) = said {
                    // The owner of a root gave a package its level there.
                    self.stated |= !is_own && &*said.ty.package == CONTROL;
                    if !is_own && let Some(row) = &said.id {
                        let row = (root, said.ty.plain(), Arc::clone(row));
                        self.touched.insert(row);
                    }
                    counts.take(said, &mut turned);
                    changed |= !is_own && counts.counts(position);
                    drop(counts);
                } else {
                    drop(counts);
                    self.stated |= is_statement(&record);
                }
            }
            taken.insert(id);
            self.uncounted.pop_front();
        }
        changed |= turned.iter().any(|(entry, _)| !taken.contains(entry));
        let refused = self.counts.write().take_own_out();
        self.refused_own.extend(refused);
        node.leave_out(turned)?;
        if self.stated {
            self.regrant(node)?;
        }
        Ok(changed)
    }
}

/// What this node writes under a root of another principal: what its grants
/// cover, as long as it copies the root.
fn write_grants<J: Journal, S: myko_entry::Signer>(
    node: &Node<J, S>,
    root: &Root,
) -> Result<Vec<(EntryId, myko_entry::Scope)>, JournalError> {
    if !node.copies(root)? {
        return Ok(Vec::new());
    }
    node.write_grants_of(root, &NodeId::of_first_key(&node.key()))
}

/// The parts of a root that this node copies, and `None` for a root that it
/// does not copy, or copies no more.
fn wanted_of<J: Journal, S: myko_entry::Signer>(
    node: &Node<J, S>,
    root: &Root,
) -> Result<Option<BTreeSet<myko_entry::Part>>, JournalError> {
    if !node.copies(root)? {
        return Ok(None);
    }
    Ok(Some(node.wants(root)?.cloned().collect()))
}

/// The row that an event writes, when it names one.
fn row_of(event: &MEvent) -> Option<counts::RowKey> {
    let id = event.item.get("id").and_then(Value::as_str)?;
    Some((Arc::clone(&event.item_type), id.into()))
}

/// Whether the record holds a statement of a node, as a grant or a removal.
fn is_statement(record: &Record) -> bool {
    let Delivery::Full(entry) = record.delivery() else {
        return false;
    };
    matches!(entry.open(), Ok(Opened::Content(Content::Statement(_))))
}

/// The packages among `packages` that have no level under the root.
fn unopened<J: Journal, S: myko_entry::Signer>(
    node: &Node<J, S>,
    root: &Root,
    packages: impl Iterator<Item = &'static str>,
) -> HashSet<Arc<str>> {
    let lacks = |package: &&str| {
        matches!(
            node.level(root, package),
            myko_node::LevelReading::Unrecorded
        )
    };
    packages.filter(lacks).map(Arc::from).collect()
}

fn unplaced(id: &EntryId) -> JournalError {
    JournalError(format!("the journal has no position for the entry {id}"))
}

/// Takes in everything that a node has as it opens, and gives what it has to
/// leave out.
fn count_all<J: Journal>(
    node: &StoreNode<J>,
    counts: &counts::Shared,
) -> Result<Turned, JournalError> {
    let key = node.key();
    let mut own: HashMap<ChainId, bool> = HashMap::new();
    let mut counts = counts.write();
    let mut all = Vec::new();
    for change in node.changes()? {
        let ((chain, number), root) = (change.at(), change.root());
        let is_own = own.entry(chain);
        let is_own = *is_own.or_insert_with(|| ChainId::of(&key, &root) == chain);
        if &*change.ty().package == CONTROL || counts.is_plain(&root, is_own, change.ty()) {
            continue;
        }
        let position = node
            .journal()
            .below()
            .position_of(&chain, number, &change.entry())?;
        let position = position.ok_or_else(|| unplaced(&change.entry()))?.get();
        all.push(counts.of_held(&change, position, is_own));
    }
    for record in node.journal().below().set_aside()? {
        let (chain, id) = (record.header().chain(), record.header().id());
        let position = node
            .journal()
            .below()
            .position_of(&chain, record.number(), &id)?;
        let position = position.ok_or_else(|| unplaced(&id))?.get();
        let root = node.root_of(&chain)?.unwrap_or_else(|| counts.private());
        let is_own = ChainId::of(&key, &root) == chain;
        all.extend(counts.of_record(&record, (position, root, is_own)));
    }
    // Each row then gets its entries in their order.
    all.sort_unstable_by_key(|said| said.at);
    let mut turned = Turned::new();
    for said in all {
        counts.take(said, &mut turned);
    }
    // The health names them. Only one that comes later is logged.
    drop(counts.take_own_out());
    drop(counts);
    Ok(turned)
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Every row `node` holds a change of under one of `roots`, as it shows them.
/// `held` and `kept` name what this build does not give a server.
fn rows<J: Journal>(
    node: &StoreNode<J>,
    roots: &[Root],
    packages: &BTreeMap<&'static str, u32>,
    held: &HeldPackages,
    kept: &Kept,
) -> Result<Vec<Found>, StartError> {
    let mut rows = Vec::new();
    for root in roots {
        rows_under(node, *root, packages, (held, kept), &mut rows)?;
    }
    Ok(rows)
}

fn rows_under<J: Journal>(
    node: &StoreNode<J>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
    (held, kept): (&HeldPackages, &Kept),
    rows: &mut Vec<Found>,
) -> Result<(), StartError> {
    let seen = Looked {
        packages,
        held,
        kept,
        is_ours: held.decides(&root),
        wanted: wanted_of(node, &root)?,
    };
    for (plain, subject) in node.subjects(root)? {
        let Subject::Entity(id) = subject else {
            continue;
        };
        if &*plain.package == CONTROL || !seen.shows(plain) {
            continue;
        }
        rows.push(seen.row(node, root, plain, id)?);
    }
    Ok(())
}

/// What decides how the rows under one root are shown.
struct Looked<'a> {
    packages: &'a BTreeMap<&'static str, u32>,
    held: &'a HeldPackages,
    kept: &'a Kept,
    /// Whether this node decides the levels of the root.
    is_ours: bool,
    /// The parts of the root that this node asked for. `None` when it does
    /// not copy the root, or no more.
    wanted: Option<BTreeSet<myko_entry::Part>>,
}

impl Looked<'_> {
    /// Whether the rows of a type under the root are shown at all. Under a
    /// root of somebody else that is so while this node may read them, which
    /// it asked for when it was told so.
    fn shows(&self, ty: &TypeName) -> bool {
        self.is_ours
            || self.wanted.as_ref().is_some_and(|wanted| {
                // With no part the node keeps what it is handed, all of it.
                wanted.is_empty() || crate::offers::covers(wanted, ty)
            })
    }

    /// One row as the node shows it now.
    fn row<J: Journal>(
        &self,
        node: &StoreNode<J>,
        root: Root,
        plain: &TypeName,
        id: &Arc<str>,
    ) -> Result<Found, StartError> {
        let (held, kept) = (self.held, self.kept);
        let Some(ty) = levels::at_level(node, &root, plain)? else {
            // No decision names the package, so the node shows nothing of it.
            return Ok(Found {
                ty: plain.clone(),
                id: Arc::clone(id),
                now: None,
                row: Some(Err(NotLoaded::Unregistered)),
                collided: Vec::new(),
                is_private: matches!(root, Root::Principal(_)),
            });
        };
        let subject = Subject::Entity(Arc::clone(id));
        let shown = Row::of(node.fields(root, &ty, &subject)?, ty.major);
        let is_here = item_origin(&ty.name).is_some_and(|here| here.package == &*ty.package);
        let now = moves::now(&ty.package, &ty.name);
        let is_held = kept.has(&ty, id)
            || held.under(&root, &ty.package).is_some()
            || now.is_some_and(|(package, _)| held.under(&root, package).is_some())
            // Only the owner of a root raises a level there.
            || (!self.is_ours
                && self.packages.get(&*ty.package).is_some_and(|major| *major != ty.major));
        let row = shown.value().map(|row| {
            if is_held {
                Err(NotLoaded::Held)
            } else if is_here {
                row.map_err(NotLoaded::Undecodable)
            } else {
                Err(NotLoaded::Unregistered)
            }
        });
        let collided = shown.collided();
        Ok(Found {
            row,
            collided: collided
                .iter()
                .map(|collided| named(&node.journal().below(), collided))
                .collect(),
            ty,
            id: Arc::clone(id),
            now: now.map(|(_, name)| name),
            is_private: matches!(root, Root::Principal(_)),
        })
    }
}

/// What the server does not get of the store, in one text. It is also logged.
fn left_out(held: &HeldPackages, kept: &Kept, rows: &[Found]) -> Option<String> {
    let all = held_back(held, kept, rows).into_iter().chain(kept.told());
    all.reduce(|one, two| format!("{one}. {two}"))
}

/// Logs each package this store holds and each crate that states no stored
/// types, and returns what the health report says for as long as the store is
/// open.
fn held_back(held: &HeldPackages, kept: &Kept, found: &[Found]) -> Option<String> {
    for package in myko::stored::without_file() {
        tracing::warn!(
            package,
            "the package defines stored types and has no stored-types.txt, so a build of its next \
             major cannot read these rows; see `myko::stored`"
        );
    }
    let why = held.reasons();
    if why.is_empty() {
        return None;
    }
    let mut rows: BTreeMap<String, u64> = BTreeMap::new();
    for found in found {
        if matches!(found.row, Some(Err(NotLoaded::Held))) && !kept.has(&found.ty, &found.id) {
            let count = rows.entry(found.ty.to_string()).or_default();
            *count = count.saturating_add(1);
        }
    }
    let rows: Vec<_> = rows
        .into_iter()
        .map(|(ty, count)| format!("{count} of {ty}"))
        .collect();
    let rows = if rows.is_empty() {
        "none".to_owned()
    } else {
        rows.join(", ")
    };
    for why in &why {
        tracing::error!(
            %why,
            "holding stored types: their rows stay in the journal, the server does not get them, \
             and writes of them are refused"
        );
    }
    tracing::error!(%rows, "rows held back");
    Some(format!(
        "the store holds rows back and refuses writes of their types: {}. Rows held: {rows}. They \
         are as they were stored. Start a build that has what is missing here: the reader, or the \
         newer major",
        why.into_iter().collect::<Vec<_>>().join("; ")
    ))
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
            node.journal().below().flush()?;
            Ok((owner, false))
        }
    }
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

/// Checks the chain of the node under each of its `own` roots, and gives the
/// newest entry of the one under the first.
fn heads_of<J: Journal>(
    node: &StoreNode<J>,
    own: &[Root],
) -> Result<Option<ChainHead>, StartError> {
    // Read once for all of them, because each reads every chain.
    let mut forks = HashMap::new();
    for (chain, number) in node.journal().below().forks()? {
        forks.entry(chain).or_insert(number);
    }
    let mut aside: HashMap<ChainId, Vec<Record>> = HashMap::new();
    for record in node.journal().below().set_aside()? {
        aside
            .entry(record.header().chain())
            .or_default()
            .push(record);
    }
    let mut first = None;
    for (index, root) in own.iter().enumerate() {
        let chain = ChainId::of(&node.key(), root);
        let aside = aside.remove(&chain).unwrap_or_default();
        let head = head_of(node, &chain, forks.get(&chain), aside)?;
        if index == 0 {
            first = head;
        }
    }
    Ok(first)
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
    fork: Option<&Sequence>,
    mut aside: Vec<Record>,
) -> Result<Option<ChainHead>, StartError> {
    let broken = |number: Sequence, what: &str| {
        StartError::Chain(format!("entry {} of {chain} {what}", number.get()))
    };
    let journal = &node.journal().below();
    if let Some(number) = fork {
        return Err(broken(*number, "is forked"));
    }
    if let Some(number) = node.first_withheld(chain)? {
        return Err(broken(number, "is held without its content"));
    }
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
mod ending;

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
        Batch, EventRecord, Lost, NodeStore, NotStored, Operation, PersistError, Persister as _,
        Readers, Request, Step, StoreOptions, Under, Write,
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
        let writes = vec![Write {
            record,
            preview: None,
            under: Under::Private,
        }];
        let mut state = persister.gate.enter(None).unwrap();
        let batch = Batch {
            writes,
            part_of: None,
        };
        state.runs(operation.as_ref());
        state.queue.push(Request::Write(operation, batch));
        persister.gate.accepted(&mut state);
        persister.gate.queued(&mut state, true);
        drop(state);
    }

    fn write_with_an_id(store: &NodeStore, id: &str) -> Result<(), PersistError> {
        let row = serde_json::json!({ "id": id, "version": "1" });
        let event = myko::wire::MEvent::set_from_value("Server", row, "test");
        store.persister.persist(event)
    }

    /// The command that wrote it is told, the health and the close say it, and
    /// everything else goes on.
    #[test]
    fn a_write_that_is_refused_after_it_has_its_place_ends_only_its_command() {
        let path = crate::test_folder("refused").unwrap();
        let store = NodeStore::open(&path).unwrap();
        let ((), stored) = Operation::run(|| write_without_an_id(&store));
        let answer = stored.wait();
        assert!(
            matches!(&answer, Err(NotStored::Refused(why)) if why.contains("no text id")),
            "{answer:?}"
        );
        // Of this one a part is stored, and it says so.
        let (taken, stored) = Operation::run(|| {
            write_without_an_id(&store);
            write_with_an_id(&store, "a")
        });
        taken.unwrap();
        stored.wait().unwrap_err();

        let (taken, stored) = Operation::run(|| write_with_an_id(&store, "b"));
        taken.unwrap();
        stored.wait().unwrap();
        store.flush().unwrap();
        assert!(store.status().failure.is_none());
        let said = store.persister.health().trouble();
        let said = format!("{said:?}");
        assert!(said.contains("2 change(s)"), "{said}");
        let why = store.close().unwrap_err();
        assert!(why.contains("no text id"), "{why}");
        assert!(!why.contains("accepted write(s) are not on"), "{why}");
        drop(store);
        let store = NodeStore::open(&path).unwrap();
        assert_eq!(store.persister.rows().unwrap().len(), 2);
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
