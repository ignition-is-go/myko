//! Writes and withdraws the `Node` and `NodePresence` rows of this runtime
//! and of the nodes connected to it.

use std::{net::SocketAddr, sync::Arc};

use hyphae::{Materialize, Signal, SubscriptionGuard, Watchable};
use myko::{
    entities::node::{
        GetAllNodePresences, KeepingRole, Node, NodeAddress, NodeHardware, NodeKey, NodePresence,
        NodePresenceId, WriteRole,
    },
    prelude::*,
    server::MykoServerContext,
};

use crate::peer_registry::PeerRegistryConfig;

fn presence_id(key: &NodeKey) -> NodePresenceId {
    NodePresenceId::from(Arc::<str>::from(key.clone()))
}

/// This runtime's own node and where it listens.
pub struct LocalNode {
    node: Node,
    presence: NodePresence,
}

impl LocalNode {
    pub fn describe(
        ctx: &MykoServerContext,
        keeping: KeepingRole,
        listener: Option<&PeerRegistryConfig>,
    ) -> Self {
        let key = NodeKey::from(Arc::<str>::from(ctx.host_id.to_string()));
        let hostname = gethostname::gethostname().to_string_lossy().into_owned();
        Self {
            node: Node {
                id: key.clone(),
                name: hostname.clone(),
                hardware: NodeHardware {
                    model: None,
                    hostname: Some(hostname),
                },
                keeping,
                writing: WriteRole::Commit,
            },
            presence: NodePresence {
                id: presence_id(&key),
                node_id: key.clone(),
                seen_by: key,
                addresses: listener
                    .map(|listener| NodeAddress::Listener {
                        host: listener.address.clone(),
                        port: listener.port,
                    })
                    .into_iter()
                    .collect(),
                version: listener.map(|listener| listener.version.clone()),
                started_at: chrono::Utc::now().to_rfc3339(),
            },
        }
    }

    fn publish(&self, ctx: &MykoServerContext) {
        if let Err(error) = ctx.set(&self.node) {
            tracing::error!("Failed to publish this node: {error}");
        }
        if let Err(error) = ctx.set(&self.presence) {
            tracing::error!("Failed to publish this node's presence: {error}");
        }
    }

    /// Publishes this node and puts it back whenever its presence goes
    /// missing, for as long as the guard lives.
    pub fn advertise(self, ctx: &MykoServerContext) -> Result<SubscriptionGuard, String> {
        self.publish(ctx);
        let presences = ctx
            .query_map(GetAllNodePresences {}, ctx.new_server_transaction())?
            .items()
            .materialize();
        let ctx = ctx.clone();
        Ok(presences.subscribe(move |signal| {
            if let Signal::Value(presences) = signal
                && !presences
                    .iter()
                    .any(|presence| presence.id == self.presence.id)
            {
                tracing::info!("This node {} is missing; publishing it again", self.node.id);
                self.publish(&ctx);
            }
        }))
    }
}

/// Publishes the node behind a new connection. It proposes: what it sends is
/// checked here before it takes effect.
pub fn publish_session(ctx: &MykoServerContext, key: Arc<str>, addr: SocketAddr) -> NodeKey {
    let key = NodeKey::from(key);
    let node = Node::new(
        key.clone(),
        addr.to_string(),
        KeepingRole::Cached,
        WriteRole::Propose,
    );
    let presence = NodePresence {
        id: presence_id(&key),
        node_id: key.clone(),
        seen_by: NodeKey::from(Arc::<str>::from(ctx.host_id.to_string())),
        addresses: vec![NodeAddress::Remote {
            socket: addr.to_string(),
        }],
        version: None,
        started_at: chrono::Utc::now().to_rfc3339(),
    };
    if let Err(error) = ctx.set(&node) {
        tracing::error!("Failed to publish connected node: {error}");
    }
    if let Err(error) = ctx.set(&presence) {
        tracing::error!("Failed to publish connected node's presence: {error}");
    }
    tracing::info!("Node connected: {} from {}", key, addr);
    key
}

fn delete_node(ctx: &MykoServerContext, key: &str) {
    let nodes = ctx.registry.get_or_create(Node::ENTITY_NAME_STATIC);
    let Some(node) = nodes.get_value(&Arc::<str>::from(key)) else {
        return;
    };
    // NOTE(ts): deleting the node cascades to its presence and windback.
    if let Err(error) = ctx.del_dyn(node) {
        tracing::error!("Failed to withdraw node {key}: {error}");
    }
}

/// Withdraws a node that is gone, and with it every node whose presence it
/// wrote: those were its connections, and nothing else can see them.
pub fn withdraw(ctx: &MykoServerContext, key: &str) {
    let presences = ctx.registry.get_or_create(NodePresence::ENTITY_NAME_STATIC);
    for (id, presence) in presences.snapshot() {
        let hosted = presence
            .as_any()
            .downcast_ref::<NodePresence>()
            .is_some_and(|presence| presence.seen_by.as_ref() == key && !presence.is_own());
        if hosted {
            delete_node(ctx, &id);
        }
    }
    delete_node(ctx, key);
}

/// Withdraws the nodes other runtimes wrote about themselves that nothing can
/// confirm: with no listener to dial, a stored presence is the only sign of
/// them, and an earlier run of this runtime leaves exactly that behind.
pub fn withdraw_unconfirmable(ctx: &MykoServerContext) {
    let own = ctx.host_id.to_string();
    let presences = ctx.registry.get_or_create(NodePresence::ENTITY_NAME_STATIC);
    for (id, presence) in presences.snapshot() {
        let stale = presence
            .as_any()
            .downcast_ref::<NodePresence>()
            .is_some_and(|presence| presence.is_own() && presence.listener().is_none());
        if stale && id.as_ref() != own {
            withdraw(ctx, &id);
        }
    }
}
