//! Whether each configured peer answers right now. What a peer is lives in
//! its `Node`; whether this node copies it lives in its [`Peer`] setting.

#![allow(clippy::expect_used)] // Infallible handler builders rely on validated host wiring.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use hyphae::{CellImmutable, CellMap, CellMutable};
use myko::entities::node::NodeConnection;
use myko::{
    myko_view, myko_view_item,
    view::{ViewBuildArgs, ViewHandler},
};
use myko_federation::NodeId;
use myko_iroh::{EndpointId, PeerSupervisor, PeerSyncStatus};
use tokio::sync::watch;

use crate::{ConfiguredPeer, Peer, peer::peer_scope, peer_connections_capability_id};

/// Whether one configured peer answers. Its id is the peer's key.
#[myko_view_item]
#[derive(Eq)]
pub struct PeerConnection {
    pub id: Arc<str>,
    pub connection: NodeConnection,
    pub last_error: Option<String>,
}

#[derive(Clone)]
pub struct PeerConnectionsState {
    writer: CellMap<Arc<str>, Arc<PeerConnection>, CellMutable>,
    nodes: CellMap<Arc<str>, Arc<PeerConnection>, CellImmutable>,
}

impl std::fmt::Debug for PeerConnectionsState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PeerConnectionsState")
            .finish_non_exhaustive()
    }
}

impl PeerConnectionsState {
    pub fn new(nodes: Vec<PeerConnection>) -> Self {
        let writer = CellMap::new();
        writer.replace_all(
            nodes
                .into_iter()
                .map(|node| (Arc::clone(&node.id), Arc::new(node)))
                .collect(),
        );
        let nodes = writer.clone().lock();
        Self { writer, nodes }
    }

    pub fn publish(&self, nodes: Vec<PeerConnection>) {
        self.writer.replace_all(
            nodes
                .into_iter()
                .map(|node| (Arc::clone(&node.id), Arc::new(node)))
                .collect(),
        );
    }

    pub fn invalidate(&self, reason: impl Into<String>) {
        tracing::warn!(reason = %reason.into(), "peer connections invalidated");
        self.writer.replace_all(Vec::new());
    }
}

/// Whether each configured peer answers right now.
#[myko_view(PeerConnection, item = Peer)]
#[derive(Copy, PartialEq, Eq)]
pub struct PeerConnectionsView {
    pub source_node: NodeId,
}

impl ViewHandler for PeerConnectionsView {
    fn source_node(&self, _local_node: NodeId) -> Option<NodeId> {
        Some(self.source_node)
    }

    fn scope_id(&self, _local_node: NodeId) -> Option<myko_federation::ScopeId> {
        Some(peer_scope(self.source_node))
    }

    fn required_capabilities(&self) -> Vec<myko_federation::CapabilityId> {
        vec![peer_connections_capability_id()]
    }

    fn build_cell(
        context: ViewBuildArgs<Self>,
    ) -> Result<impl myko::view::ViewBuildOutput<Item = Self::Item>, String> {
        Ok(myko::view::LocalView::new(
            context
                .resource::<PeerConnectionsState>()
                .map_err(|error| error.to_string())?
                .nodes
                .clone(),
        ))
    }
}

pub fn project_connections(
    peers: &BTreeMap<EndpointId, ConfiguredPeer>,
    statuses: &[PeerSyncStatus],
) -> Vec<PeerConnection> {
    let statuses = statuses
        .iter()
        .map(|status| (status.peer.id, status))
        .collect::<BTreeMap<_, _>>();
    peers
        .keys()
        .map(|endpoint| {
            let status = statuses.get(endpoint);
            PeerConnection {
                id: Arc::from(endpoint.to_string()),
                connection: if status.is_some_and(|current| current.connected) {
                    NodeConnection::Connected
                } else {
                    NodeConnection::Absent
                },
                last_error: status.and_then(|current| current.last_error.clone()),
            }
        })
        .collect()
}

#[derive(Debug)]
pub struct PeerConnectionsGuard {
    stopping: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl PeerConnectionsGuard {
    pub fn start(
        peers: Arc<Mutex<BTreeMap<EndpointId, ConfiguredPeer>>>,
        supervisor: Arc<PeerSupervisor>,
        state: PeerConnectionsState,
    ) -> Self {
        let (stopping, mut stop) = watch::channel(false);
        let mut updates = supervisor.subscribe_statuses();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() {
                            break;
                        }
                    }
                    changed = updates.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let Ok(peers) = peers.lock() else {
                            break;
                        };
                        let Ok(statuses) = supervisor.statuses() else {
                            break;
                        };
                        state.publish(project_connections(&peers, &statuses));
                    }
                }
            }
        });
        Self {
            stopping,
            task: Some(task),
        }
    }

    pub async fn shutdown(mut self) {
        self.stopping.send_replace(true);
        if let Some(task) = self.task.take() {
            let _stopped = task.await;
        }
    }
}

impl Drop for PeerConnectionsGuard {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}
