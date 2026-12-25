//! A build that was made before its release closed the newest major, as a
//! workflow does that builds first and releases after. Alone in its process,
//! because this test is a crate of that kind.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::{path::Path, sync::Arc};

use myko::{
    prelude::*,
    server::DurableStore,
    stored::{StoredTypes, as_is},
    wire::MEvent,
};
use myko_entry::TypeName;
use myko_node::Build;
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use serde_json::json;

const PACKAGE: &str = "myko-node-store";

/// The name was not there at major 1, which a release has.
#[myko_item(reads(1 = as_is))]
pub struct Task {
    pub title: Option<String>,
}

myko::submit! {
    StoredTypes {
        package: "myko-node-store",
        version: "1.0.0",
        text: "\
major 2

at 2
not released
stored Task
  id: string
  title: string?

at 1
released before this file, sealed dcf04eda-52de-5096-b260-b83039882265
stored StoreNote
  body: string
  id: string
  rank: i64
  title: string
stored StoreTag
  id: string
  label: string
stored Task
  id: string
",
        gone: &[],
        optional: &[],
    }
}

/// What a start of `folder` says, and what a server got from it. It then
/// writes the row `id`.
fn start(folder: &Path, id: &str) -> Start {
    let ((rows, health), lines) = common::logged(|| {
        let store = Arc::new(NodeStore::open_with(folder, StoreOptions::default()).unwrap());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        let rows = server.ctx().registry.get("Task");
        let mut rows: Vec<_> = rows
            .into_iter()
            .flat_map(|all| all.snapshot())
            .map(|(id, _)| id.to_string())
            .collect();
        rows.sort();
        let health = store.persister().health().trouble();
        assert_eq!(store.status().held.len(), 0);
        let row = json!({ "id": id, "title": "t" });
        let event = MEvent::set_from_value("Task", row, &store.host_id().to_string());
        store.persister().persist(event).unwrap();
        drop(server);
        store.close().unwrap();
        (rows, health)
    });
    Start {
        rows,
        health,
        lines,
    }
}

struct Start {
    rows: Vec<String>,
    health: Option<String>,
    lines: Vec<String>,
}

fn level(folder: &Path) -> myko_node::LevelReading {
    let (node, root) = common::node_of(folder, Build::opaque().reading(PACKAGE, 2));
    node.level(&root, PACKAGE)
}

/// The rows that a store of the last release has come along, new ones are
/// taken, and nothing is said of a release that is not there yet.
#[test]
fn a_release_that_is_built_before_its_major_is_closed_works_as_any_other() {
    let folder = common::folder("open-major");
    common::write_key(&folder);
    {
        let (mut node, root) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 1));
        common::raise(&mut node, root, PACKAGE, 1);
    }
    let ty = TypeName::new(PACKAGE, "Task", 1);
    common::write_row(&folder, &ty, "old", &[("id", "\"old\"")]);
    for rows in [vec!["old"], vec!["new", "old"]] {
        let found = start(&folder, "new");
        assert_eq!(
            (found.rows, found.health),
            (rows.iter().map(ToString::to_string).collect(), None)
        );
        let told: Vec<_> = found
            .lines
            .iter()
            .filter(|line| line.contains("release"))
            .collect();
        assert!(told.is_empty(), "{told:?}");
    }
    assert_eq!(level(&folder), myko_node::LevelReading::At(2));
    std::fs::remove_dir_all(&folder).unwrap();
}
