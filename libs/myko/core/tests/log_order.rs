//! Hosts that share a log end on the log's last row for an item, and a write
//! guarded on the log is applied only once the log has taken it.
//!
//! Intent: concurrent edits to one row on two hosts converge, and an edit
//! acknowledged to a caller is in the log.

#![allow(clippy::expect_used, clippy::panic)]

use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

pub use myko::*;
use myko::{
    common::to_value::ToValue,
    item::AnyItem,
    prelude::Eventable,
    server::{
        CheckedPersistError, EventRecord, HandlerRegistry, LogId, LogLoad, LogRow, LogTail,
        MykoServerContext, MykoServerRuntime, PartitionKey, PartitionSchema, PersistError,
        Persister, RelationshipManager, RevisionGuard, persister::PersisterRouter,
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType},
};
use uuid::Uuid;

/// Hyphae's reactive world is process-wide, so the tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

pub mod entry {
    use myko::prelude::*;

    #[myko_item]
    pub struct LoEntry {
        pub revision: u64,
        pub value: String,
    }
}

pub mod space {
    use myko::prelude::*;

    #[myko_item]
    pub struct LoSpace {
        pub value: String,
    }
}

pub mod folder {
    use myko::prelude::*;

    #[myko_item]
    pub struct LoFolder {
        #[serde(with = "super::met_by_the_reader")]
        #[ts(type = "string")]
        pub name: String,
    }
}

pub mod file {
    use myko::prelude::*;

    use super::folder::{LoFolder, LoFolderId};

    #[myko_item]
    pub struct LoFile {
        #[belongs_to(LoFolder)]
        pub folder_id: LoFolderId,
    }
}

use entry::LoEntry;
use file::{LoFile, LoFileId};
use folder::{LoFolder, LoFolderId};
use space::LoSpace;

type Meanwhile = Box<dyn FnOnce() + Send>;

/// Happens the next time a folder is turned into JSON or back, which a host
/// does while it takes the folder's own row from the log.
static WHILE_READING: Mutex<Option<Meanwhile>> = Mutex::new(None);

fn meanwhile() {
    let meanwhile = WHILE_READING.lock().expect("while reading").take();
    if let Some(meanwhile) = meanwhile {
        meanwhile();
    }
}

mod met_by_the_reader {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(name: &str, serializer: S) -> Result<S::Ok, S::Error> {
        super::meanwhile();
        serializer.serialize_str(name)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
        super::meanwhile();
        String::deserialize(deserializer)
    }
}

/// A log this host also tails. What a write does is the test's to decide.
struct SharedLog {
    guarded: Mutex<Option<Result<(), CheckedPersistError>>>,
    /// Happens once the log has taken the next guarded write, before the
    /// host applies it.
    then: Mutex<Option<Meanwhile>>,
    seen_before_commit: Mutex<Vec<Option<String>>>,
    store: Mutex<Option<Arc<StoreRegistry>>>,
    records: Mutex<Vec<EventRecord>>,
}

impl SharedLog {
    fn new(registry: &Arc<StoreRegistry>) -> Arc<Self> {
        Arc::new(Self {
            guarded: Mutex::new(None),
            then: Mutex::new(None),
            seen_before_commit: Mutex::new(Vec::new()),
            store: Mutex::new(Some(registry.clone())),
            records: Mutex::new(Vec::new()),
        })
    }
}

impl Persister for SharedLog {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.records.lock().expect("records").push(EventRecord {
            event,
            provenance: None,
        });
        Ok(())
    }

    fn tails_own_rows(&self) -> bool {
        true
    }

    fn persist_checked(
        &self,
        records: Vec<EventRecord>,
        _guard: &RevisionGuard,
    ) -> Result<(), CheckedPersistError> {
        let held = self
            .store
            .lock()
            .expect("store")
            .as_ref()
            .and_then(|registry| registry.get(LoEntry::ENTITY_NAME_STATIC))
            .and_then(|store| store.get_value(&Arc::from("e")))
            .map(|item| item.to_value().to_string());
        self.seen_before_commit.lock().expect("seen").push(held);
        let outcome = self
            .guarded
            .lock()
            .expect("outcome")
            .take()
            .unwrap_or(Ok(()));
        if outcome.is_ok() {
            self.records.lock().expect("records").extend(records);
            let then = self.then.lock().expect("then").take();
            if let Some(then) = then {
                then();
            }
        }
        outcome
    }
}

