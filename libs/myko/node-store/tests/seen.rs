//! Every way in which a command can see a row that another command changed and
//! that still runs. Its answer waits for the end of that one, and is then on
//! the disk together with all that it rests on.
//!
//! The kill is the disk as it is at the moment of the answer. Another server
//! starts on that.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{sync::Arc, time::Duration};

use asks::{CountPlacesTwice, ReadThings, ThingsView};
use common::{
    held::{Control, LIMIT, Release, open, open_again, spawn},
    tag::{GetAllStoreTags, StoreTag},
    user::command,
};
use myko::{
    command::{CommandContext, CommandHandler},
    core::capability::{CommandSending as _, EventPublishing as _},
    hyphae::Gettable as _,
    prelude::Eventable as _,
    query::IdFilter,
    saga::{CausedSagaCommand, SagaCommand as _},
    server::{MykoServerContext, NotStored, Unstored},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use near::Near;
use place::{GetPlaceById, GetPlacesByIds, Place, PlaceId};
use thing::{
    CountAllThings, DeleteThings, GetAllThings, GetThingById, GetThingsByIds, GetThingsByQuery,
    Thing, ThingId, ThingQuery,
};

mod place {
    use myko::prelude::*;

    #[myko_item]
    pub struct Place {
        #[searchable]
        pub name: String,
    }
}

mod thing {
    use myko::prelude::*;

    use super::place::{Place, PlaceId};

    #[myko_item]
    pub struct Thing {
        #[belongs_to(Place)]
        pub place_id: PlaceId,
        pub size: i64,
    }
}

mod near {
    use myko::{graph::ConcreteEndpoint, prelude::*};

    use super::place::{Place, PlaceId};

    #[myko_item]
    pub struct Near {
        pub one: PlaceId,
        pub other: PlaceId,
    }

    #[myko_edge]
    impl GraphEdge for Near {
        type Ends = Directed<ConcreteEndpoint<Place>, ConcreteEndpoint<Place>>;

        fn ends(&self) -> (PlaceId, PlaceId) {
            (self.one.clone(), self.other.clone())
        }
    }
}

mod asks {
    use std::sync::Arc;

    use myko::{
        command::{CommandContext, CommandError, CommandHandler},
        hyphae::MapExt as _,
        prelude::*,
    };

    use super::{
        place::GetAllPlaces,
        thing::{GetAllThings, Thing},
    };

    #[myko_view(Thing)]
    pub struct ThingsView {}
    impl ViewHandler for ThingsView {
        fn build_cell(
            ctx: ViewBuildArgs<Self>,
        ) -> impl MapQuery<Key = Arc<str>, Value = Arc<Thing>> {
            ctx.view_context.query_map_by_str(GetAllThings {})
        }
    }

    /// A report that asks another one.
    #[myko_report(usize)]
    pub struct CountPlacesTwice {}
    impl ReportHandler for CountPlacesTwice {
        type Output = usize;
        fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<usize>, Definite> {
            ctx.query_map(GetAllPlaces {})
                .entries()
                .map(|rows| Arc::new(rows.len() * 2))
                .materialize()
        }
    }

    /// Reads, and is called by another command.
    #[myko_command(HowMany)]
    pub struct ReadThings {}

    #[myko::myko_subtype]
    #[derive(Eq)]
    pub struct HowMany {
        pub rows: usize,
    }

    impl CommandHandler for ReadThings {
        fn execute(self, ctx: CommandContext) -> Result<HowMany, CommandError> {
            let rows = ctx.exec_query(GetAllThings {})?.len();
            Ok(HowMany { rows })
        }
    }
}

const QUIET: Duration = Duration::from_millis(60);

type Server = Arc<MykoServerContext>;

fn place(id: &str, name: &str) -> Place {
    Place {
        id: id.into(),
        name: name.into(),
    }
}

fn thing(id: &str, place: &str, size: i64) -> Thing {
    Thing {
        id: id.into(),
        place_id: Arc::<str>::from(place).into(),
        size,
    }
}

fn near(id: &str, one: &str, other: &str) -> Near {
    Near {
        id: id.into(),
        one: Arc::<str>::from(one).into(),
        other: Arc::<str>::from(other).into(),
    }
}

/// Changes a row, and says how the disk shows that it did.
#[derive(Clone, Copy)]
enum Change {
    SetsThing,
    DeletesThing,
    SetsPlace,
    SetsNear,
    DeletesNear,
    SetsTag,
}

impl Change {
    fn make(self, ctx: &CommandContext) {
        match self {
            Self::SetsThing => ctx.emit_set(&thing("t1", "p0", 5)).unwrap(),
            Self::DeletesThing => ctx.emit_del(&thing("t0", "p0", 0)).unwrap(),
            Self::SetsPlace => ctx.emit_set(&place("p1", "granary")).unwrap(),
            Self::SetsNear => ctx.emit_set(&near("n1", "p0", "p9")).unwrap(),
            Self::DeletesNear => ctx.emit_del(&near("n0", "p0", "p8")).unwrap(),
            Self::SetsTag => ctx
                .emit_set(&StoreTag {
                    id: "g1".into(),
                    label: "new".into(),
                })
                .unwrap(),
        }
    }

    fn is_there(self, server: &MykoServerContext) -> bool {
        let row = |ty: &str, id: &str| {
            let store = server.registry.get(ty);
            store.and_then(|store| store.get_value(&Arc::from(id)))
        };
        match self {
            // Or it went with its place.
            Self::SetsThing => row("Thing", "t1").is_some() || row("Place", "p0").is_none(),
            Self::DeletesThing => row("Thing", "t0").is_none(),
            Self::SetsPlace => row("Place", "p1").is_some(),
            Self::SetsNear => row("Near", "n1").is_some(),
            Self::DeletesNear => row("Near", "n0").is_none(),
            Self::SetsTag => row("StoreTag", "g1").is_some(),
        }
    }
}

struct Life {
    store: Arc<NodeStore>,
    control: Arc<Control>,
    path: std::path::PathBuf,
    server: Server,
    /// Keeps what is built alive, as a client that watches does.
    held: Vec<Box<dyn std::any::Any>>,
}

fn context(server: &Server, user: &str) -> CommandContext {
    let tx = uuid::Uuid::new_v4().to_string();
    command(server, user, &tx)
}

impl Life {
    fn open(name: &str) -> Self {
        let (store, control, path) = open(&format!("seen-{name}"), StoreOptions::default());
        let server = serve(&store);
        // The rows that say who may do what, as a permission service has them.
        server.commands_rest_on(&[StoreTag::ENTITY_NAME_STATIC]);
        let ctx = context(&server, "ann");
        let ((), unstored) = server.operate(|| {
            ctx.emit_set(&place("p0", "barn")).unwrap();
            ctx.emit_set(&place("p8", "mill")).unwrap();
            ctx.emit_set(&place("p9", "well")).unwrap();
            ctx.emit_set(&thing("t0", "p0", 0)).unwrap();
            ctx.emit_set(&near("n0", "p0", "p8")).unwrap();
        });
        unstored.wait().unwrap();
        Self {
            store,
            control,
            path,
            server,
            held: Vec::new(),
        }
    }

    fn close(self) {
        drop((self.held, self.server));
        self.store.close().unwrap();
        drop(self.store);
        std::fs::remove_dir_all(self.path).unwrap();
    }
}

fn serve(store: &Arc<NodeStore>) -> Server {
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    Arc::new(server.ctx())
}

/// Runs `change` and holds it open while `see` runs. The answer of `see` must
/// wait for it, and the disk must have both then.
fn check(
    name: &str,
    change: Change,
    before: impl FnOnce(&mut Life),
    see: impl Fn(&Server, &CommandContext) -> bool + Send + 'static,
) {
    let mut life = Life::open(name);
    before(&mut life);
    let first = context(&life.server, "ann");
    let (answer, running) = {
        let (told, answer) = flume::bounded(1);
        let ((), running) = life.server.operate(|| {
            change.make(&first);
            let server = Arc::clone(&life.server);
            let control = Arc::clone(&life.control);
            let seen = spawn(move || {
                let ctx = context(&server, "ben");
                let (seen, unstored): (bool, Unstored) = server.operate(|| {
                    // The wave of another test can bring a cell up to date a
                    // moment later.
                    (0..400).any(|_| {
                        let seen = see(&server, &ctx);
                        std::thread::sleep(Duration::from_millis(u64::from(!seen) * 5));
                        seen
                    })
                });
                // The disk as a kill at this moment leaves it.
                unstored.when_stored(move |stored| {
                    told.send((stored, control.records())).unwrap();
                });
                seen
            });
            assert!(seen.recv_timeout(LIMIT).unwrap(), "{name}: it saw nothing");
            assert!(
                answer.recv_timeout(QUIET).is_err(),
                "{name}: it was answered while the other one runs"
            );
        });
        (answer, running)
    };
    running.wait().unwrap();
    let (stored, records) = answer.recv_timeout(LIMIT).unwrap();
    assert_eq!(stored, Ok(()), "{name}");
    let Life {
        store,
        control,
        path,
        server,
        held,
    } = life;
    drop((held, server, first));
    store.close().unwrap();
    drop(store);
    control.put_journal(records);
    let store = open_again(&control, &path, StoreOptions::default());
    let server = serve(&store);
    assert!(
        change.is_there(&server),
        "{name}: it was answered too early"
    );
    drop(server);
    common::held::close(store, &path);
}

fn nothing(_: &mut Life) {}

fn thing_id(id: &str) -> ThingId {
    Arc::<str>::from(id).into()
}

fn place_id(id: &str) -> PlaceId {
    Arc::<str>::from(id).into()
}

#[test]
fn a_row_that_is_there_and_one_that_is_not() {
    check("snapshot", Change::SetsThing, nothing, |server, _| {
        server.entity_snapshot::<Thing>(&thing_id("t1")).is_some()
    });
    check("gone", Change::DeletesThing, nothing, |server, _| {
        server.entity_snapshot::<Thing>(&thing_id("t0")).is_none()
    });
    check("by-ids", Change::SetsThing, nothing, |_, ctx| {
        let ids = vec![thing_id("t1")];
        ctx.exec_query(GetThingsByIds { ids }).unwrap().len() == 1
    });
    check("by-ids-gone", Change::DeletesThing, nothing, |_, ctx| {
        let ids = vec![thing_id("t0")];
        ctx.exec_query(GetThingsByIds { ids }).unwrap().is_empty()
    });
    check("by-id-report", Change::SetsThing, nothing, |_, ctx| {
        let id = thing_id("t1");
        ctx.exec_report(GetThingById { id }).unwrap().is_some()
    });
}

#[test]
fn a_query_a_count_a_view_and_a_report() {
    check("all", Change::SetsThing, nothing, |_, ctx| {
        ctx.exec_query(GetAllThings {}).unwrap().len() == 2
    });
    check("all-gone", Change::DeletesThing, nothing, |_, ctx| {
        ctx.exec_query(GetAllThings {}).unwrap().is_empty()
    });
    check("by-query", Change::SetsThing, nothing, |_, ctx| {
        let of = ThingQuery {
            place_id: Some(IdFilter::Eq(place_id("p0"))),
            ..ThingQuery::default()
        };
        ctx.exec_query(GetThingsByQuery(of)).unwrap().len() == 2
    });
    check("count", Change::SetsThing, nothing, |_, ctx| {
        ctx.exec_report(CountAllThings {}).unwrap().count == 2
    });
    check("report", Change::SetsPlace, nothing, |_, ctx| {
        ctx.exec_report(CountPlacesTwice {}).unwrap() == 8
    });
    check("view", Change::SetsThing, nothing, |server, ctx| {
        let view = server.view(ThingsView {}, ctx.req.clone());
        view.snapshot().len() == 2
    });
}

/// Somebody watches it already, so it is not built for the one that asks.
#[test]
fn what_was_built_for_somebody_else() {
    let watched = |life: &mut Life| {
        let request = context(&life.server, "ben").req.clone();
        let server = &life.server;
        let report = server.report(CountPlacesTwice {}, request.clone());
        let count = server.report(CountAllThings {}, request.clone());
        let view = server.view(ThingsView {}, request);
        life.held = vec![Box::new(report), Box::new(count), Box::new(view)];
    };
    check("built-report", Change::SetsPlace, watched, |_, ctx| {
        ctx.exec_report(CountPlacesTwice {}).unwrap() == 8
    });
    check("built-count", Change::DeletesThing, watched, |_, ctx| {
        ctx.exec_report(CountAllThings {}).unwrap().count == 0
    });
    check("built-view", Change::SetsThing, watched, |server, ctx| {
        let view = server.view(ThingsView {}, ctx.req.clone());
        view.snapshot().len() == 2
    });
}

#[test]
fn the_graph_and_the_search() {
    check("edges", Change::SetsNear, nothing, |server, _| {
        let edges = server.edges::<Near>();
        edges.from_ids(&place_id("p0")).unwrap().len() == 2
    });
    check("edge-gone", Change::DeletesNear, nothing, |server, _| {
        let edges = server.edges::<Near>();
        !edges
            .exists_between(&place_id("p0"), &place_id("p8"))
            .unwrap()
    });
    check("search", Change::SetsPlace, nothing, |server, _| {
        let found = |server: &Server| {
            let index = server.search_index();
            !index
                .search(Place::ENTITY_NAME_STATIC, "granary", 9)
                .is_empty()
        };
        (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(5));
            found(server)
        })
    });
}

