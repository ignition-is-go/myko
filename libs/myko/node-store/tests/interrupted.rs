//! A command that a crash interrupted: where it is shown, how it is undone, and
//! how an operator says that this was dealt with.
//!
//! A crash here is a second server that starts on the disk as one commit of the
//! first one left it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use basket::{InBasket, InBasketId};
use common::{
    edited::{EditedRow, EditedRowId},
    held::{self, Control, LIMIT, note},
    user::{command, session},
};
use egg::{InEgg, InEggId};
use feather::InFeather;
use myko::{
    command::{CommandContext, CommandError, CommandHandler as _},
    entities::{
        framework_reports::{GetInterruptedCommands, SeeInterruptedCommands},
        undo::{GetUndoTransactions, UndoTransaction},
    },
    prelude::*,
    server::{InterruptedCommand, MykoServerContext, Operation, WriteAuthority},
    wire::{MEvent, MEventType},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};
use nest::{InNest, InNestId};
use string::InString;

mod nest {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct InNest {
        pub name: String,
    }
}

mod egg {
    use myko::prelude::*;

    use super::nest::{InNest, InNestId};

    #[myko_item(undoable)]
    pub struct InEgg {
        #[belongs_to(InNest)]
        pub nest_id: InNestId,
    }
}

mod feather {
    use myko::prelude::*;

    use super::egg::{InEgg, InEggId};

    /// Belongs to what belongs to the nest.
    #[myko_item(undoable)]
    pub struct InFeather {
        #[belongs_to(InEgg)]
        pub egg_id: InEggId,
    }
}

mod string {
    use myko::{
        graph::{ConcreteEndpoint, Directed, GraphEdge},
        prelude::*,
    };

    use super::nest::{InNest, InNestId};

    /// An edge, which goes with either of its ends.
    #[myko_item(undoable)]
    pub struct InString {
        pub from_id: InNestId,
        pub to_id: InNestId,
    }

    #[myko_edge]
    impl GraphEdge for InString {
        type Ends = Directed<ConcreteEndpoint<InNest>, ConcreteEndpoint<InNest>>;

        fn ends(&self) -> (InNestId, InNestId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}

pub mod label {
    use myko::prelude::*;

    use super::nest::{InNest, InNestId};

    /// There is one for each nest.
    #[myko_item(undoable)]
    pub struct InLabel {
        #[ensure_for(InNest)]
        pub nest_id: InNestId,
    }
}

mod basket {
    use myko::prelude::*;

    use super::apple::InAppleId;

    #[myko_item(undoable)]
    pub struct InBasket {
        #[owns_many(InApple)]
        pub apples: Vec<InAppleId>,
    }
}

mod apple {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct InApple {
        pub n: i64,
    }
}

const NO_WAIT: StoreOptions = StoreOptions {
    max_pending: None,
    retry_delay: Duration::from_millis(5),
    flush_limit: Some(Duration::from_secs(60)),
    stall_limit: None,
    raise_logged_every: None,
    gap: Duration::ZERO,
};

struct Life {
    store: Arc<NodeStore>,
    control: Arc<Control>,
    path: PathBuf,
    started: MykoServer,
    server: Arc<MykoServerContext>,
}

impl Life {
    fn open(name: &str) -> Self {
        let (store, control, path) = held::open(name, NO_WAIT);
        Self::on(store, control, path)
    }

    fn on(store: Arc<NodeStore>, control: Arc<Control>, path: PathBuf) -> Self {
        let started = MykoServer::builder().with_store(store.clone()).build();
        started.load_store().unwrap();
        started.establish_relations();
        let server = Arc::new(started.ctx());
        Self {
            store,
            control,
            path,
            started,
            server,
        }
    }

    /// Runs `work` as a command of `user` to its answer.
    fn run(&self, user: &str, tx: &str, work: impl FnOnce(&CommandContext)) {
        let ctx = command(&self.server, user, tx);
        let ((), unstored) = self.server.operate(|| work(&ctx));
        unstored.wait().unwrap();
    }

