//! A start that raises a package's level says so before it does. Alone in its
//! process, because it reads what every thread logs.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::sync::Arc;

use common::{
    Log, fixed_env,
    held::{Control, LIMIT, Release, close, open_again, spawn},
    note::StoreNote,
};
use myko::item::{Eventable as _, item_origin};
use myko_entry::{FoundPrincipal, Keypair, Member, Millis, NodeList, Roles, Root, Signs};
use myko_journal::MemoryJournal;
use myko_node::{Build, Identity, Node};
use myko_node_store::StoreOptions;

#[test]
fn a_raise_is_logged_before_it_is_on_the_disk() {
    let origin = item_origin(StoreNote::entity_name_static()).unwrap();
    let before = origin.major - 1;
    let build = Build::opaque().reading(origin.package, before);
    let identity = Identity::first(Keypair::from_seed(&[5; 32]));
    let mut node = Node::open(identity, MemoryJournal::default(), build, fixed_env()).unwrap();
    let member = Member {
        node: node.id(),
        key: node.key(),
        roles: Roles {
            signs: Signs::Votes,
            hosts_proof_page: false,
        },
    };
    let (owner, _) = node
        .found_principal(FoundPrincipal {
            nodes: NodeList::new(vec![member]).unwrap(),
            recovery: Vec::new(),
            undo_window: Millis(0),
        })
        .unwrap();
    common::raise(&mut node, Root::Principal(owner), origin.package, before);

    let folder = common::folder("raise-logged");
    common::write_key(&folder);
    let control = Arc::new(Control::default());
    let _release = Release(Arc::clone(&control));
    control.put_journal(node.journal().clone());
    control.set(|disk| disk.hold = true);
    let lines = Log::default().every_thread();
    let says = |part: &str| lines().iter().any(|line| line.contains(part));
    let opening = {
        let (control, folder) = (Arc::clone(&control), folder.clone());
        spawn(move || open_again(&control, &folder, StoreOptions::default()))
    };
    // The note of the forms goes first. It raises nothing.
    control.until_holds(1);
    control.set(|disk| disk.passes = 1);
    control.until_holds(2);
    assert!(says("this cannot be undone"), "{:#?}", lines());
    assert!(!says("raised the package's level"), "{:#?}", lines());
    control.set(|disk| disk.hold = false);
    let store = opening.recv_timeout(LIMIT).unwrap();
    assert!(says("raised the package's level"), "{:#?}", lines());
    close(store, &folder);
}
