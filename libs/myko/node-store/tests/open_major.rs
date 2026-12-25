//! A build whose stored types no release has. Alone in its process, because
//! this test is a crate of that kind.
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
fn start(folder: &Path, takes_unreleased: bool, id: &str) -> Start {
    let ((titles, health, held, written), lines) = common::logged(|| {
        let options = StoreOptions {
            takes_unreleased,
            ..StoreOptions::default()
        };
        let store = Arc::new(NodeStore::open_with(folder, options).unwrap());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        let rows = server.ctx().registry.get("Task");
        let mut titles: Vec<_> = rows
            .into_iter()
            .flat_map(|all| all.snapshot())
            .map(|(id, _)| id.to_string())
            .collect();
        titles.sort();
        let health = store.persister().health().trouble().unwrap_or_default();
        let held = store.status().held.values().sum();
        let row = json!({ "id": id, "title": "t" });
        let event = MEvent::set_from_value("Task", row, &store.host_id().to_string());
        let written = store.persister().persist(event).map_err(|why| why.message);
        drop(server);
        store.close().unwrap();
        (titles, health, held, written)
    });
    Start {
        rows: titles,
        health,
        held,
        written,
        lines,
    }
}

struct Start {
    rows: Vec<String>,
    health: String,
    held: u64,
    written: Result<(), String>,
    lines: Vec<String>,
}

fn level(folder: &Path) -> myko_node::LevelReading {
    let (node, root) = common::node_of(folder, Build::opaque().reading(PACKAGE, 2));
    node.level(&root, PACKAGE)
}

#[test]
fn only_a_store_that_is_said_to_take_them_gets_rows_of_a_major_that_is_open() {
    // A release wrote the store, and a canary opens it.
    let folder = common::folder("open-major");
    common::write_key(&folder);
    drop(start(&folder, false, "none"));
    let before = level(&folder);
    assert!(
        !matches!(before, myko_node::LevelReading::At(_)),
        "{before:?}"
    );
    {
        let (mut node, root) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 1));
        common::raise(&mut node, root, PACKAGE, 1);
    }
    let ty = TypeName::new(PACKAGE, "Task", 1);
    common::write_row(&folder, &ty, "old", &[("id", "\"old\"")]);
    let entries = common::ids_on_disk(&folder);
    for _ in 0..2 {
        let found = start(&folder, false, "new");
        assert_eq!((found.rows.len(), found.held), (0, 1), "{}", found.health);
        for why in [&found.health, &found.written.unwrap_err()] {
            assert!(
                why.contains("no release has major 2 of myko-node-store yet")
                    && why.contains("MYKO_NODE_STORE_UNRELEASED=1"),
                "{why}"
            );
        }
        let warned = "no release has the newest stored types";
        let warned: Vec<_> = found
            .lines
            .iter()
            .filter(|line| line.contains(warned))
            .collect();
        assert!(
            matches!(warned[..], [line] if line.contains("major=2")),
            "{warned:?}"
        );
    }
    assert_eq!(level(&folder), myko_node::LevelReading::At(1));
    assert_eq!(common::ids_on_disk(&folder), entries);

    // One that is its own is raised, and then the major is the same.
    for rows in [vec!["old"], vec!["new", "old"]] {
        let found = start(&folder, true, "new");
        assert_eq!(found.rows, rows, "{}", found.health);
        assert_eq!((found.health.as_str(), found.held), ("", 0));
        found.written.unwrap();
    }
    assert_eq!(level(&folder), myko_node::LevelReading::At(2));
    // The shape of its rows can be another one than this build has.
    let found = start(&folder, false, "newer");
    assert_eq!((found.rows.len(), found.held), (0, 2));
    assert!(found.written.is_err());
    std::fs::remove_dir_all(&folder).unwrap();
}