    /// What a crash now leaves.
    fn crash(&self, name: &str) -> Self {
        let end = *self.control.ends().last().unwrap();
        self.crash_at(end, name)
    }

    fn crash_at(&self, end: usize, name: &str) -> Self {
        let (control, path) = held::cut(&self.control, &self.path, end, name);
        let store = held::open_again(&control, &path, NO_WAIT);
        Self::on(store, control, path)
    }

    /// Ends this server, and starts one on what it left.
    fn restart(self) -> Self {
        let Self {
            store,
            control,
            path,
            started,
            server,
        } = self;
        drop((started, server));
        store.close().unwrap();
        drop(store);
        let store = held::open_again(&control, &path, NO_WAIT);
        Self::on(store, control, path)
    }

    fn close(self) {
        drop((self.started, self.server));
        held::close(self.store, &self.path);
    }

    fn undo(&self, user: &str, of: &str, tx: &str) -> Result<usize, CommandError> {
        let undo = UndoTransaction {
            transaction_id: of.into(),
        };
        undo.execute(command(&self.server, user, tx))
            .map(|undone| undone.events_applied)
    }

    fn see(&self, ids: Vec<Arc<str>>) -> Result<usize, CommandError> {
        let ctx = command(&self.server, "op", "see");
        let (seen, unstored) = self
            .server
            .operate(|| SeeInterruptedCommands { ids }.execute(ctx));
        unstored.wait().unwrap();
        seen
    }

    fn value(&self, id: &str) -> Option<i64> {
        let id = EditedRowId::from(id);
        let row = self.server.entity_snapshot::<EditedRow>(&id);
        row.map(|row| row.value)
    }

    fn only(&self) -> InterruptedCommand {
        let mut listed = self.server.interrupted_commands();
        assert_eq!(listed.len(), 1, "{listed:?}");
        listed.remove(0)
    }

    fn trouble(&self) -> Option<String> {
        self.store.persister().health().trouble()
    }

    /// Each transaction of `user`, and whether it was interrupted.
    fn history(&self, user: &str) -> Vec<(String, bool)> {
        let ctx = command(&self.server, user, "history");
        let page = GetUndoTransactions { limit: 10 }.execute(ctx).unwrap();
        page.entries
            .iter()
            .map(|entry| (entry.transaction_id.to_string(), entry.interrupted))
            .collect()
    }

    fn count(&self, ty: &str) -> usize {
        let rows = self.server.registry.get(ty);
        rows.map_or(0, |rows| rows.snapshot().len())
    }
}

fn set(ctx: &CommandContext, id: &str, value: i64) {
    let id = id.into();
    ctx.emit_set(&EditedRow { value, id }).unwrap();
}

/// The command wrote two of its three rows. The health, the list and
/// the history of the person say so, and it can be undone.
#[test]
fn it_is_shown_everywhere_and_the_person_can_undo_it() {
    let life = Life::open("interrupted-shown");
    life.run("ann", "t0", |ctx| set(ctx, "a", 1));
    let mut after = None;
    life.run("ann", "t1", |ctx| {
        set(ctx, "a", 2);
        set(ctx, "b", 2);
        life.store.flush().unwrap();
        after = Some(life.crash("interrupted-shown-cut"));
        set(ctx, "c", 2);
    });
    life.close();
    let life = after.unwrap();
    let values = ["a", "b", "c"].map(|id| life.value(id));
    assert_eq!(values, [Some(2), Some(2), None]);
    let one = life.only();
    assert_eq!(&*one.transaction_id, "t1");
    assert_eq!(one.user_id.as_deref(), Some("ann"));
    let rows: Vec<_> = one.rows.iter().map(|row| &*row.id).collect();
    assert_eq!(rows, ["a", "b"]);
    assert!(!one.seen);
    assert!(life.trouble().unwrap().contains(&*one.id));
    let reported = command(&life.server, "op", "report")
        .exec_report(GetInterruptedCommands {})
        .unwrap();
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].id, one.id);
    assert_eq!(
        life.history("ann"),
        [("t1".into(), true), ("t0".into(), false)]
    );
    assert!(life.history("ben").is_empty());

