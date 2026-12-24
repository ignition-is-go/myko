//! Rows written again and again. A write names what the node shows, so one
//! server never collides with itself, and a write costs the same however
//! often its row was written.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

mod common;

use std::{path::Path, sync::Arc, time::Duration};

use common::{
    held::{self, Release, open_again, titled},
    note::{StoreNote, StoreNoteId},
};
use myko::{
    item::item_origin,
    wire::{MEvent, MEventType},
};
use myko_entry::{ChainId, Content, Delivery, Edit, Opened, Sequence, TypeName};
use myko_journal::Journal;
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};

fn note(id: &str, title: &str, rank: i64) -> StoreNote {
    StoreNote {
        id: id.into(),
        title: title.into(),
        body: "body".into(),
        rank,
    }
}

fn start(folder: &Path) -> (Arc<NodeStore>, MykoServer, Vec<String>) {
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    let ((), lines) = common::logged(|| server.load_store().unwrap());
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

fn removal(id: &str) -> MEvent {
    MEvent {
        change_type: MEventType::DEL,
        ..titled(id, id)
    }
}

/// How many entries the newest change of `chain` names, for each field or
/// for its removal.
fn names(journal: &impl Journal, chain: &ChainId) -> Vec<usize> {
    let top = journal.top(chain).unwrap().unwrap();
    let records = journal.at(chain, top).unwrap();
    let Delivery::Full(entry) = records.first().unwrap().delivery() else {
        panic!("an entry without its content");
    };
    let Opened::Content(Content::Change(change)) = entry.open().unwrap() else {
        panic!("the newest entry is not a change");
    };
    match change.edit {
        Edit::Fields(edits) => edits
            .edits()
            .iter()
            .map(|edit| edit.seen.entries().len())
            .collect(),
        Edit::Remove(seen) => vec![seen.entries().len()],
    }
}

#[test]
fn a_server_that_rewrites_removes_and_restarts_never_collides_with_itself() {
    let folder = common::folder("rewrites");
    for run in 0..4 {
        let (store, server, lines) = start(&folder);
        assert_eq!(lines, Vec::<String>::new(), "run {run}");
        assert!(store.status().collisions.is_empty());
        if run > 0 {
            assert_eq!(read(&server, "a"), Some(note("a", "again", 9)));
            assert_eq!(read(&server, "b"), None);
            assert_eq!(read(&server, "c"), Some(note("c", "kept", run - 1)));
        }
        let ctx = server.ctx();
        for rank in 0..10 {
            ctx.set(&note("a", "first", rank)).unwrap();
        }
        ctx.del(&note("a", "", 0)).unwrap();
        for rank in 0..10 {
            ctx.set(&note("a", "again", rank)).unwrap();
        }
        // Removed twice over, with a write between, and left removed.
        for _ in 0..2 {
            ctx.set(&note("b", "short", 1)).unwrap();
            ctx.del(&note("b", "", 0)).unwrap();
        }
        ctx.set(&note("c", "kept", run)).unwrap();
        stop(store, server);
        assert_eq!(
            common::collisions_on_disk(&folder),
            Vec::<String>::new(),
            "run {run}"
        );
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// One row is rewritten and removed in turn, and the read that fails moves
/// one further in each time, before and after the entry is made. Then the
/// commits fail.
#[test]
fn a_write_tried_again_after_a_failure_does_not_collide_with_its_first_try() {
    let options = StoreOptions {
        retry_delay: Duration::from_millis(1),
        ..StoreOptions::default()
    };
    let (store, control, path) = held::open("retried-rewrite", options);
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    let write = |step: u32| {
        if step % 3 == 2 {
            removal("n")
        } else {
            titled("n", &format!("title {step}"))
        }
    };
    persister.persist(titled("n", "first")).unwrap();
    store.flush().unwrap();
    let mut entries = control.committed();
    let mut failed = 0;
    for step in 0..36 {
        control.set(|disk| disk.reads_left = Some(step / 3));
        persister.persist(write(step)).unwrap();
        control.until_committed(entries + 1);
        control.set(|disk| {
            failed += u32::from(disk.reads_left.is_none());
            disk.reads_left = None;
        });
        store.flush().unwrap();
        entries += 1;
        assert_eq!(control.committed(), entries, "step {step}");
        assert_eq!(
            common::collisions(control.records()),
            Vec::<String>::new(),
            "step {step}"
        );
    }
    println!("a read failed in {failed} of 36 writes");
    assert!(failed > 12, "too few reads failed: {failed}");

    for step in 36..48 {
        control.set(|disk| disk.fail = true);
        persister.persist(write(step)).unwrap();
        store.flush().unwrap_err();
        // Taken in while the disk fails.
        persister.persist(titled("n", "during")).unwrap();
        control.set(|disk| disk.fail = false);
        store.flush().unwrap();
        assert_eq!(
            common::collisions(control.records()),
            Vec::<String>::new(),
            "step {step}"
        );
    }
    store.close().unwrap();
    drop(store);

    let store = open_again(&control, &path, options);
    store.persister().persist(titled("n", "restarted")).unwrap();
    store.flush().unwrap();
    assert_eq!(
        common::collisions(control.records()),
        Vec::<String>::new(),
        "after a restart"
    );
    held::close(store, &path);
}

/// `write_row` writes with sight of nothing, as another node could have.
#[test]
fn a_collision_from_elsewhere_loads_the_greatest_height_and_is_reported() {
    let folder = common::folder("foreign");
    let (store, server, _) = start(&folder);
    // The title of `high` stands at height 3, and that of `low` at 1.
    for title in ["one", "two", "three"] {
        server.ctx().set(&note("high", title, 1)).unwrap();
    }
    server.ctx().set(&note("agrees", "same", 1)).unwrap();
    stop(store, server);
    let here = item_origin("StoreNote").unwrap();
    let ty = TypeName::new(here.package, "StoreNote", here.major);
    common::write_row(&folder, &ty, "high", &[("title", "\"elsewhere\"")]);
    common::write_row(&folder, &ty, "agrees", &[("title", "\"same\"")]);
    assert_eq!(common::collisions_on_disk(&folder), ["high.title"]);

    let (store, server, lines) = start(&folder);
    assert_eq!(read(&server, "high"), Some(note("high", "three", 1)));
    assert_eq!(read(&server, "agrees"), Some(note("agrees", "same", 1)));
    let [line] = lines.as_slice() else {
        panic!("one line for the type: {lines:#?}");
    };
    // Both values, the one shown first, each with the node that wrote it.
    let writer = store.node_id().to_string();
    assert_eq!(line.matches("entry-blake3:").count(), 2, "{line}");
    assert_eq!(line.matches(&format!(" by {writer}")).count(), 2, "{line}");
    let shown: Vec<String> = line
        .split(&[' ', '"', ','])
        .filter(|word| word.starts_with("entry-blake3:"))
        .map(str::to_owned)
        .collect();
    for part in ["ERROR", "rows=1", "\"high\"", "title: ", &ty.to_string()] {
        assert!(line.contains(part), "{part}: {line}");
    }
    let collisions = store.status().collisions;
    assert_eq!(
        collisions.into_iter().collect::<Vec<_>>(),
        [(ty.to_string(), 1)]
    );

    // A write that leaves the field alone leaves the collision. One that
    // changes the field names both changes.
    server.ctx().set(&note("high", "three", 2)).unwrap();
    store.flush().unwrap();
    stop(store, server);
    assert_eq!(common::collisions_on_disk(&folder), ["high.title"]);
    let (store, server, _) = start(&folder);
    server.ctx().set(&note("high", "four", 2)).unwrap();
    stop(store, server);
    assert_eq!(common::collisions_on_disk(&folder), Vec::<String>::new());
    // The entries it named at load are those of the two changes.
    let held = common::entries_on_disk(&folder);
    assert!(shown.iter().all(|entry| held.contains(entry)), "{shown:?}");
    let (store, server, lines) = start(&folder);
    assert_eq!(lines, Vec::<String>::new());
    assert_eq!(read(&server, "high"), Some(note("high", "four", 2)));
    stop(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// 10,000 rewrites in an optimized build. An unoptimized one signs slowly.
const REWRITES: u32 = if cfg!(debug_assertions) { 600 } else { 10_000 };

#[test]
fn a_write_reads_and_names_no_more_after_many_rewrites_than_after_ten() {
    let (store, control, path) = held::open("rewrite-reads", StoreOptions::default());
    let persister = store.persister();
    let chain = store.chain();
    let mut counted = Vec::new();
    for rewrite in 1..=REWRITES {
        let measured = rewrite == 10 || rewrite == REWRITES;
        if measured {
            // Alone in its group, so the disk holds everything before it.
            store.flush().unwrap();
        }
        let before = control.reads();
        persister
            .persist(titled("n", &format!("title {rewrite}")))
            .unwrap();
        if measured {
            store.flush().unwrap();
            let reads = control.reads() - before;
            let names = names(&control.records(), &chain);
            assert!(names.iter().all(|named| *named == 1), "{names:?}");
            println!("rewrite {rewrite}: {reads} journal reads, names {names:?}");
            counted.push(reads);
        }
    }
    assert_eq!(counted.first(), counted.last());

    // The same for a removal after them.
    let before = control.reads();
    persister.persist(removal("n")).unwrap();
    store.flush().unwrap();
    assert_eq!(Some(&(control.reads() - before)), counted.first());
    assert_eq!(names(&control.records(), &chain), [2]);
    held::close(store, &path);
}

fn resident_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or_default()
}

/// ```sh
/// cargo test --release -p myko-node-store --test rewrite -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement, run by name"]
fn the_rate_and_the_memory_of_many_rewrites_of_one_row() {
    let folder = common::folder("rewrite-rate");
    let store = NodeStore::open(&folder).unwrap();
    let persister = store.persister();
    for group in 1..=10 {
        let started = std::time::Instant::now();
        for write in 0..10_000 {
            persister
                .persist(titled("n", &format!("title {group} {write}")))
                .unwrap();
        }
        store.flush().unwrap();
        println!(
            "after {} rewrites: the last 10000 took {:?}, resident {} KiB",
            group * 10_000,
            started.elapsed(),
            resident_kib()
        );
    }
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A chain's entries are numbered from 1 with none left out.
#[test]
fn an_outage_leaves_no_gap_in_the_chain() {
    let (store, control, path) = held::open("no-gap", StoreOptions::default());
    let persister = store.persister();
    persister.persist(titled("n", "one")).unwrap();
    store.flush().unwrap();
    control.set(|disk| disk.fail = true);
    persister.persist(titled("n", "two")).unwrap();
    store.flush().unwrap_err();
    persister.persist(titled("n", "three")).unwrap();
    control.set(|disk| disk.fail = false);
    store.flush().unwrap();
    let head = store.status().head.unwrap();
    assert_eq!(Some(head.number), Sequence::new(5));
    let records = control.records();
    assert_eq!(records.top(&store.chain()).unwrap(), Some(head.number));
    held::close(store, &path);
}

/// Two rows that each hold a collision, in a store that opens on `journal`.
fn collided(folder: &Path) {
    let (store, server, _) = start(folder);
    for id in ["set", "removed"] {
        server.ctx().set(&note(id, "here", 1)).unwrap();
    }
    stop(store, server);
    let here = item_origin("StoreNote").unwrap();
    let ty = TypeName::new(here.package, "StoreNote", here.major);
    for id in ["set", "removed"] {
        common::write_row(folder, &ty, id, &[("title", "\"elsewhere\"")]);
    }
    assert_eq!(common::collisions_on_disk(folder).len(), 2);
}

/// The write that ends a collision says so, once it is on the disk, and names
/// what it replaced.
#[test]
fn a_local_write_that_replaces_a_collision_is_logged_with_every_value() {
    let folder = common::folder("settled");
    collided(&folder);
    let (lines, faults) = {
        let faults = common::faults::Faults::new(1);
        let log = common::Log::default();
        // The store logs on its own thread.
        let lines = log.every_thread();
        let store = Arc::new(common::faults::open(
            &folder,
            &faults,
            StoreOptions::default(),
        ));
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        faults.hang.store(true, std::sync::atomic::Ordering::SeqCst);
        server.ctx().set(&note("set", "settled", 1)).unwrap();
        server.ctx().del(&note("removed", "", 1)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            replaced(&lines()),
            Vec::<String>::new(),
            "a replacement that is not on the disk was reported"
        );
        faults
            .hang
            .store(false, std::sync::atomic::Ordering::SeqCst);
        store.flush().unwrap();
        // A write with no collision under it says nothing.
        server.ctx().set(&note("set", "again", 1)).unwrap();
        stop(store, server);
        (replaced(&lines()), faults)
    };
    drop(faults);
    let [set, removed] = lines.as_slice() else {
        panic!("one line for each: {lines:#?}");
    };
    for (line, id) in [(set, "id=set"), (removed, "id=removed")] {
        assert!(line.contains("WARN") && line.contains(id), "{line}");
        assert!(line.contains("title: "), "{line}");
        // The two values, and the entry that replaced them.
        assert_eq!(line.matches("entry-blake3:").count(), 3, "{line}");
        assert_eq!(line.matches(" by node-").count(), 2, "{line}");
    }
    assert_eq!(common::collisions_on_disk(&folder), Vec::<String>::new());
    std::fs::remove_dir_all(&folder).unwrap();
}

fn replaced(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter(|line| {
            // The other tests of this process log too.
            line.contains("replaced every value of a collision")
                && (line.contains("id=set") || line.contains("id=removed"))
        })
        .cloned()
        .collect()
}
