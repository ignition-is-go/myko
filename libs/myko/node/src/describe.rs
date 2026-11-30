//! What a node says about itself: its [`Node`], and its [`NodePresence`]
//! inside it.
//!
//! The node writes both under its transport key. Once it carries a slip, its
//! principal owns its `Node`, and it serves the walk from its `Node` through
//! [`PresenceOf`] only to nodes whose slip names the same principal. Each of
//! those holds a copy of both and sees a rename or a new address when it is
//! written. Every node that links it asks for that walk, served or not, and
//! the open stream is how it knows the node answers.

use std::sync::Arc;

use myko::{
    CommandContext, CommandError, CommandHandler,
    entities::node::{
        KeepingRole, Node, NodeAddress, NodeHardware, NodeKey, NodePresence, NodePresenceId,
        WriteRole,
    },
    myko_command, myko_edge,
};
use myko_federation::{CapabilityId, NodeId, Walk};
use myko_iroh::{EndpointAddr, EndpointId, IrohReplicator, NativeNodeDescriptor};

use crate::{iroh_replicator_capability_id, walks::settle};

/// How the application this node runs uses it. Given at open, and written
/// into the node's own [`Node`] every time it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeProfile {
    pub keeping: KeepingRole,
    /// What the platform calls the machine, such as "iPad".
    pub model: Option<String>,
}

impl NodeProfile {
    #[must_use]
    pub const fn new(keeping: KeepingRole) -> Self {
        Self {
            keeping,
            model: None,
        }
    }

    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

/// A node's presence, inside the node.
#[myko_edge(Node => NodePresence, contains)]
pub struct PresenceOf;

/// The key other nodes know a native node by.
#[must_use]
pub fn node_key(endpoint: EndpointId) -> NodeKey {
    NodeKey::from(endpoint.to_string())
}

/// The walk that copies one node's `Node` and its presence, and nothing else.
#[must_use]
pub fn description(key: &NodeKey) -> Walk {
    Walk::from::<Node>(key).only::<PresenceOf>()
}

/// How to dial the node a presence describes, if it wrote a native endpoint.
#[must_use]
pub fn dial(presence: &NodePresence) -> Option<NativeNodeDescriptor> {
    let id: EndpointId = presence.node_id.as_ref().parse().ok()?;
    presence.addresses.iter().find_map(|address| {
        let NodeAddress::Endpoint {
            history,
            relays,
            direct,
        } = address
        else {
            return None;
        };
        let endpoint = relays
            .iter()
            .filter_map(|relay| relay.parse().ok())
            .fold(EndpointAddr::new(id), EndpointAddr::with_relay_url);
        let endpoint = direct
            .iter()
            .filter_map(|socket| socket.parse().ok())
            .fold(endpoint, EndpointAddr::with_ip_addr);
        Some(NativeNodeDescriptor::new(
            NodeId::from_uuid(history.parse().ok()?),
            endpoint,
        ))
    })
}

fn endpoint_address(descriptor: &NativeNodeDescriptor) -> NodeAddress {
    NodeAddress::Endpoint {
        history: descriptor.node_id.to_string(),
        relays: descriptor
            .endpoint
            .relay_urls()
            .map(ToString::to_string)
            .collect(),
        direct: descriptor
            .endpoint
            .ip_addrs()
            .map(ToString::to_string)
            .collect(),
    }
}

fn default_node_name(node_id: NodeId) -> String {
    let short_id = node_id.to_string().chars().take(8).collect::<String>();
    format!("myko-{short_id}")
}

fn own_descriptor(context: &CommandContext) -> Result<NativeNodeDescriptor, CommandError> {
    Ok(context
        .resource::<IrohReplicator>()
        .map_err(|error| CommandError::reject(error.to_string()))?
        .descriptor())
}

fn own_node(context: &CommandContext, key: &NodeKey) -> Result<Option<Arc<Node>>, CommandError> {
    context.get::<Node>(key)
}

/// Writes this node's own `Node`: the name it already has, or a default one,
/// the machine it runs on, and how it keeps and writes.
#[myko_command(Node)]
pub struct DescribeNode {
    pub keeping: KeepingRole,
    pub model: Option<String>,
}

impl CommandHandler for DescribeNode {
    fn required_capabilities(&self) -> Vec<CapabilityId> {
        vec![iroh_replicator_capability_id()]
    }

