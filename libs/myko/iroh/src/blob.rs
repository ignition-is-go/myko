//! Asking a peer for the bytes an entity field names.
//!
//! A caller never asks for a hash. It names an entity, the field that holds
//! the blob, and the walk it holds the entity through, and the node asked
//! decides from what it holds whether to answer, as it decides for the walk.
//! The answer is the blob's verified encoding: the size, then the ranges the
//! caller lacks with the tree nodes that prove them, so the caller checks
//! every chunk against the hash it already holds as it arrives.
//!
//! An ask that is not answered gets an empty stream, whatever the reason:
//! no path to the entity, no such entity or field, or bytes not held.

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

use iroh::{
    EndpointAddr, EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use myko_federation::{PresentedSlip, Walk, entry::EntityRef};
use serde::{Deserialize, Serialize};

use crate::{IrohReplicationError, IrohReplicator};

/// ALPN of blob asks, on the same endpoint as every other Myko stream.
pub const MYKO_BLOB_ALPN: &[u8] = b"myko/blob/1";

/// Largest ask a node reads.
const MAX_ASK_BYTES: usize = 64 * 1024;

/// One ask for the bytes of an entity's blob field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobAsk {
    /// The walk the caller holds the entity through, which the node asked
    /// judges exactly as it judges a walk the caller follows.
    pub walk: Walk,
    pub entity: EntityRef,
    /// The name the field is stored under.
    pub field: String,
    pub slip: Option<PresentedSlip>,
    /// The chunk ranges the caller lacks, as boundaries: each pair is a range,
    /// and an odd last boundary runs to the end.
    pub missing: Vec<u64>,
}

/// Answers blob asks for a node.
#[async_trait::async_trait]
pub trait BlobService: Send + Sync + 'static {
    /// Writes the answer to `ask` on `send`, or nothing when it is not served.
    async fn serve(&self, caller: EndpointId, ask: BlobAsk, send: &mut SendStream);
}

/// Where a node's blob service is put once it has one.
#[derive(Clone, Default)]
pub struct BlobSlot(Arc<RwLock<Option<Arc<dyn BlobService>>>>);

impl std::fmt::Debug for BlobSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BlobSlot")
    }
}

impl BlobSlot {
    fn get(&self) -> Option<Arc<dyn BlobService>> {
        self.0.read().ok().and_then(|slot| slot.clone())
    }
}

/// Connections to peers kept open for further asks, so fetching many small
/// blobs costs one handshake per peer.
#[derive(Clone, Default)]
pub struct BlobConnections(Arc<tokio::sync::Mutex<HashMap<EndpointId, Connection>>>);

impl std::fmt::Debug for BlobConnections {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BlobConnections")
    }
}

#[derive(Debug, Clone)]
pub struct BlobProtocol {
    pub slot: BlobSlot,
}

impl ProtocolHandler for BlobProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let caller = connection.remote_id();
        while let Ok((mut send, mut receive)) = connection.accept_bi().await {
            let slot = self.slot.clone();
            tokio::spawn(async move {
                let ask = receive
                    .read_to_end(MAX_ASK_BYTES)
                    .await
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<BlobAsk>(&bytes).ok());
                if let (Some(ask), Some(service)) = (ask, slot.get()) {
                    service.serve(caller, ask, &mut send).await;
                }
                if send.finish().is_ok() {
                    let _read = send.stopped().await;
                }
            });
        }
        Ok(())
    }
}

impl IrohReplicator {
    /// Answers blob asks with `service` from now on, or with an empty stream
    /// when it is `None`, as before a node sets one.
    ///
    /// # Errors
    ///
    /// Returns an error if the slot's lock is poisoned.
    pub fn set_blob_service(
        &self,
        service: Option<Arc<dyn BlobService>>,
    ) -> Result<(), IrohReplicationError> {
        *self.blob_slot.0.write().map_err(|_| {
            IrohReplicationError::Supervisor("blob service lock is poisoned".to_owned())
        })? = service;
        Ok(())
    }

    /// Sends `ask` to `peer` and returns the stream its answer arrives on.
    ///
    /// # Errors
    ///
    /// Returns an error if the peer cannot be reached or the ask not sent.
    pub async fn ask_blob(
        &self,
        peer: EndpointAddr,
        ask: &BlobAsk,
    ) -> Result<RecvStream, IrohReplicationError> {
        let stream =
            |error: &dyn std::fmt::Display| IrohReplicationError::Stream(error.to_string());
        let id = peer.id;
        let mut connections = self.blob_connections.0.lock().await;
        let open = match connections.get(&id) {
            Some(connection) if connection.close_reason().is_none() => connection.clone(),
            _ => {
                let connection = self
                    .router
                    .endpoint()
                    .connect(peer, MYKO_BLOB_ALPN)
                    .await
                    .map_err(|error| IrohReplicationError::Endpoint(error.to_string()))?;
                connections.insert(id, connection.clone());
                connection
            }
        };
        drop(connections);
        let (mut send, receive) = match open.open_bi().await {
            Ok(opened) => opened,
            Err(error) => {
                self.blob_connections.0.lock().await.remove(&id);
                return Err(stream(&error));
            }
        };
        let encoded = serde_json::to_vec(ask)?;
        send.write_all(&encoded)
            .await
            .map_err(|error| stream(&error))?;
        send.finish().map_err(|error| stream(&error))?;
        Ok(receive)
    }
}
