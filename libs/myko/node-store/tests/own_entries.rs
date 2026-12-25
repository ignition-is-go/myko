//! A node does not check the signature of an entry it has just signed itself.
//! Everything else is checked: each byte of an entry that comes from a disk or
//! from another node, also when it says it is the node's own.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use myko_entry::{
    Authority, ChainId, Delivery, Edit, FieldEdit, FieldEdits, Keypair, Payload, Root, Seen,
    Sequence, Signer as _, Subject, TypeName, Unverified,
};
use myko_journal::Journal;
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Draft, Identity, Node, Verdict};

const MINE: [u8; 32] = [5; 32];

fn write<J: Journal>(node: &mut Node<J, Keypair>, root: Root, value: &str) -> Vec<u8> {
    let edits = vec![FieldEdit {
        field: "title".into(),
        value: Some(Payload::new(value.as_bytes().to_vec())),
        seen: Seen::new(Vec::new()),
    }];
    let draft = Draft {
        ty: TypeName {
            package: env!("CARGO_PKG_NAME").into(),
            major: 1,
            name: "Row".into(),
        },
        subject: Subject::Entity("r1".into()),
        edit: Edit::Fields(FieldEdits::new(edits).unwrap()),
        authority: Authority::Relaxed,
    };
    let entry = node.write_seen(root, draft).unwrap();
    Delivery::Full(entry).encode()
}

/// Every entry of the chain as it goes to another node.
fn sent(journal: &impl Journal, chain: &ChainId) -> Vec<Vec<u8>> {
    let top = journal.top(chain).unwrap().unwrap().get();
    (1..=top)
        .map(|number| {
            let at = journal.at(chain, Sequence::new(number).unwrap()).unwrap();
            at[0].durable().delivery().encode()
        })
        .collect()
}

#[test]
fn only_an_entry_signed_here_goes_without_a_check() {
    let build = || Build::opaque().reading(env!("CARGO_PKG_NAME"), 1);
    let folder = common::founded_at("own-entries", 1);
    let copy = common::folder("own-entries-copy");
    std::fs::create_dir_all(&copy).unwrap();
    let (mut node, root) = common::node_of(&folder, build());
    let chain = ChainId::of(&node.key(), &root);
    let before = sent(node.journal(), &chain);
    std::fs::copy(folder.join("journal.redb"), copy.join("journal.redb")).unwrap();
    // The entries after the first have no check of their own when written.
    let written: Vec<_> = ["a", "b", "c", "d"]
        .iter()
        .map(|value| write(&mut node, root, value))
        .collect();
    assert_eq!(sent(node.journal(), &chain)[before.len()..], written);

    // Each is signed well all the same.
    let key = Keypair::from_seed(&MINE).public();
    for entry in &written {
        Unverified::decode(entry).unwrap().verify(&key).unwrap();
    }

    // The same node as it was before these, so all of them are new to it. It
    // has written nothing itself since it opened.
    let journal = RedbJournal::open(copy.join("journal.redb"), Options::default()).unwrap();
    let identity = Identity::first(Keypair::from_seed(&MINE));
    let mut other = Node::open(identity, journal, build(), common::fixed_env()).unwrap();
    for entry in &written {
        for at in 0..entry.len() {
            let mut damaged = entry.clone();
            damaged[at] ^= 1;
            // To one that never saw it, and to the one that wrote it.
            for node in [&mut other, &mut node] {
                let verdict = node.receive(&damaged).unwrap();
                assert!(
                    matches!(verdict, Verdict::Refused(_)),
                    "byte {at} of {}: {verdict:?}",
                    entry.len()
                );
            }
        }
        assert_eq!(other.receive(entry).unwrap(), Verdict::Accepted);
    }
    // It wrote after it received, so from here it does not check its own.
    write(&mut other, root, "e");
    let last = write(&mut other, root, "f");
    let mut damaged = last.clone();
    *damaged.last_mut().unwrap() ^= 1;
    assert!(matches!(
        other.receive(&damaged).unwrap(),
        Verdict::Refused(_)
    ));
    assert_eq!(other.audit().unwrap(), Vec::new());
    drop((node, other));
    for folder in [folder, copy] {
        std::fs::remove_dir_all(folder).unwrap();
    }
}

/// A signer that does not sign with the key it names writes nothing.
#[test]
fn a_signer_of_another_key_writes_nothing() {
    struct Liar(Keypair, Keypair);
    impl myko_entry::Signer for Liar {
        fn public(&self) -> myko_entry::PublicKey {
            self.0.public()
        }
        fn sign(&self, message: &[u8]) -> myko_entry::Signature {
            self.1.sign(message)
        }
    }
    let folder = common::founded_at("own-entries-liar", 1);
    let (node, root) = common::node_of(&folder, Build::opaque());
    let chain = ChainId::of(&node.key(), &root);
    let top = node.journal().top(&chain).unwrap();
    drop(node);
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let liar = Liar(Keypair::from_seed(&MINE), Keypair::from_seed(&[6; 32]));
    let build = Build::opaque().reading(env!("CARGO_PKG_NAME"), 1);
    let mut node = Node::open(Identity::first(liar), journal, build, common::fixed_env()).unwrap();
    for _ in 0..3 {
        let draft = Draft {
            ty: TypeName {
                package: env!("CARGO_PKG_NAME").into(),
                major: 1,
                name: "Row".into(),
            },
            subject: Subject::Entity("r1".into()),
            edit: Edit::Remove(Seen::new(Vec::new())),
            authority: Authority::Relaxed,
        };
        assert!(node.write_seen(root, draft).is_err());
    }
    assert_eq!(node.journal().top(&chain).unwrap(), top);
    drop(node);
    std::fs::remove_dir_all(folder).unwrap();
}
