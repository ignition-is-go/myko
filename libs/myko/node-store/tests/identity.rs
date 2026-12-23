//! Each row of the identity table in the store's `folder` module.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::significant_drop_tightening,
    clippy::similar_names
)]

mod common;

use std::path::{Path, PathBuf};

use myko::item::item_origin;
use myko_entry::{FoundPrincipal, Keypair, Member, Millis, NodeList, Roles, Signs, TypeName};
use myko_journal::{Journal as _, MemoryJournal};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Identity, Node};
use myko_node_store::NodeStore;

fn journal_file(folder: &Path) -> PathBuf {
    folder.join("journal.redb")
}

/// A folder with a node that wrote its first entry, closed.
fn born(name: &str) -> (PathBuf, myko_entry::NodeId) {
    let folder = common::folder(name);
    let store = NodeStore::open(&folder).unwrap();
    let node = store.node_id();
    store.close().unwrap();
    drop(store);
    (folder, node)
}

fn refusal(folder: &Path) -> String {
    NodeStore::open(folder)
        .err()
        .expect("the open was not refused")
        .to_string()
}

fn key_text(folder: &Path) -> String {
    std::fs::read_to_string(folder.join("node.key")).unwrap()
}

/// Commits another writer's founding chain into the folder's journal.
fn add_foreign_chain(folder: &Path) {
    let key = Keypair::from_seed(&[9; 32]);
    let env = common::fixed_env();
    let mut node = Node::open(Identity::first(key), MemoryJournal::default(), env).unwrap();
    node.found_principal(FoundPrincipal {
        nodes: NodeList::new(vec![Member {
            node: node.id(),
            key: node.key(),
            roles: Roles {
                signs: Signs::Votes,
                hosts_proof_page: false,
            },
        }])
        .unwrap(),
        recovery: Vec::new(),
        undo_window: Millis(0),
    })
    .unwrap();
    let memory = node.journal();
    let mut batch = Vec::new();
    for chain in memory.chains().unwrap() {
        let top = memory.top(&chain).unwrap().unwrap();
        let mut at = Some(myko_entry::Sequence::FIRST);
        while let Some(number) = at.filter(|number| *number <= top) {
            batch.extend(memory.at(&chain, number).unwrap());
            at = number.next();
        }
    }
    let mut journal = RedbJournal::open(journal_file(folder), Options::default()).unwrap();
    journal.commit(batch).unwrap();
}

#[test]
fn a_first_start_marks_the_key_file_with_the_node_chain() {
    let folder = common::folder("first-mark");
    let store = NodeStore::open(&folder).unwrap();
    let chain = store.chain();
    store.close().unwrap();
    drop(store);
    let text = key_text(&folder);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(lines.get(1), Some(&chain.to_string().as_str()));
    assert!(!folder.join("node.key.new").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(folder.join("node.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_marked_key_beside_a_deleted_journal_is_refused_as_gone() {
    let (folder, _) = born("journal-deleted");
    let key = key_text(&folder);
    std::fs::remove_file(journal_file(&folder)).unwrap();
    let refused = refusal(&folder);
    assert!(refused.contains("The journal is gone"), "{refused}");
    assert!(
        refused.contains("will not restart under the same id"),
        "{refused}"
    );
    assert_eq!(key_text(&folder), key, "the key file changed");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_marked_key_beside_an_emptied_journal_is_refused_as_gone() {
    let (folder, _) = born("journal-emptied");
    std::fs::remove_file(journal_file(&folder)).unwrap();
    drop(RedbJournal::open(journal_file(&folder), Options::default()).unwrap());
    let refused = refusal(&folder);
    assert!(refused.contains("The journal is gone"), "{refused}");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_marked_key_beside_another_node_journal_is_refused() {
    let (folder, _) = born("marked-other");
    let (donor, _) = born("marked-donor");
    std::fs::copy(journal_file(&donor), journal_file(&folder)).unwrap();
    let refused = refusal(&folder);
    assert!(refused.contains("does not hold that chain"), "{refused}");
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::remove_dir_all(&donor).unwrap();
}

#[test]
fn an_unmarked_key_beside_an_empty_journal_continues_the_first_start() {
    let (folder, _) = born("unmarked-empty");
    let seed = key_text(&folder).lines().next().unwrap().to_owned();
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    write_key(&folder, &format!("{seed}\n"));
    let store = NodeStore::open(&folder).unwrap();
    let node = store.node_id();
    let chain = store.chain();
    store.close().unwrap();
    drop(store);
    assert_eq!(key_text(&folder), format!("{seed}\n{chain}\n"));
    let store = NodeStore::open(&folder).unwrap();
    assert_eq!(store.node_id(), node);
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_unmarked_key_whose_chain_is_in_the_journal_finishes_the_mark() {
    let (folder, node) = born("unmarked-founded");
    let full = key_text(&folder);
    let seed = full.lines().next().unwrap();
    write_key(&folder, &format!("{seed}\n"));
    add_foreign_chain(&folder);
    let store = NodeStore::open(&folder).unwrap();
    assert_eq!(store.node_id(), node);
    store.close().unwrap();
    drop(store);
    assert_eq!(key_text(&folder), full);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_unmarked_key_that_opens_no_chain_in_a_written_journal_is_refused() {
    let (folder, _) = born("unmarked-foreign");
    write_key(&folder, &format!("{}\n", "ab".repeat(32)));
    let refused = refusal(&folder);
    assert!(refused.contains("opens no chain"), "{refused}");
    assert_eq!(key_text(&folder), format!("{}\n", "ab".repeat(32)));
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn another_writer_chain_in_the_journal_does_not_disturb_open() {
    let (folder, node) = born("foreign-chain");
    add_foreign_chain(&folder);
    let store = NodeStore::open(&folder).unwrap();
    assert_eq!(store.node_id(), node);
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_journal_with_only_another_writer_chain_and_no_key_file_is_refused() {
    let folder = common::folder("foreign-only");
    std::fs::create_dir_all(&folder).unwrap();
    add_foreign_chain(&folder);
    let refused = refusal(&folder);
    assert!(refused.contains("is missing"), "{refused}");
    assert!(!folder.join("node.key").exists(), "a key was made");
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Rows of a registered type under another major version, or another package,
/// than this build defines it with.
#[test]
fn rows_of_another_major_or_package_of_a_registered_type_refuse_the_start() {
    let here = item_origin("StoreNote").unwrap();
    let next = TypeName::new(here.package, "StoreNote", here.major + 1);
    let other = TypeName::new("another-package", "StoreNote", here.major);
    for ty in [next, other] {
        let (folder, _) = born("moved-type");
        common::write_row(&folder, &ty, "n1", &[("id", "\"n1\"")]);
        let entries = common::ids_on_disk(&folder);
        for _ in 0..2 {
            let refused = refusal(&folder);
            assert!(
                refused.contains(&format!("the journal holds rows of {ty}")),
                "{refused}"
            );
            assert!(
                refused.contains(&format!("{}/StoreNote@{}", here.package, here.major)),
                "{refused}"
            );
        }
        assert_eq!(common::ids_on_disk(&folder), entries, "the journal changed");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

fn write_key(folder: &Path, text: &str) {
    use std::io::Write as _;
    let path = folder.join("node.key");
    drop(std::fs::remove_file(&path));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(&path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}
