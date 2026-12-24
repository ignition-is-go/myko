//! A server that starts from a data folder with no Postgres: its writes
//! become entries of the node's chain, and a restart finds its rows.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

mod common;

use std::{path::Path, sync::Arc};

use common::{
    note::{StoreNote, StoreNoteId},
    tag::{StoreTag, StoreTagId},
};
use myko_entry::{
    CONTROL, ChainId, Content, Delivery, Edit, EntryId, NodeId, Opened, PublicKey, Root, Sequence,
    Subject, Unverified,
};
use myko_journal::{Journal, Shelf};
use myko_journal_redb::{Options, RedbJournal};
use myko_node_store::NodeStore;
use myko_server::{DurableStore as _, MykoServer};
use uuid::Uuid;

fn note(id: &str, title: &str, body: &str, rank: i64) -> StoreNote {
    StoreNote {
        id: id.into(),
        title: title.into(),
        body: body.into(),
        rank,
    }
}

fn tag(id: &str, label: &str) -> StoreTag {
    StoreTag {
        id: id.into(),
        label: label.into(),
    }
}

/// A server on the store in `folder`, loaded and ready.
fn start(folder: &Path) -> (Arc<NodeStore>, MykoServer) {
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    assert!(!server.is_ready(), "a server is not ready before it loads");
    server.load_store().unwrap();
    assert!(server.is_ready());
    assert!(server.postgres_producer.is_none());
    (store, server)
}

/// Stops the server and its store. The folder is free once the store is
/// dropped.
fn stop(store: Arc<NodeStore>, server: MykoServer) {
    drop(server);
    store.close().unwrap();
    assert!(
        Arc::into_inner(store).is_some(),
        "the server kept the store"
    );
}

fn read_note(server: &MykoServer, id: &str) -> Option<StoreNote> {
    server
        .ctx()
        .entity_snapshot::<StoreNote>(&StoreNoteId::from(Arc::<str>::from(id)))
        .map(|row| (*row).clone())
}

fn read_tag(server: &MykoServer, id: &str) -> Option<StoreTag> {
    server
        .ctx()
        .entity_snapshot::<StoreTag>(&StoreTagId::from(Arc::<str>::from(id)))
        .map(|row| (*row).clone())
}

struct Identity {
    node: NodeId,
    host: Uuid,
    chain: ChainId,
    head: (Sequence, EntryId),
}

fn identity(store: &NodeStore) -> Identity {
    let head = store.status().head.unwrap();
    Identity {
        node: store.node_id(),
        host: store.host_id(),
        chain: store.chain(),
        head: (head.number, head.entry),
    }
}

/// One entry of the chain as the journal file holds it.
struct Written {
    id: EntryId,
    change: Option<(String, String, Edit)>,
}

/// Reads the chain from the journal file, and checks every entry from its
/// bytes against the key the chain's first header names.
fn chain_from_disk(folder: &Path, chain: &ChainId) -> (PublicKey, Vec<Written>) {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    assert_eq!(journal.chains().unwrap(), [*chain]);
    assert!(journal.forks().unwrap().is_empty());
    assert!(journal.set_aside().unwrap().is_empty());
    let top = journal.top(chain).unwrap().unwrap();
    let first = journal.at(chain, Sequence::FIRST).unwrap();
    let (key, root) = first[0].header().opening().unwrap();
    assert!(matches!(root, Root::Principal(_)));
    assert_eq!(*chain, ChainId::of(&key, &root));

    let mut written = Vec::new();
    let mut at = Some(Sequence::FIRST);
    while let Some(number) = at.filter(|number| *number <= top) {
        let records = journal.at(chain, number).unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.shelf, Shelf::Accepted);
        let verified = Unverified::decode(&record.delivery().encode())
            .unwrap()
            .verify(&key)
            .unwrap();
        assert_eq!(verified.delivery(), record.delivery());
        let Delivery::Full(entry) = verified.delivery() else {
            panic!("the node's own chain holds a header without its content");
        };
        let change = match entry.open().unwrap() {
            Opened::Content(Content::Change(change)) if &*change.ty.package != CONTROL => {
                assert_eq!(change.ty.package.as_ref(), env!("CARGO_PKG_NAME"));
                assert_eq!(change.ty.major.to_string(), env!("CARGO_PKG_VERSION_MAJOR"));
                let Subject::Entity(id) = &change.subject else {
                    panic!("a row is an entity");
                };
                Some((change.ty.name.to_string(), id.to_string(), change.edit))
            }
            _ => None,
        };
        written.push(Written {
            id: record.header().id(),
            change,
        });
        at = number.next();
    }
    (key, written)
}