fn host() -> (MykoServerContext, Arc<SharedLog>) {
    let registry = Arc::new(StoreRegistry::new());
    let log = SharedLog::new(&registry);
    let mut router = PersisterRouter::default();
    router.set_default(Some(log.clone()));
    let ctx = MykoServerContext::new(
        Uuid::new_v4(),
        registry,
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(router),
        Arc::new(myko::search::SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    );
    (ctx, log)
}

fn entry(revision: u64, value: &str) -> LoEntry {
    entry_at("e", revision, value)
}

fn entry_at(id: &str, revision: u64, value: &str) -> LoEntry {
    LoEntry {
        id: id.into(),
        revision,
        value: value.into(),
    }
}

/// The row the log took when this host wrote `item`.
fn logged(log: &SharedLog, item: &LoEntry) -> MEvent {
    let records = log.records.lock().expect("records");
    records
        .iter()
        .map(|record| &record.event)
        .find(|event| event.item == item.to_value())
        .expect("this host wrote the item")
        .clone()
}

fn logged_by_other(item: &LoEntry) -> MEvent {
    MEvent::from_item(item, MEventType::SET, &Uuid::new_v4().to_string())
}

fn deleted_by_other(item: &LoEntry) -> MEvent {
    MEvent::from_item(item, MEventType::DEL, &Uuid::new_v4().to_string())
}

fn row(id: u64, event: &MEvent) -> LogRow {
    LogRow {
        id: LogId(id),
        event: event.clone(),
    }
}

/// Every row this host wrote, numbered from `first` in the order the log
/// took them.
fn own_rows(log: &SharedLog, first: u64) -> Vec<LogRow> {
    let records = log.records.lock().expect("records");
    (first..)
        .zip(records.iter())
        .map(|(id, record)| row(id, &record.event))
        .collect()
}

/// The snapshot being loaded holds the first `rows` rows this host wrote. A
/// backend says so for each row the host still awaits.
fn snapshot_holds(load: &mut LogLoad, log: &SharedLog, rows: usize) {
    let records = log.records.lock().expect("records");
    for record in records.iter().take(rows) {
        load.in_snapshot(&record.event);
    }
}

/// Write `value` guarded on the log, which takes it.
fn guarded_write(ctx: &MykoServerContext, value: &str) {
    let guard = RevisionGuard {
        entity_type: LoEntry::ENTITY_NAME_STATIC.into(),
        item_id: "e".into(),
        expected: None,
    };
    let item: Arc<dyn AnyItem> = Arc::new(entry(1, value));
    ctx.replace_batch_any_checked([item], [], &guard)
        .expect("guard holds");
}

/// Run `task` on another thread and wait for it, as a second caller of the
/// host or its reader does.
fn elsewhere(task: impl FnOnce() + Send) {
    thread::scope(|scope| {
        scope.spawn(task);
    });
}

fn in_change(tx: &Arc<str>, mut events: Vec<MEvent>) -> Vec<MEvent> {
    for event in &mut events {
        event.tx = tx.clone();
    }
    events
}

fn value(ctx: &MykoServerContext) -> Option<String> {
    value_at(ctx, "e")
}

fn value_at(ctx: &MykoServerContext, id: &str) -> Option<String> {
    ctx.registry
        .get_or_create(LoEntry::ENTITY_NAME_STATIC)
        .get_value(&Arc::from(id))
        .and_then(|item| {
            item.to_value()
                .get("value")
                .and_then(|value| value.as_str().map(str::to_owned))
        })
}

/// The race the same-row finding measured: both hosts write at once, the log
/// puts host A's row (id 86) before host B's (id 87), and each host tails
/// both. Host B applied its own row first, so it meets A's row after it.
#[test]
fn a_host_whose_write_the_log_orders_last_ends_on_it_after_applying_the_other_hosts() {
    let _serial = SERIAL.lock();
    let (b, log) = host();
    b.set(&entry(1, "from-b")).expect("local write");
    let a_row = logged_by_other(&entry(1, "from-a"));
    let b_row = logged(&log, &entry(1, "from-b"));

    b.apply_logged(&a_row);
    assert_eq!(value(&b).as_deref(), Some("from-a"), "A's row is applied");
    b.apply_logged(&b_row);
    assert_eq!(
        value(&b).as_deref(),
        Some("from-b"),
        "B's own row, last in the log, wins again"
    );
}

#[test]
fn a_host_whose_write_the_log_orders_first_ends_on_the_other_hosts() {
    let _serial = SERIAL.lock();
    let (a, log) = host();
    a.set(&entry(1, "from-a")).expect("local write");
    a.apply_logged(&logged(&log, &entry(1, "from-a")));
    a.apply_logged(&logged_by_other(&entry(1, "from-b")));
    assert_eq!(value(&a).as_deref(), Some("from-b"));
}

/// A host that keeps writing one row sees its own earlier rows come back
/// behind its newer state; applying them would make the row jump backwards.
#[test]
fn an_own_row_read_back_behind_newer_own_writes_leaves_the_row_alone() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    ctx.set(&entry(1, "first")).expect("write");
    ctx.set(&entry(2, "second")).expect("write");
    ctx.apply_logged(&logged(&log, &entry(1, "first")));
    assert_eq!(value(&ctx).as_deref(), Some("second"));
    ctx.apply_logged(&logged(&log, &entry(2, "second")));
    assert_eq!(value(&ctx).as_deref(), Some("second"));
}

