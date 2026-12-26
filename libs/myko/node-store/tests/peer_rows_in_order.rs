//! Rows of peers beside local commands on the store of a node.
//!
//! Nothing in the store says yet which rows wait in it. [`Watched`] stands for
//! that. It notes a row when the store took the write, and forgets it when the
//! store says that the command is on the disk.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use common::{
    edited::EditedRow,
    faults::Draws,
    held::{Control, LIMIT, Release, open, open_again, spawn},
    note::StoreNote,
    tag::StoreTag,
    user::command,
};
use line::Line;
use myko::{
    command::CommandHandler as _,
    core::capability::EventPublishing as _,
    entities::undo::{UndoLastTransaction, UndoPreviewInput},
    identity::UserId,
    item::AnyItem,
    prelude::{Eventable, ToValue as _},
    server::{
        EventRecord, GroupedWrite, HistoryReplayProvider, LogLoad, MykoServerContext, Operation,
        OperationId, PersistError, PersistHealth, Persister, StoresOperations, Unstored,
    },
    wire::{MEvent, MEventType},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore, MykoServer};
use uuid::Uuid;

mod line {
    use myko::{graph::ConcreteEndpoint, prelude::*};

    use super::common::tag::{StoreTag, StoreTagId};

    /// An edge, so a write of it takes the lock of the graph too.
    #[myko_item]
    pub struct Line {
        pub one: StoreTagId,
        pub other: StoreTagId,
        pub label: String,
    }

    #[myko_edge]
    impl GraphEdge for Line {
        type Ends = Directed<ConcreteEndpoint<StoreTag>, ConcreteEndpoint<StoreTag>>;

        fn ends(&self) -> (StoreTagId, StoreTagId) {
            (self.one.clone(), self.other.clone())
        }
    }
}

/// How long a test waits to be sure something did not happen.
const QUIET: Duration = Duration::from_millis(300);
/// How long the race runs, in seconds.
const SECONDS_ENV: &str = "MYKO_NODE_STORE_PEER_ROWS_SECONDS";

type Row = (String, String);

#[derive(Default)]
struct Notes {
    /// The command that wrote each row last, while that is not stored.
    waiting: HashMap<Row, Option<OperationId>>,
    /// The last value of each row that the store took.
    last: HashMap<Row, Option<serde_json::Value>>,
}

struct Watched {
    inner: Arc<dyn Persister>,
    notes: Arc<Mutex<Notes>>,
}

impl Persister for Watched {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        Err(PersistError {
            entity_type: event.item_type.to_string().into(),
            message: "a write came without the ones it was made with".into(),
        })
    }

    fn persist_record(&self, record: EventRecord) -> Result<(), PersistError> {
        self.persist(record.event)
    }

    fn persist_record_with_preview(
        &self,
        record: EventRecord,
        _preview: Option<Arc<UndoPreviewInput>>,
    ) -> Result<(), PersistError> {
        self.persist(record.event)
    }

    fn persist_batch(&self, writes: Vec<GroupedWrite>) -> Result<(), PersistError> {
        let events: Vec<_> = writes
            .iter()
            .map(|write| write.record.event.clone())
            .collect();
        // Held, so that the notes have the order of the store.
        let mut notes = self.notes.lock().unwrap();
        self.inner.persist_batch(writes)?;
        for event in events {
            let id = event.item["id"].as_str().unwrap().to_owned();
            let row = (event.item_type.to_string(), id);
            let by = Operation::current().map(|operation| operation.id());
            notes.waiting.insert(row.clone(), by);
            let value = (event.change_type == MEventType::SET).then_some(event.item);
            notes.last.insert(row, value);
        }
        drop(notes);
        Ok(())
    }

    fn wants_undo_preview(&self) -> bool {
        self.inner.wants_undo_preview()
    }

    fn supports_provenance(&self) -> bool {
        self.inner.supports_provenance()
    }

    fn history_identity(&self) -> Option<String> {
        self.inner.history_identity()
    }

    fn complete_transaction(&self, tx: &str, user: &UserId) -> Result<(), String> {
        self.inner.complete_transaction(tx, user)
    }

    fn flush(&self) -> Result<(), String> {
        self.inner.flush()
    }

    fn begin_whole(&self) {
        self.inner.begin_whole();
    }

    fn end_whole(&self, finished: Option<(&str, &UserId)>) -> Result<(), String> {
        self.inner.end_whole(finished)
    }

    fn operations(&self) -> Option<Arc<dyn StoresOperations>> {
        self.inner.operations()
    }

    fn closed(&self) -> bool {
        self.inner.closed()
    }

    fn health(&self) -> Arc<PersistHealth> {
        self.inner.health()
    }
}

