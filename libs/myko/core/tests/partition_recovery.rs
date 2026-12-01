//! Crash recovery uses fresh domains, preserves admissions and is bounded.
#![allow(clippy::expect_used, clippy::panic)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub use myko::*;
use myko::{
    prelude::*,
    server::{
        HandlerRegistry, MykoServerContext, MykoServerRuntime, PartitionKey, PartitionSchema,
        PendingWrites, PersistError, Persister, PersisterRouter, RelationshipManager,
    },
    store::StoreRegistry,
    wire::MEvent,
};
use parking_lot::Mutex;
use uuid::Uuid;

mod room {
    use myko::prelude::*;
    #[myko_item]
    pub struct RecoveryRoom {
        pub label: String,
    }
}
mod reading {
    use myko::prelude::*;
    #[myko_item]
    pub struct RecoveryReading {
        #[myko_partition_key]
        pub room: String,
        pub level: i64,
    }
}
mod sample {
    use myko::prelude::*;
    #[myko_item]
    pub struct RecoverySample {
        pub room: String,
        pub level: i64,
    }
}
use reading::RecoveryReading;
use room::RecoveryRoom;
use sample::RecoverySample;

#[derive(Default)]
struct Log(Mutex<Vec<MEvent>>);
impl Persister for Log {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.0.lock().push(event);
        Ok(())
    }
}

