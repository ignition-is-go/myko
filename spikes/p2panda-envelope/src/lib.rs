//! Spike: our entry on top of the p2panda-core header, and catch-up of one
//! log with p2panda-sync's `LogSync`.
//!
//! Layout of one entry:
//! - p2panda header: version, verifying key, signature, payload size,
//!   payload hash, seq num, backlink, and one extension, the opaque chain id.
//! - p2panda body: our fields (salt, node id, type, subject, change), padded
//!   to a size bucket. The header signs the body through its payload hash.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use futures_channel::mpsc as fmpsc;
use futures_util::{SinkExt, StreamExt, stream};
use p2panda_core::logs::Logs;
use p2panda_core::{AnyOperation, Body, Hash, Header, SeqNum, SigningKey, VerifyingKey};
use p2panda_store::logs::{LogEntry, LogStore, LogStream};
use p2panda_sync::protocols::{LogSync, LogSyncEvent, LogSyncMessage, LogSyncMetrics};
use p2panda_sync::traits::Protocol;
use serde::{Deserialize, Serialize};

/// Opaque id of one chain. It carries nothing about the subject or type.
pub type ChainId = [u8; 32];

/// The only header extension. Everything else rides in the body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ext {
    pub chain: ChainId,
}

/// Body size bucket. Every body is padded to a multiple of this, so the
/// header's payload size reveals only the bucket.
pub const BUCKET: usize = 512;

/// Our entry fields, carried in the body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub salt: [u8; 16],
    pub node_id: [u8; 32],
    pub type_name: String,
    pub subject: Vec<u8>,
    pub change: Vec<u8>,
}

impl Entry {
    pub fn new(node_id: [u8; 32], type_name: &str, subject: &[u8], change: &[u8]) -> Self {
        Self {
            salt: rand::random(),
            node_id,
            type_name: type_name.to_owned(),
            subject: subject.to_vec(),
            change: change.to_vec(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(BUCKET);
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&self.node_id);
        put(&mut out, self.type_name.as_bytes());
        put(&mut out, &self.subject);
        put(&mut out, &self.change);
        let padded = out.len().div_ceil(BUCKET) * BUCKET;
        out.resize(padded, 0);
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let salt = bytes.get(..16)?.try_into().ok()?;
        let node_id = bytes.get(16..48)?.try_into().ok()?;
        let mut at = 48;
        let type_name = String::from_utf8(take(bytes, &mut at)?.to_vec()).ok()?;
        let subject = take(bytes, &mut at)?.to_vec();
        let change = take(bytes, &mut at)?.to_vec();
        Some(Self { salt, node_id, type_name, subject, change })
    }
}

fn put(out: &mut Vec<u8>, field: &[u8]) {
    out.extend_from_slice(&(field.len() as u32).to_le_bytes());
    out.extend_from_slice(field);
}

fn take<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    let len = u32::from_le_bytes(bytes.get(*at..*at + 4)?.try_into().ok()?) as usize;
    let field = bytes.get(*at + 4..*at + 4 + len)?;
    *at += 4 + len;
    Some(field)
}

/// A writer: one signing key, one node id. Chains are per key and chain id.
pub struct Writer {
    pub key: SigningKey,
    pub node_id: [u8; 32],
    heads: BTreeMap<ChainId, (SeqNum, Hash)>,
}

impl Writer {
    pub fn new(node_id: [u8; 32]) -> Self {
        Self { key: SigningKey::generate(), node_id, heads: BTreeMap::new() }
    }

    /// Replace the signing key. The node id stays. The new key starts new chains.
    pub fn replace_key(&mut self) {
        self.key = SigningKey::generate();
        self.heads.clear();
    }

    pub fn write(&mut self, chain: ChainId, entry: &Entry) -> AnyOperation {
        let body = Body::from_bytes(entry.encode());
        let (seq, back) = match self.heads.get(&chain) {
            Some((s, h)) => (s + 1, Some(*h)),
            None => (0, None),
        };
        let op = sign(&self.key, chain, seq, back, &body);
        self.heads.insert(chain, (seq, op.hash));
        op
    }
}

/// Sign one operation at an explicit position. Used to forge forks in tests.
pub fn sign(key: &SigningKey, chain: ChainId, seq: SeqNum, back: Option<Hash>, body: &Body) -> AnyOperation {
    let header: Header<Ext> = Header::builder()
        .body(body.as_bytes())
        .seq_num(seq)
        .backlink(back)
        .build(key, Ext { chain });
    AnyOperation { hash: header.hash(), header: header.into(), body: Some(body.clone()) }
}

