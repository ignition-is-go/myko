//! Bytes an entity field names by their hash, kept in a store this node
//! chooses and fetched from linked nodes that may serve them.
//!
//! The bytes never travel in a command or an entry: a command carries the
//! [`Blob`] value, whose hash is the bytes' key in every store. A node asks a
//! peer for the field of an entity, never for a hash, and the peer serves
//! only a caller with a path to that entity, so knowing a hash grants
//! nothing. What a node keeps follows its keeping role: a node that keeps
//! what it watches fetches every blob its entities name as they arrive, and
//! a screen fetches only what it shows and keeps a bounded cache.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    num::NonZeroU64,
    ops::Range,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh_blobs::{
    Hash,
    api::blobs::Bitfield,
    store::{
        GcConfig, ProtectCb, ProtectOutcome,
        fs::{FsStore, options::Options},
    },
};
pub use myko::blob::{Blob, BlobField, BlobHash};
use myko::entities::node::KeepingRole;
use myko_federation::{
    NodeHandle, PresentedSlip, Walk, WalkAccess, WalkCaller, WalkGate,
    entry::{Change, EntityRef, Subject},
};
use myko_iroh::{
    BlobAsk, BlobService, EndpointAddr, EndpointId, IrohReplicator, endpoint_principal_id,
};
use myko_items::MykoItem;
use tokio::{
    sync::{Semaphore, watch},
    task::JoinHandle,
};

use crate::walks::{LinkedPeer, NodeGate, WatchedWalk};

/// Chunk ranges of a blob, in BLAKE3's 1 KiB chunks.
pub use bao_tree::ChunkRanges;

/// How long bytes added on this node stay kept with no entity naming them,
/// so a command that names them commits before a sweep could drop them.
const ADDED_GRACE: Duration = Duration::from_secs(600);

/// How many fetches a node that keeps blobs runs at once in the background.
const BACKGROUND_FETCHES: usize = 4;

/// How often a node retries the blobs it still lacks when nothing changes.
const RETRY_EVERY: Duration = Duration::from_secs(5);

/// How much a screen keeps of what it showed.
const SCREEN_CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// How soon a requested sweep runs.
pub const SWEEP_EVERY: Duration = Duration::from_secs(2);

/// What a store holds of one blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    Missing,
    /// Some verified chunks, `bytes` of them in all.
    Partial {
        bytes: u64,
    },
    Complete {
        size: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BlobError {
    #[error("blob store: {0}")]
    Store(String),
    /// This node holds no such entity, or the entity no blob in that field.
    #[error("this node holds no blob in that field")]
    NotNamed,
    /// No linked node served the bytes. A node that may not have them is
    /// told exactly this, as one that has none is.
    #[error("no linked node served the blob")]
    NotServed,
    #[error("blob transfer: {0}")]
    Transfer(String),
}

fn store_error(error: impl std::fmt::Display) -> BlobError {
    BlobError::Store(error.to_string())
}

/// Where a node keeps blobs, keyed by hash.
///
/// The bytes of one hash are stored once, whichever entities name them. A
/// store keeps, for each blob, what proves any range of it against the hash
/// (BLAKE3's tree, an outboard), so it can serve a range verified and take
/// a transfer up again from the chunks it already verified.
///
/// An object store can implement it: an object per hash and one for its
/// outboard, ranged reads, a record of verified ranges for a blob still
/// arriving, and deletion. Nothing here assumes a local file.
#[async_trait::async_trait]
pub trait BlobStore: Send + Sync + 'static {
    /// Stores bytes and returns their hash.
    async fn put(&self, bytes: Bytes) -> Result<BlobHash, BlobError>;

    async fn held(&self, hash: BlobHash) -> Result<Held, BlobError>;

    /// The verified chunk ranges not held yet.
    async fn missing(&self, hash: BlobHash) -> Result<ChunkRanges, BlobError>;

    /// Bytes `range` of a complete blob.
    async fn read(&self, hash: BlobHash, range: Range<u64>) -> Result<Bytes, BlobError>;

    /// Writes the size and the verified encoding of `ranges` to `to`.
    async fn send(
        &self,
        hash: BlobHash,
        ranges: ChunkRanges,
        to: &mut iroh::endpoint::SendStream,
    ) -> Result<(), BlobError>;

    /// Reads what [`Self::send`] wrote for `ranges`, checking every chunk
    /// against `hash` before it is kept. A chunk that fails stops the read,
    /// and what was verified before it stays.
    async fn receive(
        &self,
        hash: BlobHash,
        ranges: ChunkRanges,
        from: Answer,
    ) -> Result<(), BlobError>;

    /// Drops, soon, every blob the keeper does not name at that moment.
    fn sweep_soon(&self);

    async fn close(&self);
}

