//! Following a walk on a peer and holding what it sends.

use std::time::Instant;

use myko_federation::{Introduction, PresentedSlip, Walk, WalkBatchPart, WalkBatchRest};

use super::{
    Arc, Connection, Duration, EndpointAddr, EndpointId, IrohReplicationError, IrohReplicator,
    JoinHandle, LogPosition, MYKO_REPLICATION_ALPN, NodeId, NodeRequestEnvelope, RecvStream,
    ReplicationCheckpoint, ReplicationCursorKey, ReplicationCursorStore, ReplicationFrame,
    ReplicationRequest, read_frame, watch, write_request_envelope,
};

/// How long progress may stay unsaved.
///
/// A checkpoint only spares the source a resend, so it is saved this long
/// after the first batch it does not cover, not once per batch: a save is a
/// synchronous disk write, and one per batch would cap the copy rate.
const CHECKPOINT_EVERY: Duration = Duration::from_millis(250);

/// Whether a follower currently has a stream open to its peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkLinkState {
    /// No stream is open; the follower is connecting or waiting to retry.
    Away,
    /// The peer answered and the stream is open.
    Following,
}

/// Observable state of one walk followed on one peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkSyncStatus {
    pub peer: EndpointAddr,
    pub walk: Walk,
    /// The history the peer serves, once it has answered or a checkpoint
    /// names it.
    pub source_node: Option<NodeId>,
    /// Where the last complete batch held from this peer ended.
    pub cursor: Option<LogPosition>,
    /// The cursor the checkpoint held when this follower started.
    pub resumed_from: Option<LogPosition>,
    pub link: WalkLinkState,
    pub batches: u64,
    pub last_error: Option<String>,
}

/// Handle to a background follower of one walk on one peer.
#[derive(Debug)]
pub struct WalkSync {
    stop: watch::Sender<()>,
    task: JoinHandle<()>,
    status: watch::Receiver<WalkSyncStatus>,
}

impl WalkSync {
    /// Returns the follower's progress and latest transient error.
    #[must_use]
    pub fn status(&self) -> WalkSyncStatus {
        self.status.borrow().clone()
    }

    /// Subscribes to status changes for this follower.
    #[must_use]
    pub fn subscribe_status(&self) -> watch::Receiver<WalkSyncStatus> {
        self.status.clone()
    }

    /// Stops the follower once its progress is saved.
    ///
    /// # Errors
    ///
    /// Returns an error if the background task terminated abnormally.
    pub async fn shutdown(self) -> Result<(), IrohReplicationError> {
        drop(self.stop);
        self.task
            .await
            .map_err(|error| IrohReplicationError::Supervisor(error.to_string()))
    }
}

/// Returns where a follower of `walk` on one peer keeps its checkpoint.
///
/// A cursor counts only for the principal it was earned as: what a peer
/// sends depends on the slip presented, so a node that takes a slip, or a
/// different one, starts each walk from the beginning.
///
/// # Errors
///
/// Returns an error if the walk cannot be encoded.
pub fn walk_cursor_key(
    peer_id: EndpointId,
    walk: &Walk,
    slip: Option<&PresentedSlip>,
) -> Result<ReplicationCursorKey, IrohReplicationError> {
    let walk = serde_json::to_string(walk)?;
    Ok(ReplicationCursorKey::new(
        "iroh-walk",
        slip.map_or_else(
            || format!("{peer_id}|{walk}"),
            |slip| format!("{peer_id}|{walk}|{}", slip.principal),
        ),
    ))
}

/// The walk a follower asks for, the slip it shows, and what it says.
type Asked<'a> = (
    &'a Walk,
    Option<&'a PresentedSlip>,
    Option<&'a Introduction>,
);

/// What a follower holds from its peer, and how much of that is saved.
struct Progress {
    key: ReplicationCursorKey,
    store: Arc<dyn ReplicationCursorStore>,
    source: Option<NodeId>,
    cursor: Option<LogPosition>,
    saved: Saved,
}

/// Why a walk stream stopped being read without an error.
enum StreamEnd {
    /// Open it again at once, from the cursor now held.
    Reopen,
    /// The follower was told to stop.
    Stopped,
}

enum Saved {
    Current,
    Behind { since: Instant },
}

