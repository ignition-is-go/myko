//! Spike only, never merged. A server whose durable store is a node that is
//! connected with another server's node, so that both show the rows of one
//! shared root.
//!
//! Every shortcut is listed in the README beside this crate.

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::future::BoxFuture;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, TransportAddr,
    endpoint::{PortmapperConfig, presets},
    protocol::Router,
};
use myko::{
    item::item_origin,
    server::{DurableStore, LogLoad, MykoServerContext, PersistError, Persister},
    wire::{MEvent, MEventType},
};
use myko_auth::{
    Access, AuthError, AuthenticatedIdentity, Authenticator, AuthorizationRequest, Authorizer,
    Capability, Credentials, EntityAction, EntityScope, MykoAuthProvider, Principal, PrincipalKind,
    ResourceRef, RoleKey, SubjectRef, Who,
};
use myko_entry::{
    Access as NodeAccess, Authority, CONTROL, Edit, EntryId, FieldEdit, FieldEdits, FoundPrincipal,
    Grant, Holder, Keypair, Member, Millis, Motion, NodeId, NodeList, Part, Payload, PublicKey,
    Removal, Removed, Roles, Root, Scope, Seen, Signer as _, Signs, Statement, Subject, TypeName,
    WallTime,
};
use myko_iroh::{ALPN, Options, Peering};
use myko_journal::JournalError;
use myko_journal_redb::RedbJournal;
use myko_node::{Build, Clock, Draft, Entropy, Env, Identity, LevelReading, Node, Outcome, Shown};
use myko_peer::{About, Held, Hub};
use myko_server::MykoServer;
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub type Failure = Box<dyn std::error::Error + Send + Sync>;
type Handle = Peering<RedbJournal, Keypair>;
type SpikeNode = Node<Held<RedbJournal>, Keypair>;

/// The package of the row that both programs know.
pub const PROJECT_PACKAGE: &str = "join-spike-project";
pub const PROJECT_TYPE: &str = "SpikeProject";

/// The key of the reader whose grant the test gives and takes away. A
/// shortcut: nobody proves that key, the bearer token `bob` stands for it.
#[must_use]
pub fn bob() -> Keypair {
    Keypair::from_seed(&[0xB0; 32])
}

pub struct Config {
    pub folder: PathBuf,
    pub ws: SocketAddr,
    pub iroh_port: u16,
    /// The other node, which the first start puts on the owner's list.
    pub member: Option<PublicKey>,
    /// The owner and the project that the other node founded.
    pub roots: Option<(Root, Root)>,
    /// The node to dial, and where its endpoint is.
    pub peer: Option<(PublicKey, EndpointAddr)>,
    /// The packages this program links, each with its major.
    pub packages: Vec<(String, u32)>,
    /// Packages that only the other program links. The founder records
    /// their level too.
    pub other_packages: Vec<(String, u32)>,
    /// The types this program registers.
    pub types: &'static [&'static str],
}

struct System;

impl Clock for System {
    fn now(&self) -> WallTime {
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        WallTime(since.map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        }))
    }
}

impl Entropy for System {
    fn fill(&mut self, bytes: &mut [u8]) {
        if getrandom::fill(bytes).is_err() {
            std::process::abort();
        }
    }
}

/// A line of the log with the time of day in milliseconds, so that the lines
/// of two processes can be put in order.
fn stamp(what: &str) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let ms = now.map_or(0, |now| now.as_millis() % 100_000_000);
    eprintln!("[{ms:>8} ms] {what}");
}

/// Reads the 32 bytes in `path`, or draws them and writes the file.
fn seed(path: &Path) -> Result<[u8; 32], Failure> {
    if let Ok(text) = std::fs::read_to_string(path) {
        let mut seed = [0; 32];
        for (index, byte) in seed.iter_mut().enumerate() {
            let at = index * 2;
            *byte = u8::from_str_radix(text.get(at..at + 2).ok_or("short key file")?, 16)?;
        }
        return Ok(seed);
    }
    let mut seed = [0; 32];
    getrandom::fill(&mut seed).map_err(|error| error.to_string())?;
    let text: String = seed.iter().map(|byte| format!("{byte:02x}")).collect();
    std::fs::write(path, text)?;
    Ok(seed)
}