    // Everything goes on, and a restart changes nothing.
    life.run("ben", "t2", |ctx| set(ctx, "d", 1));
    let life = life.restart();
    assert_eq!(life.only(), one);
    assert_eq!(life.undo("ann", "t1", "u1").unwrap(), 2);
    let values = ["a", "b", "c", "d"].map(|id| life.value(id));
    assert_eq!(values, [Some(1), None, None, Some(1)]);

    // An operator says that this was dealt with.
    assert!(life.trouble().is_some());
    let error = life.see(vec!["nobody".into()]).unwrap_err();
    assert!(error.message.contains("nobody"), "{error:?}");
    // A command that runs is stored in parts too, and is not one of them.
    life.run("ben", "t3", |ctx| {
        set(ctx, "e", 1);
        life.store.flush().unwrap();
        let seen = std::thread::scope(|scope| {
            let see = scope.spawn(|| life.see(vec![one.id.clone()]));
            see.join().unwrap()
        });
        assert_eq!(seen.unwrap(), 1);
        assert_eq!(life.only().id, one.id);
        assert_eq!(life.trouble(), None);
    });
    assert_eq!(life.trouble(), None);
    assert!(life.only().seen);
    let life = life.restart();
    assert!(life.only().seen);
    assert_eq!(life.trouble(), None);
    life.close();
}

/// Others built on what it wrote, so an undo says which rows are in the way and
/// takes nothing back.
#[test]
fn who_changed_its_rows_since_is_in_the_way_of_an_undo() {
    let life = Life::open("interrupted-changed");
    let mut after = None;
    life.run("ann", "t1", |ctx| {
        set(ctx, "a", 1);
        set(ctx, "b", 1);
        life.store.flush().unwrap();
        after = Some(life.crash("interrupted-changed-cut"));
        set(ctx, "c", 1);
    });
    life.close();
    let life = after.unwrap();
    life.run("ben", "t2", |ctx| set(ctx, "b", 5));
    let error = life.undo("ann", "t1", "u1").unwrap_err();
    assert!(error.message.contains("conflicts"), "{error:?}");
    assert_eq!((life.value("a"), life.value("b")), (Some(1), Some(5)));
    // Once that is undone, it can be.
    assert_eq!(life.undo("ben", "t2", "u2").unwrap(), 1);
    assert_eq!(life.undo("ann", "t1", "u3").unwrap(), 2);
    assert_eq!((life.value("a"), life.value("b")), (None, None));
    life.close();
}

/// A thread of the server has no person. It is listed all the same, and an
/// operator can say that it was seen.
#[test]
fn a_command_of_nobody_is_listed_too() {
    let life = Life::open("interrupted-nobody");
    let mut after = None;
    let ((), unstored) = Operation::run(|| {
        life.store.persister().persist(note("n1")).unwrap();
        life.store.flush().unwrap();
        after = Some(life.crash("interrupted-nobody-cut"));
        life.store.persister().persist(note("n2")).unwrap();
    });
    unstored.wait().unwrap();
    life.close();
    let life = after.unwrap();
    let one = life.only();
    assert_eq!(one.user_id, None);
    assert_eq!(&*one.rows[0].id, "n1");
    assert!(life.trouble().is_some());
    life.see(vec![one.id]).unwrap();
    assert_eq!(life.trouble(), None);
    life.close();
}

/// A command that stands in the way of nobody: its end is in the same commit
/// as its last write, at each commit that a crash can leave.
#[test]
fn a_command_with_an_answer_is_never_listed() {
    let life = Life::open("interrupted-answered");
    for number in 0..20 {
        life.run("ann", &format!("t{number}"), |ctx| {
            set(ctx, "a", number);
            if number % 2 == 0 {
                life.store.flush().unwrap();
            }
            set(ctx, "b", number);
        });
        let after = life.crash(&format!("interrupted-answered-{number}"));
        assert!(after.server.interrupted_commands().is_empty(), "{number}");
        assert_eq!(after.trouble(), None);
        after.close();
    }
    life.close();
}

