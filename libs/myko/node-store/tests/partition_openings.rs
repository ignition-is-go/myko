//! What a partition shows when it opens again, against what the next start
//! shows, and what stays of it once the row that opened it is removed.
//!
//! A partition is closed by the removal of a shared row, here a room. Rows of
//! it that belong to the room go with the room, wherever they are. The others
//! wait until the room is there again. Meanwhile a shared row that they belong
//! to can go. Then they are gone too when the room opens, as after a start.
//!
//! `MYKO_NODE_STORE_RACE_ROUNDS` makes the races longer.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines
)]

mod common;

use std::{
    path::PathBuf,
    sync::{
        Arc, Barrier, Mutex, Once,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use binder::Binder;
use common::held;
use home::Home;
use mark::Mark;
use memo::Memo;
use myko::{
    hyphae::MapDiff,
    item::AnyItem,
    prelude::*,
    server::{
        MutationValidatorRegistration, MykoServerContext, PartitionKey, PartitionSchema,
        ProposedState,
    },
    wire::{MEvent, MEventType},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use page::Page;
use piece::Piece;
use remark::Remark;
use room::Room;
use sample::Sample;
use sheet::Sheet;
use tag::Tag;
use tally::Tally;

mod room {
    use myko::prelude::*;

    /// Shared. Setting one opens the partition named by its id.
    #[myko_item]
    pub struct Room {}
}

mod tag {
    use myko::prelude::*;

    /// Shared.
    #[myko_item]
    pub struct Tag {}
}

mod page {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Lives in the room that it names, and belongs to nothing.
    #[myko_item]
    pub struct Page {
        #[myko_partition_key]
        pub room: Arc<str>,
    }
}

mod memo {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::room::{Room, RoomId};

    /// Lives in a room and belongs to it.
    #[myko_item]
    pub struct Memo {
        #[myko_partition_key]
        pub room: Arc<str>,
        #[belongs_to(Room)]
        pub room_id: RoomId,
    }
}

mod remark {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::memo::{Memo, MemoId};

    /// Lives in a room and belongs to a memo.
    #[myko_item]
    pub struct Remark {
        #[myko_partition_key]
        pub room: Arc<str>,
        #[belongs_to(Memo)]
        pub memo_id: MemoId,
    }
}

mod mark {
    use myko::prelude::*;

    use super::{
        room::{Room, RoomId},
        tag::{Tag, TagId},
    };

    /// As a tally, and it belongs to nothing. So a start does not miss its tag.
    #[myko_item]
    pub struct Mark {
        #[ensure_for(Room)]
        pub room_id: RoomId,
        #[ensure_for(Tag)]
        pub tag_id: TagId,
    }
}

mod piece {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::tag::{Tag, TagId};

    /// Lives in a room, and goes with the shared row that it belongs to.
    #[myko_item]
    pub struct Piece {
        #[myko_partition_key]
        pub room: Arc<str>,
        #[belongs_to(Tag)]
        pub tag_id: TagId,
    }
}

mod tally {
    use myko::prelude::*;

    use super::{
        room::{Room, RoomId},
        tag::{Tag, TagId},
    };

    /// One for each room and tag, in the room.
    #[myko_item]
    pub struct Tally {
        #[ensure_for(Room)]
        pub room_id: RoomId,
        #[ensure_for(Tag)]
        #[belongs_to(Tag)]
        pub tag_id: TagId,
    }
}

mod sheet {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Lives in a room, and is owned by a binder.
    #[myko_item]
    pub struct Sheet {
        #[myko_partition_key]
        pub room: Arc<str>,
    }
}

mod binder {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::{
        sheet::SheetId,
        tag::{Tag, TagId},
    };

    /// Lives in a room, belongs to a tag and owns sheets.
    #[myko_item]
    pub struct Binder {
        #[myko_partition_key]
        pub room: Arc<str>,
        #[belongs_to(Tag)]
        pub tag_id: TagId,
        #[owns_many(Sheet)]
        pub sheets: Vec<SheetId>,
    }
}

mod home {
    use std::sync::Arc;

    use myko::prelude::*;

    /// Shared. Says in which room the sample of the same id lives.
    #[myko_item]
    pub struct Home {
        pub room: Arc<str>,
    }
}

mod sample {
    use myko::prelude::*;

    use super::tag::{Tag, TagId};

    /// Lives where the [`Home`](super::home::Home) of its id says.
    #[myko_item]
    pub struct Sample {
        #[belongs_to(Tag)]
        pub tag_id: TagId,
        pub n: i64,
    }
}

type Server = Arc<MykoServerContext>;

const LIMIT: Duration = Duration::from_secs(60);

fn rounds(or: u64) -> u64 {
    std::env::var("MYKO_NODE_STORE_RACE_ROUNDS").map_or(or, |set| set.parse().unwrap())
}

fn schema() -> PartitionSchema {
    PartitionSchema::new()
        .lifecycle::<Room>()
        .partition_by::<Tally>(|tally| PartitionKey::new(tally.room_id.0.clone()))
        .partition_by::<Mark>(|mark| PartitionKey::new(mark.room_id.0.clone()))
        .route::<Sample>(&[Home::ENTITY_NAME_STATIC], |root, sample| {
            pass(|of| of == (Sample::ENTITY_NAME_STATIC, &*sample.tag_id.0));
            let homes = root.registry.get(Home::ENTITY_NAME_STATIC)?;
            let home = homes.get_value(&sample.id())?;
            let home = AnyItem::as_any(home.as_ref()).downcast_ref::<Home>()?;
            Some(PartitionKey::new(home.room.clone()))
        })
}

fn options() -> StoreOptions {
    StoreOptions {
        retry_delay: Duration::from_millis(5),
        flush_limit: Some(LIMIT),
        ..StoreOptions::default()
    }
}

struct Run {
    path: PathBuf,
    store: Arc<NodeStore>,
    started: MykoServer,
    server: Server,
}

impl Run {
    fn new(name: &str) -> Self {
        Self::at(common::folder_in_memory(&format!(
            "partition-openings-{name}"
        )))
    }

    /// A start, up to where the rows are loaded.
    fn at(path: PathBuf) -> Self {
        let store = Arc::new(NodeStore::open_with(&path, options()).unwrap());
        Self::on(store, path)
    }

    fn on(store: Arc<NodeStore>, path: PathBuf) -> Self {
        let started = MykoServer::builder()
            .with_store(store.clone())
            .with_partitions(schema())
            .build();
        started.load_store().unwrap();
        let server = Arc::new(started.ctx());
        Self {
            path,
            store,
            started,
            server,
        }
    }

    fn stop(self) -> PathBuf {
        self.store.flush().unwrap();
        drop((self.started, self.server));
        self.store.close().unwrap();
        self.path
    }

    /// The whole of a start.
    fn restart(self) -> Self {
        let run = Self::at(self.stop());
        run.started.establish_relations();
        run.server.settle();
        run
    }

    /// The room `r` shows `expected`, and so it does after a start.
    fn ends_with(self, expected: &[&str]) {
        assert_eq!(shown(&self.server, "r"), expected, "before a start");
        let run = self.restart();
        assert_eq!(shown(&run.server, "r"), expected, "after a start");
        std::fs::remove_dir_all(run.stop()).unwrap();
    }
}

/// The rows in the open room `name`, without the tallies.
fn shown(server: &Server, name: &str) -> Vec<String> {
    let Some(room) = server.partition(&PartitionKey::new(name)) else {
        return vec!["closed".to_owned()];
    };
    server.settle();
    let mut ids: Vec<String> = [
        "Binder", "Memo", "Page", "Piece", "Remark", "Sample", "Sheet",
    ]
    .into_iter()
    .flat_map(|ty| room.registry.get_or_create(ty).snapshot())
    .map(|(id, _)| id.to_string())
    .collect();
    ids.sort();
    ids
}

/// The tags that have a tally in the closed room `r`, and its other rows. A log
/// opens it with what waits for it, and then nothing is checked or made.
fn opened_by_a_log(server: &Server) -> (Vec<String>, Vec<String>) {
    server
        .replay([MEvent::from_item(&room("r"), MEventType::SET, "log")])
        .unwrap();
    (tallies(server), shown(server, "r"))
}

/// The tags that the room `r` has a tally for. It has a mark for the same ones.
fn tallies(server: &Server) -> Vec<String> {
    let tallies = tags_of(server, "Tally");
    assert_eq!(tags_of(server, "Mark"), tallies);
    tallies
}

fn tags_of(server: &Server, ty: &'static str) -> Vec<String> {
    let room = server.partition(&PartitionKey::new("r")).unwrap();
    server.settle();
    let mut tags: Vec<String> = room
        .registry
        .get_or_create(ty)
        .snapshot()
        .into_iter()
        .map(|(_, row)| row.to_value()["tagId"].as_str().unwrap().to_owned())
        .collect();
    tags.sort();
    tags
}

fn arc(item: impl AnyItem) -> Arc<dyn AnyItem> {
    Arc::new(item)
}

fn room(id: &str) -> Room {
    Room { id: id.into() }
}

fn tag(id: &str) -> Tag {
    Tag { id: id.into() }
}

fn page(id: &str) -> Page {
    Page {
        id: id.into(),
        room: "r".into(),
    }
}

fn memo(id: &str) -> Memo {
    Memo {
        id: id.into(),
        room: "r".into(),
        room_id: "r".into(),
    }
}

fn remark(id: &str, memo: &str) -> Remark {
    Remark {
        id: id.into(),
        room: "r".into(),
        memo_id: memo.into(),
    }
}

fn piece(id: &str, tag: &str) -> Piece {
    Piece {
        id: id.into(),
        room: "r".into(),
        tag_id: tag.into(),
    }
}

fn sheet(id: &str) -> Sheet {
    Sheet {
        id: id.into(),
        room: "r".into(),
    }
}

fn binder(id: &str, tag: &str, sheets: &[&str]) -> Binder {
    Binder {
        id: id.into(),
        room: "r".into(),
        tag_id: tag.into(),
        sheets: sheets.iter().map(|sheet| (*sheet).into()).collect(),
    }
}

fn home(id: &str, room: &str) -> Home {
    Home {
        id: id.into(),
        room: room.into(),
    }
}

fn sample(id: &str, tag: &str, n: i64) -> Sample {
    Sample {
        id: id.into(),
        tag_id: tag.into(),
        n,
    }
}

/// Gives a room that was closed the time to let go of everything.
fn closes_for_good() {
    std::thread::sleep(Duration::from_millis(100));
}

fn until(mut done: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    while !done() {
        if started.elapsed() > LIMIT {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

/// The payload of a crash that a test asks for.
struct Injected;

/// Makes the propagation of the room `r` fail.
fn crash(server: &Server) {
    static QUIET: Once = Once::new();
    QUIET.call_once(|| {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if info.payload().downcast_ref::<Injected>().is_none() {
                before(info);
            }
        }));
    });
    let domain = server.partition(&PartitionKey::new("r")).unwrap().domain();
    domain.hand_off(|| std::panic::panic_any(Injected));
    domain.flush();
    assert!(domain.failure().is_some());
}

/// Waits until the room `r` is built again.
fn rebuilt(server: &Server) {
    let is_well = || {
        server
            .partition(&PartitionKey::new("r"))
            .is_some_and(|room| room.domain().failure().is_none())
    };
    assert!(until(is_well), "the room was not built again");
}

/// Stops one write of a row in a room before it has its place, or whoever
/// asks where a sample is to go.
struct Gate {
    /// The row is of this type and names this tag. With a `*` at the end it is
    /// the start of the name.
    of: (&'static str, &'static str),
    /// How many it lets by first.
    lets_by: usize,
    entered: mpsc::Sender<()>,
    released: mpsc::Receiver<()>,
}

/// The type that a gate names for the write of a sample.
const WRITTEN_SAMPLE: &str = "written Sample";

static GATES: Mutex<Vec<Gate>> = Mutex::new(Vec::new());

fn pass(names: impl Fn((&str, &str)) -> bool) {
    let gate = {
        let mut gates = GATES.lock().unwrap();
        let at = gates.iter_mut().position(|gate| {
            let is_next = names(gate.of) && gate.lets_by == 0;
            if names(gate.of) {
                gate.lets_by = gate.lets_by.saturating_sub(1);
            }
            is_next
        });
        let gate = at.map(|at| gates.remove(at));
        drop(gates);
        gate
    };
    if let Some(gate) = gate {
        gate.entered.send(()).unwrap();
        gate.released.recv_timeout(LIMIT).unwrap();
    }
}

fn names_tag(row: &Arc<dyn AnyItem>, tag: &str) -> bool {
    let named = row.to_value();
    // A sheet names none, so it goes by its own name.
    let named = named["tagId"]
        .as_str()
        .or_else(|| named["id"].as_str())
        .unwrap();
    tag.strip_suffix('*')
        .map_or(named == tag, |start| named.starts_with(start))
}

#[allow(clippy::unnecessary_wraps, reason = "a validator can refuse")]
fn pass_gate(state: &ProposedState<'_>, _reversal: bool) -> Result<(), String> {
    pass(|(ty, tag)| {
        let mut written = state.upserts.iter().chain(state.deletes);
        written.any(|row| {
            // The route of a sample has a gate of its own.
            let is_sample = row.entity_type() == Sample::ENTITY_NAME_STATIC;
            let of = if is_sample {
                WRITTEN_SAMPLE
            } else {
                row.entity_type()
            };
            of == ty && names_tag(row, tag)
        })
    });
    Ok(())
}

myko::inventory::submit! {
    MutationValidatorRegistration {
        validate_reversal_deletes: false,
        entity_types: &["Binder", "Piece", "Sample", "Sheet", "Tally"],
        validate: pass_gate,
    }
}

/// The next one with a row of the type `ty` that names `tag` stops. The first
/// end hears of it, and the second lets it go on.
fn stops(ty: &'static str, tag: &'static str) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    stops_after(0, ty, tag)
}

fn stops_after(
    lets_by: usize,
    ty: &'static str,
    tag: &'static str,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, enters) = mpsc::channel();
    let (release, released) = mpsc::channel();
    GATES.lock().unwrap().push(Gate {
        of: (ty, tag),
        lets_by,
        entered,
        released,
    });
    (enters, release)
}

// A row that a shared row takes along.

/// Rows of each kind that belong to the tag `goes` or to the tag `stays`.
fn fill(server: &Server) {
    server.set(&room("r")).unwrap();
    server.set(&tag("goes")).unwrap();
    server.set(&tag("stays")).unwrap();
    server.set(&page("page")).unwrap();
    server.set(&piece("piece-goes", "goes")).unwrap();
    server.set(&piece("piece-stays", "stays")).unwrap();
    server.set(&sheet("sheet-goes")).unwrap();
    server.set(&sheet("sheet-stays")).unwrap();
    server
        .set(&binder("binder-goes", "goes", &["sheet-goes"]))
        .unwrap();
    server
        .set(&binder("binder-stays", "stays", &["sheet-stays"]))
        .unwrap();
    for (id, tag) in [("sample-goes", "goes"), ("sample-stays", "stays")] {
        server.set(&home(id, "r")).unwrap();
        server.set(&sample(id, tag, 1)).unwrap();
    }
    server.settle();
}

const STAYS: [&str; 5] = [
    "binder-stays",
    "page",
    "piece-stays",
    "sample-stays",
    "sheet-stays",
];

#[test]
fn a_room_opens_without_the_rows_whose_parent_went_while_it_was_closed() {
    let run = Run::new("parent-went");
    fill(&run.server);
    run.server.del(&room("r")).unwrap();
    closes_for_good();
    run.server.del(&tag("goes")).unwrap();
    run.server.set(&room("r")).unwrap();
    assert_eq!(tallies(&run.server), ["stays"]);
    run.ends_with(&STAYS);
}

#[test]
fn a_room_opens_without_the_rows_whose_parent_went_while_it_was_closing() {
    let run = Run::new("parent-went-closing");
    fill(&run.server);
    let server = &run.server;
    myko::hyphae::batch(|| {
        server.del(&room("r")).unwrap();
        server.del(&tag("goes")).unwrap();
        server.set(&room("r")).unwrap();
    });
    assert_eq!(tallies(server), ["stays"]);
    run.ends_with(&STAYS);
}

/// The room is closed over the start.
#[test]
fn a_room_opens_after_a_start_without_the_rows_whose_parent_went() {
    let run = Run::new("parent-went-start");
    fill(&run.server);
    run.server.del(&room("r")).unwrap();
    closes_for_good();
    run.server.del(&tag("goes")).unwrap();
    let run = run.restart();
    run.server.set(&room("r")).unwrap();
    assert_eq!(tallies(&run.server), ["stays"]);
    run.ends_with(&STAYS);
}

/// A start removes them from the disk also when their room stays closed.
#[test]
fn a_start_removes_the_rows_that_wait_and_whose_parent_went() {
    let run = Run::new("waits-start");
    fill(&run.server);
    run.server.del(&room("r")).unwrap();
    closes_for_good();
    run.server.del(&tag("goes")).unwrap();
    let run = run.restart();
    let (_, rows) = opened_by_a_log(&run.server);
    assert_eq!(rows, STAYS);
    std::fs::remove_dir_all(run.stop()).unwrap();
}

/// The sheet waits for another room than its binder, one that is looked at
/// first. The binder is still there then, and goes only after it.
#[test]
fn a_start_removes_a_row_whose_owner_waits_elsewhere_and_goes_after_it() {
    let run = Run::new("waits-elsewhere");
    let server = &run.server;
    for name in ["q", "r"] {
        server.set(&room(name)).unwrap();
    }
    server.set(&tag("goes")).unwrap();
    let in_q = Sheet {
        room: "q".into(),
        ..sheet("sheet")
    };
    server.set(&in_q).unwrap();
    server.set(&binder("binder", "goes", &["sheet"])).unwrap();
    for name in ["q", "r"] {
        server.del(&room(name)).unwrap();
    }
    closes_for_good();
    server.del(&tag("goes")).unwrap();
    let run = run.restart();
    // A log opens a room as it is on the disk, without a look at its rows.
    let opens = MEvent::from_item(&room("q"), MEventType::SET, "log");
    run.server.replay([opens]).unwrap();
    run.server.settle();
    assert_eq!(shown(&run.server, "q"), Vec::<String>::new());
    std::fs::remove_dir_all(run.stop()).unwrap();
}

/// The parent is back before the room is, so no start would miss it.
#[test]
fn a_row_waits_for_its_room_when_its_parent_went_and_came_back() {
    let run = Run::new("parent-back");
    fill(&run.server);
    run.server.del(&room("r")).unwrap();
    closes_for_good();
    run.server.del(&tag("goes")).unwrap();
    run.server.set(&tag("goes")).unwrap();
    run.server.set(&room("r")).unwrap();
    assert_eq!(tallies(&run.server), ["goes", "stays"]);
    let mut all = STAYS.to_vec();
    all.extend(["binder-goes", "piece-goes", "sample-goes", "sheet-goes"]);
    all.sort_unstable();
    run.ends_with(&all);
}

/// A routed row whose home names a room that is closed waits. It is checked
/// when its home names an open one.
#[test]
fn a_routed_row_that_waited_does_not_land_once_its_parent_went() {
    let run = Run::new("routed-lands");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&room("other")).unwrap();
    server.set(&tag("goes")).unwrap();
    server.set(&home("s", "other")).unwrap();
    server.set(&sample("s", "goes", 1)).unwrap();
    server.del(&room("other")).unwrap();
    closes_for_good();
    server.del(&tag("goes")).unwrap();
    server.set(&home("s", "r")).unwrap();
    run.ends_with(&[]);
}

// The row that opened the room is removed.

/// The memo belongs to the room and the page does not. The memo is gone from
/// the disk too: a room of the same id does not find it after a start.
#[test]
fn what_belongs_to_a_room_goes_with_it_and_the_rest_waits() {
    let run = Run::new("room-goes");
    run.server.set(&room("r")).unwrap();
    run.server.set(&memo("memo")).unwrap();
    run.server.set(&remark("remark", "memo")).unwrap();
    run.server.set(&page("page")).unwrap();
    run.server.del(&room("r")).unwrap();
    closes_for_good();
    // Only the rows are loaded, so nothing is checked by this start.
    let run = Run::at(run.stop());
    assert_eq!(
        opened_by_a_log(&run.server),
        (vec![], vec!["page".to_owned()])
    );
    std::fs::remove_dir_all(run.stop()).unwrap();
}

#[test]
fn what_belongs_to_a_room_is_gone_when_the_room_comes_back_at_once() {
    let run = Run::new("room-back");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&memo("memo")).unwrap();
    server.set(&page("page")).unwrap();
    server.settle();
    myko::hyphae::batch(|| {
        server.del(&room("r")).unwrap();
        server.set(&room("r")).unwrap();
    });
    run.ends_with(&["page"]);
}