/// The node key and the endpoint key of the folder, made at the first call.
pub fn keys(folder: &Path) -> Result<(Keypair, SecretKey), Failure> {
    std::fs::create_dir_all(folder)?;
    let node = Keypair::from_seed(&seed(&folder.join("node.key"))?);
    let endpoint = SecretKey::from_bytes(&seed(&folder.join("endpoint.key"))?);
    Ok((node, endpoint))
}

type RowKey = (String, String);

/// What the store's thread and the persister share.
#[derive(Default)]
struct Shared {
    /// The row that the server's memory was last given, by its own writes or
    /// from the node.
    shown: HashMap<RowKey, Value>,
    /// Local writes of a row that the node does not hold yet.
    pending: HashMap<RowKey, u32>,
    /// Whether bob may read the project, by the statements the node holds.
    bob_reads: bool,
}

enum Change {
    /// The fields that changed, and `None` for one that is gone.
    Fields(Vec<(String, Option<Vec<u8>>)>),
    Remove,
}

enum Job {
    Write {
        key: RowKey,
        package: String,
        change: Change,
    },
    GrantBob,
    RemoveBob,
}

/// A read of everything the node shows under the project.
struct Snapshot {
    rows: BTreeMap<RowKey, (String, Value)>,
    bob_reads: bool,
    gaps: usize,
    listed: usize,
    /// Entries that the node keeps and does not show, such as those past a
    /// fork.
    held: usize,
}

fn value_of(shown: Shown) -> Option<Value> {
    let bytes = match shown {
        Shown::Value(bytes) | Shown::Older { value: bytes, .. } => bytes,
        Shown::Collision(alternates) => alternates.into_iter().next()?.value?,
        _ => return None,
    };
    serde_json::from_slice(&bytes).ok()
}

fn snapshot(node: &SpikeNode, project: Root) -> Result<Snapshot, JournalError> {
    let listed = node.list(project, &Part::All)?.value;
    let mut rows = BTreeMap::new();
    for (ty, subject) in &listed {
        let Subject::Entity(id) = subject else {
            continue;
        };
        if &*ty.package == CONTROL {
            continue;
        }
        let mut row = Map::new();
        for (field, shown) in node.fields(project, ty, subject)? {
            if let Some(value) = value_of(shown) {
                row.insert(field.to_owned(), value);
            }
        }
        if !row.is_empty() {
            rows.insert(
                (ty.name.to_string(), id.to_string()),
                (ty.package.to_string(), Value::Object(row)),
            );
        }
    }
    Ok(Snapshot {
        rows,
        bob_reads: !node.readable(&project, &bob().public())?.is_empty(),
        gaps: node
            .missing(&project)?
            .iter()
            .map(|(_, gaps)| gaps.len())
            .sum(),
        listed: listed.len(),
        held: node.held(&project)?.len(),
    })
}

fn write(
    node: &mut SpikeNode,
    project: Root,
    key: &RowKey,
    package: &str,
    change: Change,
) -> Result<(), String> {
    let LevelReading::At(level) = node.level(&project, package) else {
        return Err(format!("the project has no level for {package} here yet"));
    };
    let edit = match change {
        Change::Remove => Edit::Remove(Seen::default()),
        Change::Fields(fields) => {
            let edits = fields
                .into_iter()
                .map(|(field, value)| FieldEdit {
                    field: field.into(),
                    value: value.map(Payload::new),
                    seen: Seen::default(),
                })
                .collect();
            match FieldEdits::new(edits) {
                Some(edits) => Edit::Fields(edits),
                None => return Ok(()),
            }
        }
    };
    let draft = Draft {
        ty: TypeName::new(package, &key.0, level),
        subject: Subject::Entity(key.1.as_str().into()),
        edit,
        authority: Authority::Relaxed,
    };
    node.write_seen(project, draft)
        .map(drop)
        .map_err(|error| error.to_string())
}