struct WatchedStore(Arc<NodeStore>, Arc<Watched>);

impl DurableStore for WatchedStore {
    fn persister(&self) -> Arc<dyn Persister> {
        Arc::<Watched>::clone(&self.1)
    }

    fn host_id(&self) -> Uuid {
        self.0.host_id()
    }

    fn load(&self, load: &mut LogLoad) -> Result<(), String> {
        self.0.load(load)
    }

    fn history(&self) -> Option<Arc<dyn HistoryReplayProvider>> {
        self.0.history()
    }
}

/// A server on a store of a node, which also shows rows of peers.
#[derive(Clone)]
struct Life {
    store: Arc<NodeStore>,
    notes: Arc<Mutex<Notes>>,
    server: Arc<MykoServerContext>,
}

impl Life {
    fn on(store: Arc<NodeStore>) -> Self {
        let notes = Arc::new(Mutex::new(Notes::default()));
        let watched = Watched {
            inner: store.persister(),
            notes: Arc::clone(&notes),
        };
        let watched = Arc::new(WatchedStore(Arc::clone(&store), Arc::new(watched)));
        let server = MykoServer::builder().with_store(watched).build();
        server.load_store().unwrap();
        let server = Arc::new(server.ctx());
        drop(server.peer_rows());
        Self {
            store,
            notes,
            server,
        }
    }

    /// Whether a local write of a row waits, which is what `newer_here` asks.
    fn waits(&self, ty: &str, id: &str) -> bool {
        let row = (ty.to_owned(), id.to_owned());
        self.notes.lock().unwrap().waiting.contains_key(&row)
    }

    /// Shows `rows`, as the node that has them would. Returns how many were
    /// shown and how many were passed over.
    fn show(&self, rows: &[MEvent]) -> (usize, usize) {
        let peers = self.server.peer_rows();
        let shown = peers.show(rows, |ty, id| self.waits(ty, id)).unwrap();
        (shown.shown, shown.passed_over.len())
    }

    /// As [`Self::show`], on a thread, so that a test ends when it waits.
    fn show_soon(&self, rows: Vec<MEvent>) -> (usize, usize) {
        let life = self.clone();
        let shown = spawn(move || life.show(&rows));
        shown
            .recv_timeout(LIMIT)
            .expect("a row of a peer waited for the disk")
    }

    /// Runs `work` as a command, and notes when it is stored.
    fn run<T>(&self, work: impl FnOnce() -> T) -> (T, flume::Receiver<bool>) {
        let ((done, id), unstored): (_, Unstored) = self.server.operate(|| {
            let id = Operation::current().unwrap().id();
            (work(), id)
        });
        let notes = Arc::clone(&self.notes);
        let (told, answer) = flume::bounded(1);
        unstored.when_stored(move |stored| {
            if stored.is_ok() {
                let mut notes = notes.lock().unwrap();
                notes.waiting.retain(|_, by| *by != Some(id));
            }
            let _sent = told.send(stored.is_ok());
        });
        (done, answer)
    }

    fn put(&self, id: &str, title: &str) -> flume::Receiver<bool> {
        self.run(|| self.server.set(&note(id, title)).unwrap()).1
    }