/// Decode header bytes and body bytes received from a peer, verifying the
/// signature (inside `AnyHeader::decode`) and the body hash and size.
pub fn verify_raw(header: &[u8], body: Option<&[u8]>) -> Result<(Header<Ext>, Option<Entry>), String> {
    let h = Header::<Ext>::decode(header).map_err(|e| e.to_string())?;
    let entry = match body {
        None => None,
        Some(b) => {
            let body = Body::from_bytes(b);
            if h.payload_hash != Some(body.hash()) || h.payload_size != body.size() {
                return Err("payload mismatch".into());
            }
            Some(Entry::decode(b).ok_or("bad body")?)
        }
    };
    Ok((h, entry))
}

#[derive(Clone, Debug)]
pub struct Stored {
    pub op: AnyOperation,
}

/// What ingest found.
#[derive(Debug, PartialEq, Eq)]
pub enum Ingest {
    New,
    Duplicate,
    BodyFilled,
    Fork,
    Rejected(String),
}

/// Audit of one chain from its headers alone.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Audit {
    pub height: Option<SeqNum>,
    pub withheld: Vec<SeqNum>,
    pub lost: Vec<SeqNum>,
    pub broken_links: Vec<SeqNum>,
    pub forks: Vec<SeqNum>,
}

type Key = (VerifyingKey, ChainId);

#[derive(Default)]
struct Inner {
    logs: BTreeMap<Key, BTreeMap<SeqNum, Vec<Stored>>>,
    frozen: BTreeSet<VerifyingKey>,
}

/// In-memory store standing in for redb. A view shares the data and adds a
/// per-peer filter: entries whose hash is in `withheld` are served as header only.
#[derive(Clone, Default)]
pub struct MemStore {
    inner: Arc<Mutex<Inner>>,
    withheld: Arc<Mutex<HashSet<Hash>>>,
    /// Report the height of the contiguous run of entries we hold with bodies,
    /// not the highest header. Lets a widened peer ask again for withheld bodies.
    pub body_height: bool,
}

impl MemStore {
    pub fn view(&self, withheld: HashSet<Hash>) -> Self {
        Self { inner: self.inner.clone(), withheld: Arc::new(Mutex::new(withheld)), body_height: false }
    }

    pub fn set_withheld(&self, w: HashSet<Hash>) {
        *self.withheld.lock().unwrap() = w;
    }

    pub fn is_frozen(&self, k: &VerifyingKey) -> bool {
        self.inner.lock().unwrap().frozen.contains(k)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().logs.values().map(|l| l.values().map(Vec::len).sum::<usize>()).sum()
    }

    pub fn ingest(&self, op: AnyOperation) -> Ingest {
        if let Some(body) = &op.body
            && (op.header.payload_hash != Some(body.hash()) || op.header.payload_size != body.size())
        {
            return Ingest::Rejected("payload mismatch".into());
        }
        let chain = match Header::<Ext>::try_from(op.header.clone()) {
            Ok(h) => h.extensions.chain,
            Err(e) => return Ingest::Rejected(e.to_string()),
        };
        let author = op.header.verifying_key;
        let mut inner = self.inner.lock().unwrap();
        let slot = inner.logs.entry((author, chain)).or_default().entry(op.header.seq_num).or_default();
        if let Some(existing) = slot.iter_mut().find(|s| s.op.hash == op.hash) {
            if existing.op.body.is_none() && op.body.is_some() {
                existing.op.body = op.body;
                return Ingest::BodyFilled;
            }
            return Ingest::Duplicate;
        }
        let forked = !slot.is_empty();
        slot.push(Stored { op });
        if forked {
            inner.frozen.insert(author);
            Ingest::Fork
        } else {
            Ingest::New
        }
    }