/// The room is closed already when its row is removed: a log said that it is
/// gone, and took nothing along.
#[test]
fn what_belongs_to_a_room_that_is_closed_goes_with_it() {
    let run = Run::new("room-closed");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&memo("memo")).unwrap();
    server.set(&remark("remark", "memo")).unwrap();
    server.set(&page("page")).unwrap();
    server
        .replay([MEvent::from_item(&room("r"), MEventType::DEL, "log")])
        .unwrap();
    closes_for_good();
    server.del(&room("r")).unwrap();
    assert_eq!(opened_by_a_log(server), (vec![], vec!["page".to_owned()]));
    std::fs::remove_dir_all(run.stop()).unwrap();
}

/// Closes the room `r` while it writes one tally after the other for `tags`,
/// and calls `then` while it still does.
fn closes_between_tallies(server: &Server, tags: &[Tag], first: &'static str, then: impl FnOnce()) {
    closes_between(server, tags, stops("Tally", first), then);
}

fn closes_between(
    server: &Server,
    tags: &[Tag],
    (enters, release): (mpsc::Receiver<()>, mpsc::Sender<()>),
    then: impl FnOnce(),
) {
    let batch = tags.iter().cloned().map(arc);
    let (_, unstored) = server.operate(|| server.set_batch_any(batch));
    enters.recv_timeout(LIMIT).unwrap();
    std::thread::scope(|scope| {
        // It waits for the write that is stopped, and for no later one.
        let closes = scope.spawn(|| server.del(&room("r")).unwrap());
        std::thread::sleep(Duration::from_millis(10));
        release.send(()).unwrap();
        closes.join().unwrap();
    });
    then();
    unstored.wait().unwrap();
    server.settle();
}