    fn title(&self, id: &str) -> Option<String> {
        let row = self.server.entity_snapshot::<StoreNote>(&id.into())?;
        Some(row.title.clone())
    }
}

fn note(id: &str, title: &str) -> StoreNote {
    StoreNote {
        id: id.into(),
        title: title.into(),
        body: String::new(),
        rank: 1,
    }
}

/// A row as another node wrote it.
fn from_peer<T: Eventable + AnyItem>(row: &T) -> MEvent {
    MEvent::set_from_value(T::ENTITY_NAME_STATIC, row.to_value(), "another-node")
}

fn removed_by_peer(ty: &str, id: &str) -> MEvent {
    let row = serde_json::json!({ "id": id });
    let mut event = MEvent::set_from_value(ty, row, "another-node");
    event.change_type = MEventType::DEL;
    event
}

/// The disk hangs. The store took the write, so it can say that the row has a
/// newer value here, and a peer's row does not go over it. Other rows of peers
/// are shown meanwhile. Nothing of a peer is written or waits.
#[test]
fn a_local_write_that_is_not_on_the_disk_yet_is_newer_than_a_peer_row() {
    let (store, control, path) = open("peer-rows-newer", StoreOptions::default());
    let life = Life::on(store);
    assert_eq!(life.put("a", "start").recv_timeout(LIMIT), Ok(true));
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);
    let stored = life.put("a", "local");
    control.until_holds(1);

    let before = life.store.status();
    assert_eq!(before.pending, 1);
    let rows = ["a", "b"].map(|id| from_peer(&note(id, "peer")));
    assert_eq!(life.show_soon(rows.to_vec()), (1, 1));
    assert_eq!(life.title("a").as_deref(), Some("local"));
    assert_eq!(life.title("b").as_deref(), Some("peer"));
    let gone = vec![removed_by_peer("StoreNote", "a")];
    assert_eq!(life.show_soon(gone), (0, 1));
    assert_eq!(life.title("a").as_deref(), Some("local"));
    assert_eq!(life.store.status(), before, "a row of a peer took a place");
    assert!(stored.try_recv().is_err());

    drop(release);
    assert_eq!(stored.recv_timeout(LIMIT), Ok(true));
    assert_eq!(life.show_soon(rows.to_vec()), (1, 0));
    assert_eq!(life.title("a").as_deref(), Some("peer"));
    life.store.flush().unwrap();
    assert_eq!(control.ids(), ["a", "a"], "a row of a peer was written");
    drop(life.server);
    common::held::close(life.store, &path);
}

/// Everybody sees a peer's row, and what a command made of it, before that is
/// stored. The answer to the command waits. A kill before that takes back what
/// the command wrote.
#[test]
fn a_command_that_read_a_peer_row_is_seen_at_once_and_answered_when_it_is_stored() {
    let (store, control, path) = open("peer-rows-seen", StoreOptions::default());
    let life = Life::on(store);
    assert_eq!(life.put("a", "start").recv_timeout(LIMIT), Ok(true));
    let release = Release(Arc::clone(&control));
    control.set(|disk| disk.hold = true);

    let rows = vec![from_peer(&note("p", "peer"))];
    assert_eq!(life.show_soon(rows), (1, 0));
    // One who only read it has an answer, although the disk hangs.
    let (title, read) = life.run(|| life.title("p"));
    assert_eq!(title.as_deref(), Some("peer"));
    assert_eq!(read.recv_timeout(LIMIT), Ok(true));

    let ((), stored) = life.run(|| {
        let title = life.title("p").unwrap();
        life.server.set(&note("w", &format!("of {title}"))).unwrap();
    });
    control.until_holds(1);
    assert_eq!(life.title("w").as_deref(), Some("of peer"));
    assert!(stored.recv_timeout(QUIET).is_err(), "it was answered early");
    let killed = control.records();

    drop(release);
    assert_eq!(stored.recv_timeout(LIMIT), Ok(true));
    end(life, &path);
    assert_eq!(control.ids(), ["a", "w"]);

    // The disk as a kill at that moment left it.
    let control = Arc::new(Control::default());
    control.put_journal(killed);
    let life = Life::on(open_again(&control, &path, StoreOptions::default()));
    assert_eq!(life.title("w"), None);
    drop(life.server);
    common::held::close(life.store, &path);
}