#[test]
fn a_delete_the_log_orders_after_another_hosts_write_removes_the_row() {
    let _serial = SERIAL.lock();
    let (b, log) = host();
    b.set(&entry(1, "seed")).expect("seed");
    b.apply_logged(&logged(&log, &entry(1, "seed")));
    b.del(&entry(1, "seed")).expect("local delete");
    b.apply_logged(&logged_by_other(&entry(2, "from-a")));
    assert_eq!(value(&b).as_deref(), Some("from-a"));
    let delete = log.records.lock().expect("records").last().cloned();
    b.apply_logged(&delete.expect("the delete's row").event);
    assert_eq!(value(&b), None, "the delete is last in the log");
}

/// The Postgres tail hands a page of rows over at once, own and foreign mixed.
#[test]
fn a_tailed_page_leaves_a_host_on_its_own_row_when_the_log_orders_it_last() {
    let _serial = SERIAL.lock();
    let (a, log) = host();
    a.set(&entry(1, "from-a")).expect("local write");
    a.apply_logged_events(&[
        logged_by_other(&entry(1, "from-b")),
        logged(&log, &entry(1, "from-a")),
    ]);
    assert_eq!(value(&a).as_deref(), Some("from-a"));

    a.set(&entry(2, "from-a-again")).expect("local write");
    a.apply_logged_events(&[
        logged(&log, &entry(2, "from-a-again")),
        logged_by_other(&entry(2, "from-b-again")),
    ]);
    assert_eq!(value(&a).as_deref(), Some("from-b-again"));
}

#[test]
fn own_and_foreign_rows_in_one_change_end_on_the_changes_last_row() {
    let _serial = SERIAL.lock();
    for own_last in [true, false] {
        let (a, log) = host();
        a.set(&entry(1, "from-a")).expect("local write");
        let ours = logged(&log, &entry(1, "from-a"));
        let tx = ours.tx.clone();
        let mut change = vec![logged_by_other(&entry(1, "from-b")), ours];
        if !own_last {
            change.reverse();
        }
        change.push(logged_by_other(&entry_at("f", 1, "from-b")));
        a.apply_logged_events(&in_change(&tx, change));
        let last = if own_last { "from-a" } else { "from-b" };
        assert_eq!(value(&a).as_deref(), Some(last), "own_last={own_last}");
        assert_eq!(value_at(&a, "f").as_deref(), Some("from-b"));
    }
}

#[test]
fn a_guarded_write_is_in_the_log_before_it_is_applied_here() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    let guard = RevisionGuard {
        entity_type: LoEntry::ENTITY_NAME_STATIC.into(),
        item_id: "e".into(),
        expected: None,
    };
    let item: Arc<dyn AnyItem> = Arc::new(entry(1, "committed"));
    ctx.replace_batch_any_checked([item], [], &guard)
        .expect("guard holds");
    assert_eq!(
        *log.seen_before_commit.lock().expect("seen"),
        vec![None],
        "the row was not yet applied when the log took it"
    );
    assert_eq!(value(&ctx).as_deref(), Some("committed"));
    assert_eq!(log.records.lock().expect("records").len(), 1);
}

