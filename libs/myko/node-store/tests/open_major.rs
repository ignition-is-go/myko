//! A build that was made before its release closed the newest major, as a
//! workflow does that builds first and releases after. Alone in its process,
//! because this test is a crate of that kind.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::{path::Path, sync::Arc};

use myko::{
    prelude::*,
    server::DurableStore,
    stored::{StoredTypes, as_is},
    wire::MEvent,
};
use myko_entry::{
    Access, Authority, Delivery, Edit, FieldEdit, FieldEdits, Grant, Holder, Keypair, NodeId,
    Payload, Scope, Seen, Sequence, Signer as _, Statement, Subject, TypeName,
};
use myko_journal::{Journal as _, MemoryJournal, Note, NoteEdit};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Draft, Identity, Node, OWNER_NOTE};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use serde_json::json;

const PACKAGE: &str = "myko-node-store";

/// The name was not there at major 1, which a release has.
#[myko_item(reads(1 = as_is))]
pub struct Task {
    pub title: Option<String>,
}

myko::submit! {
    StoredTypes {
        package: "myko-node-store",
        version: "1.0.0",
        text: "\
major 2

at 2
not released
stored Task
  id: string
  title: string?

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

/// What a start of `folder` says, and what a server got from it. It then
/// writes the row `id`.
fn start(folder: &Path, id: &str) -> Start {
    let ((rows, health), lines) = common::logged(|| {
        let store = Arc::new(NodeStore::open_with(folder, StoreOptions::default()).unwrap());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        let rows = server.ctx().registry.get("Task");
        let mut rows: Vec<_> = rows
            .into_iter()
            .flat_map(|all| all.snapshot())
            .map(|(id, _)| id.to_string())
            .collect();
        rows.sort();
        let health = store.persister().health().trouble();
        let row = json!({ "id": id, "title": "t" });
        let event = MEvent::set_from_value("Task", row, &store.host_id().to_string());
        store.persister().persist(event).unwrap();
        drop(server);
        store.close().unwrap();
        (rows, health)
    });
    Start {
        rows,
        health,
        lines,
    }
}

struct Start {
    rows: Vec<String>,
    health: Option<String>,
    lines: Vec<String>,
}

fn level(folder: &Path) -> myko_node::LevelReading {
    let (node, root) = common::node_of(folder, Build::opaque().reading(PACKAGE, 2));
    node.level(&root, PACKAGE)
}

/// The rows that a store of the last release has come along, new ones are
/// taken, and nothing is said of a release that is not there yet.
#[test]
fn a_release_that_is_built_before_its_major_is_closed_works_as_any_other() {
    let folder = common::founded_at("open-major", 1);
    let ty = TypeName::new(PACKAGE, "Task", 1);
    common::write_row(&folder, &ty, "old", &[("id", "\"old\"")]);
    for rows in [vec!["old"], vec!["new", "old"]] {
        let found = start(&folder, "new");
        assert_eq!(
            (found.rows, found.health),
            (rows.iter().map(ToString::to_string).collect(), None)
        );
        let told: Vec<_> = found
            .lines
            .iter()
            .filter(|line| line.contains("release"))
            .collect();
        assert!(told.is_empty(), "{told:?}");
    }
    assert_eq!(level(&folder), myko_node::LevelReading::At(2));
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Puts what a store notes of the form of `Task` in its journal: from which
/// entry on, the major, and the form.
fn note_forms(folder: &Path, eras: &[(u64, u32, &str)]) {
    let mut journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let mut name = vec![OWNER_NOTE];
    name.extend_from_slice(format!("form/{PACKAGE}/Task").as_bytes());
    let value = serde_json::to_vec(eras).unwrap();
    let note = NoteEdit::Keep(Note { name, value });
    journal.commit_noted(Vec::new(), vec![note]).unwrap();
}

/// Another build began to raise the package to the same major, wrote its own
/// form of each value, and was killed before it decided the level.
#[test]
fn a_raise_that_another_form_began_is_written_again() {
    let folder = common::founded_at("other-raise", 1);
    let ty = TypeName::new(PACKAGE, "Task", 1);
    common::write_row(&folder, &ty, "old", &[("id", "\"old\"")]);
    let other = |_: &TypeName, _: &str, _: &[u8]| Some(b"\"of another form\"".to_vec());
    let next = {
        let build = Build::opaque().reading(PACKAGE, 2);
        let build = build.upgrading(PACKAGE, 1, Arc::new(other));
        let (mut node, root) = common::node_of(&folder, build);
        let chain = *node.journal().chains().unwrap().first().unwrap();
        let next = node.journal().top(&chain).unwrap().unwrap().get() + 1;
        assert_eq!(node.migrate(root, PACKAGE, 2).unwrap().values.len(), 1);
        next
    };
    let first = (1, 1, "stored Task\n  id: string\n");
    note_forms(&folder, &[first, (next, 2, "stored Task\n  id: i64\n")]);
    let found = start(&folder, "new");
    assert_eq!((found.rows, found.health), (vec!["old".to_owned()], None));
    assert_eq!(start(&folder, "new").rows, ["new", "old"]);
    let (node, root) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 2));
    assert_eq!(node.held(&root).unwrap(), Vec::new());
    drop(node);
    std::fs::remove_dir_all(&folder).unwrap();
}

fn row_of(id: &str, more: &[(&str, &str)]) -> Edit {
    let id = format!("\"{id}\"");
    let edits = [("id", &*id), ("title", "\"t\"")]
        .into_iter()
        .chain(more.iter().copied());
    let edits = edits.map(|(field, value)| FieldEdit {
        field: field.into(),
        value: Some(Payload::new(value.as_bytes().to_vec())),
        seen: Seen::default(),
    });
    Edit::Fields(FieldEdits::new(edits.collect()).unwrap())
}

/// Nothing says which form the rows of another node have. One with a value
/// that this build does not read is kept, and the others are served.
#[test]
fn a_row_of_another_node_that_would_lose_a_value_is_kept() {
    let folder = common::folder("other-node");
    common::write_key(&folder);
    start(&folder, "mine");
    let key = Keypair::from_seed(&[8; 32]);
    let (mut mine, root) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 2));
    let grant = mine
        .state(
            root,
            Statement::Grant(Grant {
                holder: Holder::Node(NodeId::of_first_key(&key.public())),
                access: Access::Write,
                scope: Scope::Root,
                not_before: None,
                not_after: None,
            }),
        )
        .unwrap();
    let build = Build::opaque().reading(PACKAGE, 2);
    let env = common::fixed_env();
    let mut other = Node::open(Identity::first(key), MemoryJournal::new(), build, env).unwrap();
    other.want(root, []).unwrap();
    let chain = *mine.journal().chains().unwrap().first().unwrap();
    let mut at = Some(Sequence::FIRST);
    while let Some(number) = at {
        for record in mine.journal().at(&chain, number).unwrap() {
            other.receive(&record.delivery().encode()).unwrap();
            at = number.next();
        }
        if mine.journal().top(&chain).unwrap() == Some(number) {
            break;
        }
    }
    for (id, more) in [
        ("whole", &[][..]),
        ("empty", &[("color", "null")]),
        ("strange", &[("color", "\"red\"")]),
    ] {
        let draft = Draft {
            ty: TypeName::new(PACKAGE, "Task", 2),
            subject: Subject::Entity(id.into()),
            edit: row_of(id, more),
            authority: Authority::Relaxed,
        };
        let written = other.write_under(root, grant.header().id(), draft).unwrap();
        mine.receive(&Delivery::Full(written).encode()).unwrap();
    }
    assert_eq!(mine.held(&root).unwrap(), Vec::new());
    drop(mine);
    let store = Arc::new(NodeStore::open_with(&folder, StoreOptions::default()).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let rows = server.ctx().registry.get("Task").unwrap().snapshot();
    let mut ids: Vec<_> = rows.into_iter().map(|(id, _)| id.to_string()).collect();
    ids.sort();
    assert_eq!(ids, ["empty", "mine", "whole"]);
    let told = store.persister().health().trouble().unwrap();
    assert!(told.contains("1 of myko-node-store/Task"), "{told}");
    assert!(told.contains("another node wrote it"), "{told}");
    assert!(told.contains("color"), "{told}");
    let row = json!({ "id": "strange", "title": "mine" });
    let event = MEvent::set_from_value("Task", row, &store.host_id().to_string());
    assert!(store.persister().persist(event).is_err());
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A store from before the notes has rows of a form that nobody noted. They
/// are served, and what they lose is in the health for good, also when a write
/// went over them and when the row is changed and not only shortened.
#[test]
fn a_store_without_notes_says_for_good_what_its_rows_lose() {
    let folder = common::founded_at("no-notes", 2);
    let ty = TypeName::new(PACKAGE, "Task", 2);
    for (id, more) in [("whole", None), ("strange", Some(("color", "\"red\"")))] {
        let text = format!("\"{id}\"");
        let fields: Vec<_> = std::iter::once(("id", &*text)).chain(more).collect();
        common::write_row(&folder, &ty, id, &fields);
    }
    let told = "1 of myko-node-store/Task (1 in color)";
    for writes in ["strange", "whole", "whole"] {
        let found = start(&folder, writes);
        assert_eq!(found.rows, ["strange", "whole"]);
        let health = found.health.unwrap();
        assert!(health.contains(told), "{health}");
        assert!(health.contains("on a copy of the folder"), "{health}");
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// What `folder` has beside its entries, by the name of each note of a store.
fn notes_of(folder: &Path) -> Vec<(String, String)> {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let notes = journal.notes().unwrap().into_iter();
    notes
        .filter(|note| note.name.first() == Some(&OWNER_NOTE))
        .map(|note| (text(&note.name[1..]), text(&note.value)))
        .collect()
}

/// A later build adds what this one does not know. The node would stop at it
/// with words that say nothing to an operator.
#[test]
fn a_store_that_a_later_build_changed_is_refused_in_plain_words() {
    let folder = common::folder("later-build");
    start(&folder, "mine");
    let notes = notes_of(&folder);
    let (_, opened) = notes.iter().find(|(name, _)| name == "opened").unwrap();
    assert_eq!(
        *opened,
        format!("[1,\"myko-node-store {}\"]", env!("CARGO_PKG_VERSION"))
    );
    let mut journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let mut name = vec![OWNER_NOTE];
    name.extend_from_slice(b"opened");
    let strange = [
        (name, &b"[2,\"myko-node-store 99.0.0\"]"[..]),
        (vec![0xfe], b"of a kind that this build does not have"),
    ];
    let strange = strange.map(|(name, value)| {
        let value = value.to_vec();
        NoteEdit::Keep(Note { name, value })
    });
    journal.commit_noted(Vec::new(), strange.to_vec()).unwrap();
    drop(journal);
    let before = notes_of(&folder);
    let Err(why) = NodeStore::open_with(&folder, StoreOptions::default()) else {
        panic!("it opened");
    };
    let why = why.to_string();
    for part in [
        "myko-node-store 99.0.0 opened",
        "nothing is lost",
        "the copy of the folder",
    ] {
        assert!(why.contains(part), "{part}: {why}");
    }
    assert_eq!(notes_of(&folder), before);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A raise that stopped can leave a row with some values of each major. No
/// form describes such a row.
#[test]
fn a_row_with_values_of_several_majors_is_kept_when_its_form_is_another() {
    let folder = common::founded_at("several-majors", 1);
    let old = TypeName::new(PACKAGE, "Task", 1);
    common::write_row(&folder, &old, "mixed", &[("id", "\"mixed\"")]);
    let next = {
        let (mut node, root) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 2));
        let chain = *node.journal().chains().unwrap().first().unwrap();
        common::raise(&mut node, root, PACKAGE, 2);
        node.journal().top(&chain).unwrap().unwrap().get() + 1
    };
    let new = TypeName::new(PACKAGE, "Task", 2);
    common::write_over_row(&folder, &new, "mixed", &[("title", "\"t\"")]);
    let first = (1, 1, "stored Task\n  id: string\n");
    let other = "stored Task\n  id: string\n  title: string\n";
    note_forms(&folder, &[first, (next, 2, other)]);
    let found = start(&folder, "new");
    assert_eq!(found.rows, Vec::<String>::new());
    let health = found.health.unwrap();
    assert!(health.contains("values of several majors"), "{health}");
    std::fs::remove_dir_all(&folder).unwrap();
}