/// Closes the store, and keeps its folder.
fn end(life: Life, path: &Path) {
    drop(life.server);
    life.store.close().unwrap();
    drop(life.store);
    assert!(path.exists());
}

fn tag(id: &str, label: &str) -> StoreTag {
    StoreTag {
        id: id.into(),
        label: label.into(),
    }
}

fn line(n: u64, label: &str) -> Line {
    Line {
        id: format!("l{n}").as_str().into(),
        one: Arc::<str>::from(format!("t{n}")).into(),
        other: Arc::<str>::from(format!("t{}", (n + 1) % ROWS)).into(),
        label: label.into(),
    }
}

/// Few, so that everybody meets.
const ROWS: u64 = 6;

/// A line needs both of its ends, and only what is there can be removed. So
/// the graph refuses some, and nothing of them is written.
fn made(result: Result<(), PersistError>) {
    if let Err(error) = result {
        let refused = error.message.starts_with("graph mutation rejected");
        assert!(refused, "{error}");
    }
}

/// One local command, on rows that others write too.
fn write(life: &Life, draws: &Draws, thread: u64, step: u64) {
    let server = &life.server;
    let value = format!("local {thread} {step}");
    let n = || draws.below(ROWS);
    let (one, two) = (format!("n{}", n()), format!("n{}", n()));
    let ((), _stored) = life.run(|| {
        made(match draws.below(10) {
            0 | 1 => server.set(&note(&one, &value)),
            2 => server.batch_set_dyn(&[
                Arc::new(tag(&format!("t{}", n()), &value)),
                Arc::new(note(&one, &value)),
                Arc::new(line(n(), &value)),
            ]),
            3 => {
                let sets: [Arc<dyn AnyItem>; 2] =
                    [Arc::new(note(&one, &value)), Arc::new(line(n(), &value))];
                let gone: Vec<Arc<dyn AnyItem>> = if one == two {
                    Vec::new()
                } else {
                    vec![Arc::new(note(&two, ""))]
                };
                server.replace_batch_any(sets, gone).map(drop)
            }
            4 => server.del(&note(&one, "")),
            5 => server.del_by_id("StoreNote", &one),
            6 => server.set(&line(n(), &value)),
            // Its lines go with it.
            7 => server.del(&tag(&format!("t{}", n()), "")),
            8 => {
                let ctx = command(server, "ann", &Uuid::new_v4().to_string());
                let id = format!("e{}", n()).as_str().into();
                let value = i64::try_from(step).unwrap();
                ctx.emit_set(&EditedRow { value, id }).unwrap();
                Ok(())
            }
            _ => Ok(()),
        });
    });
    if draws.below(40) == 0 {
        // It holds everybody out while it writes. It is refused when somebody
        // wrote the row since, or when the other thread has work under way.
        let ctx = command(server, "ann", &Uuid::new_v4().to_string());
        drop(UndoLastTransaction {}.execute(ctx));
    }
}

/// One set of rows of a peer.
fn show(life: &Life, draws: &Draws, step: u64) -> (usize, usize) {
    let value = format!("peer {step}");
    let mut rows = Vec::new();
    for _ in 0..=draws.below(4) {
        let n = draws.below(ROWS);
        rows.push(match draws.below(7) {
            0 | 1 => from_peer(&note(&format!("n{n}"), &value)),
            2 => from_peer(&tag(&format!("t{n}"), &value)),
            3 => from_peer(&line(n, &value)),
            4 => removed_by_peer("StoreNote", &format!("n{n}")),
            5 => removed_by_peer("Line", &format!("l{n}")),
            _ => {
                let id = format!("e{n}").as_str().into();
                from_peer(&EditedRow { id, value: -1 })
            }
        });
    }
    life.show(&rows)
}

