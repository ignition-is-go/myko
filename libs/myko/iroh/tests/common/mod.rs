//! Nodes on real endpoints on this machine, each with a journal on disk. No
//! relay, no lookup, no port mapping.

#![allow(dead_code, clippy::panic)]

use std::{
    collections::{BTreeMap, VecDeque},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use iroh::{
    Endpoint, EndpointAddr, RelayMode, SecretKey, TransportAddr,
    endpoint::{PortmapperConfig, presets},
    protocol::Router,
};
use myko_entry::{
    ChainId, EntryId, FoundPrincipal, Keypair, Member, Millis, NodeId, NodeList, Part, PublicKey,
    Root, Sequence, Signer as _, Starts, WallTime,
};
use myko_iroh::{ALPN, Options, Peering};
use myko_journal::{Journal, JournalError, Note, NoteEdit, Record};
use myko_journal_redb::RedbJournal;
use myko_node::{Build, Clock, Entropy, Env, Identity, Node};
use myko_peer::{Channel, Held, Hub, Limit, kind};
use myko_proof_slice::{EVERY_ROLE, note, relaxed};

pub type Failure = Box<dyn std::error::Error + Send + Sync>;
pub type Outcome<T = ()> = Result<T, Failure>;
pub type Handle = Peering<Disk, Keypair>;
pub type TestHub = Hub<Disk, Keypair>;
pub type TestNode = Node<Held<Disk>, Keypair>;

pub const SLOW: &str = "test/slow/1";
pub const STORE: &str = "test/store/1";
/// Keeps the node's thread for as many microseconds as it is told.
pub const BUSY: &str = "test/busy/1";

pub struct System;

impl Clock for System {
    fn now(&self) -> WallTime {
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        let millis = since.map_or(0, |since| since.as_millis());
        WallTime(u64::try_from(millis).unwrap_or(u64::MAX))
    }
}

impl Entropy for System {
    fn fill(&mut self, bytes: &mut [u8]) {
        getrandom::fill(bytes).unwrap_or_else(|error| panic!("{error}"));
    }
}

pub fn scratch() -> Outcome<tempfile::TempDir> {
    let base = std::env::var_os("MYKO_JOURNAL_SCRATCH").map_or_else(
        || PathBuf::from(option_env!("CARGO_TARGET_TMPDIR").unwrap_or(".")),
        PathBuf::from,
    );
    std::fs::create_dir_all(&base)?;
    Ok(tempfile::Builder::new()
        .prefix("myko-iroh-")
        .tempdir_in(base)?)
}

/// The signing key of node `number`. The key of its endpoint is another.
pub fn keys(number: u8) -> Keypair {
    Keypair::from_seed(&[number.wrapping_add(1); 32])
}

pub fn endpoint_key(number: u8) -> SecretKey {
    SecretKey::from_bytes(&[number.wrapping_add(101); 32])
}

/// A port that stays free while a test leaves it. The system gives none below
/// 32768 to whoever asks for any.
pub fn port_of_its_own() -> Outcome<u16> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let place = u64::from(std::process::id())
            .wrapping_mul(16)
            .wrapping_add(next);
        let port = u16::try_from((place % 20_000).saturating_add(10_000))?;
        if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }
}

pub async fn endpoint(number: u8, port: u16) -> Outcome<Endpoint> {
    endpoint_of(endpoint_key(number), port).await
}

/// An endpoint on this machine that talks to no relay and no lookup.
/// With a port of its own it waits until the endpoint that had it before is
/// gone. The system frees a port a moment after that one is closed.
pub async fn endpoint_of(key: SecretKey, port: u16) -> Outcome<Endpoint> {
    endpoint_for(key, port, &Options::default()).await
}

pub async fn endpoint_with(number: u8, port: u16, options: &Options) -> Outcome<Endpoint> {
    endpoint_for(endpoint_key(number), port, options).await
}

