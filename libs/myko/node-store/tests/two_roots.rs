//! What the journal says of one command that writes rows under two roots.
//!
//! An entry has one root, so such a command is several entries in two chains.
//! This is about the node and its journal. What a store does with rows under
//! several roots is in `kinds.rs` and `roots_kill.rs`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::arithmetic_side_effects)]

mod common;

use std::path::Path;

use myko_entry::{
    Authority, ChainId, Content, Delivery, Edit, FieldEdit, FieldEdits, Finish, Group, Keypair,
    Opened, Origin, Payload, Root, Seen, Sequence, Subject, TypeName,
};
use myko_journal::Journal;
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Draft, Identity, Node};
use myko_node_store::Grouped;

const PACKAGE: &str = env!("CARGO_PKG_NAME");
const COMMAND: Group = Group([7; 16]);

type Grouping = Node<Grouped<RedbJournal>, Keypair>;

fn open(folder: &Path) -> Grouping {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let key = Keypair::from_seed(&[5; 32]);
    let build = Build::opaque().reading(PACKAGE, 1);
    let journal = Grouped::new(journal);
    Node::open(Identity::first(key), journal, build, common::fixed_env()).unwrap()
}

/// A folder with a private root and a thing, and both of them.
fn two_roots(name: &str) -> (std::path::PathBuf, Root, Root) {
    let folder = common::founded_at(name, 1);
    let (mut node, private) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 1));
    let Root::Principal(owner) = private else {
        panic!("the first root is a principal");
    };
    let (thing, _) = node
        .found_thing(owner, TypeName::new(PACKAGE, "Plan", 1))
        .unwrap();
    (folder, private, Root::Thing(thing))
}

fn origin() -> Origin {
    Origin {
        transaction: "tx".into(),
        operation: None,
    }
}

fn write(node: &mut Grouping, root: Root, ty: &str, id: &str) {
    let edits = vec![FieldEdit {
        field: "name".into(),
        value: Some(Payload::new(b"\"n\"".to_vec())),
        seen: Seen::default(),
    }];
    let draft = Draft {
        ty: TypeName::new(PACKAGE, ty, 1),
        subject: Subject::Entity(id.into()),
        edit: Edit::Fields(FieldEdits::new(edits).unwrap()),
        authority: Authority::Relaxed,
    };
    node.write_seen_from(root, draft, Some(origin()), Some(COMMAND))
        .unwrap();
}

fn finish(node: &mut Grouping, root: Root) {
    let finish = Finish {
        transaction: "tx".into(),
        user: "ann".into(),
    };
    node.finish_transactions(root, vec![finish]).unwrap();
}

/// What a later start can read of the command: for each chain, its entries of
/// the command in order, and whether the chain says that it is at its end.
fn read(folder: &Path) -> Vec<(ChainId, Vec<String>, bool)> {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let mut chains = Vec::new();
    for chain in journal.chains().unwrap() {
        let (mut rows, mut ended) = (Vec::new(), false);
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at {
            let records = journal.at(&chain, number).unwrap();
            let Some(record) = records.first() else {
                break;
            };
            let Delivery::Full(entry) = record.delivery() else {
                panic!("an entry without its content");
            };
            match entry.open().unwrap() {
                Opened::Content(Content::Change(change)) if change.group == COMMAND => {
                    assert_eq!(change.origin, Some(origin()));
                    rows.push(format!("{} {number:?} {:?}", change.ty, change.subject));
                }
                Opened::Content(Content::FinishedTransactions(_)) => ended = true,
                _ => {}
            }
            at = number.next();
        }
        chains.push((chain, rows, ended));
    }
    chains
}

#[test]
fn a_command_over_two_roots_is_one_commit_and_one_transaction() {
    let (folder, private, shared) = two_roots("two-roots-commit");
    let before = read(&folder);
    assert!(before.iter().all(|(_, rows, _)| rows.is_empty()));

    let command = |node: &mut Grouping| {
        write(node, private, "Draft", "d");
        write(node, shared, "Plan", "p");
        finish(node, private);
        finish(node, shared);
    };
    // A crash before the one commit takes both parts.
    let mut node = open(&folder);
    command(&mut node);
    assert_eq!(node.journal().waiting(), 4);
    drop(node);
    assert_eq!(read(&folder), before);

    let mut node = open(&folder);
    command(&mut node);
    assert_eq!(node.journal().flush().unwrap(), 4);
    drop(node);
    let after = read(&folder);
    let parts: Vec<_> = after
        .iter()
        .map(|(_, rows, ended)| (rows.len(), *ended))
        .collect();
    assert_eq!(parts, [(1, true), (1, true)], "{after:?}");
    std::fs::remove_dir_all(&folder).unwrap();
}