fn many_tags(first: &str) -> Vec<Tag> {
    let others = (0..50).map(|number| tag(&format!("{first}-{number}")));
    std::iter::once(tag(first)).chain(others).collect()
}

/// The row of the room is removed while the room writes tallies. Those that
/// come after that belong to the room as well.
#[test]
fn what_a_room_still_writes_as_it_closes_goes_with_it() {
    let run = Run::new("closing-writes");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&page("page")).unwrap();
    closes_between_tallies(server, &many_tags("late"), "late", || ());
    closes_for_good();
    assert_eq!(opened_by_a_log(server), (vec![], vec!["page".to_owned()]));
    std::fs::remove_dir_all(run.stop()).unwrap();
}

/// The same, and some of the tags go while the room is closing, so the room is
/// not told. It opens again as it was, or anew when it has closed just then.
#[test]
fn a_room_that_opens_again_drops_what_it_wrote_for_a_parent_that_went() {
    for round in 0..rounds(20) {
        let run = Run::new(&format!("revived-writes-{round}"));
        let server = &run.server;
        server.set(&room("r")).unwrap();
        server.settle();
        let tags = many_tags("revived");
        let (go, stay) = tags.split_at(35);
        closes_between_tallies(server, &tags, "revived", || {
            server.batch_del(go).unwrap();
            // The room is further with its tallies each time, up to the end.
            std::thread::sleep(Duration::from_micros(500 * (round % 20)));
            server.set(&room("r")).unwrap();
        });
        let mut expected: Vec<_> = stay.iter().map(|tag| tag.id.to_string()).collect();
        expected.sort();
        // A mark belongs to nothing, so no start would miss its tag.
        assert_eq!(tags_of(server, "Tally"), expected, "round {round}");
        std::fs::remove_dir_all(run.stop()).unwrap();
    }
}