async fn endpoint_for(key: SecretKey, port: u16, options: &Options) -> Outcome<Endpoint> {
    let since = std::time::Instant::now();
    loop {
        let bound = Endpoint::builder(presets::Minimal)
            .secret_key(key.clone())
            .transport_config(options.transport().build())
            .relay_mode(RelayMode::Disabled)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind_addr(format!("127.0.0.1:{port}"))?
            .bind()
            .await;
        match bound {
            Ok(endpoint) => return Ok(endpoint),
            Err(_) if port != 0 && since.elapsed() < Duration::from_secs(5) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub struct Station {
    pub number: u8,
    pub handle: Handle,
    pub router: Router,
}

/// Has the disk of every node that is opened in `folder` from now on take so
/// long for each thing it stores.
pub fn slow_disk(folder: &Path, millis: u64) -> Outcome {
    Ok(std::fs::write(folder.join(SLOW_DISK), millis.to_string())?)
}

const SLOW_DISK: &str = "slow-disk";

static STORES: AtomicU64 = AtomicU64::new(0);

/// How often the disks of this process stored something so far.
pub fn stores_so_far() -> u64 {
    STORES.load(Ordering::Relaxed)
}

/// A journal that takes longer to store than its disk does, and fails while
/// there is a file at the path.
pub struct Disk(RedbJournal, Duration, PathBuf);

const BROKEN_DISK: &str = "broken-disk";

/// Has the disk of every node in `folder` store nothing more.
pub fn break_disk(folder: &Path) -> Outcome {
    Ok(std::fs::write(folder.join(BROKEN_DISK), "")?)
}

impl Journal for Disk {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.0.start()
    }

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        std::thread::sleep(self.1);
        if self.2.exists() {
            return Err(JournalError("the disk is broken".into()));
        }
        STORES.fetch_add(1, Ordering::Relaxed);
        self.0.commit_noted(batch, notes)
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.0.notes()
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.0.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.0.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.0.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.0.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.0.forks()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.0.set_aside()
    }
}

/// Opens node `number` on the journal in `folder`.
pub async fn station(folder: &Path, number: u8, port: u16, options: Options) -> Outcome<Station> {
    let endpoint = endpoint(number, port).await?;
    let handle = start(endpoint.clone(), folder, number, options).await?;
    let router = Router::builder(endpoint)
        .accept(ALPN, handle.clone())
        .spawn();
    Ok(Station {
        number,
        handle,
        router,
    })
}

pub async fn start(
    endpoint: Endpoint,
    folder: &Path,
    number: u8,
    options: Options,
) -> Outcome<Handle> {
    let open = opening(folder, number);
    Ok(match Driver::of(number) {
        Driver::Own => Peering::start(endpoint, options, open).await?,
        Driver::Caller => stepped(endpoint, options, open).await?.0,
    })
}

/// Opens node `number` on the journal in `folder`, with what the tests ask it.
pub fn opening(
    folder: &Path,
    number: u8,
) -> impl FnOnce(myko_peer::Options, [u8; 16]) -> Result<TestHub, JournalError> + Send + 'static {
    let path = folder.join(format!("node-{number}.redb"));
    move |options, run| {
        let journal = RedbJournal::open(&path, myko_journal_redb::Options::default())
            .map_err(|error| myko_journal::JournalError(error.to_string()))?;
        let millis = std::fs::read_to_string(path.with_file_name(SLOW_DISK));
        let millis = millis.ok().and_then(|text| text.parse().ok()).unwrap_or(0);
        let broken = path.with_file_name(BROKEN_DISK);
        let journal = Disk(journal, Duration::from_millis(millis), broken);
        let mut hub = Hub::open(
            Identity::first(keys(number)),
            journal,
            Build::opaque().reading("proof-slice-notes", 9),
            Env {
                clock: Box::new(System),
                entropy: Box::new(System),
            },
            options,
            run,
        )?;
        hub.on(
            "test/echo/1",
            Limit::NONE,
            Box::new(|_, _, body: &[u8]| Ok(body.to_vec())),
        );
        // Keeps the node's thread for as many milliseconds as it is told.
        hub.on(
            SLOW,
            Limit::NONE,
            Box::new(|_, _, body: &[u8]| {
                let millis = body.first().copied().unwrap_or(0);
                std::thread::sleep(Duration::from_millis(u64::from(millis)));
                Ok(Vec::new())
            }),
        );
        hub.on(
            BUSY,
            Limit::NONE,
            Box::new(|_, _, body: &[u8]| {
                let micros = <[u8; 2]>::try_from(body).map_or(0, u16::from_be_bytes);
                let (since, most) = (
                    std::time::Instant::now(),
                    Duration::from_micros(micros.into()),
                );
                while since.elapsed() < most {}
                Ok(Vec::new())
            }),
        );
        // Writes an entry under each root.
        hub.on(
            STORE,
            Limit::NONE,
            Box::new(|node, _, _| {
                static COUNT: AtomicU64 = AtomicU64::new(0);
                let number = COUNT.fetch_add(1, Ordering::Relaxed);
                for root in node.roots()? {
                    if let Ok(draft) = relaxed(&format!("stored {number}"), "title", b"1") {
                        node.write(root, draft).ok();
                    }
                }
                Ok(Vec::new())
            }),
        );
        hub.on(
            kind::VOTE,
            Limit::NONE,
            Box::new(|_, _, body: &[u8]| Ok(body.to_vec())),
        );
        hub.on(
            kind::LIVE,
            Limit::NONE,
            Box::new(|_, _, body: &[u8]| {
                let millis = body.first().copied().unwrap_or(0);
                std::thread::sleep(Duration::from_millis(u64::from(millis)));
                Ok(Vec::new())
            }),
        );
        Ok(hub)
    }
}

