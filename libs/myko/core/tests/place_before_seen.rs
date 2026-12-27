//! Every write has its place in the order of its store before anybody can see
//! it. A command that sees a change and ends then ends after it in that order,
//! so its answer waits for it, and nobody has to note what a command read.
//!
//! The store here looks at the memory of the server each time it gets writes.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing
)]

use std::sync::{Arc, Mutex, OnceLock};

use link::{PsLink, PsLinkId};
// The macros name `crate::` inside myko's own package, tests included.
pub use myko::*;
use myko::{
    item::AnyItem,
    prelude::{Eventable, ToValue as _},
    search::SearchIndex,
    server::{
        EventRecord, GroupedWrite, HandlerRegistry, MykoServerContext, MykoServerRuntime,
        NotLoaded, OperationId, PartitionKey, PartitionSchema, PersistError, RelationshipManager,
        SagaEvent, StoresOperations, WhenStored,
        persister::{Persister, PersisterRouter},
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType},
};
use room::{PsRoom, PsRoomId};
use seat::{PsSeat, PsSeatId};
use uuid::Uuid;

pub mod room {
    use myko::prelude::*;

    /// Makes the partition of its cursors.
    #[myko_item]
    pub struct PsRoom {
        #[searchable]
        pub name: String,
    }
}

pub mod seat {
    use myko::prelude::*;

    use super::room::{PsRoom, PsRoomId};

    #[myko_item]
    pub struct PsSeat {
        #[belongs_to(PsRoom)]
        pub room_id: PsRoomId,
        pub n: u64,
    }
}

pub mod plan {
    use myko::prelude::*;

    use super::room::{PsRoom, PsRoomId};

    /// There is one for each room.
    #[myko_item]
    pub struct PsPlan {
        #[ensure_for(PsRoom)]
        pub room_id: PsRoomId,
    }
}

pub mod link {
    use myko::{
        graph::{ConcreteEndpoint, Directed, GraphEdge},
        prelude::*,
    };

    use super::room::{PsRoom, PsRoomId};

    /// An edge, which goes with either of its ends.
    #[myko_item]
    pub struct PsLink {
        pub from_id: PsRoomId,
        pub to_id: PsRoomId,
    }

    #[myko_edge]
    impl GraphEdge for PsLink {
        type Ends = Directed<ConcreteEndpoint<PsRoom>, ConcreteEndpoint<PsRoom>>;

        fn ends(&self) -> (PsRoomId, PsRoomId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}

pub mod cursor {
    use myko::prelude::*;

    use super::{
        room::PsRoomId,
        seat::{PsSeat, PsSeatId},
    };

    /// Is in the partition of its room, and goes with its seat.
    #[myko_item]
    pub struct PsCursor {
        pub room_id: PsRoomId,
        #[belongs_to(PsSeat)]
        pub seat_id: PsSeatId,
        pub x: i64,
    }
}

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

/// Notes what it gets, and whether the server showed it already.
#[derive(Default)]
struct Looks {
    root: OnceLock<MykoServerContext>,
    got: Mutex<Vec<Vec<(MEventType, String, String)>>>,
    seen_first: Mutex<Vec<String>>,
    last: Mutex<std::collections::HashMap<String, serde_json::Value>>,
    /// The id of a row that it takes no write of.
    refuses: Mutex<Option<String>>,
}

impl Looks {
    fn shown(&self, ty: &str, id: &str) -> Option<serde_json::Value> {
        let root = self.root.get().unwrap();
        let partitions = root.partition_keys().into_iter();
        let mut contexts: Vec<_> = partitions.filter_map(|key| root.partition(&key)).collect();
        contexts.push(root.clone());
        contexts.iter().find_map(|ctx| {
            let row = ctx.registry.get(ty)?.get_value(&Arc::from(id))?;
            Some(row.to_value())
        })
    }

    /// The last value of a row that the store got.
    fn last_of(&self, id: &str) -> Option<serde_json::Value> {
        self.last.lock().unwrap().get(id).cloned()
    }

    /// The batches it got since the last call.
    fn take(&self) -> Vec<Vec<(MEventType, String, String)>> {
        std::mem::take(&mut *self.got.lock().unwrap())
    }
}

/// What a server has as its store.
struct Store(Arc<Looks>);

impl Persister for Store {
    fn persist(&self, _event: MEvent) -> Result<(), PersistError> {
        panic!("a write came without the ones it was made with");
    }

    fn persist_record(&self, record: EventRecord) -> Result<(), PersistError> {
        self.persist(record.event)
    }

