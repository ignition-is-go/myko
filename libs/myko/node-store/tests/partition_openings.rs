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
        Arc, Mutex, Once,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use binder::Binder;
use common::held;
use home::Home;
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

fn schema() -> PartitionSchema {
    PartitionSchema::new()
        .lifecycle::<Room>()
        .partition_by::<Tally>(|tally| PartitionKey::new(tally.room_id.0.clone()))
        .route::<Sample>(&[Home::ENTITY_NAME_STATIC], |root, sample| {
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
    let mut ids: Vec<String> = ["Binder", "Memo", "Page", "Piece", "Sample", "Sheet"]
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

/// The tags that the room `r` has a tally for.
fn tallies(server: &Server) -> Vec<String> {
    let room = server.partition(&PartitionKey::new("r")).unwrap();
    server.settle();
    let mut tags: Vec<String> = room
        .registry
        .get_or_create("Tally")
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

/// Stops one write that a relation makes, before it has its place.
struct Gate {
    /// The write is of a row of this type that names this tag.
    of: (&'static str, &'static str),
    entered: mpsc::Sender<()>,
    released: mpsc::Receiver<()>,
}

static GATES: Mutex<Vec<Gate>> = Mutex::new(Vec::new());

fn pass_gate(state: &ProposedState<'_>, _reversal: bool) -> Result<(), String> {
    let gate = {
        let mut gates = GATES.lock().unwrap();
        let written: Vec<_> = state.upserts.iter().chain(state.deletes).collect();
        let at = gates.iter().position(|gate| {
            written
                .iter()
                .any(|row| row.entity_type() == gate.of.0 && row.to_value()["tagId"] == gate.of.1)
        });
        at.map(|at| gates.remove(at))
    };
    if let Some(gate) = gate {
        gate.entered.send(()).unwrap();
        gate.released.recv_timeout(LIMIT).unwrap();
    }
    Ok(())
}

myko::inventory::submit! {
    MutationValidatorRegistration {
        validate_reversal_deletes: false,
        entity_types: &["Piece", "Tally"],
        validate: pass_gate,
    }
}

/// The next write of a row of the type `ty` that names `tag` stops. The first
/// end hears of it, and the second lets it go on.
fn stops(ty: &'static str, tag: &'static str) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, enters) = mpsc::channel();
    let (release, released) = mpsc::channel();
    GATES.lock().unwrap().push(Gate {
        of: (ty, tag),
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
    run.server.set(&page("page")).unwrap();
    run.server.del(&room("r")).unwrap();
    closes_for_good();
    // Only the rows are loaded, so nothing is checked by this start.
    let run = Run::at(run.stop());
    run.server.set(&room("r")).unwrap();
    run.ends_with(&["page"]);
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
    server.set(&page("page")).unwrap();
    server
        .replay([MEvent::from_item(&room("r"), MEventType::DEL, "log")])
        .unwrap();
    closes_for_good();
    server.del(&room("r")).unwrap();
    let run = Run::at(run.stop());
    run.server.set(&room("r")).unwrap();
    run.ends_with(&["page"]);
}

/// Closes the room `r` while it writes one tally after the other for `tags`,
/// and calls `then` while it still does.
fn closes_between_tallies(server: &Server, tags: &[Tag], first: &'static str, then: impl FnOnce()) {
    let (enters, release) = stops("Tally", first);
    let batch = tags.iter().cloned().map(arc);
    let (_, unstored) = server.operate(|| server.set_batch_any(batch));
    enters.recv_timeout(LIMIT).unwrap();
    std::thread::scope(|scope| {
        // It waits for the write that is stopped, and for no later one.
        let closes = scope.spawn(|| server.del(&room("r")).unwrap());
        std::thread::sleep(Duration::from_millis(50));
        release.send(()).unwrap();
        closes.join().unwrap();
    });
    then();
    unstored.wait().unwrap();
    server.settle();
}

fn many_tags(first: &str) -> Vec<Tag> {
    let others = (0..200).map(|number| tag(&format!("{first}-{number}")));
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

/// The same, and the tags go while the room is closing. So the room is not
/// told, and it opens again as it was.
#[test]
fn a_room_that_opens_again_drops_what_it_wrote_for_a_parent_that_went() {
    let run = Run::new("revived-writes");
    let server = &run.server;
    server.set(&room("r")).unwrap();
    server.settle();
    let tags = many_tags("revived");
    closes_between_tallies(server, &tags, "revived", || {
        for tag in &tags {
            server.del(tag).unwrap();
        }
        server.set(&room("r")).unwrap();
    });
    assert_eq!(tallies(server), Vec::<String>::new());
    run.ends_with(&[]);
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
    server.set(&tag("t")).unwrap();
    server.set(&memo("memo")).unwrap();
    server.set(&page("page")).unwrap();
    server.settle();
    run.store.flush().unwrap();
    let begun = control.committed();
    let (removed, unstored) = server.operate(|| server.del(&room("r")));
    removed.unwrap();
    unstored.wait().unwrap();
    server.settle();
    run.store.flush().unwrap();
    let ended = control.committed();
    assert!(ended > begun);
    // A crash leaves whole commits. With no gap between them, one can end
    // inside the removal.
    for end in control.ends().into_iter().filter(|end| *end >= begun) {
        let (control, path) = held::cut(
            &control,
            &run.path,
            end,
            &format!("partition-openings-cut-{end}"),
        );
        let store = held::open_again(&control, &path, options());
        let run = Run::on(store, path);
        run.started.establish_relations();
        let server = &run.server;
        if end == begun {
            assert_eq!(shown(server, "r"), ["memo", "page"]);
            assert_eq!(tallies(server), ["t"]);
        } else {
            assert_eq!(
                opened_by_a_log(server),
                (vec![], vec!["page".to_owned()]),
                "a crash at {end} of {ended}"
            );
        }
        std::fs::remove_dir_all(run.stop()).unwrap();
    }
    std::fs::remove_dir_all(run.stop()).unwrap();
}

// Two writes of one shared row.

/// Somebody who hears of a write of a tag writes the tag again, before the
/// first write is derived in the rooms. So the later write is derived first.
#[test]
fn a_room_has_a_tally_for_the_tags_that_are_there_whatever_is_derived_first() {
    for (last, expected) in [
        (MEventType::DEL, vec!["kept"]),
        (MEventType::SET, vec!["kept", "t"]),
    ] {
        let run = Run::new(&format!("derived-first-{last:?}"));
        let server = &run.server;
        server.set(&room("r")).unwrap();
        server.set(&tag("kept")).unwrap();
        if last == MEventType::SET {
            server.set(&tag("t")).unwrap();
        }
        server.settle();
        let armed = AtomicBool::new(true);
        let writes = Arc::clone(server);
        let tags = server.registry.get_or_create("Tag");
        let hears = tags.subscribe_diffs(move |diff| {
            if matches!(diff, MapDiff::Initial { .. }) || !armed.swap(false, Ordering::SeqCst) {
                return;
            }
            match last {
                MEventType::DEL => writes.del(&tag("t")).unwrap(),
                MEventType::SET => writes.set(&tag("t")).unwrap(),
            }
        });
        match last {
            MEventType::DEL => server.set(&tag("t")).unwrap(),
            MEventType::SET => server.del(&tag("t")).unwrap(),
        }
        assert_eq!(tallies(server), expected);
        drop(hears);
        run.ends_with(&[]);
    }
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
    for round in 0..5 {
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

/// A room that crashed is closed before it is built again. Nobody runs what it
/// had left to do, and the commands that did it end all the same.
#[test]
fn a_command_ends_when_its_crashed_room_is_closed() {
    let run = Run::new("crash-close");
    let server = &run.server;
    fill(server);
    crash(server);
    let (_, first) = server.operate(|| server.del(&tag("goes")));
    let (closed, second) = server.operate(|| server.del(&room("r")));
    closed.unwrap();
    let (tell, told) = mpsc::channel();
    for unstored in [first, second] {
        let tell = tell.clone();
        unstored.when_stored(move |stored| tell.send(stored).unwrap());
    }
    for _ in 0..2 {
        told.recv_timeout(LIMIT)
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
