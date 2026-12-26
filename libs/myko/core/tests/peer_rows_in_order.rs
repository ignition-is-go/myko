//! Rows of peers beside local writes that get their place in the order of the
//! store before anybody sees them.
//!
//! The store here gives a place and never reaches a disk. The real one is in
//! `peer_rows_in_order.rs` of the node store.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing
)]

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use hyphae::MapDiff;
// The macros name `crate::` inside myko's own package, tests included.
pub use myko::*;
use myko::{
    item::AnyItem,
    prelude::{Eventable, ToValue as _},
    search::SearchIndex,
    server::{
        GroupedWrite, HandlerRegistry, MykoServerContext, MykoServerRuntime, Operation,
        OperationId, PeerRowsShown, PersistError, RelationshipManager, StoresOperations,
        WhenStored,
        persister::{Persister, PersisterRouter},
    },
    store::StoreRegistry,
    wire::MEvent,
};
use page::PoPage;
use uuid::Uuid;

pub mod page {
    use myko::prelude::*;

    #[myko_item]
    pub struct PoPage {
        pub text: String,
    }
}

pub mod cover {
    use myko::prelude::*;

    use super::page::{PoPage, PoPageId};

    /// There is one for each page.
    #[myko_item]
    pub struct PoCover {
        #[ensure_for(PoPage)]
        pub page_id: PoPageId,
    }
}

/// The longest a test waits for something that must happen.
const LIMIT: Duration = Duration::from_secs(60);

struct Everything;

impl StoresOperations for Everything {
    fn ended(&self, _id: OperationId, then: WhenStored) {
        then(Ok(()));
    }

    fn ended_without_a_write(&self, _id: OperationId, then: WhenStored) {
        then(Ok(()));
    }

    fn is_settled(&self) -> bool {
        true
    }
}

type Hook = Box<dyn FnOnce() + Send>;

/// Gives writes their place. `before` runs once, right before it does.
#[derive(Default)]
struct Order {
    before: Mutex<Option<Hook>>,
    /// The rows that wait. None ever reaches the disk.
    waiting: Mutex<HashSet<String>>,
    /// The command of each batch.
    commands: Mutex<Vec<Option<OperationId>>>,
}

impl Order {
    fn waits(&self, id: &str) -> bool {
        self.waiting.lock().unwrap().contains(id)
    }
}

struct Store(Arc<Order>);

impl Persister for Store {
    fn persist(&self, _event: MEvent) -> Result<(), PersistError> {
        panic!("a write came without the ones it was made with");
    }

    fn persist_batch(&self, writes: Vec<GroupedWrite>) -> Result<(), PersistError> {
        let hook = self.0.before.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        let command = Operation::current().map(|operation| operation.id());
        self.0.commands.lock().unwrap().push(command);
        let ids = writes.iter().map(|write| {
            let id = write.record.event.item.get("id").unwrap();
            id.as_str().unwrap().to_owned()
        });
        self.0.waiting.lock().unwrap().extend(ids);
        Ok(())
    }

    fn operations(&self) -> Option<Arc<dyn StoresOperations>> {
        Some(Arc::new(Everything))
    }
}