/// The room is closing and has one more tally to write. It opens, and while its
/// rows are checked it writes that tally and closes. Both tags are gone.
#[test]
fn a_room_that_closes_while_it_is_checked_is_checked_again() {
    let run = Run::new("closes-while-checked");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&tag("nowhere")).unwrap();
    server.set(&sample("s", "nowhere", 1)).unwrap();
    server.settle();
    let tags = many_tags("written");
    let mut was_asked = None;
    let first = stops("Tally", "written*");
    let (stopped, resume) = stops_after(40, "Tally", "written*");
    closes_between(server, &tags, first, || {
        stopped.recv_timeout(LIMIT).unwrap();
        server.batch_del(&tags).unwrap();
        // The check has read the rows by the time it asks for the sample.
        let (asked, go_on) = stops("Sample", "nowhere");
        std::thread::scope(|scope| {
            scope.spawn(|| server.set(&room("r")).unwrap());
            was_asked = Some(asked.recv_timeout(LIMIT));
            resume.send(()).unwrap();
            closes_for_good();
            go_on.send(()).unwrap();
        });
    });
    was_asked.unwrap().unwrap();
    assert_eq!(tags_of(server, "Tally"), ["nowhere"]);
    std::fs::remove_dir_all(run.stop()).unwrap();
}