/// Names the blobs a store keeps when it sweeps, asked at the sweep.
pub trait Keeper: Send + Sync + 'static {
    fn keep(&self) -> HashSet<BlobHash>;
}

fn hash_of(hash: BlobHash) -> Hash {
    Hash::from(*hash.as_bytes())
}

fn blob_hash(hash: Hash) -> BlobHash {
    BlobHash::from_bytes(*hash.as_bytes())
}

/// A [`BlobStore`] in a directory: the Iroh blob store, which keeps small
/// blobs in its database and large ones as files named by their hash.
pub struct DirectoryBlobStore {
    store: FsStore,
    sweep: Arc<std::sync::atomic::AtomicBool>,
}

impl DirectoryBlobStore {
    /// Opens or creates the store in `dir`. It sweeps within `every` of a
    /// [`BlobStore::sweep_soon`], keeping what `keeper` names then.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory or its database cannot be opened.
    pub async fn open(
        dir: &Path,
        keeper: Arc<dyn Keeper>,
        every: Duration,
    ) -> Result<Self, BlobError> {
        let sweep = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let requested = Arc::clone(&sweep);
        let protect: ProtectCb = Arc::new(move |live| {
            let keeper = Arc::clone(&keeper);
            let requested = Arc::clone(&requested);
            Box::pin(async move {
                if !requested.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    return ProtectOutcome::Abort;
                }
                live.extend(keeper.keep().into_iter().map(hash_of));
                ProtectOutcome::Continue
            })
        });
        let mut options = Options::new(dir);
        options.gc = Some(GcConfig {
            interval: every,
            add_protected: Some(protect),
        });
        let store = FsStore::load_with_opts(dir.join("blobs.db"), options)
            .await
            .map_err(store_error)?;
        Ok(Self { store, sweep })
    }

    async fn bitfield(&self, hash: BlobHash) -> Result<Bitfield, BlobError> {
        self.store.observe(hash_of(hash)).await.map_err(store_error)
    }
}

#[async_trait::async_trait]
impl BlobStore for DirectoryBlobStore {
    async fn put(&self, bytes: Bytes) -> Result<BlobHash, BlobError> {
        let tag = self
            .store
            .add_bytes(bytes)
            .temp_tag()
            .await
            .map_err(store_error)?;
        Ok(blob_hash(tag.hash()))
    }

    async fn held(&self, hash: BlobHash) -> Result<Held, BlobError> {
        let bitfield = self.bitfield(hash).await?;
        Ok(if bitfield.is_complete() {
            Held::Complete {
                size: bitfield.size(),
            }
        } else if bitfield.ranges.is_empty() {
            Held::Missing
        } else {
            Held::Partial {
                bytes: bitfield.total_bytes(),
            }
        })
    }

    async fn missing(&self, hash: BlobHash) -> Result<ChunkRanges, BlobError> {
        Ok(ChunkRanges::all().difference(&self.bitfield(hash).await?.ranges))
    }

    async fn read(&self, hash: BlobHash, range: Range<u64>) -> Result<Bytes, BlobError> {
        self.store
            .export_ranges(hash_of(hash), range)
            .concatenate()
            .await
            .map(Bytes::from)
            .map_err(store_error)
    }

    async fn send(
        &self,
        hash: BlobHash,
        ranges: ChunkRanges,
        to: &mut iroh::endpoint::SendStream,
    ) -> Result<(), BlobError> {
        use futures::StreamExt as _;
        let mut encoded = std::pin::pin!(
            self.store
                .export_bao(hash_of(hash), ranges)
                .into_byte_stream()
        );
        while let Some(piece) = encoded.next().await {
            to.write_chunk(piece.map_err(store_error)?)
                .await
                .map_err(|error| BlobError::Transfer(error.to_string()))?;
        }
        Ok(())
    }