#[test]
fn a_guarded_write_the_log_refuses_is_neither_applied_nor_logged() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    *log.guarded.lock().expect("outcome") =
        Some(Err(CheckedPersistError::Conflict { actual: Some(3) }));
    let guard = RevisionGuard {
        entity_type: LoEntry::ENTITY_NAME_STATIC.into(),
        item_id: "e".into(),
        expected: Some(2),
    };
    let item: Arc<dyn AnyItem> = Arc::new(entry(3, "lost"));
    let error = ctx
        .replace_batch_any_checked([item], [], &guard)
        .expect_err("guard fails");
    assert!(
        matches!(error, CheckedPersistError::Conflict { actual: Some(3) }),
        "{error:?}"
    );
    assert_eq!(value(&ctx), None);
    assert!(log.records.lock().expect("records").is_empty());
}

fn partitioned_host() -> (MykoServerContext, Arc<SharedLog>) {
    let (ctx, log) = host();
    let schema = PartitionSchema::new()
        .partition_by::<LoSpace>(|space| PartitionKey::new(space.id.0.to_string()));
    (ctx.with_partitions(schema), log)
}

/// Another host's row took id 2 and commits after this host's row 3 was
/// read. A restarted host loads row 3.
#[test]
fn a_partitioned_host_keeps_its_row_when_an_older_row_commits_behind_it() {
    let _serial = SERIAL.lock();
    let (ctx, log) = partitioned_host();
    let mut tail = ctx.log_tail();
    ctx.set(&entry(1, "ours")).expect("write");

    tail.read(&own_rows(&log, 3), Some(LogId(2)));
    tail.read(&[row(2, &logged_by_other(&entry(1, "older")))], None);
    assert_eq!(value(&ctx).as_deref(), Some("ours"));
}

#[test]
fn a_partitioned_host_does_not_bring_back_an_item_it_deleted_when_an_older_row_commits() {
    let _serial = SERIAL.lock();
    let (ctx, log) = partitioned_host();
    let mut tail = ctx.log_tail();
    ctx.set(&entry(1, "ours")).expect("write");
    ctx.del(&entry(1, "ours")).expect("delete");

    tail.read(&own_rows(&log, 3), Some(LogId(2)));
    tail.read(&[row(2, &logged_by_other(&entry(1, "older")))], None);
    assert_eq!(value(&ctx), None);
}

/// A host that started on a log another host wrote to before. That host
/// writes nothing more.
fn after_a_snapshot_of_another_hosts_row() -> (MykoServerContext, Arc<SharedLog>, LogTail) {
    let (ctx, log) = host();
    let mut tail = ctx.log_tail();
    let mut load = tail.load(None);
    load.push_at(LogId(1), &logged_by_other(&entry_at("f", 1, "theirs")));
    load.finish().expect("load");
    (ctx, log, tail)
}

/// Two callers write one item at once: the log takes the guarded write
/// first, and the host applies it last.
#[test]
fn a_host_that_loaded_another_hosts_row_ends_on_the_last_of_its_overlapping_writes() {
    let _serial = SERIAL.lock();
    let (ctx, log, mut tail) = after_a_snapshot_of_another_hosts_row();
    let second = ctx.clone();
    *log.then.lock().expect("then") = Some(Box::new(move || {
        elsewhere(|| second.set(&entry(2, "plain")).expect("plain write"));
    }));
    guarded_write(&ctx, "guarded");
    assert_eq!(value(&ctx).as_deref(), Some("guarded"));

    tail.read(&own_rows(&log, 2), None);
    assert_eq!(value(&ctx).as_deref(), Some("plain"), "the log's last row");
}

/// The snapshot's row for an item lands in the store after this host wrote
/// the item.
#[test]
fn a_write_made_while_the_snapshot_loads_outlasts_the_snapshots_row() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    let mut tail = ctx.log_tail();
    let mut load = tail.load(None);
    load.push_at(LogId(1), &logged_by_other(&entry(1, "theirs")));
    ctx.set(&entry(2, "ours")).expect("write");
    load.finish().expect("load");
    assert_eq!(value(&ctx).as_deref(), Some("theirs"));

    tail.read(&own_rows(&log, 2), None);
    assert_eq!(value(&ctx).as_deref(), Some("ours"), "the log's last row");
}

/// The log holds this host's row, 1, and then another host's delete, 2.
#[test]
fn an_item_written_before_the_snapshot_goes_when_the_snapshot_holds_its_delete() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    let mut tail = ctx.log_tail();
    ctx.set(&entry(1, "early")).expect("write");

    let mut load = tail.load(None);
    snapshot_holds(&mut load, &log, 1);
    load.push_at(LogId(2), &deleted_by_other(&entry(1, "early")));
    load.finish().expect("load");
    assert_eq!(value(&ctx), None);
}