/// The fields of `next` that differ from `before`, and those that are gone.
fn changed(before: Option<&Value>, next: &Value) -> Vec<(String, Option<Vec<u8>>)> {
    let empty = Map::new();
    let before = before.and_then(Value::as_object).unwrap_or(&empty);
    let next = next.as_object().unwrap_or(&empty);
    let mut fields = Vec::new();
    for (field, value) in next {
        if before.get(field) != Some(value) {
            fields.push((field.clone(), serde_json::to_vec(value).ok()));
        }
    }
    for field in before.keys() {
        if !next.contains_key(field) {
            fields.push((field.clone(), None));
        }
    }
    fields
}

fn event(ty: &str, row: Value, change: MEventType) -> MEvent {
    MEvent {
        item: row,
        change_type: change,
        item_type: ty.into(),
        created_at: "1970-01-01T00:00:00Z".into(),
        tx: Uuid::new_v4().to_string().into(),
        // Not this host, so the server takes it as another's.
        source_id: Some("peer".into()),
    }
}

/// The store: a node on the network driver's thread.
pub struct Joined {
    handle: Handle,
    project: Root,
    host: Uuid,
    shared: Arc<Mutex<Shared>>,
    jobs: flume::Sender<Job>,
    packages: Arc<[String]>,
    kept_local: Arc<AtomicU64>,
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

struct JoinedPersister {
    shared: Arc<Mutex<Shared>>,
    jobs: flume::Sender<Job>,
    packages: Arc<[String]>,
    kept_local: Arc<AtomicU64>,
}

impl Persister for JoinedPersister {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        let refuse = |message: String| PersistError {
            entity_type: event.item_type.clone(),
            message,
        };
        let id = event
            .item
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("a row has no text id".into()))?;
        let origin = item_origin(&event.item_type)
            .ok_or_else(|| refuse("no package defines the type".into()))?;
        if !self.packages.iter().any(|package| package == origin.package) {
            // A row of a package that the project has no level for, such as
            // the server's own rows of who is connected. The spike keeps it
            // in memory only.
            self.kept_local.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        let key = (event.item_type.to_string(), id.to_owned());
        let mut shared = lock(&self.shared);
        let change = match event.change_type {
            MEventType::SET => {
                let fields = changed(shared.shown.get(&key), &event.item);
                shared.shown.insert(key.clone(), event.item.clone());
                Change::Fields(fields)
            }
            MEventType::DEL => {
                shared.shown.remove(&key);
                Change::Remove
            }
        };
        *shared.pending.entry(key.clone()).or_default() += 1;
        drop(shared);
        self.jobs
            .send(Job::Write {
                key,
                package: origin.package.to_owned(),
                change,
            })
            .map_err(|_| refuse("the store is gone".into()))
    }
}

impl DurableStore for Joined {
    fn persister(&self) -> Arc<dyn Persister> {
        Arc::new(JoinedPersister {
            shared: Arc::clone(&self.shared),
            jobs: self.jobs.clone(),
            packages: Arc::clone(&self.packages),
            kept_local: Arc::clone(&self.kept_local),
        })
    }

    fn host_id(&self) -> Uuid {
        self.host
    }

    fn load(&self, load: &mut LogLoad) -> Result<(), String> {
        let project = self.project;
        let read = futures::executor::block_on(self.handle.with(move |node| snapshot(node, project)))
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let mut shared = lock(&self.shared);
        shared.bob_reads = read.bob_reads;
        for ((ty, id), (_, row)) in read.rows {
            let event = event(&ty, row.clone(), MEventType::SET);
            if let Err(why) = load.try_push(&event) {
                load.leave(&ty, &id, &why);
            }
            shared.shown.insert((ty, id), row);
        }
        Ok(())
    }
}

/// Bearer token = principal.
struct Tokens;

