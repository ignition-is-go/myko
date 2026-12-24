//! Nodes on real endpoints on this machine, each with a journal on disk. No
//! relay, no lookup, no port mapping.

#![allow(dead_code, clippy::panic)]

use std::{
    path::{Path, PathBuf},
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
use myko_peer::{Held, Hub};
use myko_proof_slice::{EVERY_ROLE, note, relaxed};

pub type Failure = Box<dyn std::error::Error + Send + Sync>;
pub type Outcome<T = ()> = Result<T, Failure>;
pub type Handle = Peering<RedbJournal, Keypair>;
pub type TestNode = Node<Held<RedbJournal>, Keypair>;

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
    Ok(Endpoint::builder(presets::Minimal)
        .secret_key(endpoint_key(number))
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
            Box::new(|_, _, body: &[u8]| Ok(body.to_vec())),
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
        Ok(self.handle.with(move |node| answers(node, root)).await?)
    }

    pub async fn stop(self) -> Outcome {
        self.router.shutdown().await?;
        Ok(())
    }
}

pub fn answers(node: &TestNode, root: Root) -> (usize, usize, String) {
    let mut hasher = blake3::Hasher::new();
    let mut listed = node.list(root, &Part::All).value;
    listed.sort();
    for (ty, subject) in &listed {
        let shown = node.shown(root, ty, subject, "title").value;
        hasher.update(format!("{subject:?} {shown:?}\n").as_bytes());
    }
    for (chain, tips) in node.newest(&root) {
        hasher.update(format!("{chain} {tips:?}\n").as_bytes());
    }
    (
        listed.len(),
        node.gaps(&root, &Part::All).len(),
        hasher.finalize().to_string(),
    )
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