#[test]
fn a_write_that_rests_on_a_row_of_another() {
    check("parent", Change::SetsPlace, nothing, |_, ctx| {
        ctx.emit_set(&thing("t9", "p1", 1)).is_ok()
    });
    check("cascade", Change::SetsThing, nothing, |server, ctx| {
        ctx.emit_del(&place("p0", "barn")).unwrap();
        server.entity_snapshot::<Thing>(&thing_id("t1")).is_none()
    });
    check("cascade-gone", Change::DeletesThing, nothing, |_, ctx| {
        ctx.emit_del(&place("p0", "barn")).is_ok()
    });
    check("same-again", Change::SetsThing, nothing, |_, ctx| {
        ctx.emit_set(&thing("t1", "p0", 5)).is_ok()
    });
    check("endpoint", Change::SetsPlace, nothing, |_, ctx| {
        ctx.emit_set(&near("n9", "p1", "p0")).is_ok()
    });
    check(
        "deleted-already",
        Change::DeletesThing,
        nothing,
        |_, ctx| {
            let ids = vec![thing_id("t0")];
            let deleted = DeleteThings { ids }.execute(ctx.clone()).unwrap();
            deleted.deleted_count == 0
        },
    );
}

#[test]
fn another_command_the_permissions_and_what_a_command_says_itself() {
    check("called", Change::SetsThing, nothing, |_, ctx| {
        ctx.execute_command(ReadThings {}).unwrap().rows == 2
    });
    check("permissions", Change::SetsTag, nothing, |_, _| true);
    let (held, cell) = flume::bounded(1);
    let watch = move |life: &mut Life| {
        let request = context(&life.server, "ben").req.clone();
        let count = life.server.report(CountAllThings {}, request);
        held.send(count).unwrap();
    };
    let count = std::sync::OnceLock::new();
    check("out-of-sight", Change::SetsThing, watch, move |_, ctx| {
        ctx.read_out_of_sight();
        let count = count.get_or_init(|| cell.recv().unwrap());
        count.get().count == 2
    });
}

