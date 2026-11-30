//! `hydrate_snapshot` loads a fixture the way startup loads Postgres.

use std::sync::Arc;

use myko::{
    entities::node::{KeepingRole, Node, NodeKey, NodePresence, WriteRole},
    wire::{MEvent, MEventType},
};
use myko_server::MykoServer;

fn presence(id: &str, node: &str) -> NodePresence {
    NodePresence {
        id: id.into(),
        node_id: NodeKey::from(Arc::<str>::from(node)),
        seen_by: NodeKey::from(Arc::<str>::from(node)),
        addresses: Vec::new(),
        version: None,
        started_at: "2026-01-01T00:00:00Z".into(),
    }
}

#[test]
fn a_snapshot_lands_in_the_stores_without_the_mutation_pipeline() {
    let server = MykoServer::builder().build();
    // Relations are established after the load, which removes a presence
    // whose node is absent, so the fixture carries its node.
    let parent = Node::new("node-A", "A", KeepingRole::Archive, WriteRole::Commit);
    let loaded = server.hydrate_snapshot([
        MEvent::from_item(&parent, MEventType::SET, "tx-0"),
        MEvent::from_item(&presence("c1", "node-A"), MEventType::SET, "tx-1"),
        MEvent::from_item(&presence("c2", "node-A"), MEventType::SET, "tx-2"),
        MEvent::from_item(&presence("gone", "node-A"), MEventType::DEL, "tx-3"),
    ]);

    assert_eq!(loaded.map(|summary| summary.loaded), Ok(3));
    let store = server.ctx().registry.get_or_create("NodePresence");
    let mut ids: Vec<String> = store
        .snapshot()
        .into_iter()
        .map(|(id, _)| id.to_string())
        .collect();
    ids.sort();
    assert_eq!(ids, ["c1", "c2"]);
}