    async fn receive(
        &self,
        hash: BlobHash,
        ranges: ChunkRanges,
        from: Answer,
    ) -> Result<(), BlobError> {
        self.store
            .import_bao_reader(hash_of(hash), ranges, from)
            .await
            .map(drop)
            .map_err(|error| BlobError::Transfer(error.to_string()))
    }

    fn sweep_soon(&self) {
        self.sweep.store(true, std::sync::atomic::Ordering::Release);
    }

    async fn close(&self) {
        if let Err(error) = self.store.shutdown().await {
            tracing::warn!(%error, "blob store did not shut down cleanly");
        }
    }
}

/// A peer's answer to a blob ask, read for a store: its size header taken
/// already, so an empty answer is told apart before the store reads, and
/// every byte counted as it arrives.
pub struct Answer {
    head: Bytes,
    rest: iroh::endpoint::RecvStream,
    received: Arc<watch::Sender<Fetching>>,
}

impl Answer {
    fn count(&self, bytes: usize) {
        self.received.send_modify(|state| {
            if let Fetching::Running { held, .. } = state {
                *held = held.saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
            }
        });
    }

    fn take_head(&mut self, len: usize) -> Bytes {
        self.head.split_to(len.min(self.head.len()))
    }
}

fn io_error(error: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(error.to_string())
}

impl iroh_blobs::util::RecvStream for Answer {
    async fn recv_bytes(&mut self, len: usize) -> std::io::Result<Bytes> {
        if !self.head.is_empty() {
            return Ok(self.take_head(len));
        }
        let bytes = self
            .rest
            .read_chunk(len)
            .await
            .map_err(io_error)?
            .unwrap_or_default();
        self.count(bytes.len());
        Ok(bytes)
    }

    async fn recv_bytes_exact(&mut self, len: usize) -> std::io::Result<Bytes> {
        let mut buffer = vec![0; len];
        self.recv_exact(&mut buffer).await?;
        Ok(buffer.into())
    }

    async fn recv_exact(&mut self, target: &mut [u8]) -> std::io::Result<()> {
        let head = self.take_head(target.len());
        let (from_head, rest) = target.split_at_mut(head.len());
        from_head.copy_from_slice(&head);
        if !rest.is_empty() {
            self.rest.read_exact(rest).await.map_err(io_error)?;
            self.count(rest.len());
        }
        Ok(())
    }

    fn stop(&mut self, code: iroh::endpoint::VarInt) -> std::io::Result<()> {
        self.rest.stop(code).map_err(io_error)
    }

    fn id(&self) -> u64 {
        self.rest.id().index()
    }
}

/// How a fetch of one blob stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetching {
    /// `held` of `size` bytes are here and verified.
    Running {
        held: u64,
        size: u64,
    },
    Done,
    Failed(BlobError),
}

/// One blob field of one entity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlobRef {
    pub entity: EntityRef,
    /// The name the field is stored under.
    pub field: String,
}

impl BlobRef {
    #[must_use]
    pub fn new<T: MykoItem>(id: &T::Id, field: BlobField<T>) -> Self {
        Self {
            entity: EntityRef::new(T::TYPE_NAME, id.as_ref()),
            field: field.name().to_owned(),
        }
    }
}

/// A fetch some caller started, which every caller asking for the same
/// bytes shares.
pub struct BlobFetch {
    blob: Blob,
    progress: watch::Receiver<Fetching>,
    blobs: Blobs,
}

impl BlobFetch {
    #[must_use]
    pub const fn blob(&self) -> &Blob {
        &self.blob
    }

    #[must_use]
    pub fn progress(&self) -> watch::Receiver<Fetching> {
        self.progress.clone()
    }

    /// The bytes, once the fetch is done.
    ///
    /// # Errors
    ///
    /// Returns why the fetch failed.
    pub async fn bytes(mut self) -> Result<Bytes, BlobError> {
        let ended = self
            .progress
            .wait_for(|state| !matches!(state, Fetching::Running { .. }))
            .await
            .map_err(|_| BlobError::Transfer("the fetch stopped".to_owned()))?
            .clone();
        match ended {
            Fetching::Failed(error) => Err(error),
            Fetching::Done | Fetching::Running { .. } => self.blobs.read_held(&self.blob).await,
        }
    }
}

