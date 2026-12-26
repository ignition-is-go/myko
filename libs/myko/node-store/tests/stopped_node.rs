//! A node whose journal failed is stopped for good. The store opens another
//! on the same journal, and no write is lost, doubled or signed twice.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::significant_drop_tightening
)]

mod common;

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use common::{
    fixed_env,
    held::{Control, LIMIT, Release, note, open, open_again, titled},
};
use myko::{
    item::item_origin,
    server::{EventRecord, GroupedWrite, Operation, OperationProvenance, Replaces},
    wire::{MEvent, MEventType},
};
use myko_entry::{
    Access, Authority, ChainId, Content, Delivery, Edit, EntryId, FieldEdit, FieldEdits, Grant,
    Holder, Keypair, NodeId, Opened, Payload, Root, Scope, Seen, Sequence, Signer as _, Statement,
    Subject, TypeName, WallTime,
};
use myko_journal::{Journal as _, MemoryJournal, Record};
use myko_node::{Build, Draft, Identity, Node, Shown};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::DurableStore as _;

fn quick() -> StoreOptions {
    StoreOptions {
        retry_delay: Duration::from_millis(1),
        ..StoreOptions::default()
    }
}

/// Options under which only a flush tries a failed disk again.
fn never_by_itself() -> StoreOptions {
    StoreOptions {
        retry_delay: Duration::from_secs(3600),
        ..StoreOptions::default()
    }
}

/// The id of each entry of `chain`, one for each number.
fn numbers(records: &MemoryJournal, chain: &ChainId) -> Vec<EntryId> {
    let mut ids = Vec::new();
    let mut at = Some(Sequence::FIRST);
    while let Some(number) = at {
        match records.at(chain, number).unwrap().as_slice() {
            [] => break,
            [record] => ids.push(record.header().id()),
            many => panic!("{} entries at {}", many.len(), number.get()),
        }
        at = number.next();
    }
    ids
}

