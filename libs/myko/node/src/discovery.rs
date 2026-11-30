//! Framework-owned LAN discovery configuration and live nearby-node view.

#![allow(clippy::expect_used)] // Infallible handler builders rely on validated host wiring.

use std::sync::Arc;

use hyphae::{CellImmutable, CellMap, CellMutable};
use myko::{
    CommandContext, CommandError, CommandHandler,
    entities::node::Node,
    myko_command, myko_item, myko_view, myko_view_item,
    view::{ViewBuildArgs, ViewHandler},
};
use myko_discovery::{DiscoveredNode, LanAdvertisement, LanDiscovery};
use myko_federation::{NodeHandle, NodeId};
use myko_iroh::NativeNodeDescriptor;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

use crate::{
    discovery_capability_id,
    peer::{PeerRoster, peer_scope},
    walks::settle,
};

/// Whether this node shows itself to, and looks for, other nodes on its LAN.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(myko_items::schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(crate = "myko_items::schemars"))]
#[serde(rename_all = "snake_case")]
pub enum LanPresence {
    /// Advertise this node and browse for others.
    Advertised,
    /// Neither advertise nor browse.
    Hidden,
}

/// Whether this node shows itself on its LAN. A setting of this node alone:
/// no edge leads to it, so no walk from anything else reaches it. What it
/// shows is its own [`Node`].
#[myko_item(filters = false, deletes = false)]
#[derive(Eq)]
pub struct LanDiscoverySetting {
    pub presence: LanPresence,
}

/// Changes whether this node advertises itself and discovers others on its
/// LAN.
#[myko_command(LanDiscoverySetting)]
pub struct ConfigureLanDiscovery {
    pub presence: LanPresence,
}

impl CommandHandler for ConfigureLanDiscovery {
    fn execute(self, context: CommandContext) -> Result<LanDiscoverySetting, CommandError> {
        settle(
            &context,
            LanDiscoverySetting {
                id: LanDiscoverySettingId::from(context.node_id().to_string()),
                presence: self.presence,
            },
        )
    }
}

#[derive(Clone)]
pub struct DiscoveryViewState {
    writer: CellMap<Arc<str>, Arc<DiscoveredNodeRow>, CellMutable>,
    nearby: CellMap<Arc<str>, Arc<DiscoveredNodeRow>, CellImmutable>,
    status: Arc<watch::Sender<LanDiscoveryStatus>>,
}

/// What LAN discovery on this node is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LanDiscoveryStatus {
    /// The node has not acted on its setting yet.
    Settling,
    /// The setting asks for nothing to be advertised.
    Hidden,
    /// The node listens on loopback only, so nobody nearby could reach it.
    LoopbackOnly,
    /// Advertising this node and browsing for others.
    Browsing,
    /// The platform refused to start multicast discovery.
    Failed(String),
}

impl std::fmt::Debug for DiscoveryViewState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DiscoveryViewState")
            .finish_non_exhaustive()
    }
}

impl DiscoveryViewState {
    pub fn new() -> Self {
        let writer = CellMap::new();
        let nearby = writer.clone().lock();
        let (status, _) = watch::channel(LanDiscoveryStatus::Settling);
        Self {
            writer,
            nearby,
            status: Arc::new(status),
        }
    }

    pub(crate) fn status(&self) -> LanDiscoveryStatus {
        self.status.borrow().clone()
    }

    pub fn publish(&self, nodes: Vec<DiscoveredNode>) {
        self.writer.replace_all(
            nodes
                .into_iter()
                .map(|node| {
                    let id = Arc::from(node.endpoint_id().to_string());
                    (Arc::clone(&id), Arc::new(DiscoveredNodeRow { id, node }))
                })
                .collect(),
        );
    }

    pub(crate) fn descriptor_for(&self, node_id: NodeId) -> Result<NativeNodeDescriptor, String> {
        self.nearby
            .snapshot()
            .into_iter()
            .map(|(_, row)| row)
            .find(|row| row.node.node_id() == node_id)
            .map(|row| row.node.descriptor.clone())
            .ok_or_else(|| "the selected node is no longer visible through discovery".to_owned())
    }
}

