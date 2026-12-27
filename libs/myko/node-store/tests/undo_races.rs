//! An undo and a write of somebody else in the same moment, for each way in
//! which one row can depend on another. When both succeed, the other write came
//! after the undo. One that came before it is in its way.
//!
//! `UNDO_RACE_TRIES` says how often each race is run.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::cast_precision_loss,
    clippy::as_conversions
)]

#[path = "common/mod.rs"]
mod support;
use support::user;

use std::{
    path::PathBuf,
    sync::{Arc, Barrier, Mutex},
    time::{Duration, Instant},
};

use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::undo::UndoTransaction,
    prelude::{EventPublishing as _, Eventable},
    server::{
        HistoryEntityKey, HistoryReplayProvider, MykoServerContext, PartitionKey, PartitionSchema,
    },
    wire::{MEventType, QueryWindow},
};
use myko_node_store::NodeStore;
use myko_server::{DurableStore as _, MykoServer};

mod room {
    use myko::prelude::*;
    #[myko_item]
    pub struct RaceRoom {}
    impl myko::server::PartitionKeyField for RaceRoomId {
        fn partition_key(&self) -> Option<myko::server::PartitionKey> {
            self.0.partition_key()
        }
    }
}
mod owner {
    use myko::prelude::*;
    /// Shared, and what rows in rooms depend on.
    #[myko_item(undoable)]
    pub struct RaceOwner {
        #[serde(default)]
        pub room_id: Option<Arc<str>>,
    }
    use std::sync::Arc;
}
mod kind {
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct RaceKind {}
}
mod slot {
    use super::{RaceOwner, RaceOwnerId, RaceRoomId};
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct RaceSlot {
        #[myko_partition_key]
        pub room_id: RaceRoomId,
        #[belongs_to(RaceOwner)]
        pub owner_id: RaceOwnerId,
    }
}
mod setting {
    use super::{RaceKind, RaceKindId, RaceRoom, RaceRoomId};
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct RaceSetting {
        #[belongs_to(RaceKind)]
        #[ensure_for(RaceKind)]
        pub kind_id: RaceKindId,
        #[myko_partition_key]
        #[belongs_to(RaceRoom)]
        #[ensure_for(RaceRoom)]
        pub room_id: RaceRoomId,
        #[serde(default)]
        pub value: Option<i64>,
    }
}
mod item {
    use super::RaceRoomId;
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct RaceItem {
        #[myko_partition_key]
        pub room_id: RaceRoomId,
    }
}
mod case {
    use super::{RaceItemId, RaceRoomId};
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct RaceCase {
        #[myko_partition_key]
        pub room_id: RaceRoomId,
        #[owns_many(RaceItem)]
        pub items: Vec<RaceItemId>,
    }
}
mod pointer {
    use super::RaceRoomId;
    use myko::prelude::*;
    use std::sync::Arc;
    /// Names an owner, and is not deleted with it.
    #[myko_item(undoable)]
    pub struct RacePointer {
        #[myko_partition_key]
        pub room_id: RaceRoomId,
        pub target: Arc<str>,
    }
}
mod edge {
    use super::{RaceOwner, RaceOwnerId, RaceRoomId};
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct RaceEdge {
        #[myko_partition_key]
        pub room_id: RaceRoomId,
        pub from_id: RaceOwnerId,
        pub to_id: RaceOwnerId,
    }
    #[myko_edge]
    impl GraphEdge for RaceEdge {
        type Ends = Directed<ConcreteEndpoint<RaceOwner>, ConcreteEndpoint<RaceOwner>>;
        fn ends(&self) -> (RaceOwnerId, RaceOwnerId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
mod mark {
    use super::{RaceOwner, RaceOwnerId};
    use myko::prelude::*;
    /// It is in the room of its owner.
    #[myko_item(undoable)]
    pub struct RaceMark {
        #[belongs_to(RaceOwner)]
        pub owner_id: RaceOwnerId,
        pub text: String,
    }
}
mod folder {
    use super::RaceRoomId;
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct RaceFolder {
        #[myko_partition_key]
        pub room_id: RaceRoomId,
        pub name: String,
    }
}
mod sheet {
    use super::{RaceFolder, RaceFolderId, RaceRoomId};
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct RaceSheet {
        #[myko_partition_key]
        pub room_id: RaceRoomId,
        #[belongs_to(RaceFolder)]
        pub folder_id: RaceFolderId,
    }
}
use case::*;
use edge::*;
use folder::*;
use item::*;
use kind::*;
use mark::*;
use owner::*;
use pointer::*;
use room::*;
use setting::*;
use sheet::*;
use slot::*;

myko::submit! { myko::relationship::ReferenceRegistration {
    local_type: RacePointer::ENTITY_NAME_STATIC,
    extract_refs: |row| row.downcast_ref::<RacePointer>().map_or_else(Vec::new, |row| {
        vec![myko::graph::EntityRef::new(RaceOwner::ENTITY_NAME_STATIC, row.target.clone())]
    }),
} }

type Server = Arc<MykoServerContext>;
type Answer = Result<(), String>;

/// A server with the rooms "red" and "blue".
struct World {
    folder: PathBuf,
    store: Arc<NodeStore>,
    history: Arc<dyn HistoryReplayProvider>,
    server: Server,
}

impl World {
    fn new(name: &str) -> Self {
        let folder = support::folder(&format!("race-{name}"));
        let store = Arc::new(NodeStore::open(&folder).unwrap());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        let schema = PartitionSchema::new()
            .lifecycle::<RaceRoom>()
            .route::<RaceMark>(&[RaceOwner::ENTITY_NAME_STATIC], |root, mark| {
                let owner = root.entity_snapshot::<RaceOwner>(&mark.owner_id)?;
                Some(PartitionKey::new(owner.room_id.clone()?))
            });
        let server = Arc::new(server.ctx().with_partitions(schema));
        for room in ["red", "blue"] {
            server.set(&RaceRoom { id: room.into() }).unwrap();
        }
        server.settle();
        let history = store.history().unwrap();
        Self {
            folder,
            store,
            history,
            server,
        }
    }

    /// Where the first or last write of `kind` by `tx` is in the log.
    fn place(&self, tx: &str, kind: Option<&str>) -> Vec<i64> {
        let history = self.history.transaction_history(tx).unwrap();
        history
            .changes
            .iter()
            .filter(|change| kind.is_none_or(|kind| &*change.key.item_type == kind))
            .map(|change| change.last_id)
            .collect()
    }

    /// The value of a row that a start would find.
    fn stored(&self, kind: &'static str, id: &str) -> Option<serde_json::Value> {
        let window = QueryWindow {
            offset: 0,
            limit: 1,
        };
        let key = HistoryEntityKey::new(kind, id);
        let page = self.history.entity_history_page(&key, &window).unwrap();
        let latest = page.events.into_iter().next()?.event;
        (latest.change_type == MEventType::SET).then_some(latest.item)
    }

    /// The events of a row, the latest first.
    fn events(&self, kind: &'static str, id: &str) -> Vec<String> {
        let window = QueryWindow {
            offset: 0,
            limit: 20,
        };
        let key = HistoryEntityKey::new(kind, id);
        let page = self.history.entity_history_page(&key, &window).unwrap();
        page.events
            .iter()
            .map(|found| {
                let event = &found.event;
                format!(
                    "{} {} {:?} {}",
                    found.id, event.tx, event.change_type, event.item
                )
            })
            .collect()
    }

    fn close(self) {
        self.server.settle();
        drop((self.server, self.history));
        self.store.close().unwrap();
        std::fs::remove_dir_all(&self.folder).unwrap();
    }
}

fn set<T: Eventable + serde::Serialize + Clone>(context: &CommandContext, row: &T) -> Answer {
    context.emit_set(row).map_err(|error| error.message)
}

/// Sets `row` in one call with a shared one, so that it follows that one to its
/// room and is on its way for a while.
fn set_behind<T: Eventable + 'static>(server: &Server, n: usize, tx: &str, row: T) -> Answer {
    set_behind_as("bob", server, n, tx, row)
}

fn set_behind_as<T: Eventable + 'static>(
    who: &str,
    server: &Server,
    n: usize,
    tx: &str,
    row: T,
) -> Answer {
    let beside = RaceOwner {
        id: format!("beside{n}").into(),
        room_id: None,
    };
    let rows: [Arc<dyn myko::item::AnyItem>; 2] = [Arc::new(beside), Arc::new(row)];
    user::command(server, who, tx)
        .emit_set_any_batch(rows)
        .map_err(|error| error.message)
}

fn within(server: &Server, room: &str, user: &str, tx: &str) -> Result<CommandContext, String> {
    let room = server.partition(&PartitionKey::new(room));
    let room = Arc::new(room.ok_or("the room is not open")?);
    Ok(user::command(&room, user, tx))
}

fn row<T: Eventable + Clone>(server: &Server, room: &str, id: &str) -> Option<T> {
    let room = server.partition(&PartitionKey::new(room))?;
    let row = room.registry.get(T::ENTITY_NAME_STATIC)?;
    let row = row.get_value(&Arc::from(id))?;
    row.as_any().downcast_ref::<T>().cloned()
}

/// One kind of dependence.
struct Race {
    name: &'static str,
    /// What Alice does in "a<n>", and then undoes.
    first: fn(&World, usize),
    /// What Bob does meanwhile, in the transaction that he is given.
    meanwhile: fn(&Server, usize, &str) -> Answer,
    /// The type of the write of Bob that the undo depends on.
    kind: &'static str,
    /// What is wrong once both are done and Bob's write succeeded.
    after: fn(&World, usize) -> Option<String>,
    /// Whether a write of Bob that comes first refuses the undo.
    refuses: bool,
}

impl Race {
    fn run(self) {
        let tries = std::env::var("UNDO_RACE_TRIES").map_or(150, |tries| tries.parse().unwrap());
        let world = World::new(self.name);
        let (mut undone, mut refused, mut wrote, mut wrong) = (0, 0, 0, Vec::new());
        let mut length = Duration::from_millis(1);
        for n in 0..tries {
            (self.first)(&world, n);
            world.server.settle();
            let (barrier, server) = (Arc::new(Barrier::new(2)), world.server.clone());
            let (theirs, meanwhile) = (barrier.clone(), self.meanwhile);
            // Now one is first, and now the other. An undo waits for the disk,
            // so how long it takes says when Bob can come between.
            let delay = length.mul_f64((n as f64 * 0.618_034).fract() * 1.2);
            let bob = std::thread::spawn(move || {
                theirs.wait();
                let began = Instant::now();
                while began.elapsed() < delay {
                    std::hint::spin_loop();
                }
                meanwhile(&server, n, &format!("b{n}"))
            });
            barrier.wait();
            let began = Instant::now();
            let transaction_id = format!("a{n}");
            let undo = UndoTransaction { transaction_id }.execute(user::command(
                &world.server,
                "alice",
                &format!("u{n}"),
            ));
            length = (length * 7 + began.elapsed()) / 8;
            world.server.settle();
            let bob = bob.join().unwrap();
            world.server.settle();
            world.store.flush().unwrap();
            match &undo {
                Ok(_) => undone += 1,
                Err(_) => refused += 1,
            }
            if bob.is_err() {
                continue;
            }
            wrote += 1;
            if undo.is_ok() && self.refuses {
                let theirs = world.place(&format!("b{n}"), Some(self.kind));
                let ours = world.place(&format!("u{n}"), None);
                if theirs.iter().max() < ours.iter().min() {
                    wrong.push(format!(
                        "{n}: Bob wrote at {theirs:?}, the undo at {ours:?}"
                    ));
                }
            }
            wrong.extend((self.after)(&world, n).map(|why| format!("{n}: {why}")));
        }
        println!(
            "{}: {tries} tries, {undone} undone, {refused} refused, {wrote} writes of Bob, {} wrong",
            self.name,
            wrong.len()
        );
        assert!(
            wrong.is_empty(),
            "{} wrong: {:?}",
            wrong.len(),
            wrong.first()
        );
        assert!(undone > 0, "nothing was undone");
        assert!(wrote > 0, "Bob wrote nothing");
        assert!(refused > 0 || !self.refuses, "nothing was refused");
        world.close();
    }
}

const fn nothing(_: &World, _: usize) -> Option<String> {
    None
}

fn new_owner(world: &World, n: usize) {
    let row = RaceOwner {
        id: format!("o{n}").into(),
        room_id: Some("red".into()),
    };
    set(
        &user::command(&world.server, "alice", &format!("a{n}")),
        &row,
    )
    .unwrap();
}

fn new_kind(world: &World, n: usize) {
    let id = format!("k{n}").into();
    let alice = user::command(&world.server, "alice", &format!("a{n}"));
    set(&alice, &RaceKind { id }).unwrap();
}

fn slot(n: usize, room: &str) -> RaceSlot {
    RaceSlot {
        id: format!("s{n}").into(),
        room_id: room.into(),
        owner_id: format!("o{n}").into(),
    }
}

/// What `ensure_for` made for the kind of this try.
fn setting(server: &Server, n: usize) -> Option<RaceSetting> {
    let room = server.partition(&PartitionKey::new("red"))?;
    let rows = room
        .registry
        .get(RaceSetting::ENTITY_NAME_STATIC)?
        .snapshot();
    rows.into_iter()
        .filter_map(|(_, row)| row.as_any().downcast_ref::<RaceSetting>().cloned())
        .find(|row| *row.kind_id.0 == *format!("k{n}"))
}

#[test]
fn a_row_that_belongs_to_a_shared_one() {
    Race {
        name: "belongs-to",
        first: new_owner,
        meanwhile: |server, n, tx| set(&within(server, "red", "bob", tx)?, &slot(n, "red")),
        kind: RaceSlot::ENTITY_NAME_STATIC,
        after: nothing,
        refuses: true,
    }
    .run();
}

#[test]
fn a_row_that_is_ensured_for_a_shared_one() {
    Race {
        name: "ensure-for",
        first: new_kind,
        meanwhile: |server, n, tx| {
            let value = Some(1);
            let row = setting(server, n).ok_or("it is gone")?;
            set(
                &within(server, "red", "bob", tx)?,
                &RaceSetting { value, ..row },
            )
        },
        kind: RaceSetting::ENTITY_NAME_STATIC,
        after: nothing,
        refuses: true,
    }
    .run();
}

#[test]
fn a_row_that_another_in_its_room_owns() {
    Race {
        name: "owns-many",
        first: |world, n| {
            let row = RaceCase {
                id: format!("c{n}").into(),
                room_id: "red".into(),
                items: vec![format!("i{n}").into()],
            };
            let alice = within(&world.server, "red", "alice", &format!("a{n}")).unwrap();
            set(&alice, &row).unwrap();
        },
        meanwhile: |server, n, tx| {
            let id = format!("i{n}").into();
            let room_id = "red".into();
            set(
                &within(server, "red", "bob", tx)?,
                &RaceItem { room_id, id },
            )
        },
        kind: RaceItem::ENTITY_NAME_STATIC,
        after: nothing,
        refuses: true,
    }
    .run();
}

#[test]
fn a_row_that_names_a_shared_one() {
    Race {
        name: "references",
        first: new_owner,
        meanwhile: |server, n, tx| {
            let row = RacePointer {
                id: format!("p{n}").into(),
                room_id: "red".into(),
                target: format!("o{n}").into(),
            };
            set(&within(server, "red", "bob", tx)?, &row)
        },
        kind: RacePointer::ENTITY_NAME_STATIC,
        after: nothing,
        refuses: true,
    }
    .run();
}

#[test]
fn an_edge_that_ends_at_a_shared_row() {
    Race {
        name: "edge",
        first: new_owner,
        meanwhile: |server, n, tx| {
            let owner: RaceOwnerId = format!("o{n}").into();
            let row = RaceEdge {
                id: format!("e{n}").into(),
                room_id: "red".into(),
                from_id: owner.clone(),
                to_id: owner,
            };
            set(&within(server, "red", "bob", tx)?, &row)
        },
        kind: RaceEdge::ENTITY_NAME_STATIC,
        after: nothing,
        refuses: true,
    }
    .run();
}

fn new_mark(server: &Server, n: usize, tx: &str) -> Answer {
    let row = RaceMark {
        id: format!("m{n}").into(),
        owner_id: format!("o{n}").into(),
        text: "bob".into(),
    };
    set(&user::command(server, "bob", tx), &row)
}

#[test]
fn a_row_that_is_where_a_shared_one_says() {
    Race {
        name: "route",
        first: new_owner,
        meanwhile: new_mark,
        kind: RaceMark::ENTITY_NAME_STATIC,
        after: nothing,
        refuses: true,
    }
    .run();
}

#[test]
fn a_row_in_a_room_that_opens_meanwhile() {
    Race {
        name: "opens",
        first: |world, n| {
            if let Some(last) = n.checked_sub(1) {
                let id = format!("g{last}").into();
                world.server.del(&RaceRoom { id }).unwrap();
            }
            new_owner(world, n);
        },
        meanwhile: |server, n, tx| {
            let room = format!("g{n}");
            let id = room.as_str().into();
            set(
                &user::command(server, "bob", &format!("{tx}-room")),
                &RaceRoom { id },
            )?;
            set(&within(server, &room, "bob", tx)?, &slot(n, &room))
        },
        kind: RaceSlot::ENTITY_NAME_STATIC,
        after: nothing,
        refuses: true,
    }
    .run();
}

#[test]
fn a_row_of_another_room() {
    Race {
        name: "rooms",
        first: |world, n| {
            let row = RaceFolder {
                id: format!("f{n}").into(),
                room_id: "red".into(),
                name: String::new(),
            };
            let alice = within(&world.server, "red", "alice", &format!("a{n}")).unwrap();
            set(&alice, &row).unwrap();
        },
        meanwhile: |server, n, tx| {
            let row = RaceSheet {
                id: format!("h{n}").into(),
                room_id: "blue".into(),
                folder_id: format!("f{n}").into(),
            };
            set(&within(server, "blue", "bob", tx)?, &row)
        },
        kind: RaceSheet::ENTITY_NAME_STATIC,
        after: nothing,
        refuses: true,
    }
    .run();
}

fn named(n: usize, room: &str, name: &str) -> RaceFolder {
    RaceFolder {
        id: format!("f{n}").into(),
        room_id: room.into(),
        name: name.into(),
    }
}

/// Alice changes a row from "old" to "new".
fn renamed(world: &World, n: usize) {
    world.server.set(&named(n, "red", "old")).unwrap();
    let alice = within(&world.server, "red", "alice", &format!("a{n}")).unwrap();
    set(&alice, &named(n, "red", "new")).unwrap();
}

/// What is wrong when Bob's value is not in the room or not in the log.
fn lacks_bobs(world: &World, n: usize, room: &str) -> Option<String> {
    let id = format!("f{n}");
    let shown = row::<RaceFolder>(&world.server, room, &id).map(|found| found.name);
    let kept = world.stored(RaceFolder::ENTITY_NAME_STATIC, &id);
    let is_kept = kept
        .as_ref()
        .is_some_and(|kept| kept["name"] == "bob" && kept["roomId"] == room);
    (shown.as_deref() != Some("bob") || !is_kept)
        .then(|| format!("{room} shows {shown:?} and the log has {kept:?}"))
}

#[test]
fn a_row_that_both_change() {
    Race {
        name: "same-row",
        first: renamed,
        meanwhile: |server, n, tx| set(&within(server, "red", "bob", tx)?, &named(n, "red", "bob")),
        kind: RaceFolder::ENTITY_NAME_STATIC,
        after: |world, n| lacks_bobs(world, n, "red"),
        refuses: true,
    }
    .run();
}

#[test]
fn a_row_that_moves_to_another_room() {
    Race {
        name: "moves",
        first: renamed,
        meanwhile: |server, n, tx| {
            set(
                &within(server, "blue", "bob", tx)?,
                &named(n, "blue", "bob"),
            )
        },
        kind: RaceFolder::ENTITY_NAME_STATIC,
        after: |world, n| lacks_bobs(world, n, "blue"),
        refuses: true,
    }
    .run();
}

/// The undo takes the row out of the room that Bob writes it in.
#[test]
fn a_row_that_the_undo_moves_back() {
    Race {
        name: "moves-back",
        first: |world, n| {
            world.server.set(&named(n, "red", "old")).unwrap();
            let alice = within(&world.server, "blue", "alice", &format!("a{n}")).unwrap();
            set(&alice, &named(n, "blue", "new")).unwrap();
        },
        meanwhile: |server, n, tx| {
            set(
                &within(server, "blue", "bob", tx)?,
                &named(n, "blue", "bob"),
            )
        },
        kind: RaceFolder::ENTITY_NAME_STATIC,
        after: |world, n| lacks_bobs(world, n, "blue"),
        refuses: true,
    }
    .run();
}

/// Alice takes a move back while it is on its way to the other room. The undo
/// finds the row there, whether or not that room shows it yet.
#[test]
fn a_move_that_is_on_its_way_is_taken_back() {
    let tries = std::env::var("UNDO_RACE_TRIES").map_or(150, |tries| tries.parse().unwrap());
    let world = World::new("own-move");
    let mut wrong = Vec::new();
    for n in 0..tries {
        world.server.set(&named(n, "red", "old")).unwrap();
        world.server.settle();
        let transaction_id = format!("a{n}");
        let moved = named(n, "blue", "new");
        set_behind_as("alice", &world.server, n, &transaction_id, moved).unwrap();
        let undo = user::command(&world.server, "alice", &format!("u{n}"));
        let undone = UndoTransaction { transaction_id }.execute(undo).unwrap();
        assert_eq!(undone.events_applied, 2);
        world.server.settle();
        let id = format!("f{n}");
        let [red, blue] = ["red", "blue"].map(|room| {
            let found = row::<RaceFolder>(&world.server, room, &id);
            found.map(|found| found.name)
        });
        if red.as_deref() != Some("old") || blue.is_some() {
            wrong.push((n, red, blue));
        }
    }
    println!("own-move: {tries} tries, {} wrong", wrong.len());
    assert!(
        wrong.is_empty(),
        "{} wrong: {:?}",
        wrong.len(),
        wrong.first()
    );
    world.close();
}

#[test]
fn a_row_that_both_change_behind_a_shared_one() {
    Race {
        name: "same-row-behind",
        first: renamed,
        meanwhile: |server, n, tx| set_behind(server, n, tx, named(n, "red", "bob")),
        kind: RaceFolder::ENTITY_NAME_STATIC,
        after: |world, n| lacks_bobs(world, n, "red"),
        refuses: true,
    }
    .run();
}

#[test]
fn a_row_that_moves_to_another_room_behind_a_shared_one() {
    Race {
        name: "moves-behind",
        first: renamed,
        meanwhile: |server, n, tx| set_behind(server, n, tx, named(n, "blue", "bob")),
        kind: RaceFolder::ENTITY_NAME_STATIC,
        after: |world, n| lacks_bobs(world, n, "blue"),
        refuses: true,
    }
    .run();
}

#[test]
fn a_row_that_belongs_to_a_shared_one_behind_another() {
    Race {
        name: "belongs-to-behind",
        first: new_owner,
        meanwhile: |server, n, tx| set_behind(server, n, tx, slot(n, "red")),
        kind: RaceSlot::ENTITY_NAME_STATIC,
        after: nothing,
        refuses: true,
    }
    .run();
}

/// The undo makes again what is ensured for the kind, and Bob writes it too.
#[test]
fn a_shared_row_that_comes_back_while_its_room_writes() {
    /// The setting as it was. The next one has its id.
    static MADE: Mutex<Option<RaceSetting>> = Mutex::new(None);
    Race {
        name: "restores",
        first: |world, n| {
            let id: RaceKindId = format!("k{n}").into();
            world.server.set(&RaceKind { id: id.clone() }).unwrap();
            world.server.settle();
            *MADE.lock().unwrap() = setting(&world.server, n);
            let alice = user::command(&world.server, "alice", &format!("a{n}"));
            alice.emit_del(&RaceKind { id }).unwrap();
        },
        meanwhile: |server, _, tx| {
            let row = MADE.lock().unwrap().clone().ok_or("it was never made")?;
            let value = Some(1);
            set(
                &within(server, "red", "bob", tx)?,
                &RaceSetting { value, ..row },
            )
        },
        kind: RaceSetting::ENTITY_NAME_STATIC,
        after: |world, n| {
            let Some(row) = setting(&world.server, n) else {
                return Some("Bob's row is gone".into());
            };
            let stored = world.stored(RaceSetting::ENTITY_NAME_STATIC, &row.id.0);
            let stored = stored.as_ref().and_then(|row| row.get("value")?.as_i64());
            (row.value != Some(1) || stored != Some(1)).then(|| {
                let value = row.value;
                let all = world.events(RaceSetting::ENTITY_NAME_STATIC, &row.id.0);
                format!("Bob's value is {value:?} in memory and {stored:?} in the log: {all:#?}")
            })
        },
        refuses: false,
    }
    .run();
}

/// The undo changes where the marks of an owner go, and Bob writes one.
#[test]
fn a_shared_row_that_changes_while_a_row_is_routed_by_it() {
    fn owner(n: usize, room: &str) -> RaceOwner {
        RaceOwner {
            id: format!("o{n}").into(),
            room_id: Some(room.into()),
        }
    }
    Race {
        name: "reroutes",
        first: |world, n| {
            world.server.set(&owner(n, "red")).unwrap();
            let alice = user::command(&world.server, "alice", &format!("a{n}"));
            set(&alice, &owner(n, "blue")).unwrap();
        },
        meanwhile: new_mark,
        kind: RaceMark::ENTITY_NAME_STATIC,
        after: |world, n| {
            let id = format!("m{n}");
            let found: Vec<_> = ["red", "blue"]
                .into_iter()
                .filter(|room| row::<RaceMark>(&world.server, room, &id).is_some())
                .collect();
            (found.len() != 1).then(|| format!("Bob's mark is in {found:?}"))
        },
        refuses: false,
    }
    .run();
}
