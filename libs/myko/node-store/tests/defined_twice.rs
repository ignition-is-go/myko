//! Two packages that define one entity type name: refused when the store
//! starts, not at the first write.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use myko::item::ItemOriginRegistration;
use myko_node_store::NodeStore;

myko::submit! {
    ItemOriginRegistration {
        entity_type: "StoreNote",
        package: "another-package",
        major: "3",
    }
}

#[test]
fn a_type_two_packages_define_refuses_the_start_and_names_both() {
    let folder = common::folder("defined-twice");
    let refused = NodeStore::open(&folder).err().unwrap().to_string();
    assert!(refused.contains("StoreNote"), "{refused}");
    assert!(refused.contains("another-package@3"), "{refused}");
    assert!(refused.contains("myko-node-store@"), "{refused}");
    assert!(!folder.join("node.key").exists(), "the start went on");
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