/// Which thread runs the loop of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    /// One of its own.
    Own,
    /// One that has more to do, and steps it.
    Caller,
}

impl Driver {
    /// `MYKO_DRIVER` says which. Without it one half of the nodes has the one and
    /// the other half the other.
    fn of(number: u8) -> Self {
        match std::env::var("MYKO_DRIVER").as_deref() {
            Ok("own") => Self::Own,
            Ok("caller") => Self::Caller,
            _ if number.is_multiple_of(2) => Self::Own,
            _ => Self::Caller,
        }
    }
}

type Job = Box<dyn FnOnce(&mut TestHub) + Send>;

/// The work of a thread that has a store too and steps the node beside that. It
/// takes one thing in each round and stores it with what the peers brought.
#[derive(Clone)]
pub struct Store {
    jobs: Arc<Mutex<VecDeque<Job>>>,
    bell: SyncSender<()>,
}

impl Store {
    fn next(&self) -> Option<Job> {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.pop_front()
    }

    fn leave(&self, job: Job) {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.push_back(job);
    }

    /// Runs `work` in a round. Answers once that is over, and how long it took
    /// from now on.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut TestHub) -> T + Send + 'static,
    ) -> Outcome<(T, Duration)> {
        let since = std::time::Instant::now();
        let (sender, given) = tokio::sync::oneshot::channel();
        let job: Job = Box::new(move |hub| drop(sender.send(work(hub))));
        self.leave(job);
        self.bell.try_send(()).ok();
        Ok((given.await?, since.elapsed()))
    }
}

/// Node `number` with a thread that has a store too.
pub async fn with_store(folder: &Path, number: u8, options: Options) -> Outcome<(Station, Store)> {
    let endpoint = endpoint(number, 0).await?;
    let open = opening(folder, number);
    let (handle, store) = stepped(endpoint.clone(), options, open).await?;
    let router = Router::builder(endpoint)
        .accept(ALPN, handle.clone())
        .spawn();
    let station = Station {
        number,
        handle,
        router,
    };
    Ok((station, store))
}

/// Has such a thread run a node.
pub async fn stepped(
    endpoint: Endpoint,
    options: Options,
    open: impl FnOnce(myko_peer::Options, [u8; 16]) -> Result<TestHub, JournalError> + Send + 'static,
) -> Outcome<(Handle, Store)> {
    let (made, handle) = tokio::sync::oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    // When there is one in it already, the thread wakes anyhow.
    let (bell, queue) = sync_channel(1);
    let store = Store {
        jobs: Arc::default(),
        bell: bell.clone(),
    };
    let own = store.clone();
    std::thread::spawn(move || {
        let wake = move || {
            bell.try_send(()).ok();
        };
        let entered = runtime.enter();
        let opened = Peering::stepped(endpoint, options, wake, open);
        drop(entered);
        let mut node = match opened {
            Ok((handle, node)) => {
                made.send(Ok(handle)).ok();
                node
            }
            Err(error) => {
                made.send(Err(error)).ok();
                return;
            }
        };
        loop {
            let job = own.next();
            let rest = node.rest();
            if job.is_none() && !rest.is_zero() {
                queue.recv_timeout(rest).ok();
                continue;
            }
            if node.step(|hub| job.map(|job| job(hub))).is_over {
                return;
            }
        }
    });
    Ok((handle.await??, store))
}