    fn persist_batch(&self, writes: Vec<GroupedWrite>) -> Result<(), PersistError> {
        let kept = self.0.refuses.lock().unwrap().clone();
        let refused = writes
            .iter()
            .map(|write| &write.record.event)
            .find(|event| kept.is_some() && event.item["id"].as_str() == kept.as_deref());
        if let Some(event) = refused {
            return Err(PersistError {
                entity_type: Arc::clone(&event.item_type),
                message: "kept as it is".into(),
            });
        }
        let mut batch = Vec::new();
        for write in writes {
            let event = write.record.event;
            let id = event.item.get("id").unwrap().as_str().unwrap().to_owned();
            let shown = self.0.shown(&event.item_type, &id);
            let is_seen = match event.change_type {
                MEventType::SET => shown.as_ref() == Some(&event.item),
                MEventType::DEL => shown.is_none(),
            };
            if is_seen {
                let what = format!("{:?} {} {id}", event.change_type, event.item_type);
                self.0.seen_first.lock().unwrap().push(what);
            }
            self.0
                .last
                .lock()
                .unwrap()
                .insert(id.clone(), event.item.clone());
            batch.push((event.change_type, event.item_type.to_string(), id));
        }
        self.0.got.lock().unwrap().push(batch);
        Ok(())
    }

    fn operations(&self) -> Option<Arc<dyn StoresOperations>> {
        Some(Arc::new(Everything))
    }
}

fn server() -> (MykoServerContext, Arc<Looks>) {
    server_telling(None)
}

/// As [`server`], and `sagas` hear of its writes.
fn server_telling(sagas: Option<flume::Sender<SagaEvent>>) -> (MykoServerContext, Arc<Looks>) {
    let looks = Arc::new(Looks::default());
    let mut persisters = PersisterRouter::default();
    persisters.set_default(Some(Arc::new(Store(Arc::clone(&looks)))));
    let root = MykoServerContext::new(
        Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(persisters),
        Arc::new(SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: sagas,
            history_replay: None,
        },
    )
    .with_partitions(
        PartitionSchema::new()
            .lifecycle::<PsRoom>()
            .partition_by::<cursor::PsCursor>(|cursor| PartitionKey::new(cursor.room_id.0.clone())),
    );
    looks.root.set(root.clone()).ok().unwrap();
    (root, looks)
}

fn room(id: &str, name: &str) -> PsRoom {
    PsRoom {
        id: id.into(),
        name: name.into(),
    }
}

fn seat(id: &str, room: &str, n: u64) -> PsSeat {
    PsSeat {
        id: PsSeatId::from(id),
        room_id: PsRoomId::from(room),
        n,
    }
}

fn link(id: &str, from: &str, to: &str) -> PsLink {
    PsLink {
        id: PsLinkId::from(id),
        from_id: from.into(),
        to_id: to.into(),
    }
}

fn event(row: &impl Eventable, change: MEventType) -> MEvent {
    MEvent::from_item(row, change, "device")
}

/// Each way in which a server changes its memory, with what a store gets.
#[test]
fn no_way_to_write_shows_a_row_before_it_has_its_place() {
    use MEventType::{DEL, SET};
    let (root, looks) = server();
    let count = |looks: &Looks| looks.take().iter().map(Vec::len).sum::<usize>();

    root.set(&room("a", "one")).unwrap();
    // The room and its plan.
    assert_eq!(count(&looks), 2);
    root.batch_set(&[room("b", "b"), room("c", "c")]).unwrap();
    assert_eq!(count(&looks), 4);
    root.set_dyn(Arc::new(room("a", "two"))).unwrap();
    root.batch_set_dyn(&[Arc::new(seat("s1", "a", 1)), Arc::new(seat("s2", "a", 1))])
        .unwrap();
    assert_eq!(count(&looks), 3);
    root.apply_event(event(&seat("s1", "a", 2), SET)).unwrap();
    let events = |n| {
        vec![
            event(&seat("s1", "a", n), SET),
            event(&seat("s3", "b", n), SET),
        ]
    };
    root.apply_event_batch(events(3)).unwrap();
    root.apply_events_immediate(events(4)).unwrap();
    assert_eq!(count(&looks), 5);
    root.batch_set(&[link("l1", "a", "b"), link("l2", "b", "c")])
        .unwrap();
    root.set(&link("l3", "c", "c")).unwrap();
    assert_eq!(count(&looks), 3);
    let partition = root.partition(&PartitionKey::new("a")).unwrap();
    for x in 0..2 {
        partition
            .set(&cursor::PsCursor {
                id: "u1".into(),
                room_id: "a".into(),
                seat_id: "s2".into(),
                x,
            })
            .unwrap();
    }
    assert_eq!(count(&looks), 2);

    // What replaces rows of several types is one item.
    looks.take();
    let sets: [Arc<dyn AnyItem>; 2] = [Arc::new(seat("s1", "a", 9)), Arc::new(room("b", "bb"))];
    let gone: [Arc<dyn AnyItem>; 2] =
        [Arc::new(seat("s3", "b", 4)), Arc::new(link("l3", "c", "c"))];
    root.replace_batch_any(sets, gone).unwrap();
    let got = looks.take();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].len(), 4, "{got:?}");