impl Progress {
    /// Resolves when unsaved progress has waited long enough.
    async fn save_due(&self) {
        match self.saved {
            Saved::Current => std::future::pending().await,
            Saved::Behind { since } => {
                tokio::time::sleep(CHECKPOINT_EVERY.saturating_sub(since.elapsed())).await;
            }
        }
    }

    async fn save(&mut self) -> Result<(), IrohReplicationError> {
        let (Saved::Behind { .. }, Some(source)) = (&self.saved, self.source) else {
            return Ok(());
        };
        let store = Arc::clone(&self.store);
        let key = self.key.clone();
        let checkpoint = ReplicationCheckpoint::new(source, self.cursor);
        blocking(move || store.save_checkpoint(&key, checkpoint)).await?;
        self.saved = Saved::Current;
        Ok(())
    }

    /// Forgets the cursor: the peer's journal is not the one it was read from.
    async fn restart(&mut self, source: Option<NodeId>) -> Result<(), IrohReplicationError> {
        let store = Arc::clone(&self.store);
        let key = self.key.clone();
        blocking(move || store.clear_checkpoint(&key)).await?;
        self.source = source;
        self.cursor = None;
        self.saved = Saved::Current;
        Ok(())
    }
}

/// Runs a synchronous disk write off the async workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, myko_federation::NodeError> + Send + 'static,
) -> Result<T, IrohReplicationError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| IrohReplicationError::Supervisor(error.to_string()))?
        .map_err(|error| IrohReplicationError::Cursor(error.to_string()))
}

impl IrohReplicator {
    /// Follows a walk on a peer for as long as the returned handle lives:
    /// asks for what this node lacks, holds each batch, and reconnects from
    /// the saved checkpoint after a failure or a restart.
    ///
    /// The peer pushes each change as it journals it, so nothing here polls.
    /// Progress is saved after the batch it describes is journaled, a quarter
    /// of a second later at most; a crash in between costs a resend of
    /// entries this node already holds, which it drops.
    ///
    /// # Errors
    ///
    /// Returns an error if the checkpoint cannot be loaded.
    pub fn follow_walk(
        &self,
        peer: EndpointAddr,
        walk: Walk,
        (slip, introduction): (Option<PresentedSlip>, Option<Introduction>),
        store: Arc<dyn ReplicationCursorStore>,
        retry_interval: Duration,
    ) -> Result<WalkSync, IrohReplicationError> {
        let key = walk_cursor_key(peer.id, &walk, slip.as_ref())?;
        let checkpoint = store
            .load_checkpoint(&key)
            .map_err(|error| IrohReplicationError::Cursor(error.to_string()))?;
        let mut progress = Progress {
            key,
            store,
            source: checkpoint.as_ref().map(|checkpoint| checkpoint.source_node),
            cursor: checkpoint.and_then(|checkpoint| checkpoint.position),
            saved: Saved::Current,
        };
        let (task_status, status) = watch::channel(WalkSyncStatus {
            peer: peer.clone(),
            walk: walk.clone(),
            source_node: progress.source,
            cursor: progress.cursor,
            resumed_from: progress.cursor,
            link: WalkLinkState::Away,
            batches: 0,
            last_error: None,
        });
        let (stop, mut stopped) = watch::channel(());
        let replicator = self.clone();
        let task = tokio::spawn(async move {
            loop {
                let ended = replicator
                    .consume_walk_stream(
                        peer.clone(),
                        (&walk, slip.as_ref(), introduction.as_ref()),
                        &mut progress,
                        &task_status,
                        &mut stopped,
                    )
                    .await;
                let saved = progress.save().await;
                task_status.send_modify(|current| {
                    current.link = WalkLinkState::Away;
                    current.source_node = progress.source;
                    current.cursor = progress.cursor;
                    current.last_error = match (&ended, &saved) {
                        (Err(error), _) | (Ok(_), Err(error)) => Some(error.to_string()),
                        (Ok(_), Ok(())) => None,
                    };
                });
                match (ended, saved) {
                    (Ok(StreamEnd::Stopped), _) => break,
                    (Ok(StreamEnd::Reopen), Ok(())) => {}
                    (Err(_), _) | (Ok(StreamEnd::Reopen), Err(_)) => {
                        tokio::select! {
                            () = tokio::time::sleep(retry_interval) => {}
                            _ = stopped.changed() => break,
                        }
                    }
                }
            }
        });
        Ok(WalkSync { stop, task, status })
    }