/// Flushes all the time, and returns `work` with where the commits ended.
fn split(life: &Life, work: impl FnOnce()) -> Vec<usize> {
    /// Also when `work` or a flush panics, so that nobody flushes for ever.
    struct Ends<'a>(&'a AtomicBool);
    impl Drop for Ends<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let ended = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _ends = Ends(&ended);
        for _ in 0..2 {
            scope.spawn(|| {
                while !ended.load(Ordering::SeqCst) {
                    life.store.flush().unwrap();
                }
            });
        }
        work();
    });
    life.control.ends()
}

const MANY: usize = 60;

/// The delete of a row that much belongs to is cut in the middle. The start
/// after it removes the rest as a part of the same command, so that one undo
/// brings everything back.
#[test]
fn a_start_ends_a_delete_that_was_interrupted_and_one_undo_brings_it_back() {
    until_half(Way::Command);
}

/// A client publishes the removal as an event. That is no command, and a crash
/// leaves of it what it leaves of one.
#[test]
fn a_removal_that_a_client_publishes_is_ended_and_undone_like_a_command() {
    until_half(Way::Event);
}

/// The server removes the row itself, as that of a client that is gone. No
/// person did it, so it is listed, and nobody can undo it.
#[test]
fn a_removal_by_the_server_is_ended_like_a_command() {
    until_half(Way::Server);
    until_half(Way::Replacement);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Command,
    Event,
    Server,
    /// The server removes it in a call that can also write rows.
    Replacement,
}

fn until_half(way: Way) {
    // A delete can be faster than any commit.
    let half = (0..50).find(|_| half_deletes(way) > 0);
    assert!(half.is_some(), "no commit went through the delete");
}

/// Applies events that a client of `user` sent together.
fn publish(life: &Life, user: &str, events: Vec<MEvent>) {
    let writer = WriteAuthority::Caller(session(user));
    let events = life.server.parse_events(events);
    let applied = life.server.apply_item_event_batch_as(&writer, events);
    applied.unwrap();
}

/// Makes two nests, and much that goes with the first.
fn build(life: &Life) {
    life.run("ann", "made", |ctx| {
        for id in ["n", "other"] {
            let name = id.to_owned();
            ctx.emit_set(&InNest {
                id: id.into(),
                name,
            })
            .unwrap();
        }
        for number in 0..MANY {
            let id = format!("e{number}");
            ctx.emit_set(&InEgg {
                id: InEggId::from(&*id),
                nest_id: InNestId::from("n"),
            })
            .unwrap();
            ctx.emit_set(&InFeather {
                id: format!("f{number}").as_str().into(),
                egg_id: InEggId::from(&*id),
            })
            .unwrap();
            ctx.emit_set(&InString {
                id: format!("s{number}").as_str().into(),
                from_id: InNestId::from("n"),
                to_id: InNestId::from("other"),
            })
            .unwrap();
        }
    });
}

