//! A build whose stored types no release has says so at each start. Alone in
//! its process, because it links a crate of that kind.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::Arc;

use myko::stored::StoredTypes;
use myko_node_store::NodeStore;
use myko_server::MykoServer;

myko::submit! {
    StoredTypes {
        package: "not-released",
        version: "1.0.0",
        text: "major 2\n\nat 2\nnot released, since 1.0.0\n",
        gone: &[],
        optional: &[],
    }
}

#[test]
fn a_start_warns_of_an_open_major() {
    let folder = common::folder("open-major");
    let ((), lines) = common::logged(|| {
        let store = Arc::new(NodeStore::open(&folder).unwrap());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        drop(server);
        store.close().unwrap();
    });
    let warned: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("no release has the newest major"))
        .collect();
    let [line] = warned.as_slice() else {
        panic!("{lines:#?}");
    };
    assert!(
        line.contains("not-released") && line.contains("major=2"),
        "{line}"
    );
    std::fs::remove_dir_all(&folder).unwrap();
}