    async fn open_walk_stream(
        &self,
        peer: EndpointAddr,
        (walk, slip, introduction): Asked<'_>,
        after: Option<LogPosition>,
    ) -> Result<(Connection, RecvStream), IrohReplicationError> {
        let connection = self
            .router
            .endpoint()
            .connect(peer, MYKO_REPLICATION_ALPN)
            .await
            .map_err(|error| IrohReplicationError::Endpoint(error.to_string()))?;
        let (mut send, receive) = connection
            .open_bi()
            .await
            .map_err(|error| IrohReplicationError::Stream(error.to_string()))?;
        write_request_envelope(
            &mut send,
            &NodeRequestEnvelope::connected(ReplicationRequest::FollowWalk {
                walk: walk.clone(),
                after,
                slip: slip.cloned(),
                introduction: introduction.cloned(),
            }),
        )
        .await?;
        Ok((connection, receive))
    }

    /// Reads one stream until it ends or the follower is told to stop.
    ///
    /// A stop is noticed only between frames, never between journaling a
    /// part and moving the cursor past it, so the progress saved on the way
    /// out covers everything this node was sent.
    async fn consume_walk_stream(
        &self,
        peer: EndpointAddr,
        asked: Asked<'_>,
        progress: &mut Progress,
        status: &watch::Sender<WalkSyncStatus>,
        stopped: &mut watch::Receiver<()>,
    ) -> Result<StreamEnd, IrohReplicationError> {
        let (connection, mut receive) = tokio::select! {
            opened = self.open_walk_stream(peer, asked, progress.cursor) => opened?,
            _ = stopped.changed() => return Ok(StreamEnd::Stopped),
        };
        loop {
            let frame = {
                // NOTE(ts): a frame read cannot be abandoned halfway, so the
                // same read stays pending while a due checkpoint is saved.
                let read = read_frame(&mut receive);
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        frame = &mut read => break frame?,
                        () = progress.save_due() => progress.save().await?,
                        _ = stopped.changed() => {
                            connection.close(0u32.into(), b"walk follower stopped");
                            return Ok(StreamEnd::Stopped);
                        }
                    }
                }
            };
            match frame {
                ReplicationFrame::WalkBatch { part } => {
                    if progress.source.is_some_and(|known| known != part.source) {
                        // NOTE(ts): the cursor asked from belongs to the journal
                        // this peer served before, so this answer skipped history.
                        progress.restart(Some(part.source)).await?;
                        connection.close(0u32.into(), b"source history changed");
                        return Ok(StreamEnd::Reopen);
                    }
                    progress.source = Some(part.source);
                    self.hold_walk_part(*part, progress).await?;
                    status.send_modify(|current| {
                        current.link = WalkLinkState::Following;
                        current.source_node = progress.source;
                        current.cursor = progress.cursor;
                        current.batches = current.batches.saturating_add(1);
                        current.last_error = None;
                    });
                }
                ReplicationFrame::WalkCursorUnavailable { .. } => {
                    progress.restart(progress.source).await?;
                    connection.close(0u32.into(), b"walk restarts from the beginning");
                    return Ok(StreamEnd::Reopen);
                }
                ReplicationFrame::Error { message } => {
                    return Err(IrohReplicationError::Stream(format!(
                        "remote walk failed: {message}"
                    )));
                }
                frame => {
                    return Err(IrohReplicationError::Stream(format!(
                        "peer sent a {} frame on a walk stream",
                        frame.kind()
                    )));
                }
            }
        }
    }

    /// Journals one part, and moves the cursor if the part ends its batch.
    async fn hold_walk_part(
        &self,
        part: WalkBatchPart,
        progress: &mut Progress,
    ) -> Result<(), IrohReplicationError> {
        let rest = part.rest;
        if !part.groups.is_empty() {
            let node = self.node.clone();
            tokio::task::spawn_blocking(move || node.ingest_walk_batch(part.into_batch()))
                .await
                .map_err(|error| IrohReplicationError::Supervisor(error.to_string()))?
                .map_err(IrohReplicationError::Ingest)?;
        }
        if let WalkBatchRest::Done { through } = rest
            && through != progress.cursor
        {
            progress.cursor = through;
            if matches!(progress.saved, Saved::Current) {
                progress.saved = Saved::Behind {
                    since: Instant::now(),
                };
            }
        }
        Ok(())
    }
}