pub fn at(number: u8, port: u16) -> EndpointAddr {
    EndpointAddr::from_parts(
        endpoint_key(number).public(),
        [TransportAddr::Ip(([127, 0, 0, 1], port).into())],
    )
}

impl Station {
    pub fn key(&self) -> PublicKey {
        keys(self.number).public()
    }

    pub fn address(&self) -> Outcome<EndpointAddr> {
        let sockets = self.router.endpoint().bound_sockets();
        let port = sockets.first().ok_or("no socket")?.port();
        Ok(at(self.number, port))
    }

    /// Founds one principal of `count` nodes and a project of it.
    pub async fn found(&self, count: u8) -> Outcome<(Root, Root)> {
        let list = (0..count)
            .map(|number| {
                let key = keys(number).public();
                Member {
                    node: NodeId::of_first_key(&key),
                    key,
                    roles: EVERY_ROLE,
                }
            })
            .collect();
        let founding = FoundPrincipal {
            nodes: NodeList::new(list)?,
            recovery: Vec::new(),
            undo_window: Millis(0),
        };
        let roots = self
            .handle
            .with(move |node| -> Outcome<_> {
                let (owner, _) = node.found_principal(founding)?;
                let (project, _) = node.found_thing(owner, note())?;
                Ok((Root::Principal(owner), Root::Thing(project)))
            })
            .await??;
        self.want(&<[Root; 2]>::from(roots)).await?;
        Ok(roots)
    }

    pub async fn want(&self, roots: &[Root]) -> Outcome {
        for root in roots.iter().copied() {
            self.handle
                .with(move |node| node.want(root, [Part::All]))
                .await??;
        }
        Ok(())
    }

    pub async fn write(&self, root: Root, id: &str, value: &[u8]) -> Outcome {
        let draft = relaxed(id, "title", value).map_err(|error| error.to_string())?;
        self.handle
            .with(move |node| node.write_seen(root, draft))
            .await??;
        Ok(())
    }

    /// How many entities the node lists, how many gaps it knows of, and a
    /// hash of everything it shows.
    pub async fn answers(&self, root: Root) -> Outcome<(usize, usize, String)> {
        Ok(self.handle.with(move |node| answers(node, root)).await??)
    }

    pub async fn stop(self) -> Outcome {
        self.router.shutdown().await?;
        Ok(())
    }
}

pub fn answers(
    node: &TestNode,
    root: Root,
) -> Result<(usize, usize, String), myko_journal::JournalError> {
    let mut hasher = blake3::Hasher::new();
    let mut listed = node.list(root, &Part::All)?.value;
    listed.sort();
    for (ty, subject) in &listed {
        let shown = node.shown(root, ty, subject, "title").value;
        hasher.update(format!("{subject:?} {shown:?}\n").as_bytes());
    }
    hasher.update(&node.newest_digest(&root)?);
    Ok((
        listed.len(),
        node.gaps(&root, &Part::All)?.len(),
        hasher.finalize().to_string(),
    ))
}

