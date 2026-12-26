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
stored EditedRow
  id: string
  value: i64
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

#[test]
fn a_type_that_no_release_has_yet_is_stored_as_any_other() {
    let folder = common::folder("open-addition");
    for rows in [0, 1] {
        let store = Arc::new(NodeStore::open_with(&folder, StoreOptions::default()).unwrap());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        let labels = server.ctx().registry.get("Label");
        assert_eq!(labels.map_or(0, |all| all.snapshot().len()), rows);
        let host = store.host_id().to_string();
        for ty in ["Task", "Label"] {
            let event = MEvent::set_from_value(ty, json!({ "id": "a", "taskId": "a" }), &host);
            store.persister().persist(event).unwrap();
        }
        assert_eq!(store.persister().health().trouble(), None);
        drop(server);
        store.close().unwrap();
    }
    std::fs::remove_dir_all(&folder).unwrap();
}