/// Bytes a screen showed, newest last, within [`SCREEN_CACHE_BYTES`].
#[derive(Default)]
struct Shown {
    order: VecDeque<(BlobHash, u64)>,
    bytes: u64,
}

impl Shown {
    fn show(&mut self, blob: &Blob) {
        self.order.retain(|(hash, _)| *hash != blob.blake3);
        self.order.push_back((blob.blake3, blob.size));
        self.bytes = self.order.iter().map(|(_, size)| size).sum();
        while self.bytes > SCREEN_CACHE_BYTES && self.order.len() > 1 {
            if let Some((_, size)) = self.order.pop_front() {
                self.bytes = self.bytes.saturating_sub(size);
            }
        }
    }
}

struct Inner {
    store: Arc<dyn BlobStore>,
    node: NodeHandle,
    replicator: IrohReplicator,
    keeping: KeepingRole,
    /// This node's own slip, as it shows it, read when asked.
    slip: Box<dyn Fn() -> Option<PresentedSlip> + Send + Sync>,
    fetches: Mutex<HashMap<BlobHash, watch::Receiver<Fetching>>>,
    added: Mutex<HashMap<BlobHash, Instant>>,
    shown: Mutex<Shown>,
}

/// This node's blobs: the store, the fetches running, and what it keeps.
#[derive(Clone)]
pub struct Blobs(Arc<Inner>);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Every blob field the entities this node holds name now.
fn named(node: &NodeHandle) -> Vec<(BlobRef, Blob)> {
    let values = node
        .read_entities(|held| {
            held.subjects()
                .filter_map(|subject| match (subject, &held.current(subject)?.change) {
                    (Subject::Entity(entity), Change::Set { payload }) => {
                        Some((entity.clone(), payload.clone()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    values
        .into_iter()
        .flat_map(|(entity, payload)| {
            Blob::fields_in(payload.as_bytes())
                .into_iter()
                .map(move |(field, blob)| {
                    (
                        BlobRef {
                            entity: entity.clone(),
                            field,
                        },
                        blob,
                    )
                })
        })
        .collect()
}

impl Keeper for Inner {
    fn keep(&self) -> HashSet<BlobHash> {
        let mut keep: HashSet<BlobHash> = lock(&self.fetches).keys().copied().collect();
        lock(&self.added).retain(|hash, at| {
            let fresh = at.elapsed() < ADDED_GRACE;
            if fresh {
                keep.insert(*hash);
            }
            fresh
        });
        match self.keeping {
            KeepingRole::Screen => {
                keep.extend(lock(&self.shown).order.iter().map(|(hash, _)| *hash));
            }
            KeepingRole::Cached | KeepingRole::Archive => {
                keep.extend(named(&self.node).into_iter().map(|(_, blob)| blob.blake3));
            }
        }
        keep
    }
}

/// The keeper a store is opened with, before the node's blobs exist.
#[derive(Default)]
struct LateKeeper(std::sync::OnceLock<std::sync::Weak<Inner>>);

impl Keeper for LateKeeper {
    fn keep(&self) -> HashSet<BlobHash> {
        self.0
            .get()
            .and_then(std::sync::Weak::upgrade)
            .map(|inner| inner.keep())
            .unwrap_or_default()
    }
}

impl Blobs {
    /// Opens the blob store under `data_dir` and starts serving and, by
    /// `keeping`, fetching.
    pub(crate) async fn open(
        data_dir: &Path,
        node: NodeHandle,
        replicator: IrohReplicator,
        keeping: KeepingRole,
        gate: Arc<NodeGate>,
        slip: Box<dyn Fn() -> Option<PresentedSlip> + Send + Sync>,
    ) -> Result<(Self, JoinHandle<()>), BlobError> {
        let keeper = Arc::new(LateKeeper::default());
        let store: Arc<dyn BlobStore> = Arc::new(
            DirectoryBlobStore::open(
                &data_dir.join("blobs"),
                {
                    let keeper: Arc<dyn Keeper> = keeper.clone();
                    keeper
                },
                SWEEP_EVERY,
            )
            .await?,
        );
        let inner = Arc::new(Inner {
            store,
            node,
            replicator,
            keeping,
            slip,
            fetches: Mutex::default(),
            added: Mutex::default(),
            shown: Mutex::default(),
        });
        let _set = keeper.0.set(Arc::downgrade(&inner));
        let blobs = Self(inner);
        blobs
            .0
            .replicator
            .set_blob_service(Some(Arc::new(Serving {
                blobs: blobs.clone(),
                gate,
            })))
            .map_err(store_error)?;
        let keeping = tokio::spawn(blobs.clone().keep_current());
        Ok((blobs, keeping))
    }

    pub(crate) async fn close(&self) {
        // NOTE(ts): the service holds these blobs and the replicator holds
        // the service, so it is let go here or the node's journal stays open.
        if let Err(error) = self.0.replicator.set_blob_service(None) {
            tracing::warn!(%error, "blob service could not be cleared");
        }
        self.0.store.close().await;
    }

    /// Stores `bytes` on this node and returns the value a field holds to
    /// name them. Equal bytes are stored once.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot write them.
    pub async fn add(
        &self,
        bytes: impl Into<Bytes>,
        media_type: impl Into<String>,
    ) -> Result<Blob, BlobError> {
        let bytes = bytes.into();
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let hash = self.0.store.put(bytes).await?;
        lock(&self.0.added).insert(hash, Instant::now());
        Ok(Blob {
            blake3: hash,
            size,
            media_type: media_type.into(),
        })
    }

    /// What this node holds of a blob.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    pub async fn held(&self, blob: &Blob) -> Result<Held, BlobError> {
        self.0.store.held(blob.blake3).await
    }

    /// The bytes of a blob this node holds whole, or `None`.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    pub async fn read(&self, blob: &Blob) -> Result<Option<Bytes>, BlobError> {
        match self.held(blob).await? {
            Held::Complete { .. } => self.read_held(blob).await.map(Some),
            Held::Missing | Held::Partial { .. } => Ok(None),
        }
    }

    async fn read_held(&self, blob: &Blob) -> Result<Bytes, BlobError> {
        if self.0.keeping == KeepingRole::Screen {
            lock(&self.0.shown).show(blob);
        }
        self.0.store.read(blob.blake3, 0..blob.size).await
    }

    /// The blob a field of an entity this node holds names now.
    ///
    /// # Errors
    ///
    /// Returns [`BlobError::NotNamed`] when the node holds no such entity or
    /// the field holds no blob.
    pub fn named(&self, of: &BlobRef) -> Result<Blob, BlobError> {
        self.0
            .node
            .read_entities(|held| {
                match &held.current(&Subject::Entity(of.entity.clone()))?.change {
                    Change::Set { payload } => Blob::in_field(payload.as_bytes(), &of.field),
                    Change::Removed => None,
                }
            })
            .ok()
            .flatten()
            .ok_or(BlobError::NotNamed)
    }

    /// Fetches the bytes a field of an entity names, unless this node holds
    /// them already, from linked nodes this node watches the entity through.
    /// Every chunk is checked against the hash as it arrives, and a fetch
    /// after a broken one asks only for what is still missing. Callers that
    /// ask for the same bytes while one fetch runs share it.
    ///
    /// # Errors
    ///
    /// Returns [`BlobError::NotNamed`] when the node holds no such field.
    pub fn fetch(&self, of: &BlobRef) -> Result<BlobFetch, BlobError> {
        let blob = self.named(of)?;
        let mut fetches = lock(&self.0.fetches);
        let progress = if let Some(running) = fetches.get(&blob.blake3) {
            running.clone()
        } else {
            {
                let (report, progress) = watch::channel(Fetching::Running {
                    held: 0,
                    size: blob.size,
                });
                fetches.insert(blob.blake3, progress.clone());
                let blobs = self.clone();
                let (of, wanted) = (of.clone(), blob.clone());
                tokio::spawn(async move {
                    let report = Arc::new(report);
                    let ended = blobs.transfer(&of, &wanted, &report).await;
                    lock(&blobs.0.fetches).remove(&wanted.blake3);
                    report.send_replace(match ended {
                        Ok(()) => Fetching::Done,
                        Err(error) => Fetching::Failed(error),
                    });
                });
                progress
            }
        };
        drop(fetches);
        Ok(BlobFetch {
            blob,
            progress,
            blobs: self.clone(),
        })
    }

    /// Fetches a typed entity's blob field and returns its bytes.
    ///
    /// # Errors
    ///
    /// Returns why the fetch failed.
    pub async fn get<T: MykoItem>(
        &self,
        id: &T::Id,
        field: BlobField<T>,
    ) -> Result<Bytes, BlobError> {
        self.fetch(&BlobRef::new::<T>(id, field))?.bytes().await
    }

    /// Where this node could ask for an entity: each linked peer, with each
    /// walk it watches that reaches the entity here.
    fn sources(&self, entity: &EntityRef) -> Vec<(EndpointAddr, Walk)> {
        let node = &self.0.node;
        let (Ok(links), Ok(watches)) = (
            node.entities::<LinkedPeer>(),
            node.entities::<WatchedWalk>(),
        ) else {
            return Vec::new();
        };
        let walks: Vec<Walk> = watches
            .snapshot()
            .into_iter()
            .map(|(_, watch)| watch.walk.clone())
            .collect();
        let reaching: Vec<Walk> = node
            .read_entities(|held| {
                walks
                    .into_iter()
                    .filter(|walk| held.reaches(walk, entity))
                    .collect()
            })
            .unwrap_or_default();
        links
            .snapshot()
            .into_iter()
            .flat_map(|(_, link)| {
                reaching
                    .iter()
                    .map(move |walk| (link.endpoint.clone(), walk.clone()))
            })
            .collect()
    }

    async fn transfer(
        &self,
        of: &BlobRef,
        blob: &Blob,
        report: &Arc<watch::Sender<Fetching>>,
    ) -> Result<(), BlobError> {
        let store = &self.0.store;
        let mut failure = BlobError::NotServed;
        for (peer, walk) in self.sources(&of.entity) {
            let missing = match store.held(blob.blake3).await? {
                Held::Complete { .. } => return Ok(()),
                Held::Missing => ChunkRanges::all(),
                Held::Partial { bytes } => {
                    report.send_replace(Fetching::Running {
                        held: bytes,
                        size: blob.size,
                    });
                    store.missing(blob.blake3).await?
                }
            };
            let ask = BlobAsk {
                walk,
                entity: of.entity.clone(),
                field: of.field.clone(),
                slip: (self.0.slip)(),
                missing: missing.boundaries().iter().map(|chunk| chunk.0).collect(),
            };
            match self.ask(peer, &ask, blob, missing, report).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::debug!(%error, blob = %blob.blake3, "a source did not serve a blob");
                    if !matches!(error, BlobError::NotServed) {
                        failure = error;
                    }
                }
            }
        }
        match store.held(blob.blake3).await? {
            Held::Complete { .. } => Ok(()),
            Held::Missing | Held::Partial { .. } => Err(failure),
        }
    }

    async fn ask(
        &self,
        peer: EndpointAddr,
        ask: &BlobAsk,
        blob: &Blob,
        missing: ChunkRanges,
        report: &Arc<watch::Sender<Fetching>>,
    ) -> Result<(), BlobError> {
        let transfer = |error: &dyn std::fmt::Display| BlobError::Transfer(error.to_string());
        let mut rest = self
            .0
            .replicator
            .ask_blob(peer, ask)
            .await
            .map_err(|error| transfer(&error))?;
        let mut size = [0_u8; 8];
        match rest.read_exact(&mut size).await {
            Ok(()) => {}
            Err(iroh::endpoint::ReadExactError::FinishedEarly(0)) => {
                return Err(BlobError::NotServed);
            }
            Err(error) => return Err(transfer(&error)),
        }
        if NonZeroU64::new(u64::from_le_bytes(size)).map(NonZeroU64::get) != Some(blob.size)
            && blob.size != 0
        {
            return Err(transfer(
                &"the peer's blob is not the size this node's entity names",
            ));
        }
        let answer = Answer {
            head: Bytes::copy_from_slice(&size),
            rest,
            received: Arc::clone(report),
        };
        self.0.store.receive(blob.blake3, missing, answer).await
    }

    /// Keeps the blobs the node's keeping role asks for, as entities change,
    /// and sweeps what nothing names any more.
    async fn keep_current(self) {
        let Ok(wakes) = self.0.node.journal_wakes() else {
            return;
        };
        let fetching = Arc::new(Semaphore::new(BACKGROUND_FETCHES));
        let mut was_named = HashSet::new();
        self.0.store.sweep_soon();
        loop {
            let named = tokio::task::spawn_blocking({
                let node = self.0.node.clone();
                move || named(&node)
            })
            .await
            .unwrap_or_default();
            let now: HashSet<BlobHash> = named.iter().map(|(_, blob)| blob.blake3).collect();
            // NOTE(ts): bytes an entity names need no grace any more, so a
            // later change that stops naming them lets a sweep drop them.
            lock(&self.0.added).retain(|hash, _| !now.contains(hash));
            if !was_named.is_subset(&now) {
                self.0.store.sweep_soon();
            }
            was_named = now;
            if self.0.keeping != KeepingRole::Screen {
                for (of, blob) in named {
                    let running = lock(&self.0.fetches).contains_key(&blob.blake3);
                    if running || matches!(self.held(&blob).await, Ok(Held::Complete { .. })) {
                        continue;
                    }
                    let Ok(permit) = Arc::clone(&fetching).acquire_owned().await else {
                        return;
                    };
                    if let Ok(fetch) = self.fetch(&of) {
                        tokio::spawn(async move {
                            let mut progress = fetch.progress();
                            let _ended = progress
                                .wait_for(|state| !matches!(state, Fetching::Running { .. }))
                                .await;
                            drop(permit);
                        });
                    }
                }
            }
            tokio::select! {
                woke = wakes.recv_async() => {
                    if woke.is_err() {
                        return;
                    }
                    while wakes.try_recv().is_ok() {}
                }
                () = tokio::time::sleep(RETRY_EVERY) => {}
            }
        }
    }
}

/// Answers blob asks from what this node holds, by the rule a walk is
/// answered by.
struct Serving {
    blobs: Blobs,
    gate: Arc<NodeGate>,
}

#[async_trait::async_trait]
impl BlobService for Serving {
    async fn serve(&self, caller: EndpointId, ask: BlobAsk, send: &mut iroh::endpoint::SendStream) {
        let principal = endpoint_principal_id(caller);
        let caller = WalkCaller {
            node: &principal,
            slip: ask.slip.as_ref(),
            introduction: None,
        };
        let named = self
            .blobs
            .0
            .node
            .read_entities(|held| {
                let granted = matches!(
                    self.gate.access(caller, &ask.walk, held),
                    WalkAccess::Granted { .. }
                );
                if !granted || !held.reaches(&ask.walk, &ask.entity) {
                    return None;
                }
                match &held.current(&Subject::Entity(ask.entity.clone()))?.change {
                    Change::Set { payload } => Blob::in_field(payload.as_bytes(), &ask.field),
                    Change::Removed => None,
                }
            })
            .ok()
            .flatten();
        let Some(blob) = named else {
            return;
        };
        let store = &self.blobs.0.store;
        if !matches!(store.held(blob.blake3).await, Ok(Held::Complete { .. })) {
            return;
        }
        let Some(ranges) = ranges_of(&ask.missing) else {
            return;
        };
        if let Err(error) = store.send(blob.blake3, ranges, send).await {
            tracing::debug!(%error, "a blob answer stopped");
        }
    }
}

/// Chunk ranges from their boundaries, as an ask carries them.
fn ranges_of(boundaries: &[u64]) -> Option<ChunkRanges> {
    use bao_tree::ChunkNum;
    let mut ranges = ChunkRanges::empty();
    for pair in boundaries.chunks(2) {
        let range = match pair {
            [start, end] if start < end => ChunkRanges::from(ChunkNum(*start)..ChunkNum(*end)),
            [start] => ChunkRanges::from(ChunkNum(*start)..),
            _ => return None,
        };
        ranges |= range;
    }
    Some(ranges)
}