/// Returns how many cuts left a half delete.
fn half_deletes(way: Way) -> usize {
    let life = Life::open(&format!("interrupted-delete-{way:?}"));
    build(&life);
    let before = life.control.records();
    let all = [2, 2, MANY, MANY, MANY];
    let types = ["InNest", "InLabel", "InEgg", "InFeather", "InString"];
    let counts = |life: &Life| types.map(|ty| life.count(ty));
    assert_eq!(counts(&life), all);
    let from = life.control.committed();
    let nest = InNest {
        id: InNestId::from("n"),
        name: "n".to_owned(),
    };
    let ends = split(&life, || match way {
        Way::Command => life.run("ann", "gone", |ctx| ctx.emit_del(&nest).unwrap()),
        Way::Event => {
            let event = MEvent::from_item(&nest, MEventType::DEL, "client");
            publish(&life, "ann", vec![event]);
        }
        Way::Server => life.server.del(&nest).unwrap(),
        Way::Replacement => {
            let nest: Arc<dyn AnyItem> = Arc::new(nest.clone());
            life.server.replace_batch_any([], [nest]).unwrap();
        }
    });
    life.store.flush().unwrap();
    drop(before);
    let gone = [1, 1, 0, 0, 0];
    assert_eq!(counts(&life), gone);

    // Every commit that has a part of it.
    let last = *ends.last().unwrap();
    let cuts: Vec<_> = ends
        .into_iter()
        .filter(|end| *end > from && *end < last)
        .collect();
    let mut half = 0;
    let step = cuts.len().div_ceil(12).max(1);
    for (number, end) in cuts.into_iter().step_by(step).enumerate() {
        let life = life.crash_at(end, &format!("interrupted-delete-{way:?}-{number}"));
        let listed = life.server.interrupted_commands();
        if listed.is_empty() {
            // The commit has all of it, or it is one of a statement.
            assert!(
                [all, gone].contains(&counts(&life)),
                "{end}: {:?}",
                counts(&life)
            );
            life.close();
            continue;
        }
        half += 1;
        assert_eq!(counts(&life), gone, "{end}");
        let (name, user) = match way {
            Way::Command => ("a command without a name", Some("ann")),
            Way::Event => ("DEL InNest", Some("ann")),
            Way::Server | Way::Replacement => ("DEL InNest", None),
        };
        assert_eq!(
            (&*listed[0].command, listed[0].user_id.as_deref()),
            (name, user)
        );
        let gone_by = Arc::clone(&listed[0].transaction_id);
        assert_eq!(&*gone_by == "gone", way == Way::Command);
        assert_eq!(listed[0].rows.len(), 2 + 3 * MANY, "{end}");
        assert!(life.trouble().is_some());
        // Another crash, while this start removed the rest.
        for new in life.control.ends() {
            let cut = end + new;
            let again = life.crash_at(cut, &format!("interrupted-delete-{way:?}-again"));
            assert_eq!(counts(&again), gone, "{end} {cut}");
            assert_eq!(again.only(), listed[0], "{end} {cut}");
            again.close();
        }
        // One more start changes nothing.
        let life = life.restart();
        assert_eq!(life.only(), listed[0]);
        if user.is_some() {
            let undone = life.undo("ann", &gone_by, "u1").unwrap();
            assert_eq!(undone, 2 + 3 * MANY, "{end}");
            assert_eq!(counts(&life), all, "{end}");
        } else {
            life.undo("ann", &gone_by, "u1").unwrap_err();
        }
        life.close();
    }
    life.close();
    half
}

/// A client sends events together, and one of them removes a row. A part of
/// them is listed, and one undo takes it back.
#[test]
fn events_that_a_client_sends_together_with_a_removal_are_one_command() {
    let row = |id: &str, value| EditedRow {
        id: id.into(),
        value,
    };
    let event = |row, change| MEvent::from_item(&row, change, "client");
    let mut half = 0;
    for _ in 0..400 {
        let life = Life::open("interrupted-together");
        life.run("ann", "made", |ctx| set(ctx, "old", 1));
        let from = life.control.committed();
        let ends = split(&life, || {
            let mut events = vec![event(row("new", 1), MEventType::SET)];
            // More than one flush takes in, also when signing is slow.
            for number in 0..MANY {
                events.push(event(row(&format!("m{number}"), 1), MEventType::SET));
            }
            events.push(event(row("old", 1), MEventType::DEL));
            publish(&life, "ann", events);
        });
        life.store.flush().unwrap();
        assert_eq!((life.value("new"), life.value("old")), (Some(1), None));
        for end in ends.into_iter().filter(|end| *end > from) {
            let after = life.crash_at(end, "interrupted-together-cut");
            let values = (after.value("new"), after.value("old"));
            if values == (Some(1), Some(1)) {
                half += 1;
                let one = after.only();
                assert_eq!(&*one.command, "DEL EditedRow");
                let undone = after.undo("ann", &one.transaction_id, "u1").unwrap();
                assert_eq!(undone, one.rows.len());
                assert_eq!((after.value("new"), after.value("old")), (None, Some(1)));
            }
            after.close();
        }
        life.close();
        if half > 0 {
            break;
        }
    }
    assert!(half > 0, "no commit went through the events");
}

