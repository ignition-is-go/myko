//! Rows the store holds and this server did not load: no other row is lost,
//! changed or refused for want of them.
//!
//! `Server` and `Client` are of one package and the rest of another, so either
//! can be held while the other is not.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;
mod family;

use std::{path::Path, sync::Arc};

use common::Change;
use family::{FamLeaf, FamLeafId, FamStatus, FamStatusId};
use myko::{
    entities::{
        client::{Client, ClientId},
        framework_reports::GetPersistHealth,
        server::{Server, ServerId},
    },
    hyphae::Gettable as _,
    item::item_origin,
    relationship::ensure_for_id,
    request::RequestContext,
};
use myko_entry::TypeName;
use myko_node::Build;
use myko_node_store::{NodeStore, Upgrade};
use myko_server::MykoServer;

fn start(folder: &Path) -> (Arc<NodeStore>, MykoServer) {
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    server.establish_relations();
    (store, server)
}

fn stop(store: Arc<NodeStore>, server: MykoServer) {
    drop(server);
    store.close().unwrap();
    assert!(Arc::into_inner(store).is_some());
}

fn server_row(id: &str) -> Server {
    Server {
        id: ServerId(id.into()),
        version: "1".into(),
        address: "a".into(),
        port: 1,
        started_at: "t".into(),
    }
}

fn leaf(id: &str, server: &str) -> FamLeaf {
    FamLeaf {
        id: id.into(),
        server_id: ServerId(server.into()),
        label: "keep me".into(),
    }
}

fn has_leaf(server: &MykoServer, id: &str) -> bool {
    server
        .ctx()
        .entity_snapshot::<FamLeaf>(&FamLeafId::from(Arc::<str>::from(id)))
        .is_some()
}

/// The type `name` as this build defines it.
fn ty(name: &str) -> TypeName {
    let origin = item_origin(name).unwrap();
    TypeName::new(origin.package, name, origin.major)
}

/// A build of the next major brings the package of `name` to it.
fn newer_build(folder: &Path, name: &str) {
    let ty = ty(name);
    let same: Upgrade = Arc::new(|_, _, value| Some(value.to_vec()));
    let build = Build::opaque()
        .reading(&ty.package, ty.major + 1)
        .upgrading(&ty.package, ty.major, same);
    let (mut node, root) = common::node_of(folder, build);
    node.migrate(root, &ty.package, ty.major + 1).unwrap();
    common::raise(&mut node, root, &ty.package, ty.major + 1);
}

/// What was removed since `before`.
fn removals(folder: &Path, before: usize) -> Vec<Change> {
    let mut changes = common::changes_on_disk(folder).split_off(before);
    changes.retain(|(id, _)| ["s1", "c1", "c2", "k1"].contains(&id.as_str()));
    changes
}

