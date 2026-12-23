//! Hosts that share a log end on the log's last row for an item, and a write
//! guarded on the log is applied only once the log has taken it.
//!
//! Intent: concurrent edits to one row on two hosts converge, and an edit
//! acknowledged to a caller is in the log.

#![allow(clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

pub use myko::*;
use myko::{
    common::to_value::ToValue,
    item::AnyItem,
    prelude::Eventable,
    server::{
        CheckedPersistError, EventRecord, HandlerRegistry, MykoServerContext, MykoServerRuntime,
        PersistError, Persister, RelationshipManager, RevisionGuard, persister::PersisterRouter,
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

use entry::LoEntry;

/// A log this host also tails. What a write does is the test's to decide.
struct SharedLog {
    guarded: Mutex<Option<Result<(), CheckedPersistError>>>,
    seen_before_commit: Mutex<Vec<Option<String>>>,
    store: Mutex<Option<Arc<StoreRegistry>>>,
    records: Mutex<Vec<EventRecord>>,
}

impl SharedLog {
    fn new(registry: &Arc<StoreRegistry>) -> Arc<Self> {
        Arc::new(Self {
            guarded: Mutex::new(None),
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
    b.apply_logged(&MEvent::from_item(
        &entry(1, "seed"),
        MEventType::DEL,
        &b.host_id.to_string(),
    ));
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