/// A commit that is stored and says that it failed. The store cannot tell,
/// and commits the same entries once more: it signs no number again.
#[test]
fn a_commit_that_failed_and_is_found_stored_is_not_signed_again() {
    let (store, control, path) = open("landed", never_by_itself());
    let _release = Release(Arc::clone(&control));
    let persister = store.persister();
    persister.persist(note("before")).unwrap();
    store.flush().unwrap();

    fail_together(&store, &control, vec![note("landed")], true);
    let landed = numbers(&control.records(), &store.chain());
    assert_eq!(control.ids(), ["before", "filler", "landed"]);
    // It is on the disk, and nobody knows. So it is not reported.
    let status = store.status();
    let filler = landed.get(landed.len() - 2).copied();
    assert_eq!(status.head.map(|head| head.entry), filler);
    assert_eq!(status.pending, 1);
    assert!(status.failure.is_some());

    // The same row again, and one more, while the disk is away.
    persister.persist(note("landed")).unwrap();
    persister.persist(titled("landed", "changed")).unwrap();
    store.flush().unwrap();
    assert_eq!(control.ids(), ["before", "filler", "landed", "landed"]);
    let after = numbers(&control.records(), &store.chain());
    let (last, kept) = after.split_last().unwrap();
    assert_eq!(kept, landed, "an entry was signed again");
    let status = store.status();
    assert_eq!(status.head.unwrap().entry, *last);
    assert_eq!((status.failure, status.pending), (None, 0));
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

/// A store whose node holds another node's write under a grant that ends at
/// `ends`. When it ends, the node takes the write from what it shows. That
/// moves a record, and to move it the node reads the journal: the one call of
/// a running store in which the node itself meets a failed journal.
fn with_a_grant(name: &str, ends: WallTime) -> (Arc<NodeStore>, Arc<Control>, PathBuf) {
    let path = common::folder(name);
    common::write_key(&path);
    let control = Arc::new(Control::default());
    let store = open_again(&control, &path, quick());
    store.persister().persist(note("mine")).unwrap();
    let root = Root::Principal(store.owner());
    store.close().unwrap();
    drop(store);

    let env = fixed_env;
    let mut mine = Node::open(
        Identity::first(Keypair::from_seed(&[5; 32])),
        control.records(),
        Build::opaque(),
        env(),
    )
    .unwrap();
    let key = Keypair::from_seed(&[8; 32]);
    let grant = mine
        .state(
            root,
            Statement::Grant(Grant {
                holder: Holder::Node(NodeId::of_first_key(&key.public())),
                access: Access::Write,
                scope: Scope::Root,
                not_before: None,
                not_after: Some(ends),
            }),
        )
        .unwrap();
    let mut other = Node::open(
        Identity::first(key),
        MemoryJournal::new(),
        Build::opaque(),
        env(),
    )
    .unwrap();
    // A node takes nothing of a root that it was not told to copy.
    other.want(root, []).unwrap();
    let records: Vec<Record> = mine.journal().records().cloned().collect();
    // In the order of the chain, which an id does not follow.
    for number in 1..=records.len() {
        let record = records
            .iter()
            .find(|record| usize::try_from(record.number().get()).unwrap() == number)
            .unwrap();
        other.receive(&record.delivery().encode()).unwrap();
    }
    let here = item_origin("StoreNote").unwrap();
    let written = other
        .write_under(
            root,
            grant.header().id(),
            Draft {
                ty: TypeName::new(here.package, "StoreNote", here.major),
                subject: Subject::Entity("theirs".into()),
                edit: Edit::Fields(
                    FieldEdits::new(vec![FieldEdit {
                        field: "title".into(),
                        value: Some(Payload::new(b"\"theirs\"".to_vec())),
                        seen: Seen::default(),
                    }])
                    .unwrap(),
                ),
                authority: Authority::Relaxed,
            },
        )
        .unwrap();
    mine.receive(&Delivery::Full(written).encode()).unwrap();
    assert_eq!(mine.held(&root).unwrap(), Vec::new());
    control.put_journal(mine.close());
    let store = open_again(&control, &path, quick());
    (store, control, path)
}

fn now() -> WallTime {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    WallTime(u64::try_from(since.as_millis()).unwrap())
}

/// As [`with_a_grant`], with a grant that ends after `first` is done and not
/// before, however slow the machine is. Returns when it ends too.
fn before_the_end(
    name: &str,
    first: impl Fn(&NodeStore, &Control),
) -> (Arc<NodeStore>, Arc<Control>, PathBuf, WallTime, Release) {
    let mut lasts = 1500;
    loop {
        let ends = WallTime(now().0 + lasts);
        let (store, control, path) = with_a_grant(name, ends);
        let release = Release(Arc::clone(&control));
        first(&store, &control);
        if now().0 + 50 < ends.0 {
            return (store, control, path, ends, release);
        }
        drop(release);
        store.close().unwrap();
        drop(store);
        std::fs::remove_dir_all(&path).unwrap();
        lasts *= 2;
    }
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The node stops in the middle of a write, at each read of the journal in
/// turn, and the journal goes on failing while the next node is opened on it.
/// The store holds what it accepts, opens a node again and goes on.
#[test]
fn a_node_that_stops_in_a_write_is_opened_again_and_each_write_lands_once() {
    for reads_each_open in 0..12 {
        let (store, control, path, ends, _release) = before_the_end("node-stops", |_, _| {});
        let persister = store.persister();
        until("the grant did not end", || now() > ends);

        let before = store.status();
        control.set(|disk| {
            disk.reads_left = Some(0);
            disk.reads_each_open = Some(reads_each_open);
            // Enough reads for the next node would end the failure before
            // anybody saw it.
            disk.away = true;
        });
        persister.persist(titled("mine", "again")).unwrap();
        until("the node did not stop", || store.status().failure.is_some());
        let failure = store.status().failure.unwrap();
        assert!(failure.contains("an earlier call failed"), "{failure}");
        // Nothing of the stopped node shows: what is reported is what the
        // disk holds.
        assert_eq!(store.status().head, before.head);
        assert_eq!(store.status().entries, before.entries);
        for id in ["n1", "n2", "mine"] {
            persister.persist(titled(id, "later")).unwrap();
        }
        // A write of what the row already holds, judged by the next node.
        persister.persist(titled("n1", "later")).unwrap();
        // The second open comes after a node was tried on the first.
        let opens = control.opens();
        control.set(|disk| disk.away = false);
        until("no other node was tried", || {
            control.opens() >= opens + 2 || store.status().pending == 0
        });
        control.set(|disk| {
            disk.reads_each_open = None;
            disk.reads_left = None;
        });
        until("the store did not go on", || {
            let status = store.status();
            status.pending == 0 && status.failure.is_none()
        });
        let records = control.records();
        assert_eq!(
            store.status().head.map(|head| head.entry),
            numbers(&records, &store.chain()).last().copied()
        );
        store.close().unwrap();
        let root = Root::Principal(store.owner());
        drop(store);

        // The rows a new node shows, and how each of its entries stands.
        let mut node = Node::open(
            Identity::first(Keypair::from_seed(&[9; 32])),
            records,
            Build::opaque(),
            fixed_env(),
        )
        .unwrap();
        assert_eq!(node.audit().unwrap(), Vec::new());
        let changed: Vec<_> = common::changed_ids(node.journal())
            .into_iter()
            .filter(|id| id != "theirs")
            .collect();
        assert_eq!(
            changed,
            ["mine", "mine", "n1", "n2", "mine"],
            "{reads_each_open} reads"
        );
        let here = item_origin("StoreNote").unwrap();
        let ty = TypeName::new(here.package, "StoreNote", here.major);
        for id in ["mine", "n1", "n2"] {
            assert_eq!(
                node.shown(root, &ty, &Subject::Entity(id.into()), "title")
                    .value,
                Shown::Value(b"\"later\"".to_vec()),
                "{id} after {reads_each_open} reads"
            );
        }
        std::fs::remove_dir_all(&path).unwrap();
    }
}

/// The node stops in the middle of a group that is one commit. What it built
/// of the group is taken back, and the next node builds all of it.
#[test]
fn a_node_that_stops_in_a_group_leaves_no_part_of_it() {
    const COUNT: usize = 1500;
    let ids: Vec<String> = (0..COUNT).map(|at| format!("n{at}")).collect();
    for (early, reads_each_open) in [(0, None), (5, Some(0)), (15, Some(3)), (30, None)] {
        let (store, control, path, ends, _release) =
            before_the_end("node-stops-in-group", |_, _| {});
        let persister = store.persister();
        control.set(|disk| {
            disk.reads_left = Some(0);
            disk.reads_each_open = reads_each_open;
        });
        until("the time did not come", || now().0 + early >= ends.0);
        let writes = ids.iter().map(|id| {
            let mut event = note(id);
            event.tx = "group".into();
            let provenance = Some(OperationProvenance {
                request_tx: "group".into(),
                command_id: "Edit".into(),
                actor_user_id: Some("ann".into()),
                undo_of_tx: None,
                unverified_client_id: None,
                lineage: Vec::new(),
            });
            GroupedWrite {
                record: EventRecord { event, provenance },
                replaces: Replaces::Unknown,
                preview: None,
            }
        });
        // The commit has every part, whether this says so or that it failed.
        let (ended, unstored) = Operation::run(|| {
            persister.begin_whole();
            persister.persist_batch(writes.collect()).unwrap();
            persister.end_whole(Some(("group", &"ann".into())))
        });
        ended.unwrap();
        let answer = unstored.wait().map_err(|error| error.to_string());
        if let Err(error) = &answer {
            assert!(error.contains("an earlier call failed"), "{error}");
            let held = common::changed_ids(&control.records());
            assert!(
                !held.iter().any(|id| id.starts_with('n')),
                "a part is there"
            );
        }
        control.set(|disk| disk.reads_each_open = None);
        until("the store did not go on", || store.flush().is_ok());
        // All of it and its end.
        assert!(control.largest() > COUNT);
        let held = common::changed_ids(&control.records());
        let held: Vec<_> = held.into_iter().filter(|id| id.starts_with('n')).collect();
        assert_eq!(held, ids);
        let entries = numbers(&control.records(), &store.chain());
        assert_eq!(
            store.status().head.map(|head| head.entry),
            entries.last().copied()
        );
        store.close().unwrap();
        drop(store);
        std::fs::remove_dir_all(&path).unwrap();
    }
}

/// The grant ends while a long batch is built, and that stops the node. What
/// is built before is not built again.
#[test]
fn a_batch_that_is_built_in_two_tries_has_each_write_once() {
    const COUNT: usize = 10_000;
    let (store, control, path, ends, _release) = before_the_end("node-stops-in-batch", |_, _| {});
    let persister = store.persister();
    // The same value again would change nothing, so each row has two.
    let ids: Vec<_> = (0..COUNT * 2).map(|at| format!("b{}", at / 2)).collect();
    let writes = ids.iter().enumerate().map(|(at, id)| GroupedWrite {
        record: EventRecord {
            event: titled(id, if at % 2 == 0 { "one" } else { "two" }),
            provenance: None,
        },
        replaces: Replaces::Unknown,
        preview: None,
    });
    let writes: Vec<_> = writes.collect();
    control.set(|disk| disk.reads_left = Some(0));
    let early = 200;
    until("the time did not come", || now().0 + early >= ends.0);
    persister.persist_batch(writes).unwrap();
    until("the node did not stop", || store.status().failure.is_some());
    control.set(|disk| disk.reads_left = None);
    until("the store did not go on", || store.flush().is_ok());
    let held = common::changed_ids(&control.records());
    let held: Vec<_> = held.into_iter().filter(|id| id.starts_with('b')).collect();
    assert_eq!(held.len(), ids.len());
    assert!(held == ids, "not in their order");
    store.close().unwrap();
    drop((persister, store));
    std::fs::remove_dir_all(&path).unwrap();
}

/// The random group id of every change in the store's own chain.
fn groups(records: &MemoryJournal) -> Vec<[u8; 16]> {
    let key = Keypair::from_seed(&[5; 32]);
    let writer = NodeId::of_first_key(&key.public());
    records
        .records()
        .filter_map(|record| {
            let Delivery::Full(entry) = record.delivery() else {
                return None;
            };
            match entry.open().unwrap() {
                Opened::Content(Content::Change(change)) if change.writer == writer => {
                    Some(change.group.0)
                }
                _ => None,
            }
        })
        .collect()
}

fn removed(id: &str) -> MEvent {
    let mut event = note(id);
    event.change_type = MEventType::DEL;
    event
}

/// What a new node shows of the titles of `ids`. A row that was removed shows
/// no value.
fn titles(records: MemoryJournal, root: Root, ids: &[&str]) -> Vec<Option<String>> {
    let mut node = Node::open(
        Identity::first(Keypair::from_seed(&[9; 32])),
        records,
        Build::opaque(),
        fixed_env(),
    )
    .unwrap();
    assert_eq!(node.audit().unwrap(), Vec::new());
    let here = item_origin("StoreNote").unwrap();
    let ty = TypeName::new(here.package, "StoreNote", here.major);
    ids.iter()
        .map(|id| {
            match node
                .shown(root, &ty, &Subject::Entity((*id).into()), "title")
                .value
            {
                Shown::Value(bytes) => Some(serde_json::from_slice(&bytes).unwrap()),
                _ => None,
            }
        })
        .collect()
}

/// The ids that the store's own chain changes, past the first `count`.
fn mine_after(control: &Control, count: usize) -> Vec<String> {
    let ids = control.ids().into_iter().filter(|id| id != "theirs");
    ids.skip(count).collect()
}

/// Writes `rows` as one commit, which fails, stored after all or lost. A
/// commit of the row "filler" is held up while they queue behind it. The store
/// must have met no hold before.
fn fail_together(store: &NodeStore, control: &Control, rows: Vec<MEvent>, stored: bool) {
    let persister = store.persister();
    let failures = control.failures();
    control.set(|disk| disk.hold = true);
    persister.persist(note("filler")).unwrap();
    control.until_holds(1);
    for row in rows {
        persister.persist(row).unwrap();
    }
    control.set(|disk| disk.passes = 1);
    control.until_holds(2);
    fail_next(control, stored);
    control.set(|disk| disk.hold = false);
    control.until_failures(failures + 1);
    until("the failure is not reported", || {
        store.status().failure.is_some()
    });
}

/// Makes the next commit fail, stored after all or lost.
fn fail_next(control: &Control, stored: bool) {
    control.set(|disk| {
        disk.lands_and_fails = stored;
        disk.fail = !stored;
    });
}

/// Deletes and updates wait while the disk fails: some signed before the
/// commit failed, some accepted after it. Each lands once.
#[test]
fn deletes_and_updates_that_wait_for_the_disk_each_land_once() {
    for stored in [true, false] {
        let (store, control, path) = open("deletes-wait", never_by_itself());
        let _release = Release(Arc::clone(&control));
        let persister = store.persister();
        let ids = ["signed-del", "signed-set", "held-del", "held-set", "both"];
        for id in ids {
            persister.persist(note(id)).unwrap();
        }
        store.flush().unwrap();

        let signed = vec![
            removed("signed-del"),
            titled("signed-set", "new"),
            titled("both", "new"),
        ];
        fail_together(&store, &control, signed, stored);
        // A slow machine signs them in more than one commit.
        let landed = control.ids().len();
        assert!(if stored { landed > 6 } else { landed == 6 }, "{landed}");
        persister.persist(removed("held-del")).unwrap();
        persister.persist(titled("held-set", "new")).unwrap();
        persister.persist(removed("both")).unwrap();
        // Accepted twice, and the second changes nothing.
        persister.persist(removed("signed-del")).unwrap();
        control.set(|disk| disk.fail = false);
        store.flush().unwrap();

        assert_eq!(
            mine_after(&control, 6),
            [
                "signed-del",
                "signed-set",
                "both",
                "held-del",
                "held-set",
                "both"
            ],
            "stored: {stored}"
        );
        assert_eq!(
            titles(control.records(), Root::Principal(store.owner()), &ids),
            [
                None,
                Some("new".to_owned()),
                None,
                Some("new".to_owned()),
                None
            ],
            "stored: {stored}"
        );
        store.close().unwrap();
        drop(store);
        std::fs::remove_dir_all(&path).unwrap();
    }
}

/// The node itself stops at a delete. The delete and those after it are not
/// judged by the stopped node, which would find no row and drop them. The
/// first commit of the next node fails too, stored or lost.
#[test]
fn a_delete_that_meets_a_stopped_node_is_not_dropped() {
    for stored in [true, false] {
        let (store, control, path, ends, _release) = before_the_end("delete-stops", |store, _| {
            for id in ["gone", "kept"] {
                store.persister().persist(note(id)).unwrap();
            }
            store.flush().unwrap();
        });
        let persister = store.persister();
        let before = mine_after(&control, 0).len();
        until("the grant did not end", || now() > ends);

        control.set(|disk| {
            disk.reads_left = Some(0);
            disk.reads_each_open = Some(0);
        });
        persister.persist(removed("mine")).unwrap();
        until("the node did not stop", || store.status().failure.is_some());
        let failures = control.failures();
        persister.persist(removed("gone")).unwrap();
        persister.persist(titled("kept", "new")).unwrap();
        fail_next(&control, stored);
        control.set(|disk| {
            disk.reads_left = None;
            disk.reads_each_open = None;
        });
        control.until_failures(failures + 1);
        control.set(|disk| disk.fail = false);
        store.flush().unwrap();

        assert_eq!(
            mine_after(&control, before),
            ["mine", "gone", "kept"],
            "stored: {stored}"
        );
        assert_eq!(
            titles(
                control.records(),
                Root::Principal(store.owner()),
                &["mine", "gone", "kept"]
            ),
            [None, None, Some("new".to_owned())],
            "stored: {stored}"
        );
        // The node opened next draws no bytes that the stopped one drew.
        let drawn = groups(&control.records());
        let different: BTreeSet<_> = drawn.iter().collect();
        assert_eq!(different.len(), drawn.len());
        store.close().unwrap();
        drop(store);
        std::fs::remove_dir_all(&path).unwrap();
    }
}

/// The node stops while the store builds the writes it held, with many behind
/// the one that met it. They land in the order they were accepted.
#[test]
fn a_node_that_stops_among_held_writes_keeps_their_order() {
    // More than one commit holds, so one commit falls among them.
    let held: Vec<String> = (0..2100).map(|at| format!("w{at}")).collect();
    let (store, control, path, ends, _release) = before_the_end("held-order", |store, control| {
        let persister = store.persister();
        control.set(|disk| disk.fail = true);
        persister.persist(note("first")).unwrap();
        until("no commit failed", || store.status().failure.is_some());
        for id in &held {
            persister.persist(note(id)).unwrap();
        }
        // The entry that waited is stored, and the first commit of held
        // writes hangs until the grant has ended.
        control.set(|disk| {
            disk.hold = true;
            disk.passes = 1;
            disk.fail = false;
        });
        control.until_holds(1);
    });
    // The row "mine", which the store before this one wrote.
    let before = 1;
    until("the grant did not end", || now() > ends);
    control.set(|disk| {
        disk.reads_left = Some(0);
        disk.reads_each_open = Some(0);
        disk.hold = false;
    });
    until("the node did not stop", || {
        let failure = store.status().failure;
        failure.is_some_and(|failure| failure.contains("an earlier call failed"))
    });
    assert!(mine_after(&control, before).len() < held.len());
    control.set(|disk| {
        disk.reads_left = None;
        disk.reads_each_open = None;
    });
    store.flush().unwrap();
    let ids = mine_after(&control, before);
    assert_eq!(ids.first().unwrap(), "first");
    assert_eq!(ids.get(1..).unwrap(), held);
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}
