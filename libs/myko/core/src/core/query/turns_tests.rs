//! No lock of a query is held while hyphae may run callbacks.
//!
//! A batch that closes delivers on the closing thread, and hands a wave of
//! many cells to a pool and waits for it. A callback in that wave which wants
//! a lock of the closing thread never gets it, and nothing in the process is
//! delivered from then on. So each test here has a process of its own, with
//! waves of two cells on the pool, and fails when that does not end in time.
#![allow(clippy::expect_used)]

use std::{
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use hyphae::{Cell, CellMap, Gettable as _, Mutable as _, Watchable as _, scheduler::Domain};

use super::{FilteredCellMap, IdFilter, WindowedQuerySource};
use crate::{
    core::item::AnyItem,
    entities::{
        client::{Client, ClientQuery},
        server::ServerId,
    },
    store::StoreRegistry,
    wire::{QueryCursorWindow, QueryWindow},
};

/// No process here needs more than a few seconds.
const LIMIT: Duration = Duration::from_secs(30);

/// Runs `body` in a process of its own.
fn alone(test: &str, body: impl FnOnce()) {
    const ALONE: &str = "MYKO_QUERY_TURNS_TEST";
    if std::env::var_os(ALONE).is_some() {
        body();
        return;
    }
    let mut child = Command::new(std::env::current_exe().expect("the test program"))
        .args(["--exact", &format!("core::query::turns_tests::{test}")])
        .args(["--test-threads=1", "--nocapture"])
        .env(ALONE, "1")
        .env("HYPHAE_WAVE_THRESHOLD", "2")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .expect("the test program starts");
    let began = Instant::now();
    let status = loop {
        let status = child.try_wait().expect("its state");
        if status.is_some() || began.elapsed() > LIMIT {
            break status;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if status.is_none() {
        drop(child.kill());
        drop(child.wait());
    }
    let status = status.expect("a callback waits for a lock of the thread that delivers to it");
    assert!(status.success(), "{test} failed in its process: {status}");
}

/// Delivers what `write` writes on the pool, in one wave with another cell.
fn on_the_pool(write: impl FnOnce()) {
    let beside = Cell::new(0);
    let _guard = beside.subscribe(|_| {});
    hyphae::batch(|| {
        write();
        beside.set(1);
    });
}

fn row(id: &str, server: &str) -> Arc<dyn AnyItem> {
    Arc::new(Client {
        id: id.into(),
        server_id: ServerId::from(Arc::<str>::from(server)),
        address: None,
        windback: None,
    })
}

type Rows = CellMap<Arc<str>, Arc<dyn AnyItem>>;

fn put(rows: &Rows, id: &str, server: &str) {
    rows.insert(id.into(), row(id, server));
}

fn servers(rows: &[(Arc<str>, Arc<dyn AnyItem>)]) -> Vec<(String, String)> {
    let mut rows: Vec<_> = rows
        .iter()
        .filter_map(|(id, row)| {
            let client = row.as_any().downcast_ref::<Client>()?;
            Some((id.to_string(), client.server_id.to_string()))
        })
        .collect();
    rows.sort();
    rows
}

fn ids(rows: &[(Arc<str>, Arc<dyn AnyItem>)]) -> Vec<String> {
    servers(rows).into_iter().map(|(id, _)| id).collect()
}

const fn page(offset: usize) -> QueryWindow {
    QueryWindow { offset, limit: 1 }
}

/// A page of one row over the rows `a` and `c`. The first time that it changes
/// after `armed` is set, a subscriber writes the row `b`.
fn paged() -> (Rows, WindowedQuerySource, Arc<AtomicBool>) {
    let rows = Rows::new();
    put(&rows, "a", "1");
    put(&rows, "c", "1");
    let source = WindowedQuerySource::from_map(&rows.clone().lock(), page(0));
    let armed = Arc::new(AtomicBool::new(false));
    let (once, to) = (armed.clone(), rows.clone());
    let guard = source.snapshots().subscribe(move |_| {
        if once.swap(false, Ordering::SeqCst) {
            on_the_pool(|| put(&to, "b", "1"));
        }
    });
    rows.own(guard);
    (rows, source, armed)
}

#[test]
fn a_page_that_moves_reaches_a_subscriber_that_writes_rows() {
    alone(
        "a_page_that_moves_reaches_a_subscriber_that_writes_rows",
        || {
            let (_rows, source, armed) = paged();
            armed.store(true, Ordering::SeqCst);
            source.set_window(Some(page(1)));
            let shown = source.snapshots().get();
            assert_eq!(
                (ids(&shown.entries), shown.total_count),
                (vec!["b".into()], 3)
            );
        },
    );
}

#[test]
fn a_cursor_that_moves_reaches_a_subscriber_that_writes_rows() {
    alone(
        "a_cursor_that_moves_reaches_a_subscriber_that_writes_rows",
        || {
            let (_rows, source, armed) = paged();
            armed.store(true, Ordering::SeqCst);
            source.set_cursor_window(QueryCursorWindow {
                after: Some("a".into()),
                before: None,
                limit: 1,
            });
            let shown = source.snapshots().get();
            assert_eq!(
                (ids(&shown.entries), shown.total_count),
                (vec!["b".into()], 3)
            );
        },
    );
}

#[test]
fn a_row_of_a_page_reaches_a_subscriber_that_writes_rows() {
    alone(
        "a_row_of_a_page_reaches_a_subscriber_that_writes_rows",
        || {
            let (rows, source, armed) = paged();
            armed.store(true, Ordering::SeqCst);
            put(&rows, "d", "1");
            assert_eq!(source.snapshots().get().total_count, 4);
        },
    );
}

/// Who opens a page while something else is delivered finds its rows in it, and
/// is not told the same page again.
#[test]
fn a_page_has_its_rows_from_the_start() {
    let told = Arc::new(AtomicUsize::new(0));
    let (source, _guard) = hyphae::batch(|| {
        let (_rows, source, _) = paged();
        let shown = source.snapshots().get();
        assert_eq!(
            (ids(&shown.entries), shown.total_count),
            (vec!["a".into()], 2)
        );
        let told = told.clone();
        let guard = source.snapshots().subscribe(move |_| {
            told.fetch_add(1, Ordering::SeqCst);
        });
        (source, guard)
    });
    Domain::root().flush();
    assert_eq!(ids(&source.snapshots().get().entries), ["a"]);
    assert_eq!(told.load(Ordering::SeqCst), 1);
}

/// The page that is on its way decides which rows matter, not the one that was
/// delivered.
#[test]
fn a_row_that_changes_right_after_the_page_came_to_it_is_shown_as_it_is() {
    let (rows, source, _) = paged();
    hyphae::batch(|| {
        source.set_window(Some(page(1)));
        put(&rows, "c", "2");
    });
    // Another test can be the one that delivers it.
    Domain::root().flush();
    let shown = source.snapshots().get();
    assert_eq!(servers(&shown.entries), [("c".into(), "2".into())]);
}

/// Pages are delivered in the order in which they were made, also when the
/// batch of an older one closes last.
#[test]
fn a_page_does_not_come_after_a_newer_one() {
    let (_rows, source, _) = paged();
    hyphae::batch(|| {
        source.set_window(Some(page(1)));
        std::thread::scope(|threads| {
            threads.spawn(|| source.set_window(Some(page(0))));
        });
    });
    // Another test can be the one that delivers it.
    Domain::root().flush();
    let shown = source.snapshots().get();
    assert_eq!(
        (ids(&shown.entries), &shown.window),
        (vec!["a".into()], &Some(page(0)))
    );
}

fn of_servers(servers: &[&str]) -> ClientQuery {
    let servers = servers
        .iter()
        .map(|id| ServerId::from(Arc::<str>::from(*id)));
    ClientQuery {
        server_id: Some(IdFilter::In(servers.collect())),
        ..ClientQuery::default()
    }
}

/// A live answer over the row `a` of server 1 and `b` of server 2, which asks
/// for `first`. The first change of it after `armed` is set makes a subscriber
/// write the row `c` of server 1.
fn live(
    first: ClientQuery,
) -> (
    Arc<StoreRegistry>,
    Cell<ClientQuery, hyphae::CellMutable>,
    FilteredCellMap,
    Arc<AtomicBool>,
) {
    let registry = Arc::new(StoreRegistry::new());
    let store = registry.get_or_create("Client");
    store.insert("a".into(), row("a", "1"));
    store.insert("b".into(), row("b", "2"));
    let filter = Cell::new(first);
    let answer = super::query_live(registry.clone(), uuid::Uuid::new_v4(), filter.clone());
    let armed = Arc::new(AtomicBool::new(false));
    let once = armed.clone();
    let guard = answer.subscribe_diffs(move |_| {
        if once.swap(false, Ordering::SeqCst) {
            on_the_pool(|| drop(store.insert("c".into(), row("c", "1"))));
        }
    });
    filter.own(guard);
    (registry, filter, answer, armed)
}

#[test]
fn a_filter_that_changes_reaches_a_subscriber_that_writes_rows() {
    alone(
        "a_filter_that_changes_reaches_a_subscriber_that_writes_rows",
        || {
            // By its keys, and by a look at every row.
            for (first, next) in [
                (of_servers(&["1"]), of_servers(&["1", "2"])),
                (of_servers(&["1"]), ClientQuery::default()),
            ] {
                let (_registry, filter, answer, armed) = live(first);
                armed.store(true, Ordering::SeqCst);
                filter.set(next);
                assert_eq!(ids(&answer.snapshot()), ["a", "b", "c"]);
            }
        },
    );
}

#[test]
fn a_row_of_a_live_answer_reaches_a_subscriber_that_writes_rows() {
    alone(
        "a_row_of_a_live_answer_reaches_a_subscriber_that_writes_rows",
        || {
            for filter in [of_servers(&["1"]), ClientQuery::default()] {
                let (registry, _filter, answer, armed) = live(filter);
                let before = answer.snapshot().len();
                armed.store(true, Ordering::SeqCst);
                let store = registry.get_or_create("Client");
                store.insert("d".into(), row("d", "1"));
                assert_eq!(answer.snapshot().len(), before.saturating_add(2));
            }
        },
    );
}