/// Another row, another type and what is on the disk already.
#[test]
fn who_saw_nothing_of_it_does_not_wait() {
    let life = Life::open("others");
    let first = context(&life.server, "ann");
    let answers = |see: fn(&Server, &CommandContext) -> bool| {
        let server = Arc::clone(&life.server);
        let answered = spawn(move || {
            let ctx = context(&server, "ben");
            let (seen, unstored) = server.operate(|| see(&server, &ctx));
            assert!(seen);
            unstored.wait()
        });
        assert_eq!(answered.recv_timeout(Duration::from_secs(5)), Ok(Ok(())));
    };
    let ((), running) = life.server.operate(|| {
        first.emit_set(&thing("t1", "p0", 5)).unwrap();
        answers(|server, _| server.entity_snapshot::<Thing>(&thing_id("t0")).is_some());
        answers(|_, ctx| {
            let ids = vec![thing_id("t0")];
            ctx.exec_query(GetThingsByIds { ids }).unwrap().len() == 1
        });
        answers(|_, ctx| {
            let id = thing_id("t0");
            ctx.exec_report(GetThingById { id }).unwrap().is_some()
        });
        answers(|_, ctx| {
            let ids = vec![place_id("p0")];
            let places = ctx.exec_query(GetPlacesByIds { ids }).unwrap().len();
            let id = place_id("p0");
            places == 1 && ctx.exec_report(GetPlaceById { id }).unwrap().is_some()
        });
        answers(|_, ctx| ctx.exec_query(GetAllStoreTags {}).unwrap().is_empty());
        answers(|_, ctx| ctx.emit_set(&thing("t2", "p0", 5)).is_ok());
        answers(|_, ctx| ctx.emit_set(&place("p7", "ford")).is_ok());
    });
    running.wait().unwrap();
    life.close();
}