#[myko_view_item]
#[derive(Eq)]
pub struct DiscoveredNodeRow {
    pub id: Arc<str>,
    pub node: DiscoveredNode,
}

/// Live untrusted LAN advertisements visible to this node.
#[myko_view(DiscoveredNodeRow, item = PeerRoster)]
#[derive(PartialEq, Eq)]
pub struct NearbyNodesView {
    pub source_node: NodeId,
}

impl ViewHandler for NearbyNodesView {
    fn source_node(&self, _local_node: NodeId) -> Option<NodeId> {
        Some(self.source_node)
    }

    fn scope_id(&self, _local_node: NodeId) -> Option<myko_federation::ScopeId> {
        Some(peer_scope(self.source_node))
    }

    fn required_capabilities(&self) -> Vec<myko_federation::CapabilityId> {
        vec![discovery_capability_id()]
    }

    fn build_cell(
        context: ViewBuildArgs<Self>,
    ) -> Result<impl myko::view::ViewBuildOutput<Item = Self::Item>, String> {
        Ok(myko::view::LocalView::new(
            context
                .resource::<DiscoveryViewState>()
                .map_err(|error| error.to_string())?
                .nearby
                .clone(),
        ))
    }
}

/// Keeps multicast discovery running as this node's LAN setting asks.
#[derive(Debug)]
pub struct DiscoverySupervisor {
    stopping: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<Result<(), String>>>,
}

impl DiscoverySupervisor {
    pub fn start(
        node: &NodeHandle,
        descriptor: NativeNodeDescriptor,
        state: DiscoveryViewState,
        network: DiscoveryNetwork,
    ) -> Result<Self, String> {
        let settings = node
            .entities::<LanDiscoverySetting>()
            .map_err(|error| error.to_string())?;
        let nodes = node.entities::<Node>().map_err(|error| error.to_string())?;
        let (stopping, stop) = watch::channel(false);
        let task = tokio::spawn(run_discovery(
            descriptor,
            state,
            Settings { settings, nodes },
            network,
            stop,
        ));
        Ok(Self {
            stopping,
            task: Some(task),
        })
    }

    pub async fn shutdown(mut self) -> Result<(), String> {
        self.stopping.send_replace(true);
        let Some(task) = self.task.take() else {
            return Ok(());
        };
        task.await
            .map_err(|error| format!("LAN discovery supervisor panicked: {error}"))?
    }
}

impl Drop for DiscoverySupervisor {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Whether the node's endpoint can be reached from other machines at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryNetwork {
    /// Bound to every interface: advertising can help someone reach it.
    Reachable,
    /// Bound to loopback: nobody on the LAN could reach what it advertised.
    LoopbackOnly,
}

/// What decides what this node advertises: its setting and its own `Node`.
struct Settings {
    settings: CellMap<Arc<str>, Arc<LanDiscoverySetting>, CellImmutable>,
    nodes: CellMap<Arc<str>, Arc<Node>, CellImmutable>,
}

/// What discovery acts on: the setting, and the node it advertises once the
/// node has described itself.
type Wanted = (Option<LanDiscoverySetting>, Option<Node>);

