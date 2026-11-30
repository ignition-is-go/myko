//! A node, where it is right now, and the nodes connected to this one.
//!
//! A node is a running copy of the runtime with its own identity, a key. It is
//! not a principal: which principal a node acts for is a slip, and nothing
//! here names one. [`Node`] describes a node and changes rarely.
//! [`NodePresence`] says where the node is now, is written by whichever node
//! can see it, and is never authoritative.

use std::sync::Arc;

use hyphae::{JoinExt, LeftSemiJoinExt, MapExt};
use myko_macros::{myko_command, myko_report, myko_report_output, myko_view};

use crate::{
    prelude::*,
    report::{ReportContext, ReportHandler},
    server::client_registry,
};

/// How much of what it watches a node keeps.
#[myko_subtype(derive(Copy, Eq, PartialOrd, Ord, Hash))]
pub enum KeepingRole {
    /// Keeps nothing and shows what a node sends it.
    Screen,
    /// Keeps current state, plus history back to a point set by a policy.
    Cached,
    /// Keeps current state and all history.
    Archive,
}

/// Whether what a node writes takes effect by itself.
#[myko_subtype(derive(Copy, Eq, PartialOrd, Ord, Hash))]
pub enum WriteRole {
    /// The node runs where nobody controls the code, such as a browser tab,
    /// so a node that commits checks each change it sends.
    Propose,
    /// The node's changes take effect as it makes them.
    Commit,
}

/// The machine a node runs on.
#[myko_subtype(derive(Default, Eq))]
pub struct NodeHardware {
    pub model: Option<String>,
    pub hostname: Option<String>,
}

/// One node. Its id is the node's key in text form: the transport key where
/// the transport proves one, and otherwise the id the node's process or
/// connection was given.
#[myko_item(id = NodeKey)]
#[derive(Eq)]
pub struct Node {
    #[searchable]
    pub name: String,
    pub hardware: NodeHardware,
    pub keeping: KeepingRole,
    pub writing: WriteRole,
}
crate::mark_framework_typegen_type!(NodeKey);

impl Node {
    /// A node with no hardware recorded.
    pub fn new(
        id: impl Into<NodeKey>,
        name: impl Into<String>,
        keeping: KeepingRole,
        writing: WriteRole,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            hardware: NodeHardware::default(),
            keeping,
            writing,
        }
    }
}

/// One way to reach a node, or the place it was seen.
#[myko_subtype(derive(Eq))]
pub enum NodeAddress {
    /// A WebSocket listener other nodes dial.
    Listener { host: String, port: u16 },
    /// The remote socket a connected node was seen from. Nothing dials it.
    Remote { socket: String },
    /// A native endpoint, dialled by the node's key: the history it serves,
    /// the relays that forward to it and the sockets it was bound to when it
    /// wrote this.
    Endpoint {
        history: String,
        relays: Vec<String>,
        direct: Vec<String>,
    },
}

/// Where a node is right now. Its id is the node's key, so a node has at most
/// one. It is withdrawn when the node that wrote it stops seeing the node, and
/// a stored one proves nothing: see [`ConnectedNodes`].
#[myko_item]
#[derive(Eq)]
pub struct NodePresence {
    #[belongs_to(Node)]
    pub node_id: NodeKey,
    /// The node that wrote this: the node itself for its own listener, or the
    /// node holding its connection.
    pub seen_by: NodeKey,
    pub addresses: Vec<NodeAddress>,
    /// The node's software version, when the writer knows it.
    pub version: Option<String>,
    /// ISO timestamp of the node's start, or of its connection.
    pub started_at: String,
}

impl NodePresence {
    /// The first listener address, for a node that can be dialled.
    #[must_use]
    pub fn listener(&self) -> Option<(&str, u16)> {
        self.addresses.iter().find_map(|address| match address {
            NodeAddress::Listener { host, port } => Some((host.as_str(), *port)),
            NodeAddress::Remote { .. } | NodeAddress::Endpoint { .. } => None,
        })
    }

    /// Whether the node wrote this about itself.
    #[must_use]
    pub fn is_own(&self) -> bool {
        self.seen_by == self.node_id
    }
}

/// The node that received the request.
#[myko_query(Node)]
pub struct GetLocalNode {}