impl Authenticator for Tokens {
    fn authenticate(
        &self,
        credentials: Credentials,
    ) -> BoxFuture<'_, Result<AuthenticatedIdentity, AuthError>> {
        Box::pin(async move {
            let subject = credentials.bearer.ok_or(AuthError::Unauthenticated)?;
            Ok(AuthenticatedIdentity {
                user_id: None,
                principal: Principal {
                    issuer: "spike".into(),
                    kind: PrincipalKind::User,
                    subject: subject.into(),
                },
                client_id: None,
                scopes: vec![],
                delegation: vec![],
                claims: Value::Null,
                expires_at: SystemTime::now()
                    .checked_add(Duration::from_secs(3600))
                    .ok_or(AuthError::Unavailable)?,
            })
        })
    }
}

/// Row access worked out from what the node holds: `alice` stands for the
/// owner, and `bob` reads the project while the node holds a grant to his
/// key that no removal took away.
struct Rights {
    shared: Arc<Mutex<Shared>>,
    revision: Arc<AtomicU64>,
    types: &'static [&'static str],
    project: String,
}

impl Rights {
    fn scopes(&self, actions: &[EntityAction]) -> Vec<EntityScope> {
        self.types
            .iter()
            .flat_map(|entity_type| {
                actions.iter().map(|action| EntityScope {
                    entity_type,
                    action: *action,
                })
            })
            .collect()
    }
}

impl Authorizer for Rights {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }

    fn inspects_proposed_events(&self) -> bool {
        false
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn row_access(&self, identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        let subject = identity?.principal.subject.clone();
        let editor = RoleKey("member".into());
        let all = [
            EntityAction::Read,
            EntityAction::Write,
            EntityAction::Delete,
        ];
        let root = if &*subject == "alice" {
            Capability::new(self.scopes(&all))
        } else {
            Capability::default()
        };
        let mut nodes = Vec::new();
        if &*subject == "bob" && lock(&self.shared).bob_reads {
            nodes.push((
                ResourceRef {
                    entity_type: PROJECT_TYPE,
                    id: self.project.clone().into(),
                },
                SubjectRef::Principal(subject.to_string().into()),
                Capability::new(self.scopes(&[EntityAction::Read])),
            ));
        }
        Some(Access::compile(
            Who {
                principal: subject.to_string().into(),
                roles: Arc::from([editor.clone()]),
            },
            [(SubjectRef::Role(editor), root)],
            nodes,
        ))
    }
}

async fn endpoint(key: SecretKey, port: u16, options: &Options) -> Result<Endpoint, Failure> {
    Ok(Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .transport_config(options.transport().build())
        .relay_mode(RelayMode::Disabled)
        .portmapper_config(PortmapperConfig::Disabled)
        .clear_ip_transports()
        .bind_addr(format!("127.0.0.1:{port}"))?
        .bind()
        .await?)
}

/// Founds the owner and the project, with `member` on the owner's list as a
/// node that signs nothing.
fn found(
    node: &mut SpikeNode,
    member: Option<PublicKey>,
) -> Result<(Root, Root), Box<dyn std::error::Error + Send + Sync>> {
    let own = node.key();
    let mut list = vec![Member {
        node: NodeId::of_first_key(&own),
        key: own,
        roles: Roles {
            signs: Signs::Votes,
            hosts_proof_page: false,
        },
    }];
    if let Some(key) = member {
        list.push(Member {
            node: NodeId::of_first_key(&key),
            key,
            roles: Roles::default(),
        });
    }
    let founding = FoundPrincipal {
        nodes: NodeList::new(list)?,
        recovery: Vec::new(),
        undo_window: Millis(0),
    };
    let (owner, _) = node.found_principal(founding)?;
    let (project, _) = node.found_thing(owner, TypeName::new(PROJECT_PACKAGE, PROJECT_TYPE, 1))?;
    Ok((Root::Principal(owner), Root::Thing(project)))
}