async fn run_discovery(
    descriptor: NativeNodeDescriptor,
    state: DiscoveryViewState,
    Settings { settings, nodes }: Settings,
    network: DiscoveryNetwork,
    mut stopping: watch::Receiver<bool>,
) -> Result<(), String> {
    let own: Arc<str> = Arc::from(crate::describe::node_key(descriptor.endpoint.id).as_ref());
    let (change_sender, mut change_receiver) = mpsc::channel(1);
    change_sender
        .try_send(())
        .map_err(|_| "LAN discovery settings could not publish initial state".to_owned())?;
    let updates = change_sender.clone();
    let changes_guard = settings.subscribe_diffs(move |_| {
        let _sent = updates.try_send(());
    });
    let updates = change_sender.clone();
    let node_guard = nodes.subscribe_diffs(move |_| {
        let _sent = updates.try_send(());
    });
    let mut current: Option<Wanted> = None;
    let mut discovery: Option<LanDiscovery> = None;
    let mut discovery_updates = None;
    loop {
        tokio::select! {
            changed = stopping.changed() => {
                if changed.is_err() || *stopping.borrow() {
                    break;
                }
            }
            update = change_receiver.recv() => {
                update.ok_or_else(|| "LAN discovery settings subscription closed".to_owned())?;
                let next: Wanted = (
                    settings
                        .snapshot()
                        .into_iter()
                        .next()
                        .map(|(_, setting)| setting.as_ref().clone()),
                    nodes.get_value(&own).map(|node| node.as_ref().clone()),
                );
                if current.as_ref() == Some(&next) {
                    continue;
                }
                // NOTE(ts): clear the nearby list only when stopping a running
                // browser. Nothing else publishes before discovery starts, and an
                // unconditional clear here would erase rows published meanwhile.
                if let Some(running) = discovery.take() {
                    running.shutdown().await;
                    discovery_updates = None;
                    state.publish(Vec::new());
                }
                let status = match (&next, network) {
                    ((None, _), _) => LanDiscoveryStatus::Hidden,
                    ((Some(setting), _), _) if setting.presence == LanPresence::Hidden => {
                        LanDiscoveryStatus::Hidden
                    }
                    ((Some(_), _), DiscoveryNetwork::LoopbackOnly) => {
                        LanDiscoveryStatus::LoopbackOnly
                    }
                    ((Some(_), None), DiscoveryNetwork::Reachable) => LanDiscoveryStatus::Settling,
                    ((Some(_), Some(node)), DiscoveryNetwork::Reachable) => {
                        match LanDiscovery::start(LanAdvertisement::full_node(
                            descriptor.clone(),
                            node.clone(),
                        )) {
                            Ok(running) => {
                                state.publish(running.snapshot());
                                discovery_updates = Some(running.subscribe());
                                discovery = Some(running);
                                LanDiscoveryStatus::Browsing
                            }
                            Err(error) => {
                                tracing::warn!(%error, "LAN discovery could not start");
                                LanDiscoveryStatus::Failed(error)
                            }
                        }
                    }
                };
                state.status.send_replace(status);
                current = Some(next);
            }
            changed = wait_for_discovery(&mut discovery_updates) => {
                changed?;
                if let Some(updates) = &discovery_updates {
                    state.publish(updates.borrow().clone());
                }
            }
        }
    }
    if let Some(running) = discovery {
        running.shutdown().await;
    }
    drop((changes_guard, node_guard));
    drop((settings, nodes));
    Ok(())
}

async fn wait_for_discovery(
    updates: &mut Option<watch::Receiver<Vec<DiscoveredNode>>>,
) -> Result<(), String> {
    match updates {
        Some(updates) => updates.changed().await.map_err(|error| error.to_string()),
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use myko_discovery::{ParticipantCapabilities, ParticipantKind};
    use myko_iroh::{EndpointAddr, SecretKey};

    fn discovered_node(node_id: NodeId, name: &str) -> DiscoveredNode {
        let key = SecretKey::generate().public();
        DiscoveredNode {
            descriptor: NativeNodeDescriptor::new(node_id, EndpointAddr::new(key)),
            node: Node::new(
                key.to_string(),
                name,
                myko::entities::node::KeepingRole::Cached,
                myko::entities::node::WriteRole::Commit,
            ),
            kind: ParticipantKind::FullNode,
            capabilities: ParticipantCapabilities::full_node(),
            reachable: true,
            last_error: None,
        }
    }

    #[test]
    fn discovery_resolves_the_current_descriptor_by_node_identity() -> Result<(), String> {
        let state = DiscoveryViewState::new();
        let first = discovered_node(NodeId::new(), "first");
        let selected = discovered_node(NodeId::new(), "selected");
        state.publish(vec![first, selected.clone()]);

        let descriptor = state.descriptor_for(selected.node_id())?;
        if descriptor != selected.descriptor {
            return Err("discovery resolved the wrong node descriptor".to_owned());
        }
        if state.descriptor_for(NodeId::new()).is_ok() {
            return Err("discovery resolved a node that is not currently visible".to_owned());
        }
        Ok(())
    }
}