/// Says whether a row holds what a peer wrote.
fn is_of_peer(value: &serde_json::Value) -> bool {
    let of_peer = |field: &str| {
        let text = value.get(field).and_then(serde_json::Value::as_str);
        text.is_some_and(|text| text.starts_with("peer"))
    };
    of_peer("title") || of_peer("label") || value.get("value") == Some(&(-1).into())
}

/// Two threads run local commands and two show rows of peers, on the same few
/// rows and a real disk. It ends in time, so nobody waits for one who waits
/// for him. Memory never has a local value that is not the last one, and the
/// disk has the last local value of each row and nothing of a peer.
#[test]
fn local_commands_and_peer_rows_end_in_time_and_in_one_order() {
    let seconds = std::env::var(SECONDS_ENV).map_or(3, |set| set.parse().unwrap());
    let folder = common::folder("peer-rows-race");
    let life = Life::on(Arc::new(NodeStore::open(&folder).unwrap()));
    let over = Arc::new(AtomicBool::new(false));
    let [writes, shows, passes] = [(); 3].map(|()| Arc::new(AtomicU64::new(0)));
    let mut threads = Vec::new();
    for thread in 0..4_u64 {
        let (life, over) = (life.clone(), Arc::clone(&over));
        let (writes, shows, passes) = (writes.clone(), shows.clone(), passes.clone());
        threads.push(spawn(move || {
            let draws = Draws::new(thread + 1);
            let mut step = 0;
            while !over.load(Ordering::SeqCst) {
                step += 1;
                if thread < 2 {
                    write(&life, &draws, thread, step);
                    writes.fetch_add(1, Ordering::SeqCst);
                    // Lets the disk come up to it now and then.
                    if step.is_multiple_of(64) {
                        life.store.flush().unwrap();
                    }
                } else {
                    let (new, older) = show(&life, &draws, step);
                    shows.fetch_add(u64::try_from(new).unwrap(), Ordering::SeqCst);
                    passes.fetch_add(u64::try_from(older).unwrap(), Ordering::SeqCst);
                }
            }
        }));
    }
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(20));
    }
    over.store(true, Ordering::SeqCst);
    for thread in threads {
        thread.recv_timeout(LIMIT).expect("somebody waits for good");
    }
    life.store.flush().unwrap();

    let count = |count: &AtomicU64| count.load(Ordering::SeqCst);
    let counts = (count(&writes), count(&shows), count(&passes));
    println!("local commands, rows shown, rows passed over: {counts:?}");
    assert!(counts.1 > 0 && counts.2 > 0, "they never met: {counts:?}");
    let last = std::mem::take(&mut life.notes.lock().unwrap().last);
    let now = |server: &MykoServerContext, (ty, id): &Row| {
        let row = server.registry.get(ty)?.get_value(&Arc::from(&**id))?;
        Some(row.to_value())
    };
    for (row, last) in &last {
        if let Some(value) = now(&life.server, row).filter(|value| !is_of_peer(value)) {
            assert_eq!(Some(&value), last.as_ref(), "{row:?} in memory");
        }
    }
    end(life, &folder);

    let life = Life::on(Arc::new(NodeStore::open(&folder).unwrap()));
    for ty in ["StoreNote", "StoreTag", "Line", "EditedRow"] {
        for id in life.server.registry.get_or_create(ty).snapshot() {
            let row = (ty.to_owned(), id.0.to_string());
            assert!(last.contains_key(&row), "{row:?} is of a peer");
        }
    }
    for (row, last) in &last {
        // A start removes a line whose end is not here.
        if row.0 != "Line" {
            assert_eq!(&now(&life.server, row), last, "{row:?} on the disk");
        }
    }
    drop(life.server);
    common::held::close(life.store, &folder);
}