/// Records the level of each package that has none under the project.
fn settle_levels(
    node: &mut SpikeNode,
    project: Root,
    packages: &[(String, u32)],
) -> Result<(), Failure> {
    let mut raises = BTreeMap::new();
    for (package, major) in packages {
        if matches!(node.level(&project, package), LevelReading::Unrecorded) {
            raises.insert(Arc::<str>::from(package.as_str()), *major);
        }
    }
    if raises.is_empty() {
        return Ok(());
    }
    let (draft, version) = node.draft_levels(project, &raises)?;
    let step = node.decide(project, Motion::from(&draft), version)?;
    match step.outcome {
        Some(Outcome::Decided { .. }) => Ok(()),
        other => Err(format!("the levels were not decided: {other:?}").into()),
    }
}

/// Runs the server until the process is killed.
#[allow(clippy::too_many_lines)]
pub async fn run(config: Config) -> Result<(), Failure> {
    let mark = |what: &str| stamp(what);
    let (node_key, endpoint_key) = keys(&config.folder)?;
    let node_public = node_key.public();
    let options = Options::default();
    let endpoint = endpoint(endpoint_key, config.iroh_port, &options).await?;
    mark("the endpoint is bound");
    let journal = config.folder.join("journal.redb");
    let all: Vec<_> = config
        .packages
        .iter()
        .chain(&config.other_packages)
        .cloned()
        .collect();
    let stated = all.clone();
    let seed_of_node = seed(&config.folder.join("node.key"))?;
    let handle: Handle = Peering::start(endpoint.clone(), options, move |options, run| {
        let journal = RedbJournal::open(&journal, myko_journal_redb::Options::default())
            .map_err(|error| JournalError(error.to_string()))?;
        let build = stated
            .iter()
            .fold(Build::opaque(), |build, (package, major)| {
                build.reading(package, *major)
            });
        Hub::open(
            Identity::first(Keypair::from_seed(&seed_of_node)),
            journal,
            build,
            Env {
                clock: Box::new(System),
                entropy: Box::new(System),
            },
            options,
            run,
        )
    })
    .await?;
    mark("the node is open");
    let mut events = handle.events();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(myko_peer::Event::Changed(_)) => {}
                Ok(event) => {
                    let text = format!("{event:?}");
                    mark(text.get(..text.len().min(260)).unwrap_or(&text));
                }
                Err(myko_iroh::Lost::Closed) => break,
                Err(lost) => mark(&lost.to_string()),
            }
        }
    });
    let router = Router::builder(endpoint.clone())
        .accept(ALPN, handle.clone())
        .spawn();

    // The roots: founded here at the first start, or given.
    let roots_file = config.folder.join("roots");
    let (owner, project) = if let Ok(text) = std::fs::read_to_string(&roots_file) {
        let mut parts = text.split_whitespace();
        (
            Root::parse(parts.next().ok_or("no owner")?)?,
            Root::parse(parts.next().ok_or("no project")?)?,
        )
    } else if let Some(roots) = config.roots {
        roots
    } else {
        let member = config.member;
        handle.with(move |node| found(node, member)).await??
    };
    std::fs::write(&roots_file, format!("{owner} {project}\n"))?;
    for root in [owner, project] {
        handle
            .with(move |node| node.want(root, [Part::All]))
            .await??;
    }
    if config.roots.is_none() {
        handle
            .with(move |node| settle_levels(node, project, &all))
            .await??;
    }
    if let Some(member) = config.member
        && config.peer.is_none()
    {
        handle.name(member, About::Everything).await?;
    }
    if let Some((peer, address)) = config.peer.clone() {
        handle.dial(peer, address, About::Everything).await?;
    }

    mark("the roots are wanted and the peer is dialed");
    let shared = Arc::new(Mutex::new(Shared::default()));
    let (jobs, queued) = flume::unbounded();
    let writes_failed = Arc::new(AtomicU64::new(0));
    let kept_local = Arc::new(AtomicU64::new(0));
    let store = Arc::new(Joined {
        handle: handle.clone(),
        project,
        host: Uuid::new_v5(&Uuid::NAMESPACE_OID, node_public.to_string().as_bytes()),
        shared: Arc::clone(&shared),
        jobs: jobs.clone(),
        packages: config.packages.iter().map(|(name, _)| name.clone()).collect(),
        kept_local: Arc::clone(&kept_local),
    });
    let revision = Arc::new(AtomicU64::new(1));
    let rights = Rights {
        shared: Arc::clone(&shared),
        revision: Arc::clone(&revision),
        types: config.types,
        project: project.to_string(),
    };
    let provider =
        MykoAuthProvider::new(Arc::new(Tokens), Arc::new(rights)).with_live_permissions();
    let server = Arc::new(
        MykoServer::builder()
            .with_bind_addr(config.ws)
            .with_store(store.clone())
            .with_auth_provider(Arc::new(provider))
            .build(),
    );
    let context: Arc<OnceLock<MykoServerContext>> = Arc::new(OnceLock::new());

    // Lines on the standard input stand for the commands that would write a
    // grant and take it away.
    let orders = jobs.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let job = match line.trim() {
                "grant-bob" => Job::GrantBob,
                "remove-bob" => Job::RemoveBob,
                _ => continue,
            };
            if orders.send(job).is_err() {
                break;
            }
        }
    });

    let follower = Follower {
        handle: handle.clone(),
        project,
        owner,
        shared,
        queued,
        context: Arc::clone(&context),
        revision,
        writes_failed,
        kept_local,
        folder: config.folder.clone(),
        status: json!({
            "node": node_public.to_string(),
            "endpoint": endpoint.id().to_string(),
            "iroh_port": endpoint.bound_sockets().first().map(SocketAddr::port),
            "ws": config.ws.to_string(),
            "owner": owner.to_string(),
            "project": project.to_string(),
        }),
        grant: None,
        applied: 0,
        unknown: 0,
        wrote: BTreeMap::new(),
        refused: None,
    };
    std::thread::Builder::new()
        .name("spike-store".into())
        .spawn(move || follower.run())?;

    let serving = Arc::clone(&server);
    let ready = Arc::clone(&context);
    tokio::spawn(async move {
        // The follower shows nothing before the server has loaded its rows.
        while !serving.is_ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        ready.set(serving.ctx()).ok();
        mark("the server is ready");
    });
    let result = server.run().await;
    router.shutdown().await.ok();
    drop(store);
    result
}

