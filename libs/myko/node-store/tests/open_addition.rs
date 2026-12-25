//! A build with a type that was added since the last release. Alone in its
//! process, because this test is a crate of that kind.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::sync::Arc;

use myko::{prelude::*, server::DurableStore, stored::StoredTypes, wire::MEvent};
use myko_entry::TypeName;
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use serde_json::json;

pub mod task {
    use super::*;

    #[myko_item]
    pub struct Task {}
}

/// Each task has one.
pub mod label {
    use super::*;
    use crate::task::{Task, TaskId};

    #[myko_item]
    pub struct Label {
        #[ensure_for(Task)]
        pub task_id: TaskId,
    }
}

myko::submit! {
    StoredTypes {
        package: "myko-node-store",
        version: "1.0.0",
        text: "\
major 1

at 1, added 1
not released
stored Label
  id: string
  taskId: string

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

/// The types that a release has are as always.
#[test]
fn only_a_store_that_is_said_to_take_them_gets_rows_of_a_type_that_no_release_has() {
    let folder = common::folder("open-addition");
    for takes_unreleased in [false, true, false] {
        let options = StoreOptions {
            takes_unreleased,
            ..StoreOptions::default()
        };
        let store = Arc::new(NodeStore::open_with(&folder, options).unwrap());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        let write = |ty: &str| {
            let host = store.host_id().to_string();
            let event = MEvent::set_from_value(ty, json!({ "id": "a", "taskId": "a" }), &host);
            store.persister().persist(event).map_err(|why| why.message)
        };
        write("Task").unwrap();
        let written = write("Label");
        let health = store.persister().health().trouble().unwrap_or_default();
        if takes_unreleased {
            assert_eq!((written, health.as_str()), (Ok(()), ""));
        } else {
            let written = written.unwrap_err();
            for why in [&health, &written] {
                assert!(
                    why.contains("no release has myko-node-store/Label yet"),
                    "{why}"
                );
            }
        }
        drop(server);
        store.close().unwrap();
    }
    let store = Arc::new(NodeStore::open_with(&folder, StoreOptions::default()).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    assert!(
        server
            .ctx()
            .registry
            .get("Label")
            .is_none_or(|all| all.snapshot().is_empty())
    );
    server.establish_relations();
    // A task that is made now has none, and is stored all the same.
    let task = task::Task { id: "b".into() };
    server.ctx().set(&task).unwrap();
    assert_eq!(
        server.ctx().registry.get("Task").unwrap().snapshot().len(),
        2
    );
    let label = TypeName::new("myko-node-store", "Label", 1);
    let held = std::collections::BTreeMap::from([(label.to_string(), 1)]);
    assert_eq!(store.status().held, held);
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}
