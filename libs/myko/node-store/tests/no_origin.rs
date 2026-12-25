//! A type that does not say which package defines it: refused when the server
//! starts, not at its first write.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use common::note::StoreNote;
use myko::{item::Eventable, prelude::ItemRegistration};
use myko_node_store::NodeStore;
use myko_server::MykoServer;

myko::submit! {
    ItemRegistration {
        entity_type: "NamelessRow",
        crate_name: module_path!(),
        parse: <StoreNote as Eventable>::parse,
        parse_bytes: <StoreNote as Eventable>::parse_bytes,
        serialize_json: |_| myko::serde_json::value::to_raw_value(&()),
    }
}

#[test]
fn a_type_without_an_origin_refuses_the_start_and_is_named() {
    let folder = common::folder("no-origin");
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    let refused = server.load_store().unwrap_err().to_string();
    assert!(refused.contains("NamelessRow"), "{refused}");
    assert!(!refused.contains("StoreNote"), "{refused}");
    store.close().unwrap();
    drop((server, store));
    std::fs::remove_dir_all(&folder).unwrap();
}