/// A thread that a command left behind removes a row. That stays a part of the
/// transaction of the command, so the person sees one thing to undo.
#[test]
fn what_a_command_removes_after_its_end_is_of_its_transaction() {
    let life = Life::open("interrupted-later");
    let nest = InNest {
        id: InNestId::from("n"),
        name: "n".to_owned(),
    };
    life.run("ann", "made", |ctx| ctx.emit_set(&nest).unwrap());
    command(&life.server, "ann", "gone")
        .emit_del(&nest)
        .unwrap();
    life.store.flush().unwrap();
    let rows = |life: &Life| (life.count("InNest"), life.count("InLabel"));
    assert_eq!(rows(&life), (0, 0));
    let life = life.restart();
    assert_eq!(
        life.history("ann"),
        [("gone".into(), false), ("made".into(), false)]
    );
    assert_eq!(life.undo("ann", "gone", "u1").unwrap(), 2);
    assert_eq!(rows(&life), (1, 1));
    life.close();
}

/// The server makes a row, and that sets off the one that its type ensures.
#[test]
fn a_new_row_that_sets_off_another_is_listed_when_a_crash_cuts_it() {
    let nest = InNest {
        id: InNestId::from("n"),
        name: "n".to_owned(),
    };
    let mut cut = false;
    for _ in 0..400 {
        let life = Life::open("interrupted-new");
        let from = life.control.committed();
        let ends = split(&life, || life.server.set(&nest).unwrap());
        life.store.flush().unwrap();
        for end in ends.into_iter().filter(|end| *end > from) {
            let after = life.crash_at(end, "interrupted-new-cut");
            for one in after.server.interrupted_commands() {
                assert_eq!(&*one.command, "SET InNest");
                cut = true;
            }
            assert_eq!(after.count("InNest"), after.count("InLabel"));
            after.close();
        }
        life.close();
        if cut {
            break;
        }
    }
    assert!(cut, "no commit went through it");
}

/// A client sets a row again and again whose type ensures another one. Each
/// value replaces the last one that waits, as one of any other type does.
#[test]
fn a_live_value_of_a_type_that_ensures_rows_is_no_command() {
    let options = StoreOptions {
        max_pending: std::num::NonZeroU64::new(1),
        ..NO_WAIT
    };
    let (store, control, path) = held::open("interrupted-live", options);
    let life = Life::on(store, control, path);
    let _release = held::Release(Arc::clone(&life.control));
    let name = |number: i32| InNest {
        id: InNestId::from("n"),
        name: number.to_string(),
    };
    let publish = |number| {
        let event = MEvent::from_item(&name(number), MEventType::SET, "device");
        life.server.apply_event(event).unwrap();
    };
    publish(0);
    life.store.flush().unwrap();
    life.control.set(|disk| disk.hold = true);
    (1..100).for_each(publish);
    let waits = life.store.status().pending;
    assert!(waits < 10, "{waits} writes wait");
    life.control.set(|disk| disk.hold = false);
    life.store.flush().unwrap();
    assert_eq!(life.count("InLabel"), 1);
    life.close();
}

/// A start removes rows whose parent is gone, with what belongs to them. A
/// crash cuts that start, and the next one ends it.
#[test]
fn a_removal_by_a_start_is_listed_when_a_crash_cuts_it() {
    let life = Life::open("interrupted-start");
    life.run("ann", "made", |ctx| {
        let nest_id = InNestId::from("nobody");
        let id = InEggId::from("e");
        ctx.emit_set(&InEgg { nest_id, id }).unwrap();
        for number in 0..MANY {
            let id = format!("f{number}").as_str().into();
            let egg_id = InEggId::from("e");
            ctx.emit_set(&InFeather { egg_id, id }).unwrap();
        }
    });
    let mut cut = false;
    for round in 0..400 {
        let end = *life.control.ends().last().unwrap();
        let started = life.crash_at(end, "interrupted-start-first");
        started.store.flush().unwrap();
        for new in started.control.ends() {
            let after = started.crash_at(end + new, "interrupted-start-cut");
            assert_eq!((after.count("InEgg"), after.count("InFeather")), (0, 0));
            for one in after.server.interrupted_commands() {
                assert_eq!((&*one.command, one.rows.len()), ("DEL InEgg", 1 + MANY));
                cut = true;
            }
            after.close();
        }
        started.close();
        if cut {
            break;
        }
        assert!(round < 399, "no commit went through the start");
    }
    life.close();
}

