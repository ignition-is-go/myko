//! No lock of ours is held while hyphae may run callbacks.
//!
//! A batch that closes delivers on the closing thread, and hands a wave of
//! many cells to a pool and waits for it. A callback of that delivery that
//! wants a lock the closing thread holds never gets it, and nothing in the
//! process is delivered from then on. Each test here makes such a delivery,
//! in a process of its own with waves of two cells on the pool, and fails
//! when that process does not end in time.
#![allow(clippy::expect_used)]

use std::{
    process::{Command, Stdio},
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    hyphae::{Cell, Mutable, Watchable, scheduler::set_wave_threshold},
    prelude::*,
    request::RequestContext,
    server::{MykoServerContext, PartitionKey, PartitionSchema},
    store::{StoreRegistry, transactions::AccessGate},
    wire::QueryWindow,
};

mod tag {
    use crate::prelude::*;

    #[myko_item]
    pub struct WlTag {}
}
use tag::{WlTag, WlTagId};

mod page {
    use crate::prelude::*;

    #[myko_item]
    pub struct WlPage {
        pub text: u64,
    }
}
use page::{WlPage, WlPageId};

mod link {
    use super::{WlPage, WlPageId, WlTag, WlTagId};
    use crate::prelude::*;

    #[myko_item]
    pub struct WlLink {
        pub tag_id: WlTagId,
        pub page_id: WlPageId,
    }

    #[myko_edge]
    impl GraphEdge for WlLink {
        type Ends = Directed<ConcreteEndpoint<WlTag>, ConcreteEndpoint<WlPage>>;

        fn ends(&self) -> (WlTagId, WlPageId) {
            (self.tag_id.clone(), self.page_id.clone())
        }

        const A_ADJACENCY: AdjacencyPolicy = AdjacencyPolicy::Eager;
    }
}
use link::{WlLink, WlLinkGraphTargetsFrom};

mod room {
    use crate::prelude::*;

    /// Setting a room opens the partition named by its id.
    #[myko_item]
    pub struct WlRoom {}
}
use room::WlRoom;

mod note {
    use crate::prelude::*;

    /// A row of a partition.
    #[myko_item]
    pub struct WlNote {}
}
use note::WlNote;

/// How long the process of one test can take. None needs more than a few
/// seconds.
const LIMIT: Duration = Duration::from_mins(1);