    root.del(&seat("s2", "a", 1)).unwrap();
    partition.settle();
    root.batch_del(&[seat("s1", "a", 9)]).unwrap();
    root.set(&seat("s4", "c", 1)).unwrap();
    root.set(&seat("s5", "c", 1)).unwrap();
    root.del_by_id("PsSeat", "s5").unwrap();
    // The cursor went with its seat.
    assert_eq!(count(&looks), 6);

    // The room, and all that goes with it.
    root.del_dyn(Arc::new(room("a", "two"))).unwrap();
    let mut gone: Vec<_> = looks.take().into_iter().flatten().collect();
    gone.sort_by(|a, b| (&a.1, &a.2).cmp(&(&b.1, &b.2)));
    let types: Vec<_> = gone
        .iter()
        .map(|(change, ty, _)| (*change, &**ty))
        .collect();
    assert_eq!(types, [(DEL, "PsLink"), (DEL, "PsPlan"), (DEL, "PsRoom")]);
    root.batch_del_dyn(&[Arc::new(room("b", "bb")), Arc::new(room("c", "c"))])
        .unwrap();
    // Two rooms, two plans, a seat and a link.
    assert_eq!(count(&looks), 6);

    assert_eq!(*looks.seen_first.lock().unwrap(), Vec::<String>::new());
}

/// Two that write one row have the same order in memory and in the store.
#[test]
fn memory_has_the_writes_of_a_row_in_the_order_of_the_store() {
    let (root, looks) = server();
    root.set(&room("a", "a")).unwrap();
    looks.take();
    for round in 0..200_u64 {
        std::thread::scope(|scope| {
            for thread in 0..4_u64 {
                let root = &root;
                scope.spawn(move || {
                    let n = round * 10 + thread;
                    if thread == 0 {
                        root.apply_event(event(&seat("s", "a", n), MEventType::SET))
                            .unwrap();
                    } else {
                        root.batch_set(&[seat("s", "a", n), seat("other", "a", n)])
                            .unwrap();
                    }
                });
            }
        });
        let shown = looks.shown("PsSeat", "s").unwrap();
        assert_eq!(looks.last_of("s"), Some(shown));
    }
}

/// The first delete of a room makes the index of its seats, while others write
/// seats. None of those is missing in it.
#[test]
fn a_seat_that_is_written_during_the_first_delete_goes_with_its_room() {
    for round in 0..20 {
        let (root, _looks) = server();
        root.batch_set(&[room("a", "a"), room("b", "b")]).unwrap();
        let many: Vec<_> = (0..20_000)
            .map(|number| seat(&format!("b{number}"), "b", 1))
            .collect();
        root.batch_set(&many).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for number in 0..3_000 {
                    root.set(&seat(&format!("a{number}"), "a", 1)).unwrap();
                }
            });
            // The other one is at work when the index is made.
            let seats = root.registry.get("PsSeat").unwrap();
            while seats.snapshot().len() < 20_010 {
                std::thread::yield_now();
            }
            root.del(&room("b", "b")).unwrap();
        });
        root.del(&room("a", "a")).unwrap();
        let seats = root.registry.get("PsSeat").unwrap().snapshot();
        assert_eq!(seats.len(), 0, "round {round}");
    }
}

fn cursor(id: &str, x: i64) -> cursor::PsCursor {
    cursor::PsCursor {
        id: id.into(),
        room_id: "a".into(),
        seat_id: "s1".into(),
        x,
    }
}

/// Writes `cursors` behind a shared row, so they have their place and are on
/// their way to the partition until the batch around this ends.
fn send(root: &MykoServerContext, cursors: &[cursor::PsCursor]) {
    let shared: Arc<dyn AnyItem> = Arc::new(seat("s1", "a", 2));
    let rows = cursors
        .iter()
        .map(|row| -> Arc<dyn AnyItem> { Arc::new(row.clone()) });
    root.set_batch_any(std::iter::once(shared).chain(rows))
        .unwrap();
}

