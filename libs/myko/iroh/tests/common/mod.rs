//! Nodes on real endpoints on this machine, each with a journal on disk. No
//! relay, no lookup, no port mapping.

#![allow(dead_code, clippy::panic)]

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use iroh::{
    Endpoint, EndpointAddr, RelayMode, SecretKey, TransportAddr,
    endpoint::{PortmapperConfig, presets},
    protocol::Router,
};
use myko_entry::{
    FoundPrincipal, Keypair, Member, Millis, NodeId, NodeList, Part, PublicKey, Root, Signer as _,
    WallTime,
};
use myko_iroh::{ALPN, Options, Peering};
use myko_journal_redb::RedbJournal;
use myko_node::{Build, Clock, Entropy, Env, Identity, Node};
use myko_peer::{Held, Hub, Limit};
use myko_proof_slice::{EVERY_ROLE, note, relaxed};

pub type Failure = Box<dyn std::error::Error + Send + Sync>;
pub type Outcome<T = ()> = Result<T, Failure>;
pub type Handle = Peering<RedbJournal, Keypair>;
pub type TestNode = Node<Held<RedbJournal>, Keypair>;

pub const SLOW: &str = "test/slow/1";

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

pub async fn endpoint(number: u8, port: u16) -> Outcome<Endpoint> {
    endpoint_of(endpoint_key(number), port).await
}

/// An endpoint on this machine that talks to no relay and no lookup.
pub async fn endpoint_of(key: SecretKey, port: u16) -> Outcome<Endpoint> {
    Ok(Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .transport_config(Options::default().transport().build())
        .relay_mode(RelayMode::Disabled)
        .portmapper_config(PortmapperConfig::Disabled)
        .clear_ip_transports()
        .bind_addr(format!("127.0.0.1:{port}"))?
        .bind()
        .await?)
}

pub struct Station {
    pub number: u8,
    pub handle: Handle,
    pub router: Router,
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
    let path = folder.join(format!("node-{number}.redb"));
    Ok(Peering::start(endpoint, options, move |options, run| {
        let journal = RedbJournal::open(&path, myko_journal_redb::Options::default())
            .map_err(|error| myko_journal::JournalError(error.to_string()))?;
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
        Ok(hub)
    })
    .await?)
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
    hasher.update(&node.newest(&root)?);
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

impl Way {
    pub fn parse(text: &str) -> Outcome<Self> {
        match text {
            "silent" => Ok(Self::Silent),
            "guest" => Ok(Self::Guest),
            "forged" => Ok(Self::Forged),
            _ => Err("no such way".into()),
        }
    }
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

impl Opened {
    pub async fn send(&mut self, frame: &myko_peer::Frame) -> Outcome {
        let bytes = frame.encode();
        let length = u32::try_from(bytes.len())?.to_be_bytes();
        self.send.write_all(&length).await?;
        self.send.write_all(&bytes).await?;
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

/// Passes datagrams between an endpoint and those that dial it, each `lag`
/// late. Ends when it is dropped.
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
    lag: Duration,
    to: tokio::sync::mpsc::UnboundedSender<(tokio::time::Instant, SocketAddr, Vec<u8>)>,
) {
    let mut bytes = vec![0; 65536];
    while let Ok((size, client)) = from.recv_from(&mut bytes).await {
        let datagram = bytes.get(..size).unwrap_or_default().to_vec();
        let Some(due) = tokio::time::Instant::now().checked_add(lag) else {
            return;
        };
        if to.send((due, client, datagram)).is_err() {
            return;
        }
    }
}

impl Lag {
    pub async fn new(target: u16, lag: Duration) -> Outcome<Self> {
        use std::sync::Arc;
        let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await?);
        let port = front.local_addr()?.port();
        let task = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            let (send, mut forth) = tokio::sync::mpsc::unbounded_channel();
            tasks.spawn(delay(Arc::clone(&front), lag, send));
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
                    tasks.spawn(delay(Arc::clone(&back), lag, send));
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
        let mut opened = self.open(&to).await?;
        let hello = self.proof(&opened.connection, &to, &self.keys())?;
        opened.send(&myko_peer::Frame::Hello(hello)).await?;
        let ask = |id| myko_peer::Frame::Ask {
            id,
            kind: SLOW.into(),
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