/// Runs `body` in a process of its own: a delivery that is stuck is stuck for
/// the whole process, and the size of a wave is a setting of the process.
fn alone(test: &str, body: impl FnOnce()) {
    const ALONE: &str = "MYKO_WAVE_LOCK_TEST";
    if std::env::var_os(ALONE).is_some() {
        set_wave_threshold(2);
        body();
        return;
    }
    let mut child = Command::new(std::env::current_exe().expect("the test program"))
        .args([
            "--exact",
            &format!("wave_lock_tests::{test}"),
            "--test-threads=1",
        ])
        .env(ALONE, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the test program starts");
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("its state") {
            break Some(status);
        }
        if began.elapsed() > LIMIT {
            drop(child.kill());
            drop(child.wait());
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let status = status.expect("a callback waits for a lock of the thread that delivers to it");
    assert!(status.success(), "{test} failed in its process: {status}");
}

/// Runs `work` on several threads of the pool in one wave. For a subscriber,
/// whose delivery then waits for all of them.
fn on_the_pool(work: impl Fn(usize) + Send + Sync + 'static) {
    let work = Arc::new(work);
    let cells: Vec<_> = (0..4).map(|_| Cell::new(false)).collect();
    let guards: Vec<_> = cells
        .iter()
        .enumerate()
        .map(|(at, cell)| {
            let work = Arc::clone(&work);
            cell.subscribe(move |signal| {
                if matches!(signal, crate::hyphae::Signal::Value(go) if **go) {
                    work(at);
                }
            })
        })
        .collect();
    crate::hyphae::batch(|| {
        for cell in &cells {
            cell.set(true);
        }
    });
    // Whoever delivers this has not run the wave yet.
    std::mem::forget((cells, guards));
}

fn context() -> MykoServerContext {
    MykoServerContext::new(
        uuid::Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(crate::server::HandlerRegistry::new()),
        Arc::new(crate::server::RelationshipManager::new()),
        Arc::new(crate::server::PersisterRouter::default()),
        Arc::new(crate::search::SearchIndex::new()),
        crate::server::MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    )
}

fn request(ctx: &MykoServerContext) -> Arc<RequestContext> {
    Arc::new(RequestContext::from_client(
        "tx".into(),
        "client".into(),
        ctx.host_id,
    ))
}

fn link(id: &str, page: &str) -> WlLink {
    WlLink {
        id: id.into(),
        tag_id: WlTagId::from("tag"),
        page_id: WlPageId::from(page),
    }
}

fn pages(text: u64) -> Vec<WlPage> {
    (0..64)
        .map(|at| WlPage {
            id: format!("page{at}").into(),
            text,
        })
        .collect()
}

/// A tag, `pages(0)`, and a link from the tag to each of the pages.
fn linked() -> MykoServerContext {
    let ctx = context();
    ctx.set(&WlTag { id: "tag".into() }).expect("a tag");
    ctx.batch_set(&pages(0)).expect("the pages");
    let links: Vec<_> = (0..64)
        .map(|at| link(&format!("link{at}"), &format!("page{at}")))
        .collect();
    ctx.batch_set(&links).expect("the links");
    ctx
}

#[test]
fn answers_of_the_far_ends_open_beside_writes_of_them() {
    alone("answers_of_the_far_ends_open_beside_writes_of_them", || {
        let ctx = linked();
        let stop = AtomicBool::new(false);
        let written = AtomicUsize::new(0);
        let open = || {
            ctx.query_map_untyped(
                WlLinkGraphTargetsFrom::new(WlTagId::from("tag")),
                request(&ctx),
            )
        };
        let texts = |rows: &crate::query::FilteredCellMap| -> Vec<u64> {
            let mut rows = rows.snapshot();
            rows.sort_by(|(a, _), (b, _)| a.cmp(b));
            rows.iter()
                .filter_map(|(_, row)| row.as_any().downcast_ref::<WlPage>())
                .map(|page| page.text)
                .collect()
        };
        std::thread::scope(|threads| {
            for _ in 0..2 {
                threads.spawn(|| {
                    while !stop.load(Ordering::SeqCst) {
                        let text = written.fetch_add(1, Ordering::SeqCst);
                        ctx.batch_set(&pages(text as u64)).expect("the pages");
                    }
                });
            }
            let began = Instant::now();
            while began.elapsed() < Duration::from_secs(3) {
                assert_eq!(texts(&open()).len(), 64, "an answer opens whole");
            }
            stop.store(true, Ordering::SeqCst);
        });
        // One that opened beside the writes is as one that opens now.
        let kept = open();
        ctx.batch_set(&pages(u64::MAX)).expect("the pages");
        assert_eq!(texts(&kept), [u64::MAX; 64]);
        ctx.del(&link("link0", "page0")).expect("a link");
        assert_eq!(texts(&kept).len(), 63);
    });
}

#[test]
fn a_window_that_moves_reaches_a_subscriber_that_writes_edges() {
    alone(
        "a_window_that_moves_reaches_a_subscriber_that_writes_edges",
        || {
            let ctx = linked();
            let endpoint = <ConcreteEndpoint<WlTag> as crate::graph::EndpointSpec>::erase(
                &WlTagId::from("tag"),
            )
            .expect("an endpoint");
            let page = |offset| QueryWindow { offset, limit: 1 };
            let source = ctx
                .graph_index()
                .expect("a graph")
                .watch_window_at(
                    WlLink::ENTITY_NAME_STATIC,
                    crate::graph::EndPosition::A,
                    &endpoint,
                    page(0),
                )
                .expect("a watch")
                .expect("a window");
            let moved = Arc::new(AtomicBool::new(false));
            let _guard = source.snapshots().subscribe({
                let (ctx, moved) = (ctx.clone(), Arc::clone(&moved));
                move |_| {
                    if moved.swap(false, Ordering::SeqCst) {
                        let ctx = ctx.clone();
                        on_the_pool(move |at| {
                            ctx.set(&link(&format!("late{at}"), &format!("page{at}")))
                                .expect("a link");
                        });
                    }
                }
            });
            moved.store(true, Ordering::SeqCst);
            source.set_window(Some(page(1)));
            assert_eq!(
                source.snapshots().get().total_count,
                68,
                "the window has the edges that its subscriber wrote"
            );
        },
    );
}

#[test]
fn an_edge_reaches_subscribers_that_write_edges() {
    alone("an_edge_reaches_subscribers_that_write_edges", || {
        let ctx = linked();
        let armed = Arc::new(AtomicUsize::new(0));
        let _guard = ctx
            .registry
            .get_or_create(WlLink::ENTITY_NAME_STATIC)
            .subscribe_diffs({
                let (ctx, armed) = (ctx.clone(), Arc::clone(&armed));
                move |_| {
                    let round = armed.swap(0, Ordering::SeqCst);
                    if round == 0 {
                        return;
                    }
                    let ctx = ctx.clone();
                    on_the_pool(move |at| {
                        ctx.set(&link(&format!("late{round}-{at}"), "page1"))
                            .expect("a link");
                    });
                }
            });
        let late = || {
            ctx.edges::<WlLink>()
                .to(&WlPageId::from("page1"))
                .expect("the links of a page")
                .len()
        };
        armed.store(1, Ordering::SeqCst);
        ctx.set(&link("one", "page0")).expect("one link");
        assert_eq!(late(), 5);
        armed.store(2, Ordering::SeqCst);
        ctx.batch_set(&[link("two", "page0"), link("three", "page0")])
            .expect("two links");
        assert_eq!(late(), 9);
        armed.store(3, Ordering::SeqCst);
        ctx.replace_batch_any(
            [Arc::new(link("four", "page0")) as Arc<dyn AnyItem>],
            [Arc::new(link("one", "page0")) as Arc<dyn AnyItem>],
        )
        .expect("one link for another");
        assert_eq!(late(), 13);
    });
}

#[test]
fn a_write_that_excludes_others_reaches_subscribers_that_write() {
    alone(
        "a_write_that_excludes_others_reaches_subscribers_that_write",
        || {
            let gate = Arc::new(AccessGate::default());
            let (row, wrote) = (Cell::new(0), Arc::new(AtomicUsize::new(0)));
            let armed = AtomicBool::new(false);
            let _guard = row.subscribe({
                let (gate, wrote) = (Arc::clone(&gate), Arc::clone(&wrote));
                move |signal| {
                    if matches!(signal, crate::hyphae::Signal::Value(row) if **row == 1)
                        && !armed.swap(true, Ordering::SeqCst)
                    {
                        let (gate, wrote) = (Arc::clone(&gate), Arc::clone(&wrote));
                        on_the_pool(move |_| {
                            gate.hold(false, true, || wrote.fetch_add(1, Ordering::SeqCst));
                        });
                    }
                }
            });
            gate.hold(true, false, || crate::hyphae::batch(|| row.set(1)));
            assert_eq!(wrote.load(Ordering::SeqCst), 4);
        },
    );
}

/// Its answer moves `PROBE`, whose subscriber can ask for the same answer.
#[myko_report(u64)]
pub struct WlProbe {}

static PROBE: std::sync::OnceLock<Cell<u64, crate::hyphae::CellMutable>> =
    std::sync::OnceLock::new();

impl ReportHandler for WlProbe {
    type Output = u64;

    fn compute(&self, _: ReportContext) -> impl Materialize<Arc<u64>, Definite> {
        crate::hyphae::batch(|| PROBE.get_or_init(|| Cell::new(0)).set(1));
        Cell::new(Arc::new(7)).lock()
    }
}

#[test]
fn an_answer_is_asked_for_by_what_its_build_delivers() {
    alone("an_answer_is_asked_for_by_what_its_build_delivers", || {
        let ctx = context();
        let asked = Arc::new(AtomicUsize::new(0));
        let ask = {
            let (ctx, asked) = (ctx.clone(), Arc::clone(&asked));
            move || {
                let answer = ctx.report(WlProbe {}, request(&ctx));
                assert_eq!(*answer.get(), 7);
                asked.fetch_add(1, Ordering::SeqCst);
            }
        };
        let armed = AtomicBool::new(true);
        let _guard = PROBE.get_or_init(|| Cell::new(0)).subscribe(move |signal| {
            if matches!(signal, crate::hyphae::Signal::Value(at) if **at == 1)
                && armed.swap(false, Ordering::SeqCst)
            {
                ask();
                let ask = ask.clone();
                on_the_pool(move |_| ask());
            }
        });
        assert_eq!(*ctx.report(WlProbe {}, request(&ctx)).get(), 7);
        assert_eq!(asked.load(Ordering::SeqCst), 5);
    });
}

#[test]
fn partitions_open_beside_a_subscriber_that_opens_one() {
    alone("partitions_open_beside_a_subscriber_that_opens_one", || {
        let root = context().with_partitions(PartitionSchema::new().lifecycle::<WlRoom>());
        let _services = root.in_each_partition(|_| ());
        let trigger = Cell::new(0_u64);
        let _guard = trigger.subscribe({
            let root = root.clone();
            move |_| drop(root.open_partition(PartitionKey::new("always")))
        });
        let start = Barrier::new(2);
        let stop = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                start.wait();
                let mut at = 0;
                while !stop.load(Ordering::SeqCst) {
                    at += 1;
                    crate::hyphae::batch(|| trigger.set(at));
                }
            });
            start.wait();
            let began = Instant::now();
            while began.elapsed() < Duration::from_secs(3) {
                drop(root.open_partition(PartitionKey::new("again")));
                root.close_partition(&PartitionKey::new("again"));
            }
            stop.store(true, Ordering::SeqCst);
        });
    });
}

#[test]
fn a_write_waits_for_a_delivery_that_closes_its_partition() {
    alone(
        "a_write_waits_for_a_delivery_that_closes_its_partition",
        || {
            let key = || PartitionKey::new("one");
            let root = context()
                .with_partitions(PartitionSchema::new().partition_by::<WlNote>(move |_| key()));
            root.open_partition(key());
            let note = |at: &str| WlNote { id: at.into() };
            let trigger = Cell::new(false);
            let meet = Arc::new(Barrier::new(2));
            let _guard = trigger.subscribe({
                let (root, meet) = (root.clone(), Arc::clone(&meet));
                move |signal| {
                    if !matches!(signal, crate::hyphae::Signal::Value(go) if **go) {
                        return;
                    }
                    // It lands once this delivery is done, and the write of the
                    // other thread waits for it.
                    root.set(&note("before")).expect("a write from root");
                    meet.wait();
                    std::thread::sleep(Duration::from_millis(300));
                    root.close_partition(&key());
                }
            });
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    meet.wait();
                    assert!(root.set(&note("after")).is_err(), "it is closed by now");
                });
                crate::hyphae::batch(|| trigger.set(true));
            });
        },
    );
}
