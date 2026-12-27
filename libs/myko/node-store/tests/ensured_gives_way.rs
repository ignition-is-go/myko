//! The row that `ensure_for` makes when an undo brings a shared row back, beside
//! a write of the same row by somebody that is already under way. The write
//! stays.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/mod.rs"]
mod support;
#[path = "common/user.rs"]
mod user;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use myko::{
    command::CommandHandler as _,
    entities::undo::UndoTransaction,
    prelude::{EventPublishing as _, Eventable as _},
    server::{HistoryEntityKey, MykoServerContext, PartitionKey, PartitionSchema, PendingWrites},
    wire::QueryWindow,
};
use myko_node_store::NodeStore;
use myko_server::{DurableStore as _, MykoServer};

mod room {
    use myko::prelude::*;
    #[myko_item]
    pub struct GiveRoom {}
    impl myko::server::PartitionKeyField for GiveRoomId {
        fn partition_key(&self) -> Option<myko::server::PartitionKey> {
            self.0.partition_key()
        }
    }
}
mod kind {
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct GiveKind {}
}
mod setting {
    use super::{GiveKind, GiveKindId, GiveRoom, GiveRoomId};
    use myko::prelude::*;
    use std::sync::Arc;
    #[myko_item(undoable)]
    pub struct GiveSetting {
        #[belongs_to(GiveKind)]
        #[ensure_for(GiveKind)]
        pub kind_id: GiveKindId,
        #[myko_partition_key]
        #[belongs_to(GiveRoom)]
        #[ensure_for(GiveRoom)]
        pub room_id: GiveRoomId,
        #[serde(default)]
        pub value: super::Value,
        /// Filled in, in a clone, after the look whether the row is there.
        #[server_owned]
        pub kept_by: Arc<str>,
    }
}
use kind::*;
use room::*;
use setting::*;

type Stop = Mutex<Option<Box<dyn FnOnce() + Send>>>;
/// Runs when a value that nobody wrote is next cloned. That is after the look
/// whether the setting is there, and before the write that makes it.
static MADE: Stop = Mutex::new(None);
/// Runs when Bob's value is next serialized. That is within his write, before it
/// has its place in the log.
static WRITTEN: Stop = Mutex::new(None);

fn reach(stop: &Stop) {
    let run = stop.lock().unwrap().take();
    if let Some(run) = run {
        run();
    }
}

/// The value of a setting.
#[derive(Debug, Default, PartialEq, Eq, serde::Deserialize, myko::TS)]
pub struct Value(Option<i64>);
myko::impl_filterable_opaque!(Value);

impl Clone for Value {
    fn clone(&self) -> Self {
        if self.0.is_none() {
            reach(&MADE);
        }
        Self(self.0)
    }
}

impl serde::Serialize for Value {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        if self.0.is_some() {
            reach(&WRITTEN);
        }
        self.0.serialize(to)
    }
}

/// The hooks are shared.
static ALONE: Mutex<()> = Mutex::new(());

struct World {
    folder: std::path::PathBuf,
    store: Arc<NodeStore>,
    server: Arc<MykoServerContext>,
    red: Arc<MykoServerContext>,
}

impl World {
    fn new(name: &str) -> Self {
        let folder = support::folder(name);
        let store = Arc::new(NodeStore::open(&folder).unwrap());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        let schema = PartitionSchema::new().lifecycle::<GiveRoom>();
        let server = Arc::new(server.ctx().with_partitions(schema));
        server.set(&GiveRoom { id: "red".into() }).unwrap();
        server.settle();
        let red = Arc::new(server.partition(&PartitionKey::new("red")).unwrap());
        Self {
            folder,
            store,
            server,
            red,
        }
    }

    fn settings(&self) -> Vec<GiveSetting> {
        let settings = self
            .red
            .registry
            .get_or_create(GiveSetting::ENTITY_NAME_STATIC);
        let settings = settings.snapshot().into_iter();
        settings
            .filter_map(|(_, row)| row.as_any().downcast_ref::<GiveSetting>().cloned())
            .collect()
    }

    /// Makes the kind, removes it as Alice in "removes", and says what was made
    /// for it.
    fn make_and_remove(&self, kind: &GiveKind) -> GiveSetting {
        self.server.set(kind).unwrap();
        self.server.settle();
        let made = self.settings().pop().unwrap();
        let alice = user::command(&self.server, "alice", "removes");
        alice.emit_del(kind).unwrap();
        drop(alice);
        self.server.settle();
        self.store.flush().unwrap();
        assert!(self.settings().is_empty());
        made
    }