/// A room with a seat, and its partition.
fn opened(root: &MykoServerContext) -> MykoServerContext {
    root.set(&room("a", "a")).unwrap();
    root.set(&seat("s1", "a", 1)).unwrap();
    root.partition(&PartitionKey::new("a")).unwrap()
}

/// A later write came to memory first. The one that is passed over is stored
/// all the same, and a saga that acts on each write hears of it.
#[test]
fn a_saga_hears_of_a_write_that_a_later_one_passed_in_memory() {
    let nothing: [Arc<dyn AnyItem>; 0] = [];
    // One row and several take different paths.
    for ids in [&["u1"][..], &["u1", "u2"]] {
        let (sagas, events) = flume::unbounded();
        let (root, looks) = server_telling(Some(sagas));
        let partition = opened(&root);
        let of = |x| ids.iter().map(move |id| cursor(id, x)).collect::<Vec<_>>();
        hyphae::batch(|| {
            send(&root, &of(1));
            let later = of(2)
                .into_iter()
                .map(|row| -> Arc<dyn AnyItem> { Arc::new(row) });
            partition.replace_batch_any(later, nothing.clone()).unwrap();
        });
        partition.settle();
        let mut heard: Vec<_> = events
            .try_iter()
            .filter(|event| &*event.item_type == "PsCursor")
            .map(|event| {
                let id = event.item["id"].as_str().unwrap().to_owned();
                (id, event.item["x"].as_i64().unwrap())
            })
            .collect();
        heard.sort_unstable();
        let expected: Vec<_> = ids
            .iter()
            .flat_map(|id| [((*id).to_owned(), 1), ((*id).to_owned(), 2)])
            .collect();
        assert_eq!(heard, expected);
        for id in ids {
            assert_eq!(looks.shown("PsCursor", id).unwrap()["x"], 2, "{id}");
        }
    }
}

/// The write on its way is older than the removal, so there is no row that a
/// second removal could remove.
#[test]
fn a_row_on_its_way_that_was_removed_is_not_removed_again() {
    let (root, looks) = server();
    let partition = opened(&root);
    looks.take();
    hyphae::batch(|| {
        send(&root, &[cursor("u1", 1)]);
        partition.del_by_id("PsCursor", "u1").unwrap();
        partition.del_by_id("PsCursor", "u1").unwrap();
    });
    partition.settle();
    assert_eq!(looks.shown("PsCursor", "u1"), None);
    let got: Vec<_> = looks
        .take()
        .into_iter()
        .flatten()
        .filter(|(_, ty, _)| ty == "PsCursor")
        .map(|(change, _, _)| change)
        .collect();
    assert_eq!(got, [MEventType::SET, MEventType::DEL]);
}

/// The store has a row that this server could not load. A write replaces it,
/// and is removed before it came to memory. Then the row is nowhere.
#[test]
fn a_row_that_was_not_loaded_is_gone_when_the_write_over_it_is_removed_on_its_way() {
    let (root, _looks) = server();
    let mut load = root.load_log();
    load.leave("PsCursor", "u1", &NotLoaded::Undecodable("a text".into()));
    load.finish().unwrap();
    let partition = opened(&root);
    assert!(root.exists_unloaded("PsCursor", "u1"));
    hyphae::batch(|| {
        send(&root, &[cursor("u1", 1)]);
        partition.del_by_id("PsCursor", "u1").unwrap();
    });
    partition.settle();
    assert!(!root.exists_unloaded("PsCursor", "u1"));
}

/// The store keeps a row as it is and takes no write of it. Then none is on
/// its way to the partition, and there is nothing to remove.
#[test]
fn a_write_that_the_store_refuses_is_not_on_its_way() {
    let (root, looks) = server();
    let partition = opened(&root);
    *looks.refuses.lock().unwrap() = Some("u1".into());
    hyphae::batch(|| {
        let rows: [Arc<dyn AnyItem>; 2] = [Arc::new(seat("s1", "a", 2)), Arc::new(cursor("u1", 1))];
        let refused = root.set_batch_any(rows).unwrap_err();
        assert_eq!(refused.message, "kept as it is");
        looks.take();
        partition.del_by_id("PsCursor", "u1").unwrap();
    });
    partition.settle();
    assert_eq!(looks.shown("PsCursor", "u1"), None);
    assert_eq!(looks.take(), Vec::<Vec<_>>::new());
}