    pub fn audit(&self, author: &VerifyingKey, chain: &ChainId) -> Audit {
        let inner = self.inner.lock().unwrap();
        let mut a = Audit::default();
        let Some(log) = inner.logs.get(&(*author, *chain)) else { return a };
        let max = *log.keys().next_back().unwrap();
        a.height = Some(max);
        let mut prev: Option<&Vec<Stored>> = None;
        for seq in 0..=max {
            match log.get(&seq) {
                None => {
                    a.lost.push(seq);
                    prev = None;
                }
                Some(here) => {
                    if here.len() > 1 {
                        a.forks.push(seq);
                    }
                    if here.iter().any(|s| s.op.body.is_none()) {
                        a.withheld.push(seq);
                    }
                    if let Some(p) = prev {
                        let linked = here.iter().all(|s| p.iter().any(|q| s.op.header.backlink == Some(q.op.hash)));
                        if !linked {
                            a.broken_links.push(seq);
                        }
                    }
                    prev = Some(here);
                }
            }
        }
        a
    }

    pub fn get(&self, author: &VerifyingKey, chain: &ChainId, seq: SeqNum) -> Vec<AnyOperation> {
        let inner = self.inner.lock().unwrap();
        inner.logs.get(&(*author, *chain)).and_then(|l| l.get(&seq)).map(|v| v.iter().map(|s| s.op.clone()).collect()).unwrap_or_default()
    }

    fn served(&self, s: &Stored) -> AnyOperation {
        let mut op = s.op.clone();
        if self.withheld.lock().unwrap().contains(&op.hash) {
            op.body = None;
        }
        op
    }

    fn range(&self, author: &VerifyingKey, chain: &ChainId, after: Option<SeqNum>, until: Option<SeqNum>) -> Vec<AnyOperation> {
        let inner = self.inner.lock().unwrap();
        let Some(log) = inner.logs.get(&(*author, *chain)) else { return vec![] };
        log.iter()
            .filter(|(s, _)| after.is_none_or(|a| **s > a) && until.is_none_or(|u| **s <= u))
            .flat_map(|(_, v)| v.iter().map(|s| self.served(s)))
            .collect()
    }
}

impl LogStore<AnyOperation, VerifyingKey, ChainId, SeqNum, Hash> for MemStore {
    type Error = Infallible;

    async fn get_latest_entry_tx(&self, author: &VerifyingKey, log_id: &ChainId) -> Result<Option<AnyOperation>, Infallible> {
        Ok(self.range(author, log_id, None, None).pop())
    }

    async fn get_log_heights(&self, author: &VerifyingKey, logs: &[ChainId]) -> Result<Option<BTreeMap<ChainId, SeqNum>>, Infallible> {
        let inner = self.inner.lock().unwrap();
        let mut out = BTreeMap::new();
        for chain in logs {
            let Some(log) = inner.logs.get(&(*author, *chain)) else { continue };
            let h = if self.body_height {
                let mut h = None;
                for seq in 0.. {
                    match log.get(&seq) {
                        Some(v) if v.iter().all(|s| s.op.body.is_some()) => h = Some(seq),
                        _ => break,
                    }
                }
                h
            } else {
                log.keys().next_back().copied()
            };
            if let Some(h) = h {
                out.insert(*chain, h);
            }
        }
        Ok((!out.is_empty()).then_some(out))
    }

    async fn get_log_size(&self, author: &VerifyingKey, log_id: &ChainId, after: Option<SeqNum>, until: Option<SeqNum>) -> Result<Option<(u32, u32)>, Infallible> {
        let ops = self.range(author, log_id, after, until);
        if ops.is_empty() {
            return Ok(None);
        }
        let bytes = ops.iter().map(|o| o.header.size() + o.body.as_ref().map_or(0, |b| b.size())).sum();
        Ok(Some((ops.len() as u32, bytes)))
    }

    fn log_entries(&self, author: &VerifyingKey, log_id: &ChainId, after: Option<SeqNum>, until: Option<SeqNum>) -> Result<LogStream<AnyOperation, ChainId, Infallible>, Infallible> {
        let chain = *log_id;
        let items: Vec<_> = self
            .range(author, log_id, after, until)
            .into_iter()
            .map(|op| Ok(LogEntry { bytes: op.header.encode(), log_id: chain, entry: op }))
            .collect();
        Ok(Box::pin(stream::iter(items)))
    }

    async fn prune_entries_tx(&self, author: &VerifyingKey, log_id: &ChainId, until: &SeqNum) -> Result<u64, Infallible> {
        let mut inner = self.inner.lock().unwrap();
        let Some(log) = inner.logs.get_mut(&(*author, *log_id)) else { return Ok(0) };
        let before = log.len();
        log.retain(|s, _| s >= until);
        Ok((before - log.len()) as u64)
    }
}