fn field_names(edit: &Edit) -> Vec<&str> {
    match edit {
        Edit::Fields(fields) => fields.edits().iter().map(|edit| &*edit.field).collect(),
        Edit::Remove(_) => Vec::new(),
    }
}

#[test]
fn a_server_on_a_data_folder_finds_its_rows_after_a_restart() {
    let folder = common::folder("restart");

    let (store, server) = start(&folder);
    let ctx = server.ctx();
    ctx.set(&note("n1", "one", "first body", 1)).unwrap();
    ctx.set(&note("n2", "two", "second body", 2)).unwrap();
    ctx.set(&note("n3", "three", "third body", 3)).unwrap();
    ctx.set(&tag("t1", "red")).unwrap();
    // The same row again changes nothing.
    ctx.set(&note("n1", "one", "first body", 1)).unwrap();
    // One field of one row.
    ctx.set(&note("n2", "two, retitled", "second body", 2))
        .unwrap();
    ctx.del(&note("n3", "three", "third body", 3)).unwrap();
    store.flush().unwrap();
    let before = identity(&store);
    assert_eq!(server.host_id, before.host);
    stop(store, server);

    let (store, server) = start(&folder);
    let after = identity(&store);
    assert_eq!(after.node, before.node, "the node id changed");
    assert_eq!(after.host, before.host, "the host id changed");
    assert_eq!(server.host_id, before.host);
    assert_eq!(after.chain, before.chain);
    assert_eq!(after.head, before.head, "a restart alone wrote an entry");
    assert_eq!(
        read_note(&server, "n1"),
        Some(note("n1", "one", "first body", 1))
    );
    assert_eq!(
        read_note(&server, "n2"),
        Some(note("n2", "two, retitled", "second body", 2))
    );
    assert_eq!(read_note(&server, "n3"), None);
    assert_eq!(read_tag(&server, "t1"), Some(tag("t1", "red")));
    // A row loaded from the journal is compared like one written this run.
    server
        .ctx()
        .set(&note("n1", "one", "first body", 1))
        .unwrap();
    store.flush().unwrap();
    assert_eq!(identity(&store).head, before.head);
    stop(store, server);

    let (key, mut written) = chain_from_disk(&folder, &before.chain);
    // The node id is the one the journal's first entry establishes.
    assert_eq!(NodeId::of_first_key(&key), before.node);

    let levels = written.remove(1);
    assert!(
        levels.change.is_none(),
        "the second entry decides the first levels"
    );
    // The founding, four new rows, one changed field, one removal.
    assert_eq!(written.len(), 7);
    assert_eq!(written[6].id, before.head.1);
    assert!(
        written[0].change.is_none(),
        "the first entry founds the owner"
    );
    let changes: Vec<_> = written[1..]
        .iter()
        .map(|entry| entry.change.as_ref().unwrap())
        .collect();
    let subjects: Vec<_> = changes
        .iter()
        .map(|(ty, id, _)| (ty.as_str(), id.as_str()))
        .collect();
    assert_eq!(
        subjects,
        [
            ("StoreNote", "n1"),
            ("StoreNote", "n2"),
            ("StoreNote", "n3"),
            ("StoreTag", "t1"),
            ("StoreNote", "n2"),
            ("StoreNote", "n3"),
        ]
    );
    assert_eq!(field_names(&changes[0].2), ["body", "id", "rank", "title"]);
    assert_eq!(field_names(&changes[3].2), ["id", "label"]);

    let Edit::Fields(retitled) = &changes[4].2 else {
        panic!("a changed field is a field edit");
    };
    let [only] = retitled.edits() else {
        panic!(
            "the one-field change holds {} fields",
            retitled.edits().len()
        );
    };
    assert_eq!(&*only.field, "title");
    assert_eq!(
        only.value.as_ref().unwrap().as_bytes(),
        br#""two, retitled""#
    );
    assert_eq!(only.seen.entries(), [written[2].id]);

    let Edit::Remove(seen) = &changes[5].2 else {
        panic!("a DEL is a removal");
    };
    assert_eq!(seen.entries(), [written[3].id]);

    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_type_names_the_package_that_defines_it() {
    use myko::item::item_origin;

    let here = item_origin("StoreNote").unwrap();
    assert_eq!(here.package, env!("CARGO_PKG_NAME"));
    assert_eq!(here.major.to_string(), env!("CARGO_PKG_VERSION_MAJOR"));
    // A type another package defines names that package, not this one.
    assert_eq!(
        item_origin("Client").map(|origin| origin.package),
        Some("myko")
    );
    assert_eq!(item_origin("NoSuchType"), None);
}

#[test]
fn a_second_store_on_one_folder_is_refused() {
    let folder = common::folder("two-stores");
    let first = NodeStore::open(&folder).unwrap();
    let refused = NodeStore::open(&folder).err().unwrap().to_string();
    assert!(
        refused.contains("another process holds the data folder"),
        "{refused}"
    );
    first.close().unwrap();
    drop(first);
    NodeStore::open(&folder).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Every chain of the folder's journal with its top. redb rewrites its file
/// header on open, so the bytes are not compared.
fn journal_state(folder: &Path) -> Vec<(ChainId, Option<Sequence>)> {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    journal
        .chains()
        .unwrap()
        .into_iter()
        .map(|chain| (chain, journal.top(&chain).unwrap()))
        .collect()
}

/// A folder whose journal has entries, closed, with its node id.
fn written_folder(name: &str) -> (std::path::PathBuf, NodeId) {
    let folder = common::folder(name);
    let (store, server) = start(&folder);
    server.ctx().set(&tag("t1", "red")).unwrap();
    store.flush().unwrap();
    let node = store.node_id();
    stop(store, server);
    (folder, node)
}

#[test]
fn a_missing_key_beside_a_journal_is_refused_and_no_key_is_made() {
    let (folder, _) = written_folder("key-missing");
    let key_file = folder.join("node.key");
    let journal = journal_state(&folder);
    std::fs::remove_file(&key_file).unwrap();

    let refused = NodeStore::open(&folder).err().unwrap().to_string();
    assert!(refused.contains("is missing"), "{refused}");
    assert!(refused.contains("No new key was made"), "{refused}");
    assert!(!key_file.exists(), "a key was made");
    assert_eq!(journal_state(&folder), journal, "the journal changed");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[cfg(unix)]
#[test]
fn another_key_beside_a_journal_is_refused_and_the_right_key_is_taken_back() {
    use std::os::unix::fs::PermissionsExt as _;

    let (folder, node) = written_folder("key-swapped");
    let (other, _) = written_folder("key-donor");
    let key_file = folder.join("node.key");
    let own = std::fs::read(&key_file).unwrap();
    let journal = journal_state(&folder);

    std::fs::copy(other.join("node.key"), &key_file).unwrap();
    let refused = NodeStore::open(&folder).err().unwrap().to_string();
    assert!(refused.contains("Nothing was written"), "{refused}");
    assert!(refused.contains("do not belong together"), "{refused}");
    assert_eq!(journal_state(&folder), journal, "the journal changed");

    std::fs::write(&key_file, &own).unwrap();
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let refused = NodeStore::open(&folder).err().unwrap().to_string();
    assert!(refused.contains("can be read by others"), "{refused}");

    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let store = NodeStore::open(&folder).unwrap();
    assert_eq!(store.node_id(), node);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::remove_dir_all(&other).unwrap();
}

#[cfg(unix)]
#[test]
fn the_key_file_is_made_readable_by_its_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;

    let folder = common::folder("key-mode");
    let store = NodeStore::open(&folder).unwrap();
    let mode = std::fs::metadata(store.folder().key_file())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}