/// The log takes a guarded write as row 1, another host deletes the item as
/// row 2, and the snapshot is loaded before the host applies its write.
#[test]
fn a_guarded_write_running_across_the_snapshot_does_not_outlast_a_delete_in_it() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    let tail = Arc::new(Mutex::new(ctx.log_tail()));
    let (loading, logged) = (tail.clone(), log.clone());
    *log.then.lock().expect("then") = Some(Box::new(move || {
        elsewhere(|| {
            let mut load = loading.lock().expect("tail").load(None);
            snapshot_holds(&mut load, &logged, 1);
            load.push_at(LogId(2), &deleted_by_other(&entry(1, "early")));
            load.finish().expect("load");
        });
    }));
    guarded_write(&ctx, "early");

    tail.lock().expect("tail").read(&[], None);
    assert_eq!(value(&ctx), None, "the log's last row is the delete");
}

/// A guarded write is running when the host starts to follow the log. A
/// second write of the item runs whole inside it, so the host applies the
/// first one last, and the log orders it first.
#[test]
fn a_write_begun_before_the_log_was_followed_does_not_hide_a_later_one() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    let tail = Arc::new(Mutex::new(None));
    let (following, second) = (tail.clone(), ctx.clone());
    *log.then.lock().expect("then") = Some(Box::new(move || {
        *following.lock().expect("tail") = Some(second.log_tail());
        elsewhere(|| second.set(&entry(2, "later")).expect("later write"));
    }));
    guarded_write(&ctx, "earlier");
    assert_eq!(value(&ctx).as_deref(), Some("earlier"));

    let mut rows = own_rows(&log, 1);
    rows.push(row(3, &logged_by_other(&entry_at("f", 1, "theirs"))));
    let mut tail = tail.lock().expect("tail").take().expect("a tail");
    tail.read(&rows, None);
    assert_eq!(value(&ctx).as_deref(), Some("later"), "the log's last row");
}

/// A guarded write is running when the host starts to follow the log, and
/// the snapshot the host then loads holds another host's later row.
#[test]
fn a_write_running_when_the_log_is_first_followed_does_not_outlast_a_later_row() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    let tail = Arc::new(Mutex::new(None));
    let (following, second) = (tail.clone(), ctx.clone());
    *log.then.lock().expect("then") = Some(Box::new(move || {
        let mut tail = second.log_tail();
        let mut load = tail.load(None);
        load.push_at(LogId(2), &logged_by_other(&entry(2, "later")));
        load.finish().expect("load");
        *following.lock().expect("tail") = Some(tail);
    }));
    guarded_write(&ctx, "earlier");
    assert_eq!(value(&ctx).as_deref(), Some("earlier"));

    let mut tail = tail.lock().expect("tail").take().expect("a tail");
    tail.read(&[], None);
    assert_eq!(value(&ctx).as_deref(), Some("later"), "the log's last row");
}

/// Two writes of one item overlapped before the snapshot: the host applied
/// the guarded one last, and the log took it first. The snapshot holds the
/// plain one, which the host leaves out because it holds the item.
#[test]
fn a_snapshot_of_the_hosts_own_row_replaces_what_an_overlapping_write_left() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    let mut tail = ctx.log_tail();
    ctx.set(&entry(1, "plain")).expect("plain write");
    guarded_write(&ctx, "guarded");
    assert_eq!(value(&ctx).as_deref(), Some("guarded"));

    let mut load = tail.load(None);
    snapshot_holds(&mut load, &log, 2);
    load.push_at(LogId(1), &logged_by_other(&entry_at("f", 1, "theirs")));
    load.push_at(LogId(3), &logged(&log, &entry(1, "plain")));
    load.finish().expect("load");
    tail.read(&[], None);
    assert_eq!(value(&ctx).as_deref(), Some("plain"), "the log's last row");
}

#[test]
fn a_snapshot_names_the_items_the_host_wrote_and_has_not_read_back() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    let mut tail = ctx.log_tail();
    ctx.set(&entry_at("read", 1, "a")).expect("write");
    tail.read(&own_rows(&log, 1), None);
    ctx.set(&entry_at("unread", 1, "b")).expect("write");

    let load = tail.load(None);
    let written: Vec<_> = load.written().iter().map(|(_, id)| &**id).collect();
    assert_eq!(written, ["unread"]);
}