/// The parent of a row goes after the row was checked and before anybody can
/// find the room that opens with it.
#[test]
fn a_parent_that_goes_while_the_room_opens_takes_its_rows_along() {
    let run = Run::new("goes-while-opening");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    for name in ["first", "second"] {
        server.set(&tag(name)).unwrap();
        server.set(&piece(&format!("piece-{name}"), name)).unwrap();
    }
    server.del(&room("r")).unwrap();
    closes_for_good();
    server.del(&tag("first")).unwrap();
    let (enters, release) = stops("Piece", "first");
    std::thread::scope(|scope| {
        scope.spawn(|| server.set(&room("r")).unwrap());
        enters.recv_timeout(LIMIT).unwrap();
        server.del(&tag("second")).unwrap();
        release.send(()).unwrap();
    });
    assert_eq!(tallies(server), Vec::<String>::new());
    run.ends_with(&[]);
}

/// The process ends somewhere in the removal of a room. The next start does
/// the rest: whatever belongs to a room that is gone is gone too.
#[test]
fn a_crash_in_the_removal_of_a_room_leaves_nothing_that_belongs_to_it() {
    let quick = StoreOptions {
        gap: Duration::ZERO,
        ..options()
    };
    let (store, control, path) = held::open("partition-openings-cut", quick);
    let run = Run::on(store, path);
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&tag("cut")).unwrap();
    server.set(&memo("memo")).unwrap();
    server.set(&page("page")).unwrap();
    server.settle();
    run.store.flush().unwrap();
    let begun = control.committed();
    // The room is on the disk as removed before the rest is written.
    let (enters, release) = stops("Tally", "cut");
    std::thread::scope(|scope| {
        scope.spawn(|| server.del(&room("r")).unwrap());
        enters.recv_timeout(LIMIT).unwrap();
        control.until_committed(begun + 1);
        release.send(()).unwrap();
    });
    server.settle();
    run.store.flush().unwrap();
    let ended = control.committed();
    let mut interrupted = 0;
    // A crash leaves whole commits.
    for end in control.ends().into_iter().filter(|end| *end >= begun) {
        let (control, path) = held::cut(
            &control,
            &run.path,
            end,
            &format!("partition-openings-cut-{end}"),
        );
        let store = held::open_again(&control, &path, options());
        let run = Run::on(store, path);
        interrupted += run.server.interrupted_commands().len();
        run.started.establish_relations();
        let server = &run.server;
        if end == begun {
            assert_eq!(shown(server, "r"), ["memo", "page"]);
            assert_eq!(tallies(server), ["cut"]);
        } else {
            assert_eq!(
                opened_by_a_log(server),
                (vec![], vec!["page".to_owned()]),
                "a crash at {end} of {ended}"
            );
        }
        std::fs::remove_dir_all(run.stop()).unwrap();
    }
    assert!(interrupted > 0, "a crash was inside the removal");
    std::fs::remove_dir_all(run.stop()).unwrap();
}

// Two writes of one shared row.

/// Two threads set and remove the same tag at the same moment. Their writes can
/// be derived in another order than they were made.
#[test]
fn a_room_has_a_tally_for_the_tags_that_are_there_whatever_is_derived_first() {
    let run = Run::new("derived-first");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    for round in 0..rounds(400) {
        let meet = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                meet.wait();
                server.set(&tag("t")).unwrap();
            });
            meet.wait();
            server.del(&tag("t")).unwrap();
        });
        let tags = server.registry.get_or_create("Tag").snapshot();
        let expected: Vec<_> = tags.into_iter().map(|(id, _)| id.to_string()).collect();
        assert_eq!(tallies(server), expected, "round {round}");
    }
    run.ends_with(&[]);
}

// A row that changes its room, or its owner.

/// A room opens and is about to remove a piece whose tag is gone. Just then
/// somebody gives the piece another tag and another room.
#[test]
fn a_row_that_is_written_elsewhere_as_its_room_opens_is_not_removed() {
    let run = Run::new("written-elsewhere");
    let server = &run.server;
    for name in ["r", "q"] {
        server.set(&room(name)).unwrap();
    }
    server.set(&tag("elsewhere")).unwrap();
    server.set(&tag("stays")).unwrap();
    server.set(&piece("piece", "elsewhere")).unwrap();
    server.del(&room("r")).unwrap();
    closes_for_good();
    server.del(&tag("elsewhere")).unwrap();
    let (enters, release) = stops("Piece", "elsewhere");
    std::thread::scope(|scope| {
        scope.spawn(|| server.set(&room("r")).unwrap());
        enters.recv_timeout(LIMIT).unwrap();
        let moved = Piece {
            room: "q".into(),
            ..piece("piece", "stays")
        };
        server.set(&moved).unwrap();
        release.send(()).unwrap();
    });
    assert_eq!(shown(server, "r"), Vec::<String>::new());
    assert_eq!(shown(server, "q"), ["piece"]);
    let run = run.restart();
    assert_eq!(shown(&run.server, "q"), ["piece"]);
    run.ends_with(&[]);
}

