//! A runtime's own `Node`, the nodes connected to it, and ownership when a
//! node's presence goes.

#![allow(clippy::expect_used)]

use std::{sync::Arc, time::Duration};

use futures_util::SinkExt;
use myko::{
    entities::node::{
        ConnectedNodes, KeepingRole, Node, NodeAddress, NodeConnection, NodeConnectionStatus,
        NodeKey, NodePresence, WriteRole,
    },
    item::AnyItem,
    prelude::*,
    server::MykoServerContext,
};
use myko_server::{MykoServer, NodeOwnershipManager, peer_registry::PeerRegistryConfig};
use tokio::time::timeout;

pub mod lease {
    use std::sync::Arc;

    use myko::prelude::*;

    #[myko_item]
    pub struct Lease {
        pub label: String,
        #[node_owned]
        pub owner: Arc<str>,
    }
}

use lease::Lease;

fn rows<T: Clone + 'static>(ctx: &MykoServerContext, entity_type: &str) -> Vec<T> {
    ctx.registry
        .get_or_create(entity_type)
        .snapshot()
        .into_iter()
        .filter_map(|(_, item)| item.as_any().downcast_ref::<T>().cloned())
        .collect()
}

fn nodes(ctx: &MykoServerContext) -> Vec<Node> {
    rows(ctx, Node::ENTITY_NAME_STATIC)
}

fn presences(ctx: &MykoServerContext) -> Vec<NodePresence> {
    rows(ctx, NodePresence::ENTITY_NAME_STATIC)
}