/// The host deleted the item and wrote it again. The log has the delete,
/// and not yet the second write.
#[test]
fn an_item_written_again_stays_when_the_snapshot_holds_the_hosts_own_delete() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host();
    let mut tail = ctx.log_tail();
    ctx.set(&entry(1, "first")).expect("write");
    ctx.del(&entry(1, "first")).expect("delete");
    ctx.set(&entry(2, "again")).expect("write");

    let delete = log.records.lock().expect("records").get(1).cloned();
    let mut load = tail.load(None);
    snapshot_holds(&mut load, &log, 2);
    load.push_at(LogId(2), &delete.expect("the delete's row").event);
    load.finish().expect("load");
    tail.read(&[], None);
    assert_eq!(value(&ctx).as_deref(), Some("again"));

    tail.read(&own_rows(&log, 1).split_off(2), None);
    assert_eq!(value(&ctx).as_deref(), Some("again"), "the log's last row");
}

fn folder(id: &str, name: &str) -> LoFolder {
    LoFolder {
        id: LoFolderId::from(id),
        name: name.into(),
    }
}

/// Read back the rows this host has logged since the last time. `write` runs
/// whole on another thread while the host takes them, or right after if the
/// host lets no write in or takes them without a look at their folders.
fn read_back_while(ctx: &MykoServerContext, log: &SharedLog, write: impl FnOnce() + Send) {
    let rows = unread(log);
    let (start, started) = mpsc::channel();
    let (finish, finished) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            started.recv().expect("the read");
            write();
            finish.send(()).ok();
        });
        *WHILE_READING.lock().expect("while reading") = Some(Box::new(move || {
            start.send(()).expect("the writer");
            finished.recv_timeout(Duration::from_secs(1)).ok();
        }));
        ctx.apply_logged_events(&rows);
        meanwhile();
    });
}

fn unread(log: &SharedLog) -> Vec<MEvent> {
    let mut records = log.records.lock().expect("records");
    records.drain(..).map(|record| record.event).collect()
}

/// A host that knows it shares its log.
fn host_that_read_another_hosts_row() -> (MykoServerContext, Arc<SharedLog>) {
    let (ctx, log) = host();
    ctx.apply_logged(&logged_by_other(&entry_at("f", 1, "theirs")));
    (ctx, log)
}

#[test]
fn a_finished_write_is_not_replaced_by_an_earlier_own_row_that_is_being_read_back() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host_that_read_another_hosts_row();
    let change = ["a", "b"].map(|id| -> Arc<dyn AnyItem> { Arc::new(folder(id, "first")) });
    ctx.replace_batch_any(change, []).expect("write");
    read_back_while(&ctx, &log, || {
        ctx.set(&folder("b", "second")).expect("write");
    });

    let held = ctx
        .registry
        .get_or_create(LoFolder::ENTITY_NAME_STATIC)
        .get_value(&Arc::from("b"));
    assert_eq!(
        held.map(|item| item.to_value()),
        Some(folder("b", "second").to_value())
    );
}

#[test]
fn a_child_of_a_parent_written_again_stays_while_the_parents_own_delete_is_read_back() {
    let _serial = SERIAL.lock();
    let (ctx, log) = host_that_read_another_hosts_row();
    ctx.set(&folder("parent", "first")).expect("write");
    ctx.apply_logged_events(&unread(&log));
    ctx.del(&folder("parent", "first")).expect("delete");
    read_back_while(&ctx, &log, || {
        ctx.set(&folder("parent", "again")).expect("write");
        ctx.set(&LoFile {
            id: LoFileId::from("child"),
            folder_id: LoFolderId::from("parent"),
        })
        .expect("write");
    });

    let rows = unread(&log);
    let deleted: Vec<_> = rows
        .iter()
        .filter(|event| event.change_type == MEventType::DEL)
        .map(|event| &event.item)
        .collect();
    let held = [
        (LoFolder::ENTITY_NAME_STATIC, "parent"),
        (LoFile::ENTITY_NAME_STATIC, "child"),
    ]
    .map(|(kind, id)| {
        let store = ctx.registry.get_or_create(kind);
        store.get_value(&Arc::from(id)).is_some()
    });
    assert_eq!(
        (held, deleted),
        ([true, true], vec![]),
        "whether parent and child are held, and what the log deletes"
    );
}