/// The same for a row that names what it owns.
#[test]
fn a_start_ends_the_delete_of_an_owner_that_was_interrupted() {
    let life = Life::open("interrupted-owner");
    let apples: Vec<_> = (0..MANY)
        .map(|number| apple::InAppleId::from(&*format!("a{number}")))
        .collect();
    let basket = InBasket {
        id: InBasketId::from("b"),
        apples: apples.clone(),
    };
    life.run("ann", "made", |ctx| {
        for id in apples {
            ctx.emit_set(&apple::InApple { id, n: 1 }).unwrap();
        }
        ctx.emit_set(&basket).unwrap();
    });
    // Its apples go in one batch, so there is one place for a cut.
    let mut half = None;
    for round in 0..400 {
        let gone = format!("gone{round}");
        let from = life.control.committed();
        let ends = split(&life, || {
            life.run("ann", &gone, |ctx| ctx.emit_del(&basket).unwrap());
        });
        let last = *ends.last().unwrap();
        for end in ends.into_iter().filter(|end| *end > from && *end < last) {
            let after = life.crash_at(end, "interrupted-owner-cut");
            if after.server.interrupted_commands().is_empty() {
                after.close();
            } else {
                half = Some((after, gone.clone()));
                break;
            }
        }
        if half.is_some() {
            break;
        }
        life.undo("ann", &gone, &format!("back{round}")).unwrap();
    }
    let (after, gone) = half.expect("no commit went through the delete");
    assert_eq!((after.count("InBasket"), after.count("InApple")), (0, 0));
    assert_eq!(after.only().rows.len(), 1 + MANY);
    assert_eq!(after.undo("ann", &gone, "u1").unwrap(), 1 + MANY);
    assert_eq!((after.count("InBasket"), after.count("InApple")), (1, MANY));
    after.close();
    life.close();
}

/// The command that was interrupted removed the row and made it again. What
/// belongs to the new one stays.
#[test]
fn a_start_removes_nothing_of_a_row_that_was_made_again() {
    let life = Life::open("interrupted-again");
    let nest = InNest {
        id: InNestId::from("n"),
        name: "n".to_owned(),
    };
    life.run("ann", "made", |ctx| ctx.emit_set(&nest).unwrap());
    let mut after = None;
    life.run("ann", "again", |ctx| {
        ctx.emit_del(&nest).unwrap();
        ctx.emit_set(&nest).unwrap();
        ctx.emit_set(&InEgg {
            id: InEggId::from("e"),
            nest_id: InNestId::from("n"),
        })
        .unwrap();
        life.store.flush().unwrap();
        after = Some(life.crash("interrupted-again-cut"));
    });
    life.close();
    let life = after.unwrap();
    assert_eq!(life.server.interrupted_commands().len(), 1);
    assert_eq!((life.count("InNest"), life.count("InEgg")), (1, 1));
    life.close();
}