struct Follower {
    handle: Handle,
    project: Root,
    owner: Root,
    shared: Arc<Mutex<Shared>>,
    queued: flume::Receiver<Job>,
    context: Arc<OnceLock<MykoServerContext>>,
    revision: Arc<AtomicU64>,
    writes_failed: Arc<AtomicU64>,
    kept_local: Arc<AtomicU64>,
    folder: PathBuf,
    status: Value,
    /// The grant to bob that this node wrote.
    grant: Option<EntryId>,
    applied: u64,
    unknown: u64,
    /// The entries this node wrote since its start, by type and kind.
    wrote: BTreeMap<String, u64>,
    /// What the node said of the last write that it refused.
    refused: Option<String>,
}

impl Follower {
    fn run(mut self) {
        let grant_file = self.folder.join("bob.grant");
        if let Ok(text) = std::fs::read_to_string(&grant_file) {
            self.grant = EntryId::parse(text.trim()).ok();
        }
        loop {
            let mut next = self.queued.recv_timeout(Duration::from_millis(20)).ok();
            while let Some(job) = next {
                self.work(job, &grant_file);
                next = self.queued.try_recv().ok();
            }
            self.show();
        }
    }

    fn work(&mut self, job: Job, grant_file: &Path) {
        let project = self.project;
        match job {
            Job::Write {
                key,
                package,
                change,
            } => {
                let written = key.clone();
                let kind = match &change {
                    Change::Remove => "removes",
                    Change::Fields(_) => "sets",
                };
                let result = futures::executor::block_on(
                    self.handle
                        .with(move |node| write(node, project, &written, &package, change)),
                );
                match &result {
                    Ok(Ok(())) => {
                        *self.wrote.entry(format!("{} {kind}", key.0)).or_default() += 1;
                    }
                    other => {
                        tracing::error!(?key, ?other, "a write did not reach the node");
                        self.refused = Some(format!("{other:?}"));
                        self.writes_failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let mut shared = lock(&self.shared);
                if let Some(count) = shared.pending.get_mut(&key) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        shared.pending.remove(&key);
                    }
                }
            }
            Job::GrantBob => {
                let grant = Statement::Grant(Grant {
                    holder: Holder::Node(NodeId::of_first_key(&bob().public())),
                    access: NodeAccess::Read,
                    scope: Scope::Root,
                    not_before: None,
                    not_after: None,
                });
                let result = futures::executor::block_on(
                    self.handle.with(move |node| node.state(project, grant)),
                );
                match result {
                    Ok(Ok(entry)) => {
                        stamp("the grant is written");
                        let id = entry.header().id();
                        std::fs::write(grant_file, id.to_string()).ok();
                        self.grant = Some(id);
                    }
                    other => tracing::error!(?other, "the grant was not written"),
                }
            }
            Job::RemoveBob => {
                let Some(grant) = self.grant.take() else {
                    tracing::error!("there is no grant to remove");
                    return;
                };
                let Some(removal) = Removal::new(Removed::Statement(grant), Vec::new()) else {
                    return;
                };
                let result = futures::executor::block_on(
                    self.handle
                        .with(move |node| node.state(project, Statement::Removal(removal))),
                );
                if matches!(result, Ok(Ok(_))) {
                    stamp("the removal is written");
                } else {
                    tracing::error!(?result, "the removal was not written");
                }
                std::fs::remove_file(grant_file).ok();
            }
        }
    }