/// The removal of a sheet takes it off the list of its binder in memory. The
/// disk keeps the list, so a sheet that is made again has an owner there. A
/// room that opens or is built again goes by the disk.
#[test]
fn a_sheet_that_is_made_again_keeps_its_owner() {
    let run = Run::new("sheet-again");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&tag("t")).unwrap();
    server.set(&sheet("sheet")).unwrap();
    server.set(&binder("binder", "t", &["sheet"])).unwrap();
    server.del(&sheet("sheet")).unwrap();
    server.set(&sheet("sheet")).unwrap();
    crash(server);
    rebuilt(server);
    assert_eq!(shown(server, "r"), ["binder", "sheet"]);
    server.del(&sheet("sheet")).unwrap();
    server.set(&sheet("sheet")).unwrap();
    server.del(&room("r")).unwrap();
    closes_for_good();
    server.set(&room("r")).unwrap();
    run.ends_with(&["binder", "sheet"]);
}

/// A binder changes its room while a sheet on its list is removed in the first
/// one. The list is not put back there.
#[test]
fn a_binder_that_moves_while_its_sheet_goes_is_in_one_room() {
    let run = Run::new("binder-moves");
    let server = &run.server;
    for name in ["r", "q"] {
        server.set(&room(name)).unwrap();
    }
    server.set(&tag("t")).unwrap();
    for round in 0..rounds(400) {
        server.set(&sheet("sheet")).unwrap();
        let here = binder("binder", "t", &["sheet"]);
        server.set(&here).unwrap();
        let meet = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                meet.wait();
                server.del(&sheet("sheet")).unwrap();
            });
            meet.wait();
            let moved = Binder {
                room: "q".into(),
                ..here
            };
            server.set(&moved).unwrap();
        });
        assert_eq!(shown(server, "r"), Vec::<String>::new(), "round {round}");
        assert_eq!(shown(server, "q"), ["binder"], "round {round}");
    }
    run.ends_with(&[]);
}

// A removal that has lost its reason by the time it is made.

/// `removes` sets off a removal, and that stops before it has its place. A
/// command writes just then, and the removal goes on.
///
/// A write to the room that is stopped is answered once the room goes on.
fn writes_before_the_removal(
    (stopped, resume): (mpsc::Receiver<()>, mpsc::Sender<()>),
    removes: impl FnOnce() + Send,
    writes: impl FnOnce() + Send,
) {
    std::thread::scope(|scope| {
        let removing = scope.spawn(removes);
        stopped.recv_timeout(LIMIT).unwrap();
        let (tell, told) = mpsc::channel();
        let writing = scope.spawn(move || {
            writes();
            tell.send(()).unwrap();
        });
        let _ = told.recv_timeout(Duration::from_millis(300));
        resume.send(()).unwrap();
        writing.join().unwrap();
        removing.join().unwrap();
    });
}

fn two_rooms(name: &str) -> Run {
    let run = Run::new(name);
    for name in ["r", "q"] {
        run.server.set(&room(name)).unwrap();
    }
    run.server.set(&tag("stays")).unwrap();
    run
}

/// The rooms `r` and `q` show this, and so they do after a start.
fn both_end_with(run: Run, r: &[&str], q: &[&str]) {
    assert_eq!(shown(&run.server, "r"), r, "r before a start");
    assert_eq!(shown(&run.server, "q"), q, "q before a start");
    let run = run.restart();
    assert_eq!(shown(&run.server, "q"), q, "q after a start");
    run.ends_with(r);
}

fn in_q(piece: Piece) -> Piece {
    Piece {
        room: "q".into(),
        ..piece
    }
}

#[test]
fn a_row_that_got_another_parent_and_room_stays_when_its_old_parent_goes() {
    let run = two_rooms("stale-cascade");
    let server = &run.server;
    server.set(&tag("cascades")).unwrap();
    server.set(&piece("moved", "cascades")).unwrap();
    server.set(&piece("other", "cascades")).unwrap();
    server.settle();
    writes_before_the_removal(
        stops("Piece", "cascades"),
        || server.del(&tag("cascades")).unwrap(),
        || server.set(&in_q(piece("moved", "stays"))).unwrap(),
    );
    both_end_with(run, &[], &["moved"]);
}

#[test]
fn a_row_that_got_another_parent_in_its_room_stays_when_its_old_parent_goes() {
    let run = two_rooms("stale-same-room");
    let server = &run.server;
    server.set(&tag("same-room")).unwrap();
    server.set(&piece("kept", "same-room")).unwrap();
    server.settle();
    writes_before_the_removal(
        stops("Piece", "same-room"),
        || server.del(&tag("same-room")).unwrap(),
        || server.set(&piece("kept", "stays")).unwrap(),
    );
    both_end_with(run, &["kept"], &[]);
}

#[test]
fn a_row_that_got_a_parent_and_another_room_stays_when_its_old_room_is_checked() {
    let run = two_rooms("stale-check");
    let server = &run.server;
    server.set(&piece("moved", "unmade")).unwrap();
    server.set(&page("page")).unwrap();
    server.settle();
    writes_before_the_removal(
        stops("Piece", "unmade"),
        || crash(server),
        || server.set(&in_q(piece("moved", "stays"))).unwrap(),
    );
    rebuilt(server);
    both_end_with(run, &["page"], &["moved"]);
}

/// The row is not written. The parent that it always named is made.
#[test]
fn a_row_whose_parent_is_made_while_its_room_is_checked_stays() {
    let run = two_rooms("made-while-checked");
    let server = &run.server;
    server.set(&piece("early", "made-late")).unwrap();
    server.settle();
    writes_before_the_removal(
        stops("Piece", "made-late"),
        || crash(server),
        || server.set(&tag("made-late")).unwrap(),
    );
    rebuilt(server);
    both_end_with(run, &["early"], &[]);
}

/// Nothing is stopped here, so the race falls as it does. Every repair that was
/// answered is there.
#[test]
fn rows_that_are_repaired_and_moved_while_their_rebuilt_room_is_checked_stay() {
    for round in 0..rounds(3) {
        let run = two_rooms(&format!("stale-many-{round}"));
        let server = &run.server;
        let orphans = (0..400).map(|number| arc(piece(&format!("p{number:03}"), "never")));
        server.set_batch_any(orphans).unwrap();
        server.settle();
        crash(server);
        let mut answered = Vec::new();
        for number in 0..400 {
            let id = format!("p{number:03}");
            if server.set(&in_q(piece(&id, "stays"))).is_ok() {
                answered.push(id);
            }
        }
        rebuilt(server);
        let answered: Vec<&str> = answered.iter().map(String::as_str).collect();
        both_end_with(run, &[], &answered);
    }
}