/// Asks again and again until `check` holds. Fails after `most`.
pub async fn until<F: Future<Output = Outcome<bool>>>(
    what: &str,
    most: Duration,
    mut check: impl FnMut() -> F,
) -> Outcome<Duration> {
    let started = std::time::Instant::now();
    loop {
        if check().await? {
            return Ok(started.elapsed());
        }
        if started.elapsed() > most {
            return Err(format!("not within {most:?}: {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub async fn same<const N: usize>(
    stations: [&Station; N],
    root: Root,
    listed: usize,
) -> Outcome<bool> {
    let mut hashes = Vec::new();
    for station in stations {
        let (count, gaps, hash) = station.answers(root).await?;
        if count != listed || gaps != 0 {
            return Ok(false);
        }
        hashes.push(hash);
    }
    hashes.dedup();
    Ok(hashes.len() == 1)
}

/// What a stranger does with a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// It says nothing.
    Silent,
    /// It proves a key that is named nowhere.
    Guest,
    /// It sends a proof that is none.
    Forged,
}

/// An endpoint with a key of its own that a test plays by hand.
#[derive(Clone)]
pub struct Stranger {
    pub endpoint: Endpoint,
    number: u32,
}

/// A connection that was opened by hand. Dropping it closes it.
pub struct Opened {
    pub connection: iroh::endpoint::Connection,
    pub send: iroh::endpoint::SendStream,
    pub receive: iroh::endpoint::RecvStream,
    /// The channels that are not read. Dropping one ends the connection.
    pub others: Vec<iroh::endpoint::RecvStream>,
    /// Kept for as long as the connection, when nobody else does.
    pub endpoint: Option<Endpoint>,
}

impl Stranger {
    pub async fn new(number: u32) -> Outcome<Self> {
        let mut seed = [77; 32];
        for (into, from) in seed.iter_mut().zip(number.to_be_bytes()) {
            *into = from;
        }
        Self::with_key(number, SecretKey::from_bytes(&seed)).await
    }

    pub async fn with_key(number: u32, key: SecretKey) -> Outcome<Self> {
        let endpoint = endpoint_of(key, 0).await?;
        Ok(Self { endpoint, number })
    }

    fn keys(&self) -> Keypair {
        let mut seed = [78; 32];
        for (into, from) in seed.iter_mut().zip(self.number.to_be_bytes()) {
            *into = from;
        }
        Keypair::from_seed(&seed)
    }

    /// What `keys` proves itself with to `to` on `connection`.
    pub fn proof(
        &self,
        connection: &iroh::endpoint::Connection,
        to: &EndpointAddr,
        keys: &Keypair,
    ) -> Outcome<myko_peer::Hello> {
        const LABEL: &[u8] = b"myko/peer/binding/1";
        let mut secret = [0; 32];
        connection
            .export_keying_material(&mut secret, LABEL, b"")
            .map_err(|_| "no secret")?;
        let mut hasher = blake3::Hasher::new();
        hasher
            .update(b"myko/peer/binding/1\n")
            .update(&secret)
            .update(self.endpoint.id().as_bytes())
            .update(to.id.as_bytes());
        let binding = *hasher.finalize().as_bytes();
        let (key, run) = (keys.public(), [1; 16]);
        let message =
            myko_peer::Hello::signing_bytes(myko_peer::End::Dialer, &binding, &key, &run, None);
        Ok(myko_peer::Hello {
            key,
            run,
            lost: None,
            signature: keys.sign(&message),
        })
    }

    pub async fn open(&self, to: &EndpointAddr) -> Outcome<Opened> {
        let connection = self.endpoint.connect(to.clone(), ALPN).await?;
        let (send, receive) = connection.open_bi().await?;
        Ok(Opened {
            connection,
            send,
            receive,
            others: Vec::new(),
            endpoint: None,
        })
    }

    /// Connects, does one thing and waits until it is cut off.
    pub async fn come(&self, to: EndpointAddr, way: Way) -> Outcome {
        let mut opened = self.open(&to).await?;
        if way != Way::Silent {
            let mut hello = self.proof(&opened.connection, &to, &self.keys())?;
            if way == Way::Forged {
                hello.run = [2; 16];
            }
            opened.send(&myko_peer::Frame::Hello(hello)).await?;
        }
        opened.connection.closed().await;
        Ok(())
    }
}

/// All of a connection but the first stream, which another task has.
type Rest = (
    iroh::endpoint::Connection,
    iroh::endpoint::RecvStream,
    Vec<iroh::endpoint::RecvStream>,
    Option<Endpoint>,
);

impl Opened {
    pub fn split(self) -> (iroh::endpoint::SendStream, Rest) {
        let rest = (self.connection, self.receive, self.others, self.endpoint);
        (self.send, rest)
    }

    pub async fn send(&mut self, frame: &myko_peer::Frame) -> Outcome {
        let bytes = frame.encode();
        let length = u32::try_from(bytes.len())?.to_be_bytes();
        self.send.write_all(&length).await?;
        self.send.write_all(&bytes).await?;
        Ok(())
    }

    /// Says what this end takes, and has [`Opened::hear`] read what comes on
    /// [`Channel::Live`] from now on.
    pub async fn take_channels(&mut self) -> Outcome {
        let terms = myko_peer::Terms {
            frame_bytes: 1 << 20,
            whole_bytes: 1 << 20,
            reply_bytes: 1 << 20,
            asks: 8,
            answer_ms: 0,
            kinds: vec!["test/echo/1".into()],
        };
        self.send(&myko_peer::Frame::Terms(terms)).await?;
        for _ in 0..3 {
            let mut stream = self.connection.accept_uni().await?;
            let mut number = [0];
            stream.read_exact(&mut number).await?;
            if number == [Channel::Live.number()] {
                std::mem::swap(&mut self.receive, &mut stream);
            }
            self.others.push(stream);
        }
        Ok(())
    }

    pub async fn hear(&mut self) -> Outcome<myko_peer::Frame> {
        let mut length = [0; 4];
        self.receive.read_exact(&mut length).await?;
        let mut bytes = vec![0; usize::try_from(u32::from_be_bytes(length))?];
        self.receive.read_exact(&mut bytes).await?;
        Ok(myko_peer::Frame::decode(&bytes)?)
    }
}

/// From now on an endpoint of this process hears only what comes from these
/// ports. Two endpoints tell each other their addresses, so without this they
/// find a way past a proxy that delays or cuts what is between them.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub fn hear_only(endpoint: &Endpoint, ports: &[u16]) -> Outcome {
    use std::os::fd::BorrowedFd;
    // What a filter of the kernel is made of: load two bytes, go on past so
    // many steps when they are equal, and answer how many bytes to keep.
    const LOAD: u16 = 0x28;
    const IS_EQUAL: u16 = 0x15;
    const ANSWER: u16 = 0x06;
    let mut steps = vec![socket2::SockFilter::new(LOAD, 0, 0, 0)];
    for port in ports {
        // The first two bytes of a datagram are the port it comes from.
        steps.push(socket2::SockFilter::new(IS_EQUAL, 0, 1, u32::from(*port)));
        steps.push(socket2::SockFilter::new(ANSWER, 0, 0, u32::MAX));
    }
    steps.push(socket2::SockFilter::new(ANSWER, 0, 0, 0));
    let own = endpoint.bound_sockets();
    let mut found = false;
    for file in std::fs::read_dir("/proc/self/fd")? {
        let number = file?.file_name().to_string_lossy().parse()?;
        // SAFETY: it is used only while this process, which holds the
        // endpoint, keeps the socket. Any other file answers with an error.
        let socket = unsafe { BorrowedFd::borrow_raw(number) };
        let socket = socket2::SockRef::from(&socket);
        let address = socket
            .local_addr()
            .ok()
            .and_then(|address| address.as_socket());
        let is_udp = socket
            .r#type()
            .is_ok_and(|kind| kind == socket2::Type::DGRAM);
        if is_udp && address.is_some_and(|address| own.contains(&address)) {
            socket.attach_filter(&steps)?;
            found = true;
        }
    }
    if !found {
        return Err("the socket of the endpoint was not found".into());
    }
    Ok(())
}

/// What a line between two nodes does to the datagrams on it, each way.
#[derive(Debug, Clone, Copy, Default)]
pub struct Line {
    pub lag: Duration,
    /// Bytes in a second. 0 is as many as come.
    pub rate: u64,
    /// How many of a hundred are lost.
    pub loss: u64,
    /// How many bytes wait for the line before it drops more. 0 is all.
    pub queue: u64,
}

/// One way of a [`Line`].
struct OneWay {
    line: Line,
    /// When the line has passed all that came so far.
    free: tokio::time::Instant,
    dice: u64,
}

impl OneWay {
    fn new(line: Line) -> Self {
        Self {
            line,
            free: tokio::time::Instant::now(),
            dice: 7,
        }
    }

    /// When a datagram that comes now is through. `None` when it is lost.
    fn due(&mut self, size: usize) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        self.dice = self
            .dice
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        if (self.dice >> 33).checked_rem(100)? < self.line.loss {
            return None;
        }
        let nanos = |bytes: u64| {
            let nanos = bytes.saturating_mul(1_000_000_000);
            Duration::from_nanos(nanos.checked_div(self.line.rate).unwrap_or(0))
        };
        let waits = self.free.saturating_duration_since(now);
        if self.line.queue > 0 && waits > nanos(self.line.queue) {
            return None;
        }
        self.free = self
            .free
            .max(now)
            .checked_add(nanos(u64::try_from(size).ok()?))?;
        self.free.checked_add(self.line.lag)
    }
}

/// Passes datagrams between an endpoint and those that dial it, over a
/// [`Line`]. Ends when it is dropped.
pub struct Lag {
    pub port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Lag {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Reads datagrams of one socket and hands each on when it is due.
async fn delay(
    from: std::sync::Arc<tokio::net::UdpSocket>,
    line: Line,
    to: tokio::sync::mpsc::UnboundedSender<(tokio::time::Instant, SocketAddr, Vec<u8>)>,
) {
    let mut bytes = vec![0; 65536];
    let mut way = OneWay::new(line);
    while let Ok((size, client)) = from.recv_from(&mut bytes).await {
        let datagram = bytes.get(..size).unwrap_or_default().to_vec();
        let Some(due) = way.due(size) else {
            continue;
        };
        if to.send((due, client, datagram)).is_err() {
            return;
        }
    }
}

impl Lag {
    pub async fn new(target: u16, lag: Duration) -> Outcome<Self> {
        let line = Line {
            lag,
            ..Line::default()
        };
        Self::over(target, line).await
    }

    pub async fn over(target: u16, line: Line) -> Outcome<Self> {
        use std::sync::Arc;
        let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await?);
        let port = front.local_addr()?.port();
        let task = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            let (send, mut forth) = tokio::sync::mpsc::unbounded_channel();
            tasks.spawn(delay(Arc::clone(&front), line, send));
            let mut backs: BTreeMap<SocketAddr, Arc<tokio::net::UdpSocket>> = BTreeMap::new();
            while let Some((due, client, datagram)) = forth.recv().await {
                tokio::time::sleep_until(due).await;
                let known = backs.get(&client).map(Arc::clone);
                let back = if let Some(back) = known {
                    back
                } else {
                    let Ok(back) = tokio::net::UdpSocket::bind("127.0.0.1:0").await else {
                        return;
                    };
                    let back = Arc::new(back);
                    let (send, mut coming) = tokio::sync::mpsc::unbounded_channel();
                    tasks.spawn(delay(Arc::clone(&back), line, send));
                    let front = Arc::clone(&front);
                    tasks.spawn(async move {
                        while let Some((due, _, datagram)) = coming.recv().await {
                            tokio::time::sleep_until(due).await;
                            front.send_to(&datagram, client).await.ok();
                        }
                    });
                    backs.insert(client, Arc::clone(&back));
                    back
                };
                back.send_to(&datagram, ("127.0.0.1", target)).await.ok();
            }
        });
        Ok(Self { port, task })
    }
}

impl Stranger {
    /// Proves a key that is named nowhere, and asks without end for what
    /// keeps the node's thread `millis` each time. Answers how many asks
    /// were answered when it is cut off.
    pub async fn pester(&self, to: EndpointAddr, millis: u8, count: &AtomicU64) -> Outcome {
        self.pester_with(to, SLOW, millis, count).await
    }

    pub async fn pester_with(
        &self,
        to: EndpointAddr,
        kind: &str,
        millis: u8,
        count: &AtomicU64,
    ) -> Outcome {
        let mut opened = self.open(&to).await?;
        let hello = self.proof(&opened.connection, &to, &self.keys())?;
        opened.send(&myko_peer::Frame::Hello(hello)).await?;
        opened.take_channels().await?;
        let ask = |id| myko_peer::Frame::Ask {
            id,
            kind: kind.into(),
            body: vec![millis],
        };
        for id in 0..4 {
            opened.send(&ask(id)).await?;
        }
        for id in 4.. {
            while !matches!(opened.hear().await?, myko_peer::Frame::Answer { .. }) {}
            count.fetch_add(1, Ordering::Relaxed);
            opened.send(&ask(id)).await?;
        }
        Ok(())
    }
}
