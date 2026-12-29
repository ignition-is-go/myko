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

use std::{
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use common::{
    faults::{AtForms, Faults},
    held,
};

use myko::{
    command::CommandHandler as _,
    entities::framework_reports::SeeFormNotes,
    prelude::*,
    server::{
        DurableStore, HandlerRegistry, HistoryEntityKey, HistoryFilter, HistoryReplayProvider,
    },
    stored::{StoredTypes, as_is},
    wire::{MEvent, MEventType, QueryWindow},
};
use myko_entry::{Authority, Began, Edit, Group, Origin, Seen, Subject, TypeName};
use myko_journal::{Journal as _, Note, NoteEdit};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Draft, OWNER_NOTE};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use serde_json::json;

const PACKAGE: &str = "myko-node-store";
/// What the health says of rows whose form nothing says.
const UNKNOWN: &str = "nothing says in which form rows of these types were stored";

/// The name was not there at major 1, which a release has.
#[myko_item(reads(1 = as_is))]
pub struct Task {
    pub title: Option<String>,
}

/// As [`Task`], and shared, so another node can write rows of it.
pub mod job {
    use myko::{prelude::*, stored::as_is};

    #[myko_item(shared(root), reads(1 = as_is))]
    pub struct Job {
        pub title: Option<String>,
    }
}

pub mod step {
    use myko::prelude::*;

    use super::{Task, TaskId};

    #[myko_item]
    pub struct TaskStep {
        #[belongs_to(Task)]
        pub task_id: TaskId,
    }
}