/// Two that read each other's rows, and one that waits for the answer of
/// another that rests on it.
#[test]
fn nobody_waits_for_ever() {
    let life = Life::open("each-other");
    let run = |own: &'static str, other: &'static str, meet: Arc<std::sync::Barrier>| {
        let server = Arc::clone(&life.server);
        spawn(move || {
            let ctx = context(&server, own);
            let ((), unstored) = server.operate(|| {
                ctx.emit_set(&thing(own, "p0", 1)).unwrap();
                meet.wait();
                let id = thing_id(other);
                assert!(server.entity_snapshot::<Thing>(&id).is_some());
                meet.wait();
            });
            unstored.wait()
        })
    };
    let meet = Arc::new(std::sync::Barrier::new(2));
    let both = [run("x", "y", meet.clone()), run("y", "x", meet)];
    for one in both {
        assert_eq!(one.recv_timeout(Duration::from_secs(5)), Ok(Ok(())));
    }
    life.close();

    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(2)),
        ..StoreOptions::default()
    };
    let (store, _control, path) = open("seen-network", options);
    let server = serve(&store);
    let ctx = context(&server, "ann");
    let ((), outer) = server.operate(|| {
        ctx.emit_set(&place("p1", "barn")).unwrap();
        let called = Arc::clone(&server);
        let inner = spawn(move || {
            let ctx = context(&called, "ben");
            let run = || called.entity_snapshot::<Place>(&place_id("p1")).is_some();
            let (seen, unstored) = called.operate(run);
            drop(ctx);
            (seen, unstored.wait())
        });
        let (seen, answer) = inner.recv_timeout(LIMIT).unwrap();
        let Err(NotStored::RestsOn(why)) = answer else {
            panic!("{answer:?}");
        };
        assert!(seen && why.contains("has not ended"), "{why}");
    });
    outer.wait().unwrap();
    drop((server, ctx));
    common::held::close(store, &path);
}