fn server() -> (MykoServerContext, Arc<Order>) {
    let order = Arc::new(Order::default());
    let mut persisters = PersisterRouter::default();
    persisters.set_default(Some(Arc::new(Store(Arc::clone(&order)))));
    let ctx = MykoServerContext::new(
        Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(persisters),
        Arc::new(SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    );
    drop(ctx.peer_rows());
    (ctx, order)
}

fn page(id: &str, text: &str) -> PoPage {
    PoPage {
        id: id.into(),
        text: text.into(),
    }
}

fn from_peer(id: &str) -> MEvent {
    let row = page(id, "peer").to_value();
    MEvent::set_from_value(PoPage::ENTITY_NAME_STATIC, row, "another-node")
}

fn text(ctx: &MykoServerContext, id: &str) -> Option<String> {
    Some(ctx.entity_snapshot::<PoPage>(&id.into())?.text.clone())
}

/// Runs `work` on a thread, and gives what it returns.
fn spawn<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> flume::Receiver<T> {
    let (done, result) = flume::bounded(1);
    std::thread::spawn(move || drop(done.send(work())));
    result
}

type Write = fn(&MykoServerContext) -> Result<(), PersistError>;

/// Each way in which a local write changes `a`.
const WAYS: [(&str, Write, Option<&str>); 6] = [
    ("set", |ctx| ctx.set(&page("a", "local")), Some("local")),
    (
        "batch",
        |ctx| ctx.batch_set(&[page("b", "local"), page("a", "local")]),
        Some("local"),
    ),
    (
        "replace",
        |ctx| {
            let sets: [Arc<dyn AnyItem>; 1] = [Arc::new(page("a", "local"))];
            let gone: [Arc<dyn AnyItem>; 1] = [Arc::new(page("b", "start"))];
            ctx.replace_batch_any(sets, gone).map(drop)
        },
        Some("local"),
    ),
    ("delete", |ctx| ctx.del(&page("a", "start")), None),
    (
        "batch delete",
        |ctx| ctx.batch_del(&[page("a", "start"), page("b", "start")]),
        None,
    ),
    (
        "delete by id",
        |ctx| ctx.del_by_id(PoPage::ENTITY_NAME_STATIC, "a"),
        None,
    ),
];

/// A peer's row that comes while a local write of the row gets its place waits
/// until that is in memory. The store can then say that it has the write.
#[test]
fn no_peer_row_comes_between_the_place_of_a_local_write_and_its_change() {
    for (way, write, after) in WAYS {
        let (ctx, order) = server();
        ctx.batch_set(&[page("a", "start"), page("b", "start")])
            .unwrap();
        order.waiting.lock().unwrap().clear();

        let (told, shown) = flume::bounded::<PeerRowsShown>(1);
        let early = shown.clone();
        let (peers, asked) = (ctx.peer_rows(), Arc::clone(&order));
        let show = move || {
            spawn(move || {
                let rows = [from_peer("a")];
                let result = peers.show(&rows, |_, id| asked.waits(id)).unwrap();
                told.send(result).unwrap();
            });
            // Long enough for it to come, if anything lets it.
            let came = early.recv_timeout(Duration::from_millis(100));
            assert!(came.is_err(), "a peer's row came first: {came:?}");
        };
        *order.before.lock().unwrap() = Some(Box::new(show));
        let wrote = spawn({
            let ctx = ctx.clone();
            move || write(&ctx)
        });
        let wrote = wrote.recv_timeout(LIMIT);
        assert!(matches!(wrote, Ok(Ok(()))), "{way}: {wrote:?}");
        let shown = shown.recv_timeout(LIMIT).expect(way);
        assert_eq!((shown.shown, shown.passed_over.len()), (0, 1), "{way}");
        assert_eq!(text(&ctx, "a").as_deref(), after, "{way}");
    }
}

/// The other way round: a local write that comes while a peer's row is shown
/// waits, and then sees it.
#[test]
fn a_local_write_that_waited_for_a_peer_row_sees_it() {
    let (ctx, _order) = server();
    ctx.set(&page("a", "start")).unwrap();
    let replaced = Arc::new(Mutex::new(Vec::new()));
    let notes = Arc::clone(&replaced);
    let pages = ctx.registry.get_or_create(PoPage::ENTITY_NAME_STATIC);
    let _watch = pages.subscribe_diffs(move |diff| {
        let one = std::slice::from_ref(diff);
        let changes = match diff {
            MapDiff::Batch { changes } => changes.as_slice(),
            _ => one,
        };
        for change in changes {
            if let MapDiff::Update { old_value, .. } = change {
                let text = old_value.to_value()["text"].as_str().unwrap().to_owned();
                notes.lock().unwrap().push(text);
            }
        }
    });
    let local = Mutex::new(None);
    let writer = ctx.clone();
    let shown = ctx.peer_rows().show(&[from_peer("a")], |_, _| {
        // The row is held here.
        let ctx = writer.clone();
        let wrote = spawn(move || {
            let sets: [Arc<dyn AnyItem>; 1] = [Arc::new(page("a", "local"))];
            ctx.replace_batch_any(sets, []).map(drop)
        });
        let early = wrote.recv_timeout(Duration::from_millis(100));
        assert!(early.is_err(), "the write did not wait");
        *local.lock().unwrap() = Some(wrote);
        false
    });
    assert_eq!(shown.unwrap().shown, 1);
    let wrote = local.lock().unwrap().take().unwrap();
    assert!(matches!(wrote.recv_timeout(LIMIT), Ok(Ok(()))));
    assert_eq!(text(&ctx, "a").as_deref(), Some("local"));
    assert_eq!(*replaced.lock().unwrap(), ["start", "peer"]);
}

/// A row of a peer comes without the rows that its type ensures. The first
/// local write of it makes them, and is one command with them. The next one
/// makes nothing, and is a value that a later one can replace.
#[test]
fn a_local_write_that_makes_what_a_peer_row_lacks_is_one_command() {
    let (ctx, order) = server();
    let covers = ctx.registry.get_or_create("PoCover");
    let shown = ctx.peer_rows().show(&[from_peer("a")], |_, _| false);
    assert_eq!(shown.unwrap().shown, 1);
    assert_eq!(covers.snapshot().len(), 0);
    let commands = || std::mem::take(&mut *order.commands.lock().unwrap());
    assert_eq!(commands(), []);

    ctx.set(&page("a", "local")).unwrap();
    assert_eq!(covers.snapshot().len(), 1);
    let [first, second] = commands()[..] else {
        panic!("a page and its cover");
    };
    assert!(first.is_some() && first == second, "{first:?} {second:?}");
    ctx.set(&page("a", "again")).unwrap();
    assert_eq!(commands(), [None]);
}