    /// Reads what the node shows and gives the server what changed.
    fn show(&mut self) {
        let (project, owner) = (self.project, self.owner);
        let read = futures::executor::block_on(self.handle.with(move |node| {
            let read = snapshot(node, project)?;
            let holds_owner = node.owner_of(&project)?.is_some();
            let owner_gaps: usize = node
                .missing(&owner)?
                .iter()
                .map(|(_, gaps)| gaps.len())
                .sum();
            Ok::<_, JournalError>((read, holds_owner, owner_gaps))
        }));
        let Ok(Ok((read, holds_founding, owner_gaps))) = read else {
            self.report(&json!({ "stopped": true }));
            return;
        };
        let peers = futures::executor::block_on(self.handle.peers());
        let peers: Vec<Value> = peers
            .ok()
            .into_iter()
            .flatten()
            .map(|peer| {
                json!({
                    "key": peer.key.to_string(),
                    "connected": peer.link.is_some(),
                    "faults": peer.faults.len(),
                    "fault": format!("{:?}", peer.faults.values().next()),
                })
            })
            .collect();
        let mut events = Vec::new();
        let mut shared = lock(&self.shared);
        if shared.bob_reads != read.bob_reads {
            shared.bob_reads = read.bob_reads;
            self.revision.fetch_add(1, Ordering::AcqRel);
            stamp(&format!("the node says that bob reads: {}", read.bob_reads));
        }
        if let Some(context) = self.context.get() {
            for (key, (_, row)) in &read.rows {
                if shared.pending.contains_key(key) || shared.shown.get(key) == Some(row) {
                    continue;
                }
                shared.shown.insert(key.clone(), row.clone());
                events.push(event(&key.0, row.clone(), MEventType::SET));
            }
            let mut gone: Vec<RowKey> = shared
                .shown
                .keys()
                .filter(|key| !read.rows.contains_key(*key) && !shared.pending.contains_key(*key))
                .cloned()
                .collect();
            // NOTE(spike): the project first, as its writer removed it first.
            gone.sort_by_key(|key| key.0 != PROJECT_TYPE);
            for key in gone {
                if let Some(row) = shared.shown.remove(&key) {
                    events.push(event(&key.0, row, MEventType::DEL));
                }
            }
            drop(shared);
            // NOTE(spike): not under the lock, since what the server derives
            // from an event comes back through the persister.
            for event in &events {
                if item_origin(&event.item_type).is_none() {
                    self.unknown = self.unknown.saturating_add(1);
                }
                context.apply_logged(event);
                self.applied = self.applied.saturating_add(1);
            }
        } else {
            drop(shared);
        }
        let mut by_type: BTreeMap<&str, u64> = BTreeMap::new();
        for (ty, _) in read.rows.keys() {
            *by_type.entry(ty).or_default() += 1;
        }
        self.report(&json!({
            "ready": self.context.get().is_some(),
            "holds_founding": holds_founding,
            "peers": peers,
            "rows_in_node": by_type,
            "listed": read.listed,
            "gaps": read.gaps.saturating_add(owner_gaps),
            "held_and_not_shown": read.held,
            "complete": holds_founding && read.gaps == 0 && owner_gaps == 0,
            "bob_reads": read.bob_reads,
            "applied_from_node": self.applied,
            "applied_of_unknown_type": self.unknown,
            "writes_failed": self.writes_failed.load(Ordering::Relaxed),
            "kept_out_of_the_root": self.kept_local.load(Ordering::Relaxed),
            "wrote": self.wrote,
            "refused": self.refused,
        }));
    }