/// The room finds two samples without a tag. While it removes one, the other
/// gets a tag and goes to another room. Its old room cannot write it there, and
/// has no need to.
#[test]
fn a_sample_that_is_repaired_and_leaves_while_its_room_is_checked_stays() {
    let run = two_rooms("stale-sample");
    let server = &run.server;
    for (id, tag) in [("one", "never-1"), ("two", "never-2")] {
        server.set(&home(id, "r")).unwrap();
        server.set(&sample(id, tag, 1)).unwrap();
    }
    server.settle();
    let (one, two) = (
        stops(WRITTEN_SAMPLE, "never-1"),
        stops(WRITTEN_SAMPLE, "never-2"),
    );
    crash(server);
    rebuilt(server);
    let mut first = None;
    assert!(until(|| {
        first = [("two", &one), ("one", &two)]
            .into_iter()
            .find(|(_, (enters, _))| enters.try_recv().is_ok());
        first.is_some()
    }));
    let (moved, (_, release)) = first.unwrap();
    std::thread::scope(|scope| {
        // Each has its place at once, and its answer once the room goes on.
        scope.spawn(|| server.set(&sample(moved, "stays", 2)).unwrap());
        std::thread::sleep(Duration::from_millis(200));
        scope.spawn(|| server.set(&home(moved, "q")).unwrap());
        std::thread::sleep(Duration::from_millis(200));
        release.send(()).unwrap();
    });
    server.settle();
    // The room still takes writes.
    server.set(&page("page")).unwrap();
    both_end_with(run, &["page"], &[moved]);
}

/// The binder stays, so its sheet does.
#[test]
fn what_belongs_to_a_row_that_stays_is_not_removed() {
    let run = two_rooms("stale-owner");
    let server = &run.server;
    server.set(&tag("binds")).unwrap();
    server.set(&sheet("sheet")).unwrap();
    server.set(&binder("binder", "binds", &["sheet"])).unwrap();
    server.settle();
    let moved = Binder {
        room: "q".into(),
        ..binder("binder", "stays", &["sheet"])
    };
    writes_before_the_removal(
        stops("Binder", "binds"),
        || server.del(&tag("binds")).unwrap(),
        || server.set(&moved).unwrap(),
    );
    both_end_with(run, &["sheet"], &["binder"]);
}

/// The same with rows that wait, which are removed together with what belongs
/// to them.
#[test]
fn what_belongs_to_a_row_that_leaves_an_opening_room_is_not_removed() {
    let run = two_rooms("stale-owner-waits");
    let server = &run.server;
    server.set(&tag("waits")).unwrap();
    server.set(&sheet("sheet")).unwrap();
    server.set(&binder("binder", "waits", &["sheet"])).unwrap();
    server.del(&room("r")).unwrap();
    closes_for_good();
    server.del(&tag("waits")).unwrap();
    let moved = Binder {
        room: "q".into(),
        ..binder("binder", "stays", &["sheet"])
    };
    writes_before_the_removal(
        stops("Binder", "waits"),
        || server.set(&room("r")).unwrap(),
        || server.set(&moved).unwrap(),
    );
    both_end_with(run, &["sheet"], &["binder"]);
}

/// A sheet is about to go with its binder. Another binder takes it on its list.
#[test]
fn a_row_that_got_another_owner_stays_when_its_old_owner_goes() {
    let run = two_rooms("stale-list");
    let server = &run.server;
    server.set(&tag("lists")).unwrap();
    server.set(&sheet("passed-on")).unwrap();
    server.set(&binder("old", "lists", &["passed-on"])).unwrap();
    server.settle();
    let new = Binder {
        room: "q".into(),
        ..binder("new", "stays", &["passed-on"])
    };
    writes_before_the_removal(
        stops("Sheet", "passed-on"),
        || server.del(&tag("lists")).unwrap(),
        || server.set(&new).unwrap(),
    );
    both_end_with(run, &["passed-on"], &["new"]);
}

// A room that crashed.

/// A log removes the last row of a room that is closing, so nothing is kept
/// for it any more. The room opens again as it was.
#[test]
fn a_room_that_opened_again_has_its_rows_after_a_crash() {
    let run = Run::new("crash-rows");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&page("first")).unwrap();
    myko::hyphae::batch(|| {
        server.del(&room("r")).unwrap();
        server
            .replay([MEvent::from_item(&page("first"), MEventType::DEL, "log")])
            .unwrap();
        server.set(&room("r")).unwrap();
    });
    server.set(&page("p1")).unwrap();
    server.set(&page("p2")).unwrap();
    crash(server);
    rebuilt(server);
    assert_eq!(shown(server, "r"), ["p1", "p2"]);
    // The log took the first page from memory alone.
    server.del(&page("first")).unwrap();
    std::fs::remove_dir_all(run.stop()).unwrap();
}

/// A row can come before its parent, so it is not refused. A start removes it
/// when the parent is not there, and so does the room that is built again.
#[test]
fn a_room_that_is_built_again_shows_what_a_start_shows() {
    let run = Run::new("crash-orphan");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&page("page")).unwrap();
    server.set(&piece("early", "never")).unwrap();
    assert_eq!(shown(server, "r"), ["early", "page"]);
    crash(server);
    rebuilt(server);
    run.ends_with(&["page"]);
}

/// What a removal takes along in a room that crashed is taken in the room that
/// is built instead, and the command ends.
#[test]
fn a_removal_that_meets_a_crashed_room_reaches_the_one_that_replaces_it() {
    for round in 0..rounds(5) {
        let run = Run::new(&format!("crash-derives-{round}"));
        let server = &run.server;
        fill(server);
        crash(server);
        let (removed, unstored) = server.operate(|| server.del(&tag("goes")));
        removed.unwrap();
        unstored.wait().unwrap();
        rebuilt(server);
        assert_eq!(shown(server, "r"), STAYS);
        assert_eq!(tallies(server), ["stays"]);
        let run = run.restart();
        assert!(run.server.interrupted_commands().is_empty());
        run.ends_with(&STAYS);
    }
}

