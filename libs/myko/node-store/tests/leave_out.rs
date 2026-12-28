//! A node leaves an entry out of what it shows, and takes it in again.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;
mod outside;

use myko_entry::{
    Access, Delivery, Grant, Holder, NodeId, Root, Scope, Signer as _, Statement, Subject,
    Unverified,
};
use myko_node::{Shown, Verdict};
use myko_permissions as _;
use outside::{Peer, here, row_draft};

/// The value of the name, and whether something is beside it.
fn name(peer: &Peer, root: Root) -> Option<Shown> {
    let subject = Subject::Entity("d".into());
    let ty = here("Draft");
    let mut fields = peer.node.fields(root, &ty, &subject).unwrap();
    let found = fields.find(|(field, _)| *field == "name");
    found.map(|(_, shown)| shown)
}

/// How many changes of the row the node shows.
fn changes(peer: &Peer) -> usize {
    let all = peer.node.changes().unwrap();
    all.filter(|change| &*change.ty().name == "Draft").count()
}

#[test]
fn an_entry_that_is_left_out_shows_nothing_until_it_is_taken_in_again() {
    let mut peer = Peer::new(31);
    let root = Root::Principal(peer.person());
    let origin = here("Draft");
    common::raise(&mut peer.node, root, &origin.package, origin.major);
    let write = |peer: &mut Peer, name: &str| {
        let written = peer.node.write_seen(root, row_draft("Draft", "d", name));
        written.unwrap()
    };
    let first = write(&mut peer, "one");
    let only_first = name(&peer, root);
    let second = write(&mut peer, "two");
    let both = name(&peer, root);
    assert_ne!(both, only_first);
    let (first_id, second_id) = (first.header().id(), second.header().id());

    peer.node.leave_out([(second_id, true)]).unwrap();
    assert_eq!(name(&peer, root), only_first);
    // Twice is as once.
    peer.node.leave_out([(second_id, true)]).unwrap();
    assert_eq!(changes(&peer), 1);
    peer.node.leave_out([(first_id, true)]).unwrap();
    assert_eq!(name(&peer, root), None);
    assert_eq!(changes(&peer), 0);

    // It keeps both, and stands by them.
    assert_eq!(peer.node.audit().unwrap(), Vec::new());
    for entry in [&first, &second] {
        let bytes = Delivery::Full(entry.clone()).encode();
        let verdict = peer.node.receive(&bytes).unwrap();
        assert_eq!(verdict, myko_node::Verdict::Duplicate);
    }
    assert_eq!(name(&peer, root), None, "a second copy brings nothing back");

    peer.node
        .leave_out([(second_id, false), (first_id, false)])
        .unwrap();
    assert_eq!(name(&peer, root), both);
}

/// An entry stands otherwise once more is known. The node still shows nothing
/// of one that is left out.
#[test]
fn an_entry_that_is_left_out_stays_out_when_it_is_accepted_later() {
    let mut owner = Peer::new(31);
    let root = Root::Principal(owner.person());
    let origin = here("Draft");
    common::raise(&mut owner.node, root, &origin.package, origin.major);
    let mut other = Peer::new(32);
    let mut reader = Peer::new(33);
    reader.hear(owner.node.journal());
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(NodeId::of_first_key(&other.key.public())),
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let grant = owner.node.state(root, grant).unwrap();
    other.grants.insert(root, grant.header().id());
    other.hear(owner.node.journal());
    let entry = other.row(root, "Draft", "d", "n", &[]);
    let id = Unverified::decode(&entry).unwrap().header().id();
    let waits = reader.node.receive(&entry).unwrap();
    assert!(matches!(waits, Verdict::Pending(_)), "{waits:?}");
    reader.node.leave_out([(id, true)]).unwrap();
    let grant = Delivery::Full(grant).encode();
    assert_eq!(reader.node.receive(&grant).unwrap(), Verdict::Accepted);
    assert_eq!(name(&reader, root), None);
    reader.node.leave_out([(id, false)]).unwrap();
    assert!(name(&reader, root).is_some());
}
