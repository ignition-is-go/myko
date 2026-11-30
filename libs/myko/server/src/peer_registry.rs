//! Peer registry: connections to the other nodes that listen.
//!
//! Convergence model:
//! - Desired peers are the listener presences other nodes wrote about themselves.
//! - Actual peers are active RAII handles keyed by node key.
//! - Reconcile only performs set-difference operations:
//!   - create missing handles
//!   - drop extra handles
//! - Handles self-terminate on disconnect/id-mismatch and are re-created only
//!   by future snapshots.

use std::sync::Arc;

use dashmap::DashMap;
use hyphae::{Cell, CellImmutable, Materialize, Signal, SubscriptionGuard, TapExt, Watchable};
use myko::{
    entities::node::{GetPeerPresences, NodeKey, NodePresence},
    server::MykoServerContext,
};
use tracing::info;

use crate::node_presence;

mod peer_connection_handle;
use peer_connection_handle::{PeerConnectionHandle, PeerState};

/// Status of a peer connection.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PeerStatus {
    pub peer_id: String,
    pub is_connected: bool,
    pub is_alive: bool,
    pub latency_ms: Option<u64>,
    pub last_seen: Option<String>,
}

/// Peer registry for managing connections to the other nodes that listen.
pub struct PeerRegistry {
    _peers_guard: SubscriptionGuard,
    _connections: Arc<DashMap<NodeKey, PeerConnectionHandle>>,
    _remove_guards: Arc<DashMap<NodeKey, SubscriptionGuard>>,
}

#[derive(Debug, Clone)]
pub struct PeerRegistryConfig {
    pub address: String,
    pub port: u16,
    pub version: String,
}

impl PeerRegistry {
    fn reconcile_peer_snapshot<T>(
        peers: &T,
        local_address: &str,
        local_port: u16,
        ctx: &MykoServerContext,
        connections: &Arc<DashMap<NodeKey, PeerConnectionHandle>>,
        remove_guards: &Arc<DashMap<NodeKey, SubscriptionGuard>>,
    ) where
        T: AsRef<[Arc<NodePresence>]>,
    {
        tracing::info!(
            "Current Peers: {}",
            peers
                .as_ref()
                .iter()
                .filter_map(|peer| Some((peer, peer.listener()?)))
                .map(|(peer, (host, port))| format!("{}/{host}:{port}", peer.node_id))
                .collect::<Vec<String>>()
                .join(", ")
        );

        for peer in peers.as_ref() {
            let Some((host, port)) = peer.listener() else {
                continue;
            };
            let (host, port) = (host.to_owned(), port);
            // Another node claiming this listener is an earlier run of this
            // one, so it is withdrawn.
            if host == local_address && port == local_port {
                tracing::warn!("Withdrawing stale node: {}:{host}:{port}", peer.node_id);
                ctx.unregister_peer_client(peer.node_id.as_ref());
                node_presence::withdraw(ctx, peer.node_id.as_ref());
                continue;
            }

            if connections.contains_key(&peer.node_id) {
                continue;
            }

            let handle = PeerConnectionHandle::new(peer.node_id.clone(), &host, port);

            let remove_connection_handles = connections.clone();
            let remove_state_guards = remove_guards.clone();
            let remove_key = peer.node_id.clone();
            let remove_ctx = ctx.clone();

            let state_guard = handle.signal_state.subscribe(move |state| {
                if let Signal::Value(v) = state
                    && v.as_ref() == &PeerState::Delete
                {
                    tracing::warn!("Withdrawing node: {remove_key}:{host}:{port}");
                    remove_connection_handles.remove(&remove_key);
                    remove_state_guards.remove(&remove_key);
                    remove_ctx.unregister_peer_client(remove_key.as_ref());
                    node_presence::withdraw(&remove_ctx, remove_key.as_ref());
                }
            });

            let peer_key = peer.node_id.clone();
            ctx.register_peer_client(peer_key.clone(), handle.client());
            connections.insert(peer_key.clone(), handle);
            remove_guards.insert(peer_key, state_guard);
        }
    }

    fn spawn_peer_reconcile_guard(
        peer_presences: Cell<Vec<Arc<NodePresence>>, CellImmutable>,
        local_address: String,
        local_port: u16,
        ctx: MykoServerContext,
        connections: Arc<DashMap<NodeKey, PeerConnectionHandle>>,
        remove_guards: Arc<DashMap<NodeKey, SubscriptionGuard>>,
    ) -> SubscriptionGuard {
        peer_presences
            .tap(move |peers| {
                Self::reconcile_peer_snapshot(
                    peers,
                    &local_address,
                    local_port,
                    &ctx,
                    &connections,
                    &remove_guards,
                );
            })
            .materialize()
            .subscribe(|_| {})
    }

    /// Builds the peer registry and starts its live query subscriptions.
    ///
    /// # Errors
    ///
    /// Returns an error when a required query subscription cannot be built.
    pub fn new(ctx: MykoServerContext, config: PeerRegistryConfig) -> Result<Self, String> {
        let server_req = ctx.new_server_transaction();

        let connections = Arc::new(DashMap::new());
        let remove_guards = Arc::new(DashMap::new());
        let peer_presences = ctx
            .query_map(GetPeerPresences {}, server_req)?
            .items()
            .materialize();
        let peer_sub = Self::spawn_peer_reconcile_guard(
            peer_presences,
            config.address.clone(),
            config.port,
            ctx.clone(),
            connections.clone(),
            remove_guards.clone(),
        );
        drop(ctx);
        drop(config);

        Ok(Self {
            _peers_guard: peer_sub,
            _connections: connections,
            _remove_guards: remove_guards,
        })
    }

    pub fn shutdown(&self) {
        info!("PeerRegistry shutting down");
    }
}

impl Drop for PeerRegistry {
    fn drop(&mut self) {
        tracing::warn!("Dropping Peer Registry");
        self.shutdown();
    }
}