    /// The value of the setting in memory and in the log.
    fn values(&self, id: &GiveSettingId) -> [Option<i64>; 2] {
        self.server.settle();
        self.store.flush().unwrap();
        let found = self.settings().into_iter().find(|row| row.id == *id);
        let key = HistoryEntityKey::new(GiveSetting::ENTITY_NAME_STATIC, id.0.clone());
        let window = QueryWindow {
            offset: 0,
            limit: 1,
        };
        let history = self.store.history().unwrap();
        let latest = history.entity_history_page(&key, &window).unwrap();
        let latest = latest.events.into_iter().next().unwrap().event.item;
        [
            found.and_then(|row| row.value.0),
            latest.get("value").and_then(serde_json::Value::as_i64),
        ]
    }

    fn close(self) {
        drop(MADE.lock().unwrap().take());
        let Self {
            folder,
            store,
            server,
            red,
        } = self;
        server.settle();
        drop((server, red));
        store.close().unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

#[test]
fn what_is_made_for_a_shared_row_gives_way_to_a_write_under_way() {
    let _alone = ALONE.lock();
    let world = World::new("gives-way");
    let made = world.make_and_remove(&GiveKind { id: "heat".into() });
    let id = made.id.clone();

    let (writes, is_writing) = mpsc::channel();
    let (goes_on, may_go_on) = mpsc::channel::<()>();
    let (done, is_done) = mpsc::channel::<()>();
    *WRITTEN.lock().unwrap() = Some(Box::new(move || {
        writes.send(()).unwrap();
        // The setting may have to wait for this write. Then nobody tells him.
        drop(may_go_on.recv_timeout(Duration::from_millis(500)));
    }));
    let bob = user::command(&world.red, "bob", "writes");
    let bob = std::thread::spawn(move || {
        let value = Value(Some(1));
        let wrote = bob.emit_set(&GiveSetting { value, ..made });
        drop(done);
        wrote.map_err(|error| error.message)
    });
    is_writing.recv_timeout(Duration::from_secs(20)).unwrap();
    *MADE.lock().unwrap() = Some(Box::new(move || {
        drop(goes_on.send(()));
        drop(is_done.recv_timeout(Duration::from_millis(500)));
    }));
    let transaction_id = "removes".into();
    UndoTransaction { transaction_id }
        .execute(user::command(&world.server, "alice", "undoes"))
        .unwrap();
    bob.join().unwrap().unwrap();
    assert_eq!(world.values(&id), [Some(1); 2], "in memory and in the log");
    world.close();
}

#[test]
fn what_is_made_for_a_shared_row_gives_way_to_a_write_on_its_way() {
    let _alone = ALONE.lock();
    let world = World::new("gives-way-on-its-way");
    let kind = GiveKind { id: "heat".into() };
    let made = world.make_and_remove(&kind);
    let id = made.id.clone();

    // The room is busy with telling what was made for another kind.
    let (busy, is_busy) = mpsc::channel();
    let (free, is_free) = mpsc::channel::<()>();
    let (is_told, once) = (AtomicBool::new(false), Mutex::new(Some((busy, is_free))));
    let settings = world
        .red
        .registry
        .get_or_create(GiveSetting::ENTITY_NAME_STATIC);
    let telling = settings.subscribe_diffs(move |_| {
        // The first call is the one that says what is there now.
        let first = is_told.swap(true, Ordering::AcqRel);
        if let Some((busy, is_free)) = first.then(|| once.lock().unwrap().take()).flatten() {
            busy.send(()).unwrap();
            drop(is_free.recv_timeout(Duration::from_secs(5)));
        }
    });
    world.server.set(&GiveKind { id: "cool".into() }).unwrap();
    is_busy.recv_timeout(Duration::from_secs(20)).unwrap();
    world.server.set(&kind).unwrap();
    // Bob's write is in the log, and in the room once it is free.
    let bob = user::command(&world.red, "bob", "writes");
    let value = Value(Some(1));
    let theirs = GiveSetting { value, ..made };
    PendingWrites::capture(|| bob.emit_set(&theirs)).0.unwrap();
    drop(bob);
    free.send(()).unwrap();
    world.server.settle();
    drop((telling, settings));
    assert_eq!(world.values(&id), [Some(1); 2], "in memory and in the log");
    world.close();
}