struct Service(Arc<AtomicUsize>);
impl Drop for Service {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn fixture() -> (MykoServerContext, Arc<Log>) {
    let log = Arc::new(Log::default());
    let mut router = PersisterRouter::default();
    router.set_default(Some(log.clone()));
    let root = MykoServerContext::new(
        Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(router),
        Arc::new(myko::search::SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    )
    .with_partitions(
        PartitionSchema::new()
            .lifecycle::<RecoveryRoom>()
            .subscribe_in(&[], |_, _, _| Some(PartitionKey::new("a")))
            .route::<RecoverySample>(&[], |_, row| Some(PartitionKey::new(row.room.as_str()))),
    );
    for key in ["a", "b"] {
        root.set(&RecoveryRoom {
            id: key.into(),
            label: key.into(),
        })
        .expect("open room");
    }
    (root, log)
}

fn reading(id: &str, level: i64) -> RecoveryReading {
    RecoveryReading {
        id: id.into(),
        room: "a".into(),
        level,
    }
}

fn wait(mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "recovery deadline"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn crash(ctx: &MykoServerContext) {
    ctx.domain().hand_off(|| panic!("injected partition crash"));
    ctx.domain().flush();
    assert!(ctx.domain().failure().is_some());
}

fn level(ctx: &MykoServerContext, id: &str) -> Option<i64> {
    let row = ctx
        .registry
        .get(RecoveryReading::ENTITY_NAME_STATIC)?
        .get_value(&id.into())?;
    row.as_any()
        .downcast_ref::<RecoveryReading>()
        .map(|row| row.level)
}

#[test]
fn automatically_rebuilds_state_services_and_watched_subscriptions_without_repersisting() {
    let (root, log) = fixture();
    let key = PartitionKey::new("a");
    let old = root.partition(&key).expect("a");
    let b = root.partition(&PartitionKey::new("b")).expect("b");
    root.set(&reading("keep", 7)).expect("reading");
    root.set(&reading("deleted", 2)).expect("reading");
    root.del(&reading("deleted", 2)).expect("delete");
    root.set(&RecoverySample {
        id: "sample".into(),
        room: "a".into(),
        level: 13,
    })
    .expect("sample");
    let starts = Arc::new(AtomicUsize::new(0));
    let stops = Arc::new(AtomicUsize::new(0));
    let services = root.in_each_partition({
        let starts = starts.clone();
        let stops = stops.clone();
        move |_| {
            starts.fetch_add(1, Ordering::SeqCst);
            Service(stops.clone())
        }
    });
    wait(|| starts.load(Ordering::SeqCst) == 2);
    let moved = Arc::new(AtomicUsize::new(0));
    let watch = root.watch_subscription(
        root.new_server_transaction(),
        serde_json::json!({}),
        Some(key.clone()),
        {
            let moved = moved.clone();
            Box::new(move || {
                moved.fetch_add(1, Ordering::SeqCst);
            })
        },
    );
    let initial_moves = moved.load(Ordering::SeqCst);
    let events = log.0.lock().len();
    crash(&old);
    // Healthy partitions remain the same generation and admit writes while a recovers.
    root.set(&RecoverySample {
        id: "b-sample".into(),
        room: "b".into(),
        level: 9,
    })
    .expect("b healthy");
    wait(|| starts.load(Ordering::SeqCst) == 3 && moved.load(Ordering::SeqCst) > initial_moves);
    let fresh = root.partition(&key).expect("recovered a");
    assert_ne!(fresh.domain(), old.domain());
    assert_eq!(
        root.partition(&PartitionKey::new("b")).expect("b").domain(),
        b.domain()
    );
    assert_eq!(level(&fresh, "keep"), Some(7));
    assert_eq!(level(&fresh, "deleted"), None);
    assert_eq!(
        fresh
            .registry
            .get(RecoverySample::ENTITY_NAME_STATIC)
            .expect("sample store")
            .snapshot()
            .len(),
        1
    );
    assert_eq!(stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        log.0.lock().len(),
        events + 1,
        "recovery emits no durable events"
    );
    assert!(root.partition_failure(&key).is_none());
    root.set(&reading("after", 19)).expect("writes resume");
    assert_eq!(level(&fresh, "after"), Some(19));
    assert!(!root.retry_partition(&key), "healthy retry is a no-op");
    drop(watch);
    drop(services);
}

#[test]
fn repeated_startup_crashes_exhaust_the_budget_then_allow_manual_retry() {
    let (root, _) = fixture();
    let key = PartitionKey::new("a");
    root.set(&reading("keep", 23)).expect("reading");
    let broken = Arc::new(AtomicBool::new(true));
    let starts = Arc::new(AtomicUsize::new(0));
    let _services = root.in_each_partition({
        let broken = broken.clone();
        let starts = starts.clone();
        move |ctx| {
            if ctx.partition_key() == Some(&PartitionKey::new("a")) {
                starts.fetch_add(1, Ordering::SeqCst);
                assert!(!broken.load(Ordering::SeqCst), "repeatable startup crash");
            }
        }
    });
    wait(|| {
        root.partition_recovery(&key)
            .is_some_and(|s| s.exhausted && !s.recovering)
    });
    let status = root.partition_recovery(&key).expect("status");
    assert_eq!(status.attempts, status.max_attempts);
    assert_eq!(
        starts.load(Ordering::SeqCst),
        4,
        "initial start plus three retries"
    );
    let exhausted_domain = root.partition(&key).expect("a").domain();
    thread::sleep(Duration::from_millis(600));
    assert_eq!(starts.load(Ordering::SeqCst), 4, "no infinite restart loop");
    assert!(root.set(&reading("refused", 1)).is_err());
    broken.store(false, Ordering::SeqCst);
    assert!(root.retry_partition(&key));
    assert!(
        !root.retry_partition(&key),
        "do not reset an in-flight retry cycle"
    );
    wait(|| starts.load(Ordering::SeqCst) == 5 && root.partition_failure(&key).is_none());
    let fresh = root.partition(&key).expect("a");
    assert_ne!(fresh.domain(), exhausted_domain);
    assert_eq!(level(&fresh, "keep"), Some(23));
    assert_eq!(level(&fresh, "refused"), None);
    assert_eq!(root.partition_recovery(&key).expect("status").attempts, 1);
    assert!(!root.retry_partition(&PartitionKey::new("missing")));
}

#[test]
fn a_close_does_not_resurrect_a_crashed_partition() {
    let (root, _) = fixture();
    let key = PartitionKey::new("a");
    let old = root.partition(&key).expect("a");
    root.set(&reading("old", 31)).expect("reading");
    crash(&old);
    root.close_partition(&key);
    thread::sleep(Duration::from_millis(200));
    assert!(root.partition(&key).is_none());
    let reopened = root.open_partition(key.clone()).expect("reopen");
    assert_eq!(level(&reopened, "old"), None, "close discards keyed rows");
    assert_eq!(root.partition_recovery(&key).expect("status").attempts, 0);
}

#[test]
fn a_loaded_snapshot_survives_a_crash() {
    let (root, log) = fixture();
    let key = PartitionKey::new("a");
    let mut load = root.load_log();
    let event = MEvent::set_from_value(
        RecoveryReading::ENTITY_NAME_STATIC,
        reading("loaded", 41).to_value(),
        "another-host",
    );
    load.push(&event);
    load.finish().expect("load");
    let old = root.partition(&key).expect("a");
    let events = log.0.lock().len();
    crash(&old);
    wait(|| {
        root.partition(&key)
            .is_some_and(|ctx| ctx.domain() != old.domain())
    });
    assert_eq!(
        level(&root.partition(&key).expect("fresh"), "loaded"),
        Some(41)
    );
    assert_eq!(log.0.lock().len(), events);
}

#[test]
fn admissions_queued_behind_a_crash_are_restored_including_pending_deletes() {
    let (root, log) = fixture();
    let key = PartitionKey::new("a");
    let old = root.partition(&key).expect("a");
    root.set(&reading("delete-queued", 1)).expect("initial");
    root.set(&RecoverySample {
        id: "routed-delete".into(),
        room: "a".into(),
        level: 1,
    })
    .expect("sample");
    let (entered, started) = mpsc::channel();
    let (release, released) = mpsc::channel();
    old.domain().hand_off(move || {
        entered.send(()).expect("entered");
        released
            .recv_timeout(Duration::from_secs(10))
            .expect("release");
        panic!("crash ahead of queued admissions");
    });
    started
        .recv_timeout(Duration::from_secs(10))
        .expect("worker parked");
    // A mixed write queues in a behind its shared part without waiting for a.
    let (result, pending) = PendingWrites::capture(|| {
        let shared: Arc<dyn AnyItem> = Arc::new(RecoveryRoom {
            id: "b".into(),
            label: "updated".into(),
        });
        root.set_batch_any([
            shared,
            Arc::new(reading("queued", 43)),
            Arc::new(RecoverySample {
                id: "routed-queued".into(),
                room: "a".into(),
                level: 47,
            }),
        ])?;
        root.set(&reading("queued", 53))?;
        root.del(&reading("delete-queued", 1))?;
        root.del(&RecoverySample {
            id: "routed-delete".into(),
            room: "a".into(),
            level: 1,
        })
    });
    result.expect("admitted");
    assert!(!pending.is_empty());
    let events = log.0.lock().len();
    release.send(()).expect("crash");
    wait(|| {
        root.partition(&key)
            .is_some_and(|ctx| ctx.domain() != old.domain())
    });
    let fresh = root.partition(&key).expect("fresh");
    assert_eq!(level(&fresh, "queued"), Some(53));
    assert_eq!(level(&fresh, "delete-queued"), None);
    let samples = fresh
        .registry
        .get(RecoverySample::ENTITY_NAME_STATIC)
        .expect("samples");
    assert!(samples.get_value(&Arc::from("routed-delete")).is_none());
    let row = samples
        .get_value(&Arc::from("routed-queued"))
        .expect("queued routed");
    assert_eq!(
        row.as_any()
            .downcast_ref::<RecoverySample>()
            .expect("sample")
            .level,
        47
    );
    assert_eq!(log.0.lock().len(), events, "no admissions repersisted");
    wait(|| pending.is_empty());
}

#[test]
fn a_panic_in_a_live_subscriber_keeps_the_write_that_triggered_it() {
    let (root, _) = fixture();
    let key = PartitionKey::new("a");
    let old = root.partition(&key).expect("a");
    root.set(&reading("trigger", 1)).expect("initial");
    let query = old.query_map(
        reading::GetAllRecoveryReadings {},
        old.new_server_transaction(),
    );
    let armed = Arc::new(AtomicBool::new(false));
    let _guard = old.in_domain(|| {
        query.subscribe_diffs({
            let armed = armed.clone();
            move |_| {
                assert!(!armed.load(Ordering::SeqCst), "subscriber crashed");
            }
        })
    });
    armed.store(true, Ordering::SeqCst);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        root.set(&reading("trigger", 59))
            .expect("persist before propagation");
    }));
    wait(|| {
        root.partition(&key)
            .is_some_and(|ctx| ctx.domain() != old.domain())
    });
    assert_eq!(
        level(&root.partition(&key).expect("fresh"), "trigger"),
        Some(59)
    );
}
