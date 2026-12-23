//! The store: a node on its own thread, and the persister that feeds it.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use myko::{
    item::item_origin,
    server::{DurableStore, LogLoad, PersistError, PersistHealth, Persister},
    wire::{MEvent, MEventType},
};
use myko_entry::{
    Authority, ChainHead, ChainId, Content, Delivery, FoundPrincipal, Keypair, Member, Millis,
    NodeId, NodeList, Opened, PrincipalId, Roles, Root, Sequence, Signs, Subject, TypeName,
    WallTime,
};
use myko_journal::{Journal, Shelf};
use myko_node::{Clock, Draft, Entropy, Env, Identity, Node};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    folder::{DataFolder, StartError, journal_node},
    grouped::Grouped,
    log_file::LogFileJournal,
    rows::Rows,
};

/// How long [`Persister::flush`] waits for the disk, in seconds. 0 waits
/// without limit.
pub const FLUSH_TIMEOUT_ENV: &str = "MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS";
const FLUSH_TIMEOUT_DEFAULT_SECS: u64 = 10;

type Answer = Result<(), String>;

enum Request {
    Write(MEvent),
    /// Answered once everything sent before it is durable.
    Barrier(flume::Sender<Answer>),
    Status(flume::Sender<Result<Status, String>>),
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
pub struct NodeStore {
    persister: Arc<NodePersister>,
    node: NodeId,
    owner: PrincipalId,
    chain: ChainId,
    host_id: Uuid,
    /// The rows the chain added up to at open, until a server takes them.
    held: Mutex<Option<Vec<MEvent>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    folder: DataFolder,
}

struct NodePersister {
    requests: flume::Sender<Request>,
    health: Arc<PersistHealth>,
    flush_limit: Option<Duration>,
}

/// What the node's thread reports once it is open.
struct Report {
    /// The node the journal names.
    node: NodeId,
    owner: PrincipalId,
    chain: ChainId,
    rows: Vec<(TypeName, Value)>,
}

impl NodeStore {
    /// Opens the node whose data folder is `path`, on the log file journal
    /// in that folder. The folder is made at the first start.
    ///
    /// # Errors
    ///
    /// Returns an error if another process holds the folder, if the key file
    /// and the journal do not belong together, or if the journal cannot be
    /// read into rows.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StartError> {
        let folder = DataFolder::open(path)?;
        let journal = LogFileJournal::open(&folder.journal_file())?;
        Self::start(folder, journal)
    }