/// While the disk is late the store keeps only the last value that a device
/// sent. Who read that one is stored after it, also a part of a command.
#[test]
fn a_value_that_is_kept_back_is_stored_before_who_read_it() {
    for stands in [false, true] {
        let options = StoreOptions {
            max_pending: std::num::NonZeroU64::new(1),
            ..StoreOptions::default()
        };
        let (store, control, path) = open("seen-kept", options);
        let server = serve(&store);
        server.set(&place("p0", "barn")).unwrap();
        store.flush().unwrap();
        let release = Release(Arc::clone(&control));
        control.set(|disk| disk.hold = true);
        server.set(&place("p1", "one")).unwrap();
        control.until_holds(1);
        for size in 0..5 {
            server.set(&thing("t1", "p0", size)).unwrap();
        }
        let ctx = context(&server, "ann");
        let ((), unstored) = server.operate(|| {
            let row = server.entity_snapshot::<Thing>(&thing_id("t1")).unwrap();
            assert_eq!(row.size, 4);
            ctx.emit_set(&place("p2", "two")).unwrap();
            if stands {
                ctx.what_i_wrote_stands();
            }
        });
        drop(release);
        unstored.wait().unwrap();
        let ids = control.ids();
        let of = |id: &str| ids.iter().rposition(|held| held == id).unwrap();
        assert!(of("t1") < of("p2"), "{stands}: {ids:?}");
        assert!(
            ids.iter().filter(|id| *id == "t1").count() < 5,
            "none was kept"
        );
        drop((server, ctx));
        common::held::close(store, &path);
    }
}

/// A saga writes a row because of an event. It read nothing, and rests on the
/// command that made the event.
#[test]
fn what_a_saga_writes_is_stored_with_what_set_it_off() {
    let life = Life::open("saga");
    let first = command(&life.server, "ann", "cause");
    let ((), running) = life.server.operate(|| {
        first.emit_set(&thing("t1", "p0", 5)).unwrap();
        let server = Arc::clone(&life.server);
        let done = spawn(move || {
            let (done, unstored) = server.operate(|| {
                let caused = CausedSagaCommand::new(steps::PutTag {}, "cause".into());
                Box::new(caused).execute_boxed(context(&server, "ben"))
            });
            done.unwrap();
            // Nobody waits for the answer to a saga.
            drop(unstored);
        });
        done.recv_timeout(LIMIT).unwrap();
        std::thread::sleep(QUIET);
        assert!(!life.control.ids().contains(&"g1".into()), "it went first");
    });
    running.wait().unwrap();
    life.store.flush().unwrap();
    let ids = life.control.ids();
    let of = |id: &str| ids.iter().position(|held| held == id).unwrap();
    assert!(of("t1") < of("g1"), "{ids:?}");
    drop(first);
    life.close();
}