#[test]
fn the_children_of_a_held_parent_outlive_a_start_and_a_refused_delete() {
    let folder = common::folder("held-parent");
    let (store, server) = start(&folder);
    server.ctx().set(&server_row("s1")).unwrap();
    server.ctx().set(&leaf("c1", "s1")).unwrap();
    stop(store, server);
    newer_build(&folder, "Server");

    let before = common::changes_on_disk(&folder).len();
    let (store, server) = start(&folder);
    assert_eq!(store.status().held.values().sum::<u64>(), 1);
    assert!(has_leaf(&server, "c1"));

    // The health says so, though no write was refused.
    let request = Arc::new(RequestContext::internal(
        "held".into(),
        server.host_id,
        "test",
    ));
    let health = server.ctx().report(GetPersistHealth {}, request).get();
    assert!(!health.healthy);
    let why = health.last_error.clone().unwrap();
    assert!(
        why.contains("holds rows back") && why.contains("It needs a newer build"),
        "{why}"
    );

    // While it runs: another child is accepted, and the parent's delete is
    // refused before any child goes.
    server.ctx().set(&leaf("c2", "s1")).unwrap();
    server.ctx().del(&server_row("s1")).unwrap_err();
    assert!(has_leaf(&server, "c1") && has_leaf(&server, "c2"));
    server.establish_relations();
    assert!(has_leaf(&server, "c1") && has_leaf(&server, "c2"));
    stop(store, server);
    assert_eq!(removals(&folder, before), [("c2".to_owned(), None)]);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn the_child_of_a_parent_that_does_not_decode_outlives_a_start() {
    let folder = common::folder("broken-parent");
    let (store, server) = start(&folder);
    server.ctx().set(&server_row("s1")).unwrap();
    server.ctx().set(&leaf("c1", "s1")).unwrap();
    server.ctx().set(&leaf("c2", "s2")).unwrap();
    stop(store, server);
    common::write_over_row(&folder, &ty("Server"), "s1", &[("port", "\"no port\"")]);

    let (store, server) = start(&folder);
    assert_eq!(store.status().undecodable.values().sum::<u64>(), 1);
    assert!(has_leaf(&server, "c1"));
    assert!(!has_leaf(&server, "c2"), "a true orphan was kept");
    // Its delete goes through, and takes the child along.
    server.ctx().del(&server_row("s1")).unwrap();
    assert!(!has_leaf(&server, "c1"));
    stop(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Its type moved to a package this server does not register.
#[test]
fn the_child_of_a_parent_of_another_package_outlives_a_start() {
    let folder = common::folder("moved-parent");
    let (store, server) = start(&folder);
    server.ctx().set(&leaf("c1", "s1")).unwrap();
    stop(store, server);
    let moved = TypeName::new("moved-package", "Server", 1);
    common::write_row(&folder, &moved, "s1", &[("id", "\"s1\"")]);

    let (store, server) = start(&folder);
    assert_eq!(store.status().unregistered.values().sum::<u64>(), 1);
    assert!(has_leaf(&server, "c1"));
    stop(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn what_a_held_owner_lists_outlives_a_start() {
    let folder = common::folder("held-owner");
    let (store, server) = start(&folder);
    let client = |id: &str| Client {
        id: ClientId(id.into()),
        server_id: ServerId("s1".into()),
        address: None,
        windback: None,
    };
    server.ctx().set(&server_row("s1")).unwrap();
    server.ctx().set(&client("k1")).unwrap();
    server
        .ctx()
        .set(&family::FamOwner {
            id: "o1".into(),
            server_id: ServerId("s1".into()),
            client_ids: vec![ClientId("k1".into())],
            label: String::new(),
        })
        .unwrap();
    stop(store, server);
    newer_build(&folder, "FamOwner");

    let before = common::changes_on_disk(&folder).len();
    let (store, server) = start(&folder);
    // A status is of the held package, and is ensured for each server. The
    // server's write goes through without it.
    server.ctx().set(&server_row("s2")).unwrap();
    stop(store, server);
    assert_eq!(removals(&folder, before), []);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_ensured_row_that_does_not_decode_is_not_written_over() {
    let folder = common::folder("broken-ensured");
    let (store, server) = start(&folder);
    server.ctx().set(&server_row("s1")).unwrap();
    let id = ensure_for_id("FamStatus", &["s1".into()]);
    let read = |server: &MykoServer| {
        let key = FamStatusId::from(Arc::<str>::from(&*id));
        server.ctx().entity_snapshot::<FamStatus>(&key)
    };
    assert!(read(&server).is_some());
    stop(store, server);
    common::write_over_row(&folder, &ty("FamStatus"), &id, &[("label", "7")]);

    let before = common::changes_on_disk(&folder).len();
    let (store, server) = start(&folder);
    server.ctx().set(&server_row("s1")).unwrap();
    assert!(read(&server).is_none());
    stop(store, server);
    assert_eq!(common::changes_on_disk(&folder).len(), before);
    std::fs::remove_dir_all(&folder).unwrap();
}