async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let waited = timeout(Duration::from_secs(10), async {
        while !holds() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(waited.is_ok(), "timed out waiting until {what}");
}

async fn free_port() -> u16 {
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("probe listener");
    probe.local_addr().expect("probe address").port()
}

struct Running {
    server: Arc<MykoServer>,
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn running(listener: Option<PeerRegistryConfig>) -> Running {
    let port = free_port().await;
    let mut builder =
        MykoServer::builder().with_bind_addr(std::net::SocketAddr::from(([127, 0, 0, 1], port)));
    if let Some(listener) = listener {
        builder = builder.with_peer_registry(listener);
    }
    let server = Arc::new(builder.build());
    let runtime = server.clone();
    let task = tokio::spawn(async move {
        let _stopped = runtime.run().await;
    });
    let ctx = server.ctx();
    until("the runtime publishes its own node", || {
        !nodes(&ctx).is_empty()
    })
    .await;
    Running { server, port, task }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runtime_publishes_its_own_node_and_presence_at_start() {
    let running = running(Some(PeerRegistryConfig {
        address: "127.0.0.1".into(),
        port: 4455,
        version: "9.9.9".into(),
    }))
    .await;
    let ctx = running.server.ctx();
    let key = running.server.host_id.to_string();

    let own = nodes(&ctx);
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].id.as_ref(), key);
    assert_eq!(own[0].writing, WriteRole::Commit);
    // No durable log is configured, so the runtime holds current state only.
    assert_eq!(own[0].keeping, KeepingRole::Cached);
    assert_eq!(
        own[0].hardware.hostname.as_deref(),
        Some(own[0].name.as_str())
    );

    let presence = presences(&ctx);
    assert_eq!(presence.len(), 1);
    assert_eq!(presence[0].node_id.as_ref(), key);
    assert!(presence[0].is_own());
    assert_eq!(presence[0].listener(), Some(("127.0.0.1", 4455)));
    assert_eq!(presence[0].version.as_deref(), Some("9.9.9"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_is_a_proposing_node_with_presence_until_it_closes() {
    let running = running(None).await;
    let ctx = running.server.ctx();
    let host = running.server.host_id.to_string();

    let (mut socket, _response) = {
        let url = format!("ws://127.0.0.1:{}/myko", running.port);
        let mut attempt = tokio_tungstenite::connect_async(&url).await;
        for _ in 0..200 {
            if attempt.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            attempt = tokio_tungstenite::connect_async(&url).await;
        }
        attempt.expect("connect to the runtime")
    };

    until("the connection has a node and a presence", || {
        nodes(&ctx).len() == 2 && presences(&ctx).len() == 2
    })
    .await;
    let session = nodes(&ctx)
        .into_iter()
        .find(|node| node.id.as_ref() != host)
        .expect("the connected node");
    assert_eq!(session.writing, WriteRole::Propose);
    assert_eq!(session.keeping, KeepingRole::Cached);
    let presence = presences(&ctx)
        .into_iter()
        .find(|presence| presence.node_id == session.id)
        .expect("the connected node's presence");
    assert_eq!(presence.seen_by.as_ref(), host);
    assert!(matches!(
        presence.addresses.as_slice(),
        [NodeAddress::Remote { .. }]
    ));

    let request = ctx.new_server_transaction();
    let connected = ctx
        .view(ConnectedNodes {}, request.clone())
        .expect("connected nodes view");
    let status = ctx
        .report(
            NodeConnectionStatus {
                node_id: session.id.clone(),
            },
            request.clone(),
        )
        .expect("connection status report");
    let session_key: Arc<str> = session.id.clone().into();
    until("the connected node is live", || {
        connected.get_value(&session_key).is_some()
            && status.read_current().map(|status| status.connection)
                == Ok(NodeConnection::Connected)
    })
    .await;
    assert!(
        connected
            .get_value(&Arc::<str>::from(host.as_str()))
            .is_none(),
        "the runtime is not connected to itself"
    );

    socket.close(None).await.expect("close the connection");
    drop(socket);
    until("the connected node and its presence are withdrawn", || {
        nodes(&ctx).iter().all(|node| node.id.as_ref() == host)
            && presences(&ctx)
                .iter()
                .all(|presence| presence.node_id.as_ref() == host)
    })
    .await;
    until("the withdrawn node is no longer live", || {
        connected.get_value(&session_key).is_none()
            && status.read_current().map(|status| status.connection) == Ok(NodeConnection::Absent)
    })
    .await;

    let never_connected = ctx
        .report(
            NodeConnectionStatus {
                node_id: NodeKey::from(Arc::<str>::from("never-connected")),
            },
            request,
        )
        .expect("connection status report");
    assert_eq!(
        never_connected
            .read_current()
            .map(|status| status.connection),
        Ok(NodeConnection::Absent)
    );
    assert_eq!(nodes(&ctx).len(), 1, "only the runtime's own node remains");
    assert_eq!(presences(&ctx).len(), 1);
}

fn own_presence(key: &str) -> (Node, NodePresence) {
    let key = NodeKey::from(Arc::<str>::from(key));
    (
        Node::new(
            key.clone(),
            key.to_string(),
            KeepingRole::Archive,
            WriteRole::Commit,
        ),
        NodePresence {
            id: Arc::<str>::from(key.clone()).into(),
            node_id: key.clone(),
            seen_by: key,
            addresses: Vec::new(),
            version: None,
            started_at: "2026-11-30T00:00:00Z".into(),
        },
    )
}

fn lease_owner(ctx: &MykoServerContext) -> Option<String> {
    ctx.registry
        .get_or_create(Lease::ENTITY_NAME_STATIC)
        .snapshot()
        .into_iter()
        .find_map(|(_, item)| AnyItem::node_owner(item.as_ref()).map(str::to_owned))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_owned_by_a_node_is_claimed_when_that_nodes_presence_goes() {
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    let here = server.host_id.to_string();

    let (node, presence) = own_presence(&here);
    ctx.set(&node).expect("this node");
    ctx.set(&presence).expect("this node's presence");
    let (other, other_presence) = own_presence("other-node");
    ctx.set(&other).expect("other node");
    ctx.set(&other_presence).expect("other node's presence");
    ctx.set(&Lease {
        id: "lease".into(),
        label: "lease".into(),
        owner: "other-node".into(),
    })
    .expect("lease owned by the other node");
    ctx.settle();

    NodeOwnershipManager::claim_orphaned(&ctx).expect("claim");
    ctx.settle();
    assert_eq!(
        lease_owner(&ctx).as_deref(),
        Some("other-node"),
        "a node with presence keeps what it owns"
    );

    let _watch = NodeOwnershipManager::watch_peer_deaths(&ctx).expect("ownership watch");
    ctx.del(&other_presence)
        .expect("withdraw the other node's presence");
    until(
        "the lease moves to the node that still has presence",
        || {
            ctx.settle();
            lease_owner(&ctx).as_deref() == Some(here.as_str())
        },
    )
    .await;
}