myko::submit! {
    StoredTypes {
        package: "myko-node-store",
        version: "1.0.0",
        text: "\
major 2

at 2
not released
stored EditedRow
  id: string
  value: i64
stored Job
  id: string
  title: string?
stored Task
  id: string
  title: string?
stored TaskStep
  id: string
  taskId: string

at 1
released before this file, sealed 9a7a1e45-6d3c-59e2-9ffc-ad99940a9b53
stored Job
  id: string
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

/// What the health says after a start of `folder`, and what a server got from
/// it. What the start logs is in `raise_logged.rs`. It then
/// writes the row `id`.
fn start(folder: &Path, id: &str) -> Start {
    start_of(folder, "Task", id)
}

/// As [`start`], with the rows of `ty`.
fn start_of(folder: &Path, ty: &str, id: &str) -> Start {
    let store = Arc::new(NodeStore::open_with(folder, StoreOptions::default()).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let rows = server.ctx().registry.get(ty);
    let mut rows: Vec<_> = rows
        .into_iter()
        .flat_map(|all| all.snapshot())
        .map(|(id, _)| id.to_string())
        .collect();
    rows.sort();
    let health = store.persister().health().trouble();
    let not_known = store.persister().health().not_known();
    let row = json!({ "id": id, "title": "t" });
    let event = MEvent::set_from_value(ty, row, &store.host_id().to_string());
    store.persister().persist(event).unwrap();
    drop(server);
    store.close().unwrap();
    Start {
        rows,
        health,
        not_known,
    }
}

struct Start {
    rows: Vec<String>,
    health: Option<String>,
    not_known: Option<String>,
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
        assert_eq!(found.rows, rows);
        // The row is from before the store took notes.
        assert_eq!(found.health, None);
        let told = found.not_known.unwrap();
        assert!(told.starts_with(UNKNOWN), "{told}");
        assert_eq!(told.matches("myko-node-store/Task").count(), 1);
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
    let first = (2, 1, "stored Task\n  id: string\n");
    note_forms(&folder, &[first, (next, 2, "stored Task\n  id: i64\n")]);
    let found = start(&folder, "new");
    assert_eq!((found.rows, found.health), (vec!["old".to_owned()], None));
    assert_eq!(start(&folder, "new").rows, ["new", "old"]);
    let (node, root) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 2));
    assert_eq!(node.held(&root).unwrap(), Vec::new());
    drop(node);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Nothing says which form the rows of another node have. One with a value
/// that this build does not read is kept, and the others are served. They have
/// the major that this build writes, so nothing more is said of them.
#[test]
fn a_row_of_another_node_that_would_lose_a_value_is_kept() {
    let folder = common::folder("other-node");
    common::write_key(&folder);
    start_of(&folder, "Job", "mine");
    let title = ("title", "\"t\"");
    common::others_write(
        &folder,
        &TypeName::new(PACKAGE, "Job", 2),
        &[
            ("whole", &[title]),
            ("empty", &[title, ("color", "null")]),
            ("strange", &[title, ("color", "\"red\"")]),
        ],
    );
    let store = Arc::new(NodeStore::open_with(&folder, StoreOptions::default()).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    // The load then asks for the rows again.
    let row = json!({ "id": "newer", "title": "mine" });
    let event = MEvent::set_from_value("Job", row, &store.host_id().to_string());
    store.persister().persist(event).unwrap();
    server.load_store().unwrap();
    let rows = server.ctx().registry.get("Job").unwrap().snapshot();
    let mut ids: Vec<_> = rows.into_iter().map(|(id, _)| id.to_string()).collect();
    ids.sort();
    assert_eq!(ids, ["empty", "mine", "newer", "whole"]);
    let told = store.persister().health().trouble().unwrap();
    // Which commands a crash interrupted is in the node's own chain.
    assert!(!told.contains("interrupted"), "{told}");
    assert!(told.contains("1 of myko-node-store/Job"), "{told}");
    assert!(told.contains("another node wrote it"), "{told}");
    assert!(told.contains("color"), "{told}");
    assert_eq!(store.persister().health().not_known(), None);
    let row = json!({ "id": "strange", "title": "mine" });
    let event = MEvent::set_from_value("Job", row, &store.host_id().to_string());
    assert!(store.persister().persist(event).is_err());
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A row that is kept is told of as that. It is not one of those that are
/// served and of whose form nothing is known.
#[test]
fn a_kept_row_of_another_node_is_not_told_of_as_served() {
    let folder = common::founded_at("other-kept", 1);
    let ty = TypeName::new(PACKAGE, "Job", 1);
    common::others_write(&folder, &ty, &[("strange", &[("color", "\"red\"")])]);
    for _ in 0..2 {
        let found = start_of(&folder, "Job", "mine");
        assert!(!found.rows.contains(&"strange".to_owned()));
        let told = found.health.unwrap();
        assert!(told.contains("1 of myko-node-store/Job"), "{told}");
        assert_eq!(found.not_known, None);
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Another node wrote its row at an older major. Nothing says in which form,
/// also not once this node brought the value to the new major. That is said for
/// as long as the row is there.
#[test]
fn a_row_that_another_node_wrote_at_an_older_major_is_told_until_it_is_gone() {
    let folder = common::founded_at("other-older", 1);
    let ty = TypeName::new(PACKAGE, "Job", 1);
    common::others_write(&folder, &ty, &[("theirs", &[])]);
    // Its row at the new major adds nothing to that.
    for id in ["mine", "other"] {
        let found = start_of(&folder, "Job", id);
        assert_eq!(found.health, None);
        let told = found.not_known.unwrap();
        assert!(told.contains("wrote them: myko-node-store/Job."), "{told}");
    }
    assert_eq!(level(&folder), myko_node::LevelReading::At(2));
    remove(&folder, "Job", "theirs");
    let found = start_of(&folder, "Job", "mine");
    assert_eq!(found.rows, ["mine", "other"]);
    assert_eq!((found.health, found.not_known), (None, None));
    std::fs::remove_dir_all(&folder).unwrap();
}

fn remove(folder: &Path, ty: &str, id: &str) {
    let store = NodeStore::open_with(folder, StoreOptions::default()).unwrap();
    let row = json!({ "id": id });
    let mut event = MEvent::set_from_value(ty, row, &store.host_id().to_string());
    event.change_type = MEventType::DEL;
    store.persister().persist(event).unwrap();
    store.close().unwrap();
}

/// The line of a form that is not known goes when the last such row does. The
/// rows that came since have a note, whether or not their form is another.
#[test]
fn what_is_not_known_is_told_until_the_last_such_row_is_gone() {
    for major in [1, 2] {
        let folder = common::founded_at(&format!("last-older-{major}"), major);
        let ty = TypeName::new(PACKAGE, "Task", major);
        for id in ["old", "older"] {
            common::write_row(&folder, &ty, id, &[("id", &format!("\"{id}\""))]);
        }
        assert!(start(&folder, "new").not_known.is_some());
        remove(&folder, "Task", "old");
        assert!(start(&folder, "new").not_known.is_some(), "one is left");
        remove(&folder, "Task", "older");
        for _ in 0..2 {
            let found = start(&folder, "new");
            assert_eq!((found.rows, found.not_known), (vec!["new".into()], None));
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

/// Says as the user `ann` that these notes were seen.
fn see(store: &Arc<NodeStore>, types: &[&str]) -> Result<usize, String> {
    let server = MykoServer::builder().with_store(store.clone()).build();
    let types = types.iter().map(|ty| Arc::from(*ty)).collect();
    let command = common::user::command(&Arc::new(server.ctx()), "ann", "see");
    let seen = SeeFormNotes { types }.execute(command);
    seen.map_err(|error| error.message)
}

/// The store keeps what it noted. The health is good again, and says it again
/// once the type lost more.
#[test]
fn what_an_operator_saw_is_said_again_only_when_there_is_more() {
    const TASK: &str = "myko-node-store/Task";
    let folder = common::founded_at("seen", 2);
    let ty = TypeName::new(PACKAGE, "Task", 2);
    let strange = |id: &str| {
        let id_text = format!("\"{id}\"");
        let fields = [("id", &*id_text), ("color", "\"red\"")];
        common::write_row(&folder, &ty, id, &fields);
    };
    strange("strange");
    let noted = {
        let store = Arc::new(NodeStore::open_with(&folder, StoreOptions::default()).unwrap());
        let health = store.persister().health();
        for nothing in ["Task", "myko-node-store/StoreNote", "a/b"] {
            let why = see(&store, &[TASK, nothing]).unwrap_err();
            assert!(why.contains(nothing), "{why}");
        }
        store.flush().unwrap();
        let told = health.trouble().unwrap();
        assert!(told.contains("1 of myko-node-store/Task (1 in color)"));
        assert!(told.contains("SeeFormNotes"), "{told}");
        assert!(health.not_known().unwrap().contains("SeeFormNotes"));

        assert_eq!(see(&store, &[TASK]), Ok(1));
        store.flush().unwrap();
        assert_eq!((health.trouble(), health.not_known()), (None, None));
        store.close().unwrap();
        notes_of(&folder)
    };
    let of = |kind: &str| {
        let name = format!("{kind}/{TASK}");
        noted.iter().any(|(there, _)| *there == name)
    };
    assert!(of("lost") && of("form") && of("seen"), "{noted:?}");
    for _ in 0..2 {
        let found = start(&folder, "new");
        assert!(found.rows.contains(&"strange".to_owned()));
        assert_eq!((found.health, found.not_known), (None, None));
    }

    // The type loses more: another row from before a note of its form.
    strange("stranger");
    let mut journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let mut name = vec![OWNER_NOTE];
    name.extend_from_slice(format!("form/{TASK}").as_bytes());
    let edit = vec![NoteEdit::Remove(name)];
    journal.commit_noted(Vec::new(), edit).unwrap();
    drop(journal);
    for _ in 0..2 {
        let told = start(&folder, "new").health.unwrap();
        assert!(told.contains(" of myko-node-store/Task ("), "{told}");
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// What was seen is seen once it is on the disk, and not before.
#[test]
fn what_an_operator_saw_is_seen_once_it_is_on_the_disk() {
    const TASK: &str = "myko-node-store/Task";
    let write = |store: &NodeStore, id: &str| {
        let row = json!({ "id": id, "title": "t" });
        let event = MEvent::set_from_value("Task", row, &store.host_id().to_string());
        store.persister().persist(event).unwrap();
    };
    let options = || StoreOptions {
        retry_delay: Duration::from_millis(10),
        ..StoreOptions::default()
    };
    for lands in [false, true] {
        let (store, control, path) = held::open(&format!("seen-fails-{lands}"), options());
        write(&store, "a");
        store.close().unwrap();
        drop(store);
        // As a build from before the notes leaves it.
        let mut records = control.records();
        let notes = records.notes().unwrap().into_iter();
        let edits = notes.filter(|note| note.name.first() == Some(&OWNER_NOTE));
        let edits = edits.map(|note| NoteEdit::Remove(note.name)).collect();
        records.commit_noted(Vec::new(), edits).unwrap();
        control.put_journal(records);

        let store = held::open_again(&control, &path, options());
        let health = store.persister().health();
        assert!(health.not_known().unwrap().contains(TASK));
        let _release = held::Release(Arc::clone(&control));
        control.set(|disk| {
            disk.fail = !lands;
            disk.lands_and_fails = lands;
        });
        see(&store, &[TASK]).unwrap();
        if !lands {
            write(&store, "b");
            assert!(store.flush().is_err());
            assert!(health.not_known().unwrap().contains(TASK));
            control.set(|disk| disk.fail = false);
        }
        let began = Instant::now();
        while store.flush().is_err() {
            assert!(began.elapsed() < PATIENCE);
        }
        assert_eq!((health.trouble(), health.not_known()), (None, None));
        store.close().unwrap();
        drop(store);
        let store = held::open_again(&control, &path, options());
        assert_eq!(store.persister().health().not_known(), None);
        held::close(store, &path);
    }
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
    // The order of the entries is the journal's own, and is noted with the
    // entries and not with the forms.
    notes
        .filter(|note| note.name.first() == Some(&OWNER_NOTE))
        .filter(|note| !myko_journal::is_order_note(&note.name))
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
        format!("[3,\"myko-node-store {}\"]", env!("CARGO_PKG_VERSION"))
    );
    let mut journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let mut name = vec![OWNER_NOTE];
    name.extend_from_slice(b"opened");
    let strange = [
        (name, &b"[3,\"myko-node-store 99.0.0\"]"[..]),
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
        "a newer build wrote this store",
        "it is myko-node-store 99.0.0",
        "format 3",
        "nothing is lost",
        "the copy of the folder",
    ] {
        assert!(why.contains(part), "{part}: {why}");
    }
    assert_eq!(why.matches("99.0.0").count(), 1, "{why}");
    assert_eq!(notes_of(&folder), before);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A store of format 1 counted the eras of its forms in its one chain. The
/// journal now keeps the order of all its entries, and an era counts from a
/// place in that order. With entries of another node in the journal the two
/// differ, and a start turns one into the other once.
#[test]
fn eras_that_were_counted_in_the_chain_are_counted_in_the_order_after_a_start() {
    let folder = common::founded_at("eras-counted", 1);
    let old = TypeName::new(PACKAGE, "Task", 1);
    common::write_row(&folder, &old, "old", &[("id", "\"old\"")]);
    common::others_write(&folder, &old, &[("theirs", &[]), ("more", &[])]);
    let (own, next) = {
        let (mut node, root) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 2));
        let own = myko_entry::ChainId::of(&node.key(), &root);
        // More chains, so that some come before the private one by their ids.
        let myko_entry::Root::Principal(owner) = root else {
            panic!("the private root is a principal");
        };
        for _ in 0..4 {
            node.found_thing(owner, TypeName::new(PACKAGE, "Task", 2))
                .unwrap();
        }
        common::raise(&mut node, root, PACKAGE, 2);
        (own, node.journal().top(&own).unwrap().unwrap().get() + 1)
    };
    let new = TypeName::new(PACKAGE, "Task", 2);
    common::write_row(
        &folder,
        &new,
        "new",
        &[("id", "\"new\""), ("title", "\"t\"")],
    );
    let first = (1, 1, "stored Task\n  id: string\n");
    let second = "stored Task\n  id: string\n  title: string?\n";
    note_forms(&folder, &[first, (next, 2, second)]);
    // As the rule for a journal without the order says: the chains by their
    // ids, and each chain by its numbers.
    let expected = {
        let mut journal =
            RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
        let mut name = vec![OWNER_NOTE];
        name.extend_from_slice(b"opened");
        let value = b"[1,\"myko-node-store 8.0.0\"]".to_vec();
        let opened = NoteEdit::Keep(Note { name, value });
        journal.commit_noted(Vec::new(), vec![opened]).unwrap();
        let mut chains = journal.chains().unwrap();
        chains.sort();
        let before = chains.iter().take_while(|chain| **chain != own);
        let before: u64 = before
            .map(|chain| journal.top(chain).unwrap().unwrap().get())
            .sum();
        before + next
    };
    assert_ne!(
        expected, next,
        "the chain of the other node is to come first"
    );
    start(&folder, "mine");
    let notes = notes_of(&folder);
    let form = format!("form/{PACKAGE}/Task");
    let (_, eras) = notes.iter().find(|(name, _)| *name == form).unwrap();
    let eras: Vec<(u64, u32, String)> = serde_json::from_str(eras).unwrap();
    let eras: Vec<_> = eras
        .iter()
        .map(|(from, major, _)| (*from, *major))
        .collect();
    assert_eq!(eras, [(1, 1), (expected, 2)]);
    let (_, opened) = notes.iter().find(|(name, _)| name == "opened").unwrap();
    assert!(opened.starts_with("[3,"), "{opened}");
    // The next start reads them as they are.
    start(&folder, "again");
    assert_eq!(notes_of(&folder), notes);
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

const PATIENCE: Duration = Duration::from_secs(120);

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for file in std::fs::read_dir(from).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
    }
}

const FOLDER_ENV: &str = "MYKO_NODE_STORE_FORMS_CHILD";
const LANDED_ENV: &str = "MYKO_NODE_STORE_FORMS_LANDED";

/// A server whose disk hangs in the commit of the forms. It returns at once in
/// the test run itself.
#[test]
#[ignore = "runs as the process that is stopped in its start"]
fn child() {
    let Some(folder) = std::env::var_os(FOLDER_ENV).map(std::path::PathBuf::from) else {
        return;
    };
    let landed = std::env::var_os(LANDED_ENV).is_some();
    let faults = Faults::new(0);
    *faults.at_forms.lock().unwrap() = Some(AtForms::Hangs { landed });
    let seen = Arc::clone(&faults);
    let reached = folder.with_extension("reached");
    std::thread::spawn(move || {
        while !seen.was_at_forms.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        std::fs::write(reached, "").unwrap();
    });
    drop(common::faults::open(
        &folder,
        &faults,
        StoreOptions::default(),
    ));
}

/// Stops a server while its start hangs in the commit of the forms.
fn stop_in_the_start(folder: &Path, landed: bool) {
    let reached = folder.with_extension("reached");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["child", "--exact", "--ignored"])
        .env(FOLDER_ENV, folder)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if landed {
        command.env(LANDED_ENV, "1");
    }
    let mut child = command.spawn().unwrap();
    let began = Instant::now();
    while !reached.exists() && began.elapsed() < PATIENCE {
        std::thread::sleep(Duration::from_millis(5));
    }
    let was_reached = reached.exists();
    let id = child.id().to_string();
    let sent = Command::new("kill").args(["-TERM", &id]).status().unwrap();
    let asked = Instant::now();
    let mut ended = child.try_wait().unwrap();
    while ended.is_none() && asked.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(5));
        ended = child.try_wait().unwrap();
    }
    if ended.is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert!(was_reached && sent.success(), "the start did not get there");
    assert!(ended.is_some(), "the start held the stop");
    std::fs::remove_file(reached).unwrap();
}

/// The forms, what the older rows lost and the build are noted in one commit.
/// A store whose start ends there, before it lands or after, is as one that
/// started once.
#[test]
fn a_start_that_ends_in_the_commit_of_the_forms_is_taken_up_by_the_next() {
    let made = common::founded_at("forms-commit", 1);
    let ty = TypeName::new(PACKAGE, "Task", 1);
    common::write_row(&made, &ty, "whole", &[("id", "\"whole\"")]);
    let more = [("id", "\"strange\""), ("color", "\"red\"")];
    common::write_row(&made, &ty, "strange", &more);
    let clean = made.with_extension("clean");
    copy(&made, &clean);
    let once = start(&clean, "new");
    let told = once.health.clone().unwrap();
    assert!(told.contains("1 in color"), "{told}");
    assert_eq!(once.rows, ["strange", "whole"]);
    let noted = notes_of(&clean);

    for does in [
        AtForms::Fails { landed: false },
        AtForms::Fails { landed: true },
        AtForms::Hangs { landed: false },
        AtForms::Hangs { landed: true },
    ] {
        let folder = made.with_extension("trial");
        copy(&made, &folder);
        let landed = match does {
            AtForms::Fails { landed } => {
                let faults = Faults::new(0);
                *faults.at_forms.lock().unwrap() = Some(does);
                let opened = common::faults::try_open(&folder, &faults, StoreOptions::default());
                let why = opened.err().expect("it opened").to_string();
                assert!(why.contains("commit of the forms failed"), "{why}");
                landed
            }
            AtForms::Hangs { landed } => {
                stop_in_the_start(&folder, landed);
                landed
            }
        };
        // All of the commit is there or nothing, and both files are free.
        let there = notes_of(&folder);
        assert_eq!(
            there,
            if landed { noted.clone() } else { Vec::new() },
            "{does:?}"
        );
        for writes in ["new", "newer"] {
            let found = start(&folder, writes);
            assert_eq!(found.health, once.health, "{does:?}");
            let mut rows = once.rows.clone();
            if writes == "newer" {
                rows.insert(0, "new".to_owned());
            }
            assert_eq!(found.rows, rows, "{does:?}");
        }
        assert_eq!(level(&folder), myko_node::LevelReading::At(2));
        std::fs::remove_dir_all(&folder).unwrap();
    }
    std::fs::remove_dir_all(&clean).unwrap();
    std::fs::remove_dir_all(&made).unwrap();
}

/// A store whose rows are of another form, so each read of them looks at the
/// entries that wrote them.
fn of_another_form(name: &str) -> std::path::PathBuf {
    let folder = common::founded_at(name, 2);
    let ty = TypeName::new(PACKAGE, "Task", 2);
    for id in ["a", "b"] {
        common::write_row(&folder, &ty, id, &[("id", &format!("\"{id}\""))]);
    }
    common::write_row(
        &folder,
        &ty,
        "kept",
        &[("id", "\"kept\""), ("color", "\"red\"")],
    );
    let other = "stored Task\n  color: string?\n  id: string\n";
    note_forms(&folder, &[(1, 2, other)]);
    folder
}

/// One read of the history.
type Read = Box<dyn FnOnce(&dyn HistoryReplayProvider) -> Result<(), String> + Send>;

const NOW: &str = "2100-01-01T00:00:00Z";

/// Every kind of read that looks at the form of a row is blocked by the disk.
/// The close gives up on it, and each reader is told that the store is closed.
#[test]
fn a_close_lets_go_of_those_who_read_rows_of_another_form() {
    let folder = of_another_form("close-forms");
    let faults = Faults::new(0);
    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(3)),
        ..StoreOptions::default()
    };
    let store = common::faults::open(&folder, &faults, options);
    let history = store.history().unwrap();
    let key = HistoryEntityKey::new("Task", "kept");
    let replayed = history
        .replay_to_store(NOW, &HandlerRegistry::new())
        .unwrap();
    assert_eq!(replayed.get("Task").unwrap().snapshot().len(), 2);
    let why = history.entity_event_at(&key, i64::MAX).unwrap_err();
    assert!(why.contains("had another form"), "{why}");
    let mut feed = history.subscribe_history(HistoryFilter::default()).unwrap();
    feed.poll(Duration::ZERO).unwrap();

    faults.hang_reads.store(true, Ordering::SeqCst);
    let (done, told) = flume::bounded(4);
    let read = |call: Read| {
        let (history, done) = (Arc::clone(&history), done.clone());
        std::thread::spawn(move || drop(done.send(call(&*history))));
    };
    read(Box::new(|history| {
        history
            .replay_to_store(NOW, &HandlerRegistry::new())
            .map(drop)
    }));
    let of_page = key.clone();
    read(Box::new(move |history| {
        let window = QueryWindow {
            offset: 0,
            limit: 9,
        };
        history.entity_history_page(&of_page, &window).map(drop)
    }));
    read(Box::new(move |history| {
        history.entity_event_at(&key, i64::MAX).map(drop)
    }));
    std::thread::spawn(move || drop(done.send(feed.poll(PATIENCE).map(drop))));
    assert!(
        told.recv_timeout(Duration::from_millis(300)).is_err(),
        "nothing blocked it"
    );
    let began = Instant::now();
    let closed = store.close().unwrap_err();
    assert!(closed.contains("did not let go of"), "{closed}");
    assert!(closed.contains("every accepted write is on"), "{closed}");
    assert!(began.elapsed() < Duration::from_secs(20));
    for _ in 0..4 {
        let why = told.recv_timeout(PATIENCE).unwrap().unwrap_err();
        assert!(why.contains("is closed"), "{why}");
    }
    faults.hang_reads.store(false, Ordering::SeqCst);
    drop((history, store));
    // The thread that hung lets go of the files once the disk is back.
    let began = Instant::now();
    while RedbJournal::open(folder.join("journal.redb"), Options::default()).is_err() {
        assert!(began.elapsed() < PATIENCE, "the journal is not free");
        std::thread::sleep(Duration::from_millis(5));
    }
    let found = start(&folder, "new");
    assert_eq!(found.rows, ["a", "b"]);
    assert!(found.health.unwrap().contains("1 of myko-node-store/Task"));
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A replay gives the rows that it can, and counts each one it does not.
#[test]
fn a_replay_counts_what_it_leaves_out() {
    let folder = of_another_form("replay-counts");
    for id in ["x", "y"] {
        let gone = TypeName::new("another-package", "Gone", 1);
        common::write_row(&folder, &gone, id, &[("id", "\"x\"")]);
    }
    // The replay reads on a thread of its own.
    let lines = common::Log::default().every_thread();
    let store = NodeStore::open_with(&folder, StoreOptions::default()).unwrap();
    let history = store.history().unwrap();
    let replayed = history
        .replay_to_store(NOW, &HandlerRegistry::new())
        .unwrap();
    assert_eq!(replayed.get("Task").unwrap().snapshot().len(), 2);
    let lines = lines();
    for (part, rows) in [
        (
            "rows of a type that this server does not have",
            "type=another-package/Gone rows=2",
        ),
        (
            "a form which this build does not read exactly",
            "type=Task rows=1",
        ),
    ] {
        let is_told = |line: &String| line.contains(part) && line.contains(rows);
        assert!(lines.iter().any(is_told), "{part} {rows}: {lines:#?}");
    }
    store.close().unwrap();
    drop((history, store));
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Has a server start from `folder` as it does when it runs, and gives the ids
/// of the tasks and of their steps. It then puts `rows`.
fn relate(folder: &Path, rows: &[(&str, serde_json::Value)]) -> [Vec<String>; 2] {
    let store = Arc::new(NodeStore::open_with(folder, StoreOptions::default()).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    server.establish_relations();
    let ids = ["Task", "TaskStep"].map(|ty| {
        let rows = server.ctx().registry.get(ty);
        let rows = rows.into_iter().flat_map(|all| all.snapshot());
        let mut ids: Vec<_> = rows.map(|(id, _)| id.to_string()).collect();
        ids.sort();
        ids
    });
    for (ty, row) in rows {
        let event = MEvent::set_from_value(ty, row.clone(), &store.host_id().to_string());
        store.persister().persist(event).unwrap();
    }
    drop(server);
    store.close().unwrap();
    ids
}

fn task(id: &str) -> (&'static str, serde_json::Value) {
    ("Task", json!({ "id": id, "title": "t" }))
}

fn step(id: &str, task: &str) -> (&'static str, serde_json::Value) {
    ("TaskStep", json!({ "id": id, "taskId": task }))
}

/// A folder with the task `p` and its step `old`, where a crash cut a command
/// once it had removed `p`.
fn cut_delete(name: &str) -> std::path::PathBuf {
    let folder = common::folder(name);
    common::write_key(&folder);
    relate(&folder, &[task("p"), step("old", "p")]);
    let (mut node, root) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 2));
    let command = Group([7; 16]);
    let draft = Draft {
        ty: TypeName::new(PACKAGE, "Task", 2),
        subject: Subject::Entity("p".into()),
        edit: Edit::Remove(Seen::default()),
        authority: Authority::Relaxed,
    };
    let origin = Origin {
        transaction: "cut".into(),
        operation: None,
    };
    let entry = node
        .write_seen_from(root, draft, Some(origin), Some(command))
        .unwrap();
    let number = entry.header().head().unwrap().number.get();
    let began = Began {
        command,
        name: "Cut".into(),
        transaction: "cut".into(),
        user: None,
        entries: vec![(number, number)],
    };
    node.state_commands(root, vec![began], Vec::new(), Vec::new())
        .unwrap();
    folder
}

const NOBODY: [String; 0] = [];

/// The row was made again after an interrupted delete, and a newer build gave
/// it a form that this one does not read. It is there, and so is its step.
#[test]
fn a_start_after_an_interrupted_delete_keeps_the_children_of_a_kept_row() {
    let form = "stored Task\n  id: string\n  title: string?\n";
    let folder = cut_delete("cut-kept");
    assert_eq!(relate(&folder, &[]), [NOBODY, NOBODY]);
    let next = {
        let (node, _) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 2));
        let chain = *node.journal().chains().unwrap().first().unwrap();
        node.journal().top(&chain).unwrap().unwrap().get() + 1
    };
    relate(&folder, &[task("p"), step("new", "p")]);
    let other = "stored Task\n  id: string\n  title: i64\n";
    note_forms(&folder, &[(2, 2, form), (next, 2, other)]);
    assert_eq!(relate(&folder, &[]), [vec![], vec!["new".to_owned()]]);
    // The build that reads the row has both.
    note_forms(&folder, &[(2, 2, form)]);
    assert_eq!(relate(&folder, &[]), [["p"], ["new"]]);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_start_after_an_interrupted_delete_keeps_the_children_of_a_row_that_does_not_decode() {
    let folder = cut_delete("cut-undecodable");
    assert_eq!(relate(&folder, &[]), [NOBODY, NOBODY]);
    let ty = TypeName::new(PACKAGE, "Task", 2);
    common::write_over_row(&folder, &ty, "p", &[("id", "\"p\""), ("title", "7")]);
    relate(&folder, &[step("new", "p")]);
    assert_eq!(relate(&folder, &[]), [vec![], vec!["new".to_owned()]]);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// What an interrupted command removed is not looked up then. The start goes
/// on, and removes what belongs to no row.
#[test]
fn an_interrupted_delete_beside_rows_of_another_node_stops_nothing_of_a_start() {
    let folder = cut_delete("cut-others");
    let ty = TypeName::new(PACKAGE, "Job", 2);
    common::others_write(&folder, &ty, &[("theirs", &[("title", "\"t\"")])]);
    assert_eq!(relate(&folder, &[]), [NOBODY, NOBODY]);
    std::fs::remove_dir_all(&folder).unwrap();
}