    fn report(&self, more: &Value) {
        let mut status = self.status.clone();
        if let (Some(status), Some(more)) = (status.as_object_mut(), more.as_object()) {
            for (name, value) in more {
                status.insert(name.clone(), value.clone());
            }
        }
        let path = self.folder.join("status.json");
        let draft = self.folder.join("status.json.tmp");
        if std::fs::write(&draft, status.to_string()).is_ok() {
            std::fs::rename(draft, path).ok();
        }
    }
}

/// Reads the arguments that both programs take.
pub fn config(
    packages: &[(&str, u32)],
    other_packages: &[(&str, u32)],
    types: &'static [&'static str],
) -> Result<Option<Config>, Failure> {
    let mut args = std::env::args().skip(1);
    let mut config = Config {
        folder: PathBuf::new(),
        ws: "127.0.0.1:0".parse()?,
        iroh_port: 0,
        member: None,
        roots: None,
        peer: None,
        packages: packages
            .iter()
            .map(|(name, major)| ((*name).to_owned(), *major))
            .collect(),
        other_packages: other_packages
            .iter()
            .map(|(name, major)| ((*name).to_owned(), *major))
            .collect(),
        types,
    };
    let mut print_key = false;
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--folder" => config.folder = value()?.into(),
            "--ws" => config.ws = value()?.parse()?,
            "--iroh-port" => config.iroh_port = value()?.parse()?,
            "--member" => config.member = Some(PublicKey::parse(&value()?)?),
            "--roots" => {
                let text = value()?;
                let (owner, project) = text.split_once(',').ok_or("--roots owner,project")?;
                config.roots = Some((Root::parse(owner)?, Root::parse(project)?));
            }
            "--peer" => {
                // node key, endpoint id, port
                let text = value()?;
                let mut parts = text.split(',');
                let key = PublicKey::parse(parts.next().ok_or("no key")?)?;
                let id: EndpointId = parts.next().ok_or("no endpoint")?.parse()?;
                let port: u16 = parts.next().ok_or("no port")?.parse()?;
                let address = EndpointAddr::from_parts(
                    id,
                    [TransportAddr::Ip(([127, 0, 0, 1], port).into())],
                );
                config.peer = Some((key, address));
            }
            "--print-key" => print_key = true,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    if config.folder.as_os_str().is_empty() {
        return Err("--folder is needed".into());
    }
    if print_key {
        let (node, endpoint) = keys(&config.folder)?;
        println!("{} {}", node.public(), endpoint.public());
        return Ok(None);
    }
    Ok(Some(config))
}

/// The whole of each program but for the types it links.
pub fn main_with(
    packages: &[(&str, u32)],
    other_packages: &[(&str, u32)],
    types: &'static [&'static str],
) -> Result<(), Failure> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .init();
    let Some(config) = config(packages, other_packages, types)? else {
        return Ok(());
    };
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(run(config))
}