impl QueryHandler for GetLocalNode {
    fn test_entity(ctx: QueryTestContext<Self>) -> bool {
        ctx.item.id.as_ref() == ctx.query_context.req.host_id.to_string()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Result<Option<impl crate::query::QueryBuildOutput>, String>
    where
        Self: Send + Sync + 'static,
    {
        Ok({
            let host_id: Arc<str> = ctx
                .query_context
                .query_context
                .req
                .host_id
                .to_string()
                .into();
            let store = ctx
                .query_context
                .registry()
                .get_or_create(Node::ENTITY_NAME_STATIC);
            Some(crate::query::build_ids_source_map(&store, &[host_id]))
        })
    }
}

/// The presence other nodes wrote about themselves: the nodes this one can
/// dial.
#[myko_query(NodePresence)]
pub struct GetPeerPresences {}

impl QueryHandler for GetPeerPresences {
    fn test_entity(ctx: QueryTestContext<Self>) -> bool {
        ctx.item.is_own() && ctx.item.id.as_ref() != ctx.query_context.req.host_id.to_string()
    }
}

/// Nodes with a live connection to this node.
///
/// A stored `Node` whose connection has gone is excluded: only a node whose
/// session is registered here counts. Connections held by other nodes are not
/// seen from here.
#[myko_view(Node)]
pub struct ConnectedNodes {}

impl ViewHandler for ConnectedNodes {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl crate::view::ViewBuildOutput<Item = Self::Item>, String>
    where
        Self: Send + Sync + 'static,
    {
        Ok({
            crate::view::LocalView::new({
                ctx.view_context
                    .query_map_by_str(GetAllNodes {})?
                    .left_semi_join_by(
                        client_registry().connected_ids(),
                        |node_id, _| node_id.clone(),
                        |node_id, ()| node_id.clone(),
                    )
            })
        })
    }
}

/// Whether a node has a live connection to this node.
#[myko_subtype(derive(Copy, Eq))]
pub enum NodeConnection {
    Connected,
    Absent,
}

#[myko_report_output]
#[derive(Eq)]
pub struct NodeConnectionStatusOutput {
    pub connection: NodeConnection,
}

/// Whether one node has a live connection to this node. Stored presence is
/// not consulted.
#[myko_report(NodeConnectionStatusOutput)]
pub struct NodeConnectionStatus {
    pub node_id: NodeKey,
}

impl ReportHandler for NodeConnectionStatus {
    type Output = NodeConnectionStatusOutput;

    fn compute(
        &self,
        _ctx: ReportContext,
    ) -> Result<impl crate::report::ReportBuildOutput<Self::Output>, String> {
        Ok({
            let node_id: Arc<str> = self.node_id.clone().into();
            client_registry()
                .watch_connected(&node_id)
                .map(|connected| {
                    Arc::new(NodeConnectionStatusOutput {
                        connection: if *connected {
                            NodeConnection::Connected
                        } else {
                            NodeConnection::Absent
                        },
                    })
                })
                .materialize()
        })
    }
}

/// The node that received the request, its presence and its connections.
#[myko_report_output]
#[derive(Eq)]
pub struct LocalNodeStatsOutput {
    pub node: Option<Arc<Node>>,
    pub presence: Option<Arc<NodePresence>>,
    /// Stored presences this node wrote for nodes connected to it.
    pub connection_count: usize,
    /// Seconds since `started_at` of this node's presence.
    pub uptime_seconds: Option<i64>,
}

#[myko_report(LocalNodeStatsOutput)]
pub struct LocalNodeStats {}

impl ReportHandler for LocalNodeStats {
    type Output = LocalNodeStatsOutput;