    /// Starts the node of `folder` on `journal`.
    ///
    /// At the first start the node writes its first entry, which founds the
    /// one owner every row sits under and names the node's key. At every
    /// start after that the node's id is read from the journal, and the key
    /// file is checked against it.
    ///
    /// # Errors
    ///
    /// See [`Self::open`].
    pub fn start<J: Journal + Send + 'static>(
        folder: DataFolder,
        journal: J,
    ) -> Result<Self, StartError> {
        let flush_limit = flush_limit()?;
        let identity = folder.identity(&journal)?;
        let mut seed = [0_u8; 32];
        getrandom::fill(&mut seed).map_err(|error| StartError::NoEntropy(error.to_string()))?;

        let health = Arc::new(PersistHealth::default());
        let (requests, waiting) = flume::unbounded();
        let (opened, open) = flume::bounded(1);
        let worker_health = Arc::clone(&health);
        let worker = std::thread::Builder::new()
            .name("myko-node-store".to_owned())
            .spawn(move || {
                // NOTE(ts): the node is built here because its clock and
                // random source need not be `Send`. It never leaves this
                // thread.
                match Worker::open(journal, identity, seed, worker_health) {
                    Ok((worker, report)) => {
                        if opened.send(Ok(report)).is_ok() {
                            worker.run(&waiting);
                        }
                    }
                    Err(error) => drop(opened.send(Err(error))),
                }
            })
            .map_err(|error| StartError::Thread(error.to_string()))?;
        let report = open
            .recv()
            .map_err(|_| StartError::Thread("it stopped before the node opened".to_owned()))??;

        let node = report.node;
        let host_id = host_id_of(&node);
        let source = host_id.to_string();
        let held = report
            .rows
            .into_iter()
            .map(|(ty, row)| MEvent::set_from_value(&ty.name, row, &source))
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
                flush_limit,
            }),
            node,
            owner: report.owner,
            chain: report.chain,
            host_id,
            held: Mutex::new(Some(held)),
            worker: Mutex::new(Some(worker)),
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
    /// Returns an error if the store has stopped or the journal cannot be
    /// read.
    pub fn status(&self) -> Result<Status, String> {
        let (reply, answer) = flume::bounded(1);
        self.persister
            .requests
            .send(Request::Status(reply))
            .map_err(|_| STOPPED.to_owned())?;
        answer.recv().map_err(|_| STOPPED.to_owned())?
    }

    /// Waits until every write handed over before this call is on the disk.
    ///
    /// # Errors
    ///
    /// Returns an error if a write since the last flush was refused, if the
    /// disk refused the commit, or if the wait passed its limit.
    pub fn flush(&self) -> Result<(), String> {
        self.persister.flush()
    }

    /// Makes what waits durable and stops the node's thread. Writes after
    /// this are refused. A second call does nothing.
    ///
    /// # Errors
    ///
    /// Returns what the last flush returned.
    pub fn close(&self) -> Result<(), String> {
        let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return Ok(());
        };
        let (reply, answer) = flume::bounded(1);
        let last = match self.persister.requests.send(Request::Stop(reply)) {
            Ok(()) => answer.recv().unwrap_or_else(|_| Err(STOPPED.to_owned())),
            Err(_) => Err(STOPPED.to_owned()),
        };
        if worker.join().is_err() {
            return Err("the node store's thread panicked".to_owned());
        }
        last
    }
}

impl Drop for NodeStore {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            tracing::error!(%error, "the node store did not close cleanly");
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
        for event in &held {
            load.push(event);
        }
        Ok(())
    }
}

const STOPPED: &str = "the node store has stopped";

impl NodePersister {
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
        let entity_type = Arc::clone(&event.item_type);
        self.health.record_enqueue();
        self.requests.send(Request::Write(event)).map_err(|_| {
            self.health.record_error(STOPPED.to_owned());
            PersistError {
                entity_type,
                message: STOPPED.to_owned(),
            }
        })
    }

    fn flush(&self) -> Result<(), String> {
        let (reply, answer) = flume::bounded(1);
        self.requests
            .send(Request::Barrier(reply))
            .map_err(|_| STOPPED.to_owned())?;
        match self.flush_limit {
            None => answer.recv().map_err(|_| STOPPED.to_owned())?,
            Some(limit) => answer.recv_timeout(limit).map_err(|error| match error {
                flume::RecvTimeoutError::Disconnected => STOPPED.to_owned(),
                flume::RecvTimeoutError::Timeout => format!(
                    "the node store did not reach the disk in {} seconds (raise \
                     {FLUSH_TIMEOUT_ENV}, or set it to 0 to wait without limit)",
                    limit.as_secs()
                ),
            })?,
        }
    }

    fn health(&self) -> Arc<PersistHealth> {
        Arc::clone(&self.health)
    }
}

fn flush_limit() -> Result<Option<Duration>, StartError> {
    let seconds = match std::env::var(FLUSH_TIMEOUT_ENV) {
        Ok(text) => text.trim().parse::<u64>().ok(),
        Err(std::env::VarError::NotPresent) => Some(FLUSH_TIMEOUT_DEFAULT_SECS),
        Err(std::env::VarError::NotUnicode(_)) => None,
    };
    seconds
        .map(|seconds| (seconds != 0).then(|| Duration::from_secs(seconds)))
        .ok_or_else(|| {
            StartError::TimeLimit(format!(
                "{FLUSH_TIMEOUT_ENV} must be a non-negative integer number of seconds (0 \
                 disables the limit)"
            ))
        })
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
    rows: Rows,
    names: HashMap<Arc<str>, TypeName>,
    health: Arc<PersistHealth>,
    /// Writes taken in since the last commit that reached the disk.
    uncommitted: u64,
    /// The first write refused since a flush last reported one, and how many.
    refused: Option<(String, u64)>,
    entries: u64,
    commits: u64,
    writing: Duration,
    committing: Duration,
}

