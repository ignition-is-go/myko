//! A start that raises a package's level says so before it does, says how far
//! it is while it does, and says that it is done. Alone in its process, because
//! it reads what every thread logs.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::{
    Log, fixed_env,
    held::{Control, LIMIT, Release, close, open_again, spawn},
};
use myko::{
    prelude::*,
    server::DurableStore as _,
    stored::{StoredTypes, as_is},
};
use myko_entry::{
    Authority, Edit, FieldEdit, FieldEdits, FoundPrincipal, Keypair, Member, Millis, NodeList,
    Payload, Roles, Root, Seen, Sequence, Signs, Subject, TypeName,
};
use myko_journal::{Journal as _, MemoryJournal};
use myko_node::{Build, Draft, Identity, Node};
use myko_node_store::{NodeStore, StoreOptions};

const PACKAGE: &str = "myko-node-store";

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
stored EditedRow
  id: string
  value: i64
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

/// A journal with three tasks at major 1.
fn older() -> MemoryJournal {
    let identity = Identity::first(Keypair::from_seed(&[5; 32]));
    let build = Build::opaque().reading(PACKAGE, 1);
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
    let root = Root::Principal(owner);
    common::raise(&mut node, root, PACKAGE, 1);
    for id in ["a", "b", "c"] {
        let edit = FieldEdit {
            field: "id".into(),
            value: Some(Payload::new(format!("\"{id}\"").into_bytes())),
            seen: Seen::default(),
        };
        let draft = Draft {
            ty: TypeName::new(PACKAGE, "Task", 1),
            subject: Subject::Entity(id.into()),
            edit: Edit::Fields(FieldEdits::new(vec![edit]).unwrap()),
            authority: Authority::Relaxed,
        };
        node.write(root, draft).unwrap();
    }
    node.journal().clone()
}

/// The disk holds the commit of the raise, so each raise is a long one here.
#[test]
fn a_raise_says_what_is_ahead_how_far_it_is_and_that_it_is_done() {
    const STILL: &str = "still raising the package's level";
    let journal = older();
    let lines = Log::default().every_thread();
    let mut before = 0;
    for (name, every) in [
        ("often", Some(Duration::from_millis(50))),
        ("short", StoreOptions::default().raise_logged_every),
        ("never", None),
    ] {
        let said = |part: &str| -> Vec<String> {
            let lines = lines().into_iter().skip(before);
            lines.filter(|line| line.contains(part)).collect()
        };
        let folder = common::folder(&format!("raise-logged-{name}"));
        common::write_key(&folder);
        let control = Arc::new(Control::default());
        let _release = Release(Arc::clone(&control));
        control.put_journal(journal.clone());
        control.set(|disk| disk.hold = true);
        let options = StoreOptions {
            raise_logged_every: every,
            ..StoreOptions::default()
        };
        let opening = {
            let (control, folder) = (Arc::clone(&control), folder.clone());
            spawn(move || open_again(&control, &folder, options))
        };
        // The order of the entries from before goes first, and then the note
        // of the forms. Neither raises anything.
        control.until_holds(1);
        control.set(|disk| disk.passes = 1);
        control.until_holds(2);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(said("raising the package's level"), Vec::<String>::new());
        control.set(|disk| disk.passes = 1);
        control.until_holds(3);
        let ahead = said("this cannot be undone");
        assert_eq!(ahead.len(), 1, "{ahead:#?}");
        assert!(
            ahead.iter().all(|line| line.contains("rows=3")),
            "{ahead:#?}"
        );
        let began = Instant::now();
        if name == "often" {
            // Some can be from before the disk held it.
            let first = said(STILL).len();
            while said(STILL).len() < first + 3 {
                assert!(began.elapsed() < LIMIT, "{:#?}", lines());
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(began.elapsed() > Duration::from_millis(90), "too often");
            for line in said(STILL).iter().skip(first) {
                assert!(line.contains("done=3 total=3"), "{line}");
            }
        } else {
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(said(STILL), Vec::<String>::new(), "{name}");
        }
        assert_eq!(said("raised the package's level"), Vec::<String>::new());
        control.set(|disk| disk.hold = false);
        let store = opening.recv_timeout(LIMIT).unwrap();
        assert_eq!(said("raised the package's level").len(), 1);
        let count = said(STILL).len();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(said(STILL).len(), count, "a line after the end");
        close(store, &folder);
        // This test is of a build that no release has made yet.
        assert_eq!(said("release"), Vec::<String>::new());
        before = lines().len();
    }
    let since = |before: usize, part: &str| -> Vec<String> {
        let lines = lines().into_iter().skip(before);
        lines.filter(|line| line.contains(part)).collect()
    };
    a_row_that_is_brought_along_after_a_raise_is_told_of(&since);
    what_was_seen_is_not_logged_again(&since);
}

/// The lines after so many of them that have a text in them.
type Since<'a> = &'a dyn Fn(usize, &str) -> Vec<String>;

/// The level was raised past a row. The start that brings it along says so.
fn a_row_that_is_brought_along_after_a_raise_is_told_of(since: Since<'_>) {
    const LATE: &str = "writing rows of an older major";
    let folder = common::founded_at("raise-logged-late", 1);
    let ty = TypeName::new(PACKAGE, "Task", 1);
    common::write_row(&folder, &ty, "late", &[("id", "\"late\"")]);
    {
        let (mut node, root) = common::node_of(&folder, Build::opaque().reading(PACKAGE, 2));
        common::raise(&mut node, root, PACKAGE, 2);
    }
    for told in [1, 0] {
        let before = since(0, "").len();
        NodeStore::open(&folder).unwrap().close().unwrap();
        let lines = since(before, LATE);
        assert_eq!(lines.len(), told, "{lines:?}");
        assert!(
            lines.iter().all(|line| line.contains("rows=1")),
            "{lines:?}"
        );
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

fn what_was_seen_is_not_logged_again(since: Since<'_>) {
    const TASK: &str = "myko-node-store/Task";
    let folder = common::founded_at("raise-logged-seen", 2);
    let ty = TypeName::new(PACKAGE, "Task", 2);
    let fields = [("id", "\"a\""), ("color", "\"red\"")];
    common::write_row(&folder, &ty, "a", &fields);
    // What it lost, and that its form is not known.
    for (told, sees) in [(2, false), (2, true), (0, false)] {
        let before = since(0, "").len();
        let store = NodeStore::open(&folder).unwrap();
        let lines = since(before, TASK);
        assert_eq!(lines.len(), told, "{lines:?}");
        if sees {
            store.persister().see_form_notes(&[TASK.into()]).unwrap();
        }
        store.close().unwrap();
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_migration_tells_each_change_that_it_wrote() {
    let build = Build::opaque().reading(PACKAGE, 2);
    let build = build.upgrading(PACKAGE, 1, Arc::new(|_, _, value| Some(value.to_vec())));
    let identity = Identity::first(Keypair::from_seed(&[5; 32]));
    let mut node = Node::open(identity, older(), build, fixed_env()).unwrap();
    let chain = *node.journal().chains().unwrap().first().unwrap();
    let first = node.journal().at(&chain, Sequence::FIRST).unwrap();
    let root = first.first().unwrap().header().founds().unwrap();
    for all in [&[(0, 3), (1, 3), (2, 3), (3, 3)][..], &[(0, 0)]] {
        let mut told = Vec::new();
        let tell = |done, total| told.push((done, total));
        node.migrate_telling(root, PACKAGE, 2, tell).unwrap();
        assert_eq!(told, all);
    }
}