/// A batch that a caller hands over as one is one item. No commit goes through
/// it, however often somebody flushes.
#[test]
fn no_commit_goes_through_a_batch() {
    let life = Life::open("interrupted-batch");
    let from = life.control.committed();
    let ends = split(&life, || {
        for round in 0..30 {
            life.run("ann", &format!("t{round}"), |ctx| {
                let rows: Vec<_> = (0..200)
                    .map(|number| EditedRow {
                        id: format!("{round}-{number}").as_str().into(),
                        value: 1,
                    })
                    .collect();
                ctx.emit_set_batch(&rows).unwrap();
                set(ctx, "after", round);
            });
        }
    });
    let mut last = 0;
    let mut cuts = 0;
    for end in ends.into_iter().filter(|end| *end > from) {
        if end - last < 100 && cuts > 4 {
            continue;
        }
        (last, cuts) = (end, cuts + 1);
        let life = life.crash_at(end, "interrupted-batch-cut");
        let rows = life.count("EditedRow");
        let after = usize::from(life.value("after").is_some());
        assert_eq!((rows - after) % 200, 0, "{end}: {rows} rows");
        life.close();
    }
    assert!(cuts > 5, "{cuts}");
    life.close();
}

/// A flush looks for a place where no command is open, for as long as the
/// setting says.
#[test]
fn a_short_command_stays_whole_unless_the_setting_is_0() {
    for (gap, whole) in [(Duration::from_secs(20), true), (Duration::ZERO, false)] {
        let options = StoreOptions { gap, ..NO_WAIT };
        let (store, control, path) = held::open("interrupted-gap", options);
        let life = Life::on(store, control, path);
        let before = life.control.ends().len();
        life.run("ann", "t1", |ctx| {
            set(ctx, "a", 1);
            let store = Arc::clone(&life.store);
            let beside = held::spawn(move || {
                let persister = store.persister();
                Operation::run(|| persister.persist(note("n")).unwrap())
                    .1
                    .wait()
            });
            if whole {
                let early = beside.recv_timeout(Duration::from_millis(200));
                assert!(early.is_err(), "it went through a short command");
            } else {
                assert_eq!(beside.recv_timeout(LIMIT), Ok(Ok(())));
            }
            set(ctx, "b", 1);
        });
        life.store.flush().unwrap();
        let mut listed = false;
        for (number, end) in life.control.ends()[before..].iter().enumerate() {
            let after = life.crash_at(*end, &format!("interrupted-gap-{number}"));
            listed |= !after.server.interrupted_commands().is_empty();
            after.close();
        }
        assert_eq!(listed, !whole);
        life.close();
    }
}

/// A long command costs the others the wait for a gap once, and not at each
/// answer.
#[test]
fn a_long_command_makes_the_others_wait_once() {
    let gap = Duration::from_millis(500);
    let options = StoreOptions { gap, ..NO_WAIT };
    let (store, control, path) = held::open("interrupted-once", options);
    let life = Life::on(store, control, path);
    // The gap counts from here, however late the other thread starts.
    let began = Instant::now();
    life.run("ann", "long", |ctx| {
        set(ctx, "a", 0);
        let store = Arc::clone(&life.store);
        let beside = held::spawn(move || {
            let persister = store.persister();
            for number in 0..20 {
                let write = || persister.persist(note(&format!("n{number}"))).unwrap();
                Operation::run(write).1.wait().unwrap();
            }
            began.elapsed()
        });
        // It goes on, so that each flush has a write of it.
        let took = loop {
            set(ctx, "a", 1);
            match beside.recv_timeout(Duration::from_millis(2)) {
                Ok(took) => break took,
                Err(flume::RecvTimeoutError::Timeout) => {}
                Err(gone) => panic!("{gone}"),
            }
        };
        assert!(took >= gap, "{took:?}");
        assert!(took < gap * 4, "{took:?}");
    });
    life.close();
}

/// A crash can leave a later write in one journal without an earlier one in
/// another, so a server has one.
#[test]
fn a_server_with_two_journals_does_not_start() {
    let (first, _, one) = held::open("interrupted-journal-1", NO_WAIT);
    let (second, _, two) = held::open("interrupted-journal-2", NO_WAIT);
    let server = MykoServer::builder()
        .with_store(first.clone())
        .with_persister_override("EditedRow", second.persister())
        .build();
    let error = server.load_store().unwrap_err();
    assert!(error.contains("2 journals"), "{error}");
    assert!(!server.is_ready());
    drop(server);
    held::close(first, &one);
    held::close(second, &two);
}