    fn compute(
        &self,
        ctx: ReportContext,
    ) -> Result<impl crate::report::ReportBuildOutput<Self::Output>, String> {
        Ok({
            let host_id: Arc<str> = ctx.host_id().to_string().into();
            let nodes = ctx.query_map_by_str(GetLocalNode {})?.items().materialize();
            let presences = ctx
                .query_map_by_str(GetAllNodePresences {})?
                .items()
                .materialize();
            nodes
                .join(presences)
                .map(move |(nodes, presences)| {
                    let node = nodes.first().cloned();
                    let presence = presences
                        .iter()
                        .find(|presence| presence.id.as_ref() == host_id.as_ref())
                        .cloned();
                    let connection_count = presences
                        .iter()
                        .filter(|presence| {
                            presence.seen_by.as_ref() == host_id.as_ref() && !presence.is_own()
                        })
                        .count();
                    let uptime_seconds = presence.as_ref().and_then(|presence| {
                        chrono::DateTime::parse_from_rfc3339(&presence.started_at)
                            .ok()
                            .map(|started| {
                                chrono::Utc::now()
                                    .signed_duration_since(started.with_timezone(&chrono::Utc))
                                    .num_seconds()
                            })
                    });
                    Arc::new(LocalNodeStatsOutput {
                        node,
                        presence,
                        connection_count,
                        uptime_seconds,
                    })
                })
                .materialize()
        })
    }
}

/// A connected node's choice to read state as of an earlier time.
///
/// It is an option of the connection's reads, not a description of the node,
/// so it is kept apart from [`NodePresence`] and goes when the node's entry
/// does.
#[myko_item]
#[derive(Eq)]
pub struct Windback {
    #[belongs_to(Node)]
    pub node_id: NodeKey,
    /// ISO timestamp the node reads as of.
    pub at: Arc<str>,
}

#[myko_report_output]
#[derive(Eq)]
pub struct WindbackStatusOutput {
    /// ISO timestamp the requesting node reads as of, when it has set one.
    pub windback: Option<Arc<str>>,
}

/// The windback time of the requesting node.
#[myko_report(WindbackStatusOutput)]
pub struct WindbackStatus {}

impl ReportHandler for WindbackStatus {
    type Output = WindbackStatusOutput;

    fn request_cache_scope() -> RequestCacheScope {
        RequestCacheScope::PerNode
    }

    fn compute(
        &self,
        ctx: ReportContext,
    ) -> Result<impl crate::report::ReportBuildOutput<Self::Output>, String> {
        Ok({
            let node_id = ctx.node_key().map_or_else(Arc::<str>::default, Arc::from);
            let store = ctx.registry().get_or_create(Windback::ENTITY_NAME_STATIC);

            store.get(&node_id).map(|windback| {
                let windback = windback
                    .as_ref()
                    .and_then(|windback| windback.as_any().downcast_ref::<Windback>())
                    .map(|windback| windback.at.clone());
                Arc::new(WindbackStatusOutput { windback })
            })
        })
    }
}

fn requesting_node(
    ctx: &crate::command::CommandContext,
    command: &str,
) -> Result<NodeKey, crate::command::CommandError> {
    ctx.node_key()
        .map(|node_id| NodeKey::from(Arc::<str>::from(node_id)))
        .ok_or_else(|| {
            crate::command::CommandError::new(
                ctx.tx(),
                command,
                "windback belongs to a connected node, and this request has none",
            )
        })
}

/// Reads of the requesting node return state as of `windback`.
#[myko_command(bool)]
pub struct SetWindbackTime {
    /// ISO timestamp to wind back to
    pub windback: Arc<str>,
}

impl crate::command::CommandHandler for SetWindbackTime {
    fn execute(
        self,
        ctx: crate::command::CommandContext,
    ) -> Result<bool, crate::command::CommandError> {
        let node_id = requesting_node(&ctx, "SetWindbackTime")?;
        ctx.emit_set(&Windback {
            id: WindbackId::from(Arc::<str>::from(node_id.clone())),
            node_id,
            at: self.windback,
        })?;
        Ok(true)
    }
}

/// Reads of the requesting node return live state again.
#[myko_command(bool)]
pub struct ClearWindbackTime {}

impl crate::command::CommandHandler for ClearWindbackTime {
    fn execute(
        self,
        ctx: crate::command::CommandContext,
    ) -> Result<bool, crate::command::CommandError> {
        let node_id = requesting_node(&ctx, "ClearWindbackTime")?;
        let windback = ctx.exec_report(GetWindbackById {
            id: WindbackId::from(Arc::<str>::from(node_id)),
        })?;
        if let Some(windback) = windback {
            ctx.emit_del(&*windback)?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{MEvent, MEventType};

    #[test]
    fn a_node_survives_its_wire_form() {
        let node = Node::new("key", "stage left", KeepingRole::Archive, WriteRole::Commit);
        let event = MEvent::from_item(&node, MEventType::SET, "tx");
        let parsed: Node = serde_json::from_value(event.item.clone()).expect("node from event");
        assert_eq!(parsed, node);
    }
}