    fn execute(self, context: CommandContext) -> Result<Node, CommandError> {
        let descriptor = own_descriptor(&context)?;
        let key = node_key(descriptor.endpoint.id);
        let name = own_node(&context, &key)?.map_or_else(
            || default_node_name(context.node_id()),
            |node| node.name.clone(),
        );
        let node = settle(
            &context,
            Node {
                id: key.clone(),
                name,
                hardware: NodeHardware {
                    model: self.model,
                    hostname: Some(myko_discovery::machine_hostname()),
                },
                keeping: self.keeping,
                writing: WriteRole::Commit,
            },
        )?;
        settle(
            &context,
            NodePresence {
                id: NodePresenceId::from(key.as_ref()),
                node_id: key.clone(),
                seen_by: key.clone(),
                addresses: vec![endpoint_address(&descriptor)],
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                started_at: context.created_at().to_owned(),
            },
        )?;
        let presence = NodePresenceId::from(key.as_ref());
        if context.edge::<PresenceOf>(&key, &presence)?.is_none() {
            context.connect(&key, &presence, PresenceOf)?;
        }
        Ok(node)
    }
}

/// Rewrites this node's presence with where its endpoint can be reached now.
#[myko_command]
pub struct RefreshPresence {}

impl CommandHandler for RefreshPresence {
    fn required_capabilities(&self) -> Vec<CapabilityId> {
        vec![iroh_replicator_capability_id()]
    }

    fn execute(self, context: CommandContext) -> Result<(), CommandError> {
        let descriptor = own_descriptor(&context)?;
        let key = node_key(descriptor.endpoint.id);
        let Some(presence) = context.get::<NodePresence>(&NodePresenceId::from(key.as_ref()))?
        else {
            return Err(CommandError::reject("this node has not described itself"));
        };
        settle(
            &context,
            NodePresence {
                addresses: vec![endpoint_address(&descriptor)],
                ..presence.as_ref().clone()
            },
        )
        .map(drop)
    }
}

/// Names this node. Every node of its principal sees the new name.
#[myko_command(Node)]
pub struct RenameNode {
    pub name: String,
}

impl CommandHandler for RenameNode {
    fn required_capabilities(&self) -> Vec<CapabilityId> {
        vec![iroh_replicator_capability_id()]
    }

    fn execute(self, context: CommandContext) -> Result<Node, CommandError> {
        let name = self.name.trim().to_owned();
        if name.is_empty() {
            return Err(CommandError::reject("a node's name must not be empty"));
        }
        let key = node_key(own_descriptor(&context)?.endpoint.id);
        let Some(node) = own_node(&context, &key)? else {
            return Err(CommandError::reject("this node has not described itself"));
        };
        settle(
            &context,
            Node {
                name,
                ..node.as_ref().clone()
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use myko_iroh::SecretKey;

    use super::*;

    #[test]
    fn a_presence_dials_the_endpoint_it_was_written_from() -> Result<(), String> {
        let key = SecretKey::generate().public();
        let relay = "https://relay.example.org./"
            .parse()
            .map_err(|error| format!("{error}"))?;
        let socket = "192.168.1.20:4433"
            .parse()
            .map_err(|error| format!("{error}"))?;
        let descriptor = NativeNodeDescriptor::new(
            NodeId::new(),
            EndpointAddr::new(key)
                .with_relay_url(relay)
                .with_ip_addr(socket),
        );
        let id = node_key(key);
        let presence = NodePresence {
            id: NodePresenceId::from(id.as_ref()),
            node_id: id.clone(),
            seen_by: id,
            addresses: vec![endpoint_address(&descriptor)],
            version: None,
            started_at: String::new(),
        };
        if dial(&presence) != Some(descriptor) {
            return Err(format!("presence dialled {:?}", dial(&presence)));
        }
        Ok(())
    }
}