/// The room crashes in the middle of what a removal takes along. The command
/// ends once the room that is built instead has done it, and not before.
#[test]
fn a_removal_that_crashes_a_room_ends_when_the_next_one_has_done_it() {
    let run = Run::new("crash-midway");
    let server = &run.server;
    fill(server);
    let (enters, release) = stops("Piece", "goes");
    let (tell, told) = mpsc::channel();
    let (removed, unstored) = server.operate(|| server.del(&tag("goes")));
    removed.unwrap();
    unstored.when_stored(move |stored| tell.send(stored).unwrap());
    enters.recv_timeout(LIMIT).expect("the piece is removed");
    // The validator panics when nobody holds this end.
    drop(release);
    told.recv_timeout(LIMIT)
        .expect("the command never ends")
        .unwrap();
    let room = server.partition(&PartitionKey::new("r")).unwrap();
    assert!(room.domain().failure().is_none(), "it ended before that");
    drop(room);
    run.ends_with(&STAYS);
}

/// A room that crashes at each start is given up in the end. A command that is
/// to take rows along there ends without that. Once the room can start again,
/// it does it.
#[test]
fn a_command_ends_when_its_room_is_given_up() {
    let run = Run::new("crash-given-up");
    let server = &run.server;
    fill(server);
    let is_broken = Arc::new(AtomicBool::new(true));
    let breaks = Arc::clone(&is_broken);
    let services = server.in_each_partition(move |_| {
        if breaks.load(Ordering::SeqCst) {
            std::panic::panic_any(Injected);
        }
    });
    let key = PartitionKey::new("r");
    let is_given_up = || {
        server
            .partition_recovery(&key)
            .is_some_and(|recovery| recovery.exhausted && !recovery.recovering)
    };
    assert!(until(is_given_up), "the room is still built again");
    let (tell, told) = mpsc::channel();
    let (_, unstored) = server.operate(|| server.del(&tag("goes")));
    unstored.when_stored(move |stored| tell.send(stored).unwrap());
    told.recv_timeout(Duration::from_secs(10))
        .expect("the command never ends")
        .unwrap();
    is_broken.store(false, Ordering::SeqCst);
    assert!(server.retry_partition(&key));
    rebuilt(server);
    drop(services);
    assert_eq!(shown(server, "r"), STAYS);
    run.ends_with(&STAYS);
}

/// A room that crashed is closed before it is built again. Nobody runs what it
/// had left to do, and the commands that did it end all the same.
#[test]
fn a_command_ends_when_its_crashed_room_is_closed() {
    crashes_and_closes("crash-close", |_| ());
}

/// The same, and the room opens again at once.
#[test]
fn a_command_ends_when_its_crashed_room_is_closed_and_opened() {
    crashes_and_closes("crash-close-open", |server| {
        server.set(&room("r")).unwrap();
    });
}

fn crashes_and_closes(name: &str, then: impl FnOnce(&Server)) {
    let run = Run::new(name);
    let server = &run.server;
    fill(server);
    crash(server);
    let (_, first) = server.operate(|| server.del(&tag("goes")));
    let (closed, second) = server.operate(|| server.del(&room("r")));
    closed.unwrap();
    then(server);
    let (tell, told) = mpsc::channel();
    for unstored in [first, second] {
        let tell = tell.clone();
        unstored.when_stored(move |stored| tell.send(stored).unwrap());
    }
    for _ in 0..2 {
        told.recv_timeout(Duration::from_secs(10))
            .expect("a command never ends")
            .unwrap();
    }
    let run = run.restart();
    assert!(run.server.interrupted_commands().is_empty());
    run.server.set(&room("r")).unwrap();
    run.ends_with(&STAYS);
}

/// A sample leaves a room that is closing, for another room, and the first
/// room opens again before it has closed. The sample is in the other room
/// alone.
///
/// A write in the first room is stopped inside its delivery, so the closing
/// waits for it with the room out of the list of the open ones. The home of
/// the sample changes, and waits for the closing before it can move the
/// sample. The sample is written then: its route names the other room, and its
/// place is still the room that closes.
#[test]
fn a_row_that_leaves_a_closing_room_is_not_in_it_when_it_opens_again() {
    let run = Run::new("leaves-closing");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.set(&room("q")).unwrap();
    server.set(&tag("t")).unwrap();
    server.set(&home("s", "r")).unwrap();
    server.set(&sample("s", "t", 1)).unwrap();
    assert_eq!(shown(server, "r"), ["s"]);

    let armed = Arc::new(AtomicBool::new(false));
    let (entered, enters) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let released = Mutex::new(released);
    let partition = server.partition(&PartitionKey::new("r")).unwrap();
    let pages = partition.registry.get_or_create("Page");
    let is_armed = Arc::clone(&armed);
    let gate = partition.in_domain(|| {
        pages.subscribe_diffs(move |diff| {
            if !matches!(diff, MapDiff::Initial { .. }) && is_armed.swap(false, Ordering::SeqCst) {
                entered.send(()).unwrap();
                released.lock().unwrap().recv_timeout(LIMIT).unwrap();
            }
        })
    });
    drop(partition);
    armed.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        scope.spawn(|| server.set(&page("slow")).unwrap());
        enters
            .recv_timeout(LIMIT)
            .expect("the write reached its delivery");
        scope.spawn(|| {
            myko::hyphae::batch(|| {
                server.del(&room("r")).unwrap();
                server.set(&room("r")).unwrap();
            });
        });
        let is_closing = || server.partition(&PartitionKey::new("r")).is_none();
        assert!(until(is_closing), "the room left the open ones");
        scope.spawn(|| server.set(&home("s", "q")).unwrap());
        let names_q = || {
            server
                .registry
                .get(Home::ENTITY_NAME_STATIC)
                .and_then(|homes| homes.get_value(&"s".into()))
                .is_some_and(|home| home.to_value()["room"] == "q")
        };
        assert!(until(names_q), "the home names the other room");
        scope.spawn(|| server.set(&sample("s", "t", 2)).unwrap());
        // The write of the sample has its place long before this ends.
        std::thread::sleep(Duration::from_millis(300));
        release.send(()).unwrap();
    });
    drop(gate);
    assert_eq!(shown(server, "q"), ["s"]);
    run.ends_with(&["slow"]);
}
