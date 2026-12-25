//! The level of each package, and stores that a build of another major of it
//! wrote.
//!
//! This build defines `StoreNote` at the major of this crate. The build of
//! the major before it, or after it, is played by a node on the same folder.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use common::note::{StoreNote, StoreNoteId};
use myko::{
    entities::framework_reports::GetPersistHealth,
    hyphae::Gettable as _,
    item::{item_origin, item_packages},
    request::RequestContext,
};
use myko_entry::{ChainId, Keypair, Member, NodeList, Roles, Root, Sequence, Signs, TypeName};
use myko_journal::{Journal as _, MemoryJournal};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Identity, LevelReading, Node};
use myko_node_store::{NodeStore, Readers, StoreOptions, Upgrade};
use myko_server::{DurableStore as _, MykoServer};

const PACKAGE: &str = env!("CARGO_PKG_NAME");

/// The type of a row at `major`.
fn ty(major: u32) -> TypeName {
    TypeName::new(PACKAGE, "StoreNote", major)
}

fn here() -> u32 {
    item_origin("StoreNote").unwrap().major
}

fn note(id: &str, title: &str, rank: i64) -> StoreNote {
    StoreNote {
        id: id.into(),
        title: title.into(),
        body: "body".into(),
        rank,
    }
}

/// The fields of a row whose rank is `rank` as this build has it.
fn fields(id: &str, title: &str, rank: &str) -> [(&'static str, String); 4] {
    [
        ("id", format!("\"{id}\"")),
        ("title", format!("\"{title}\"")),
        ("body", "\"body\"".to_owned()),
        ("rank", rank.to_owned()),
    ]
}

fn write(folder: &Path, major: u32, id: &str, title: &str, rank: &str) {
    let fields = fields(id, title, rank);
    let fields: Vec<_> = fields
        .iter()
        .map(|(field, value)| (*field, value.as_str()))
        .collect();
    common::write_row(folder, &ty(major), id, &fields);
}

/// The rank was a text such as `"r7"` before, and is a number now.
fn rank_reader(calls: &Arc<AtomicU64>) -> Upgrade {
    let calls = Arc::clone(calls);
    Arc::new(move |_, field, value| {
        calls.fetch_add(1, Ordering::SeqCst);
        if field != "rank" {
            return Some(value.to_vec());
        }
        let text: String = serde_json::from_slice(value).ok()?;
        let number: i64 = text.strip_prefix('r')?.parse().ok()?;
        Some(number.to_string().into_bytes())
    })
}

fn readers(calls: &Arc<AtomicU64>) -> Readers {
    Readers::default().reading(PACKAGE, here() - 1, rank_reader(calls))
}

fn start(folder: &Path, readers: Readers) -> (Arc<NodeStore>, MykoServer, Vec<String>) {
    let ((store, server), lines) = common::logged(|| {
        let store = NodeStore::open_reading(folder, StoreOptions::default(), readers).unwrap();
        let store = Arc::new(store);
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        (store, server)
    });
    assert!(server.is_ready());
    (store, server, lines)
}

fn stop(store: Arc<NodeStore>, server: MykoServer) {
    drop(server);
    store.close().unwrap();
    assert!(Arc::into_inner(store).is_some());
}

fn read(server: &MykoServer, id: &str) -> Option<StoreNote> {
    server
        .ctx()
        .entity_snapshot::<StoreNote>(&StoreNoteId::from(Arc::<str>::from(id)))
        .map(|row| (*row).clone())
}

fn level(folder: &Path, package: &str) -> LevelReading {
    let (node, root) = common::node_of(folder, Build::opaque());
    node.level(&root, package)
}

/// How many entries the one chain of a closed store holds.
fn entries(folder: &Path) -> u64 {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let [chain]: [ChainId; 1] = journal.chains().unwrap().try_into().unwrap();
    journal.top(&chain).unwrap().unwrap().get()
}

#[test]
fn a_first_start_records_the_level_of_every_package_and_a_second_writes_nothing() {
    let folder = common::folder("first-levels");
    let (store, server, lines) = start(&folder, Readers::default());
    assert_eq!(lines, Vec::<String>::new());
    stop(store, server);
    let packages = item_packages();
    assert!(packages.len() > 1, "{packages:?}");
    for (package, majors) in packages {
        let major = *majors.first().unwrap();
        assert_eq!(
            level(&folder, package),
            LevelReading::At(major),
            "{package}"
        );
    }
    // The founding, and one decision for all of them.
    assert_eq!(entries(&folder), 2);
    let (store, server, _) = start(&folder, Readers::default());
    stop(store, server);
    assert_eq!(entries(&folder), 2);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn rows_of_the_major_before_are_rewritten_once_and_the_level_is_raised() {
    let folder = common::founded_at("older-read", here() - 1);
    write(&folder, here() - 1, "a", "one", "\"r7\"");
    write(&folder, here() - 1, "b", "two", "\"r-3\"");
    let before = entries(&folder);

    let calls = Arc::new(AtomicU64::new(0));
    let (store, server, lines) = start(&folder, readers(&calls));
    assert_eq!(read(&server, "a"), Some(note("a", "one", 7)));
    assert_eq!(read(&server, "b"), Some(note("b", "two", -3)));
    assert_eq!(calls.load(Ordering::SeqCst), 8, "one call for each value");
    assert_eq!(lines, Vec::<String>::new());
    assert!(store.status().held.is_empty());
    server.ctx().set(&note("a", "changed", 8)).unwrap();
    server.ctx().del(&note("b", "", 0)).unwrap();
    server.ctx().set(&note("c", "new", 1)).unwrap();
    stop(store, server);
    assert_eq!(level(&folder, PACKAGE), LevelReading::At(here()));
    // Two rewritten rows, one decision, and the three writes.
    assert_eq!(entries(&folder), before + 6);

    // The readers are not needed again, and nothing is rewritten twice.
    let (store, server, lines) = start(&folder, Readers::default());
    assert_eq!(lines, Vec::<String>::new());
    assert_eq!(read(&server, "a"), Some(note("a", "changed", 8)));
    assert_eq!(read(&server, "b"), None);
    assert_eq!(read(&server, "c"), Some(note("c", "new", 1)));
    stop(store, server);
    assert_eq!(entries(&folder), before + 6);
    assert_eq!(common::collisions_on_disk(&folder), Vec::<String>::new());
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A process killed while it rewrites leaves some rows rewritten and the
/// level where it was.
#[test]
fn a_rewrite_that_stopped_halfway_is_finished_and_nothing_of_it_shows_before() {
    let folder = common::founded_at("older-halfway", here() - 1);
    write(&folder, here() - 1, "a", "one", "\"r7\"");
    let calls = Arc::new(AtomicU64::new(0));
    {
        let build = Build::opaque().reading(PACKAGE, here()).upgrading(
            PACKAGE,
            here() - 1,
            rank_reader(&calls),
        );
        let (mut node, root) = common::node_of(&folder, build);
        node.migrate(root, PACKAGE, here()).unwrap();
    }
    write(&folder, here() - 1, "b", "two", "\"r2\"");
    let before = entries(&folder);

    // With no reader the package is held, though one row is rewritten.
    let (store, server, _) = start(&folder, Readers::default());
    assert_eq!(read(&server, "a"), None);
    stop(store, server);

    let (store, server, _) = start(&folder, readers(&calls));
    assert_eq!(read(&server, "a"), Some(note("a", "one", 7)));
    assert_eq!(read(&server, "b"), Some(note("b", "two", 2)));
    stop(store, server);
    // Row `b`, and the decision.
    assert_eq!(entries(&folder), before + 2 + 1);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A build that raised the level without its rows leaves them as they were.
#[test]
fn a_row_left_at_the_major_before_is_not_loaded_until_it_is_written_again() {
    let folder = common::founded_at("older-left", here() - 1);
    write(&folder, here() - 1, "a", "one", "7");
    {
        let build = Build::opaque().reading(PACKAGE, here());
        let (mut node, root) = common::node_of(&folder, build);
        common::raise(&mut node, root, PACKAGE, here());
    }
    let (store, server, _) = start(&folder, Readers::default());
    assert_eq!(read(&server, "a"), None, "read as if it were of this major");
    assert_eq!(store.status().undecodable.values().sum::<u64>(), 1);
    // The same bytes. They mean something else at another major.
    let before = store.status().entries;
    server.ctx().set(&note("a", "one", 7)).unwrap();
    store.flush().unwrap();
    assert_eq!(store.status().entries, before + 1);
    stop(store, server);
    let (store, server, _) = start(&folder, Readers::default());
    assert_eq!(read(&server, "a"), Some(note("a", "one", 7)));
    stop(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Starts this build on a store whose rows it cannot take, and checks that it
/// holds them: kept, counted, not shown, and no write accepted.
fn is_held(folder: &Path, readers: Readers, at: u32, rows: u64, why: &str) {
    let (store, server, lines) = start(folder, readers);
    assert!(
        lines
            .iter()
            .any(|line| line.contains("ERROR") && line.contains("package is held")),
        "{why}: {lines:#?}"
    );
    let status = store.status();
    assert_eq!(
        status.held.into_iter().collect::<Vec<_>>(),
        [(ty(at).to_string(), rows)]
    );
    assert_eq!(read(&server, "a"), None, "a held row was shown");

    let refused = store
        .persister()
        .persist(common::held::titled("a", "over it"))
        .unwrap_err();
    assert!(refused.message.contains(why), "{refused}");
    let request = Arc::new(RequestContext::internal(
        "held".into(),
        server.host_id,
        "test",
    ));
    let health = server.ctx().report(GetPersistHealth {}, request).get();
    assert!(!health.healthy, "a refused write left the store healthy");
    stop(store, server);
}

#[test]
fn rows_of_the_major_before_are_held_when_no_reader_takes_them() {
    let folder = common::founded_at("older-held", here() - 1);
    write(&folder, here() - 1, "a", "one", "\"r7\"");
    write(&folder, here() - 1, "b", "two", "\"not a rank\"");

    is_held(&folder, Readers::default(), here() - 1, 2, "has no reader");
    // The first start recorded the other packages. Nothing more is written.
    let before = entries(&folder);
    let calls = Arc::new(AtomicU64::new(0));
    // One value that the reader refuses holds them all, and none is written.
    is_held(
        &folder,
        readers(&calls),
        here() - 1,
        2,
        "does not take the value",
    );
    assert_eq!(entries(&folder), before);
    assert_eq!(level(&folder, PACKAGE), LevelReading::At(here() - 1));

    // The older build goes on with them.
    write(&folder, here() - 1, "b", "two", "\"r2\"");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_store_of_the_major_before_with_no_rows_needs_no_reader() {
    let folder = common::founded_at("older-empty", here() - 1);
    let (store, server, _) = start(&folder, Readers::default());
    server.ctx().set(&note("a", "new", 1)).unwrap();
    stop(store, server);
    assert_eq!(level(&folder, PACKAGE), LevelReading::At(here()));
    let (store, server, _) = start(&folder, Readers::default());
    assert_eq!(read(&server, "a"), Some(note("a", "new", 1)));
    stop(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The other way round: a build of the next major has raised the level.
#[test]
fn a_store_a_newer_build_raised_is_held_and_left_as_it_is() {
    let folder = common::folder("newer");
    let (store, server, _) = start(&folder, Readers::default());
    server.ctx().set(&note("a", "one", 7)).unwrap();
    stop(store, server);
    let newer = || {
        let same: Upgrade = Arc::new(|_, _, value| Some(value.to_vec()));
        Build::opaque()
            .reading(PACKAGE, here() + 1)
            .upgrading(PACKAGE, here(), same)
    };
    {
        let (mut node, root) = common::node_of(&folder, newer());
        node.migrate(root, PACKAGE, here() + 1).unwrap();
        common::raise(&mut node, root, PACKAGE, here() + 1);
    }
    let before = entries(&folder);
    for _ in 0..2 {
        is_held(
            &folder,
            Readers::default(),
            here() + 1,
            1,
            "It needs a newer build",
        );
        assert_eq!(entries(&folder), before, "the older build wrote");
    }
    // The newer build finds its level and its row.
    assert_eq!(level(&folder, PACKAGE), LevelReading::At(here() + 1));
    let (node, root) = common::node_of(&folder, newer());
    let subject = myko_entry::Subject::Entity("a".into());
    assert_eq!(
        node.shown(root, &ty(here() + 1), &subject, "rank"),
        myko_node::Shown::Value(b"7".to_vec())
    );
    drop(node);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A held package keeps no other from being written.
#[test]
fn another_package_goes_on_beside_a_held_one() {
    let folder = common::founded_at("held-beside", here() - 1);
    write(&folder, here() - 1, "a", "one", "\"r7\"");
    let (store, server, _) = start(&folder, Readers::default());
    let before = store.status().entries;
    store
        .persister()
        .persist(myko::wire::MEvent::set_from_value(
            "Client",
            serde_json::json!({ "id": "c1" }),
            "test",
        ))
        .unwrap();
    store.flush().unwrap();
    assert_eq!(store.status().entries, before + 1);
    stop(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A type this build defines in one package, with rows under its name in
/// another. They are two types.
#[test]
fn rows_of_the_same_type_name_in_another_package_are_kept_and_not_shown() {
    let folder = common::folder("other-package");
    let (store, server, _) = start(&folder, Readers::default());
    stop(store, server);
    let other = TypeName::new("another-package", "StoreNote", here());
    common::write_row(&folder, &other, "a", &[("id", "\"a\"")]);
    let (store, server, _) = start(&folder, Readers::default());
    assert_eq!(read(&server, "a"), None);
    assert_eq!(
        store.status().unregistered.into_iter().collect::<Vec<_>>(),
        [(other.to_string(), 1)]
    );
    server.ctx().set(&note("a", "here", 1)).unwrap();
    stop(store, server);
    let (store, server, _) = start(&folder, Readers::default());
    assert_eq!(read(&server, "a"), Some(note("a", "here", 1)));
    assert_eq!(store.status().unregistered.len(), 1);
    stop(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Puts two more voters on the list of a closed store's owner.
fn add_two_voters(folder: &Path) {
    let (store, root) = common::node_of(folder, Build::opaque());
    let Root::Principal(owner) = root else {
        panic!("the root is the owner");
    };
    let mut nodes = vec![store];
    let chain = nodes[0].journal().chains().unwrap()[0];
    let founding = nodes[0].journal().at(&chain, Sequence::FIRST).unwrap()[0]
        .delivery()
        .encode();
    let mut others = Vec::new();
    for seed in [6, 7] {
        let key = Identity::first(Keypair::from_seed(&[seed; 32]));
        let journal = MemoryJournal::new();
        let mut node = Node::open(key, journal, Build::opaque(), common::fixed_env()).unwrap();
        node.receive(&founding).unwrap();
        others.push(node);
    }
    let member = |node, key, admission| Member {
        node,
        key,
        roles: Roles {
            signs: Signs::Votes,
            hosts_proof_page: false,
        },
        admission,
    };
    let store = &mut nodes[0];
    let mut members = vec![member(store.id(), store.key(), store.admission())];
    members.extend(
        others
            .iter()
            .map(|node| member(node.id(), node.key(), node.admission())),
    );
    let step = store
        .change_list(owner, NodeList::new(members).unwrap())
        .unwrap();
    let id = store.id();
    let mut sent: VecDeque<_> = step
        .send
        .into_iter()
        .map(|(to, sent)| (id, to, sent))
        .collect();
    while let Some((from, to, message)) = sent.pop_front() {
        let step = if to == id {
            store.answer(from, message).unwrap()
        } else {
            let node = others.iter_mut().find(|node| node.id() == to).unwrap();
            node.answer(from, message).unwrap()
        };
        sent.extend(step.send.into_iter().map(|(next, sent)| (to, next, sent)));
    }
    assert_eq!(store.list_of(owner).unwrap().unwrap().voters(), 3);
    store.journal().flush().unwrap();
}

/// A store whose node is one voter of three cannot raise a level alone. It
/// opens all the same, and holds the package.
#[test]
fn a_level_that_other_voters_have_to_decide_is_held_and_does_not_stop_the_start() {
    let folder = common::founded_at("older-voters", here() - 1);
    write(&folder, here() - 1, "a", "one", "\"r7\"");
    add_two_voters(&folder);
    let calls = Arc::new(AtomicU64::new(0));
    let why = "without the other voters";
    is_held(&folder, readers(&calls), here() - 1, 1, why);
    assert_eq!(level(&folder, PACKAGE), LevelReading::At(here() - 1));
    std::fs::remove_dir_all(&folder).unwrap();
}