impl<J: Journal> Worker<J> {
    fn open(
        journal: J,
        identity: Identity<Keypair>,
        seed: [u8; 32],
        health: Arc<PersistHealth>,
    ) -> Result<(Self, Report), StartError> {
        let env = Env {
            clock: Box::new(SystemClock),
            entropy: Box::new(SeededEntropy { seed, drawn: 0 }),
        };
        let mut node = Node::open(identity, Grouped::new(journal), env)?;
        let owner = match founded_owners(node.journal())?.as_slice() {
            [] => {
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
                owner
            }
            [owner] => *owner,
            owners => {
                return Err(StartError::Chain(format!(
                    "the journal founds {} owners, and this build puts every row under one",
                    owners.len()
                )));
            }
        };
        // The journal now holds the node's first entry. What that entry
        // names is who the node is.
        let named = journal_node(node.journal())?.ok_or_else(|| {
            StartError::Chain("the journal names no one node after its first entry".to_owned())
        })?;
        if named != node.id() {
            return Err(StartError::IdentityMoved {
                journal: named,
                opened: node.id(),
            });
        }
        let chain = ChainId::of(&node.key(), &Root::Principal(owner));
        let rows = fold(node.journal(), &chain)?;
        for ty in rows.types() {
            if let Some(origin) = item_origin(&ty.name)
                && (origin.package != ty.package.as_ref() || origin.major != ty.major)
            {
                return Err(StartError::TypeMoved {
                    journal: ty.clone(),
                    package: origin.package,
                    name: ty.name.to_string(),
                    major: origin.major,
                });
            }
        }
        let live = rows
            .live()
            .map(|row| row.map(|(ty, row)| (ty.clone(), row)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(StartError::Chain)?;
        Ok((
            Self {
                node,
                owner,
                rows,
                names: HashMap::new(),
                health,
                uncommitted: 0,
                refused: None,
                entries: 0,
                commits: 0,
                writing: Duration::ZERO,
                committing: Duration::ZERO,
            },
            Report {
                node: named,
                owner,
                chain,
                rows: live,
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
    fn write(&mut self, event: &MEvent) -> Result<(), String> {
        let ty = self.name(&event.item_type)?;
        let id: Arc<str> = event
            .item
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("a row of {ty} has no text id"))?
            .into();
        let edit = match event.change_type {
            MEventType::SET => {
                let row = event
                    .item
                    .as_object()
                    .ok_or_else(|| format!("{ty} {id} is not an object"))?;
                self.rows
                    .set(&ty, &id, row)
                    .map_err(|error| error.to_string())?
            }
            MEventType::DEL => self.rows.remove(&ty, &id),
        };
        let Some(edit) = edit else {
            return Ok(());
        };
        let entry = self
            .node
            .write(
                self.root_of(&ty, &id),
                Draft {
                    ty: ty.clone(),
                    subject: Subject::Entity(Arc::clone(&id)),
                    edit: edit.clone(),
                    authority: Authority::Relaxed,
                },
            )
            .map_err(|error| format!("{ty} {id}: {error}"))?;
        self.rows.apply(&ty, &id, &edit, entry.header().id());
        self.entries = self.entries.saturating_add(1);
        Ok(())
    }

    fn timed_write(&mut self, event: &MEvent) -> Result<(), String> {
        let started = Instant::now();
        let outcome = self.write(event);
        self.writing = self.writing.saturating_add(started.elapsed());
        outcome
    }

    /// Makes every entry that waits durable in one flush.
    fn commit(&mut self) -> Answer {
        let started = Instant::now();
        let flushed = self.node.journal().flush();
        self.committing = self.committing.saturating_add(started.elapsed());
        match flushed {
            Ok(records) => {
                if records > 0 {
                    self.commits = self.commits.saturating_add(1);
                }
                if self.uncommitted > 0 {
                    self.health.record_success_batch(self.uncommitted);
                    self.uncommitted = 0;
                }
                Ok(())
            }
            Err(error) => {
                tracing::error!(%error, "the node store could not reach the disk; it will try again");
                self.health.record_error_no_dequeue(error.to_string());
                Err(error.to_string())
            }
        }
    }

    fn status(&self) -> Result<Status, String> {
        let journal = self.node.journal();
        let chain = ChainId::of(&self.node.key(), &Root::Principal(self.owner));
        let head = match journal.top(&chain).map_err(|error| error.to_string())? {
            Some(top) => journal
                .at(&chain, top)
                .map_err(|error| error.to_string())?
                .first()
                .and_then(|record| record.header().head()),
            None => None,
        };
        Ok(Status {
            head,
            entries: self.entries,
            commits: self.commits,
            writing: self.writing,
            committing: self.committing,
        })
    }

    fn run(mut self, waiting: &flume::Receiver<Request>) {
        while let Ok(first) = waiting.recv() {
            let mut barriers = Vec::new();
            let mut stop = None;
            // Only what waited when this group began. Writes that keep
            // arriving would otherwise hold its commit off without end.
            let group = waiting.len();
            for request in std::iter::once(first).chain(waiting.try_iter().take(group)) {
                match request {
                    Request::Write(event) => match self.timed_write(&event) {
                        Ok(()) => self.uncommitted = self.uncommitted.saturating_add(1),
                        Err(error) => {
                            tracing::error!(%error, "the node store refused a write");
                            self.health.record_error(error.clone());
                            let count = self.refused.as_ref().map_or(0, |(_, count)| *count);
                            let first = self.refused.take().map_or(error, |(first, _)| first);
                            self.refused = Some((first, count.saturating_add(1)));
                        }
                    },
                    Request::Barrier(reply) => barriers.push(reply),
                    Request::Status(reply) => drop(reply.send(self.status())),
                    Request::Stop(reply) => {
                        stop = Some(reply);
                        break;
                    }
                }
            }
            let mut answer = self.commit();
            if answer.is_ok()
                && (!barriers.is_empty() || stop.is_some())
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
                let late = waiting
                    .try_iter()
                    .filter(|request| matches!(request, Request::Write(_)))
                    .count();
                if late > 0 {
                    let message = format!("{late} write(s) arrived after the store stopped");
                    tracing::error!("{message}; they are not on the disk");
                    self.health.record_dropped(message);
                }
                drop(reply.send(answer));
                return;
            }
        }
        if let Err(error) = self.commit() {
            tracing::error!(%error, "the node store stopped with writes that are not on the disk");
        }
    }
}

/// Every principal the journal holds an accepted founding of.
fn founded_owners<J: Journal>(journal: &J) -> Result<Vec<PrincipalId>, StartError> {
    let mut owners = Vec::new();
    for chain in journal.chains()? {
        for record in journal.at(&chain, Sequence::FIRST)? {
            if let (Shelf::Accepted, Some(Root::Principal(owner))) =
                (record.shelf, record.header().founds())
            {
                owners.push(owner);
            }
        }
    }
    Ok(owners)
}

/// Reads `chain` from its first entry to its newest into rows.
fn fold<J: Journal>(journal: &J, chain: &ChainId) -> Result<Rows, StartError> {
    let mut rows = Rows::default();
    let Some(top) = journal.top(chain)? else {
        return Ok(rows);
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
        let opened = entry
            .open()
            .map_err(|error| broken(&format!("does not read: {error}")))?;
        if let Opened::Content(Content::Change(change)) = opened
            && let Subject::Entity(id) = &change.subject
        {
            rows.apply(&change.ty, id, &change.edit, record.header().id());
        }
        at = number.next();
    }
    Ok(rows)
}