/// A command in steps. Who saw the first step waits for that alone.
#[test]
fn what_a_command_says_stands_is_waited_for_no_longer() {
    let life = Life::open("stands");
    let ctx = context(&life.server, "ann");
    let sees = |id: &'static str| {
        let server = Arc::clone(&life.server);
        spawn(move || {
            let see = || server.entity_snapshot::<Thing>(&thing_id(id)).is_some();
            let (seen, unstored) = server.operate(see);
            assert!(seen, "{id}");
            unstored.wait()
        })
    };
    let ((), running) = life.server.operate(|| {
        ctx.emit_set(&thing("s1", "p0", 1)).unwrap();
        ctx.emit_set(&thing("s2", "p0", 1)).unwrap();
        let first = sees("s1");
        assert!(first.recv_timeout(QUIET).is_err());
        ctx.what_i_wrote_stands();
        assert_eq!(first.recv_timeout(LIMIT), Ok(Ok(())));
        assert!(life.control.ids().ends_with(&["s1".into(), "s2".into()]));
        ctx.emit_set(&thing("s3", "p0", 1)).unwrap();
        let next = sees("s3");
        assert!(next.recv_timeout(QUIET).is_err());
        assert!(!life.control.ids().contains(&"s3".into()));
        assert_eq!(sees("s2").recv_timeout(LIMIT), Ok(Ok(())));
    });
    running.wait().unwrap();
    assert!(life.control.ids().contains(&"s3".into()));
    drop(ctx);
    life.close();
}

/// Only the command that somebody sent knows what is a whole.
#[test]
fn a_command_that_another_one_calls_cannot_say_that_it_stands() {
    let life = Life::open("called-stands");
    let ctx = context(&life.server, "ann");
    let ((), running) = life.server.operate(|| {
        ctx.emit_set(&thing("s1", "p0", 1)).unwrap();
        ctx.execute_command(steps::Stand {}).unwrap();
        std::thread::sleep(QUIET);
        assert!(!life.control.ids().contains(&"s1".into()));
    });
    running.wait().unwrap();
    drop(ctx);
    life.close();
}

mod steps {
    use myko::{
        command::{CommandContext, CommandError, CommandHandler},
        prelude::*,
    };

    #[myko_command]
    pub struct PutTag {}

    impl CommandHandler for PutTag {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.emit_set(&super::StoreTag {
                id: "g1".into(),
                label: "new".into(),
            })
        }
    }

    #[myko_command]
    pub struct Stand {}

    impl CommandHandler for Stand {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.what_i_wrote_stands();
            Ok(())
        }
    }
}

/// Commands that write a row at the same moment, for many rows. A start shows
/// what the memory showed last.
#[test]
fn the_disk_has_the_writes_of_a_row_in_the_order_of_the_memory() {
    const ROWS: i64 = 4_000;
    let shown = |server: &Server| -> Vec<Option<i64>> {
        let one = |row: i64| {
            let id = thing_id(&format!("o{row}"));
            server.entity_snapshot::<Thing>(&id).map(|row| row.size)
        };
        (0..ROWS).map(one).collect()
    };
    let life = Life::open("order");
    let meet = std::sync::Barrier::new(6);
    std::thread::scope(|scope| {
        for own in 0..6 {
            let (server, meet) = (&life.server, &meet);
            scope.spawn(move || {
                let ctx = context(server, "ann");
                for row in 0..ROWS {
                    meet.wait();
                    let row = thing(&format!("o{row}"), "p0", own);
                    let write = || match own {
                        0 => ctx.emit_del(&row).unwrap(),
                        _ => ctx.emit_set(&row).unwrap(),
                    };
                    drop(server.operate(write));
                }
            });
        }
    });
    let memory = shown(&life.server);
    let Life {
        store,
        control,
        path,
        server,
        held,
    } = life;
    drop((held, server));
    store.close().unwrap();
    drop(store);
    let store = open_again(&control, &path, StoreOptions::default());
    let server = serve(&store);
    assert_eq!(shown(&server), memory);
    drop(server);
    common::held::close(store, &path);
}