/// Event type for `LogSync`.
#[derive(Debug)]
pub struct Evt(pub LogSyncEvent<Ext>);

impl From<LogSyncEvent<Ext>> for Evt {
    fn from(e: LogSyncEvent<Ext>) -> Self {
        Self(e)
    }
}

pub type Msg = LogSyncMessage<ChainId>;

/// Run one LogSync session over a message sink and stream. Received
/// operations are ingested into `ingest_into`. Returns metrics and ingest results.
pub async fn run_session<Si, St>(
    serve_from: MemStore,
    ingest_into: MemStore,
    logs: Logs<VerifyingKey, ChainId>,
    mut sink: Si,
    mut stream: St,
) -> anyhow::Result<(LogSyncMetrics, Vec<Ingest>)>
where
    Si: futures_util::Sink<Msg, Error: std::fmt::Debug> + Unpin,
    St: futures_util::Stream<Item = Result<Msg, String>> + Unpin,
{
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Evt>(1024);
    let drain = tokio::spawn(async move {
        let mut results = vec![];
        while let Some(Evt(e)) = rx.recv().await {
            if let LogSyncEvent::OperationReceived { operation, .. } = e {
                results.push(ingest_into.ingest(AnyOperation::from(*operation)));
            }
        }
        results
    });
    let session: LogSync<ChainId, Ext, MemStore, Evt> = LogSync::new(serve_from, logs, tx);
    let (_dedup, metrics) = session.run(&mut sink, &mut stream).await.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let results = drain.await?;
    Ok((metrics, results))
}

/// Sync two stores in-process over channels. `a_serves` and `b_serves` are
/// the views each side serves from (they may withhold bodies).
pub async fn sync_in_process(
    a_serves: MemStore,
    a_store: MemStore,
    b_serves: MemStore,
    b_store: MemStore,
    logs: Logs<VerifyingKey, ChainId>,
) -> anyhow::Result<((LogSyncMetrics, Vec<Ingest>), (LogSyncMetrics, Vec<Ingest>))> {
    let (a_tx, b_rx) = fmpsc::channel::<Msg>(1024);
    let (b_tx, a_rx) = fmpsc::channel::<Msg>(1024);
    let a = run_session(a_serves, a_store, logs.clone(), a_tx, a_rx.map(Ok));
    let b = run_session(b_serves, b_store, logs, b_tx, b_rx.map(Ok));
    let (a, b) = tokio::join!(a, b);
    Ok((a?, b?))
}

/// Length-prefixed postcard framing of sync messages over any byte stream.
pub async fn send_frame<W: tokio::io::AsyncWrite + Unpin>(w: &mut W, m: &Msg) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let bytes = postcard::to_stdvec(m)?;
    w.write_all(&(bytes.len() as u32).to_le_bytes()).await?;
    w.write_all(&bytes).await?;
    Ok(())
}

pub async fn recv_frame<R: tokio::io::AsyncRead + Unpin>(r: &mut R) -> anyhow::Result<Option<Msg>> {
    use tokio::io::AsyncReadExt;
    let mut len = [0u8; 4];
    if r.read_exact(&mut len).await.is_err() {
        return Ok(None);
    }
    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
    r.read_exact(&mut buf).await?;
    Ok(Some(postcard::from_bytes(&buf)?))
}

/// Bridge a byte stream pair to the sink/stream `LogSync` wants.
pub fn bridge<R, W>(mut r: R, mut w: W) -> (fmpsc::Sender<Msg>, fmpsc::Receiver<Result<Msg, String>>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = fmpsc::channel::<Msg>(1024);
    let (mut in_tx, in_rx) = fmpsc::channel::<Result<Msg, String>>(1024);
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        while let Some(m) = out_rx.next().await {
            if send_frame(&mut w, &m).await.is_err() {
                break;
            }
        }
        let _ = w.shutdown().await;
    });
    tokio::spawn(async move {
        while let Ok(Some(m)) = recv_frame(&mut r).await {
            if in_tx.send(Ok(m)).await.is_err() {
                break;
            }
        }
    });
    (out_tx, in_rx)
}

/// Test helpers.
pub fn chain_id(n: u8) -> ChainId {
    let mut c = [0u8; 32];
    c[0] = n;
    c
}

pub fn change_300() -> Vec<u8> {
    (0..300u32).map(|i| (i * 7 % 251) as u8).collect()
}
