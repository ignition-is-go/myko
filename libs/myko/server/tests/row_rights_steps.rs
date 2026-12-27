//! Each part of the rule that a reader sees whole steps only, with the race
//! that it closes held open by a hook.
//!
//! A step is what one write stores. Every test stops one thread at a named
//! place, lets another thread read, and says what that reader may get.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::similar_names,
    clippy::significant_drop_tightening,
    clippy::items_after_statements
)]

mod row_rights_model;

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::ThreadId,
    time::Duration,
};

use myko::{
    hyphae::{Gettable as _, MapDiff, scheduler::Domain},
    item::AnyItem,
    prelude::{GraphQuerying as _, Querying as _, Reporting as _, Searching as _, ToValue},
    relationship::{AncestryIndex, Moved},
    server::MykoServerContext,
    store::hooks::{self, Place},
    wire::MEventType,
};
use myko_auth::Content;
use myko_server::MykoServer;
use row_rights_model::{
    doc::{CountAllVrDocs, GetAllVrDocs},
    note::GetAllVrNotes,
    *,
};

const SOON: Duration = Duration::from_secs(20);

fn org(id: &str) -> VrOrg {
    VrOrg {
        id: id.into(),
        text: String::new(),
    }
}
fn team(id: &str, org: &str) -> VrTeam {
    VrTeam {
        id: id.into(),
        org_id: org.into(),
        text: String::new(),
    }
}
fn dir(id: &str, team: &str) -> VrDir {
    VrDir {
        id: id.into(),
        team_id: team.into(),
        parent_id: None,
        text: String::new(),
    }
}
fn doc(id: &str, dir: &str, text: &str) -> VrDoc {
    VrDoc {
        id: id.into(),
        dir_id: dir.into(),
        locked: false,
        text: text.into(),
    }
}
fn arc(id: &str, from: &str, to: &str, text: &str) -> VrArc {
    VrArc {
        id: id.into(),
        dir_id: "open".into(),
        from_id: from.into(),
        to_id: to.into(),
        text: text.into(),
    }
}

/// Org `o` holds team `t`, org `o2` holds team `t2`. A reader of these tests
/// has a grant on `o`. Dir `d` is under `under`, and doc `x` in it has `text`.
fn world(under: &str, text: &str) -> (MykoServer, MykoServerContext) {
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    ctx.set(&org("o")).unwrap();
    ctx.set(&org("o2")).unwrap();
    ctx.set(&team("t", "o")).unwrap();
    ctx.set(&team("t2", "o2")).unwrap();
    ctx.set(&dir("d", under)).unwrap();
    ctx.set(&doc("x", "d", text)).unwrap();
    Domain::root().flush();
    (server, ctx)
}

fn reader(ctx: &MykoServerContext, who: &str) -> myko::report::ReportContext {
    context(ctx, who, &Grants::from([("VrOrg", "o".to_owned())]))
}

fn texts(rows: &[Arc<VrDoc>]) -> Vec<String> {
    rows.iter().map(|row| row.text.clone()).collect()
}

fn upsert(id: &str, row: &impl ToValue) -> Frame {
    Frame::Upsert(id.into(), row.to_value().to_string())
}

/// Stops one thread at one place until it is let go.
#[derive(Default)]
struct Stop {
    /// Whether the thread is there, and whether it may go on.
    state: Mutex<(bool, bool)>,
    turn: Condvar,
    thread: Mutex<Option<ThreadId>>,
    left: AtomicUsize,
}

impl Stop {
    /// Stop the thread that calls [`Self::me`] when it reaches `place` for
    /// the `nth` time.
    fn at(place: Place, nth: usize) -> (hooks::Hooked, Arc<Self>) {
        let stop = Arc::new(Self {
            left: AtomicUsize::new(nth),
            ..Self::default()
        });
        let at = stop.clone();
        let hooked = hooks::set(move |reached| {
            if reached != place
                || *at.thread.lock().unwrap() != Some(std::thread::current().id())
                || at.left.load(Ordering::SeqCst) == 0
                || at.left.fetch_sub(1, Ordering::SeqCst) != 1
            {
                return;
            }
            let mut state = at.state.lock().unwrap();
            state.0 = true;
            at.turn.notify_all();
            let _state = at
                .turn
                .wait_timeout_while(state, SOON, |state| !state.1)
                .unwrap();
        });
        (hooked, stop)
    }

    /// The calling thread is the one to stop.
    fn me(&self) {
        *self.thread.lock().unwrap() = Some(std::thread::current().id());
    }

    /// Wait until the thread is stopped.
    fn reached(&self) {
        let state = self.state.lock().unwrap();
        let (state, late) = self
            .turn
            .wait_timeout_while(state, SOON, |state| !state.0)
            .unwrap();
        assert!(!late.timed_out(), "the place was not reached");
        drop(state);
    }

    fn go(&self) {
        self.state.lock().unwrap().1 = true;
        self.turn.notify_all();
    }
}

/// A step has stored the doc and not yet the team that takes the doc away. A
/// read that begins now gets the doc as it is after the whole step.
#[test]
fn a_read_waits_for_a_step_that_is_half_stored() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open");
    let reader = reader(&ctx, "r");
    let (_hooked, stop) = Stop::at(Place::StoredType, 1);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            stop.me();
            let step = [
                event(&doc("x", "d", "SECRET"), MEventType::SET),
                event(&team("t", "o2"), MEventType::SET),
            ];
            ctx.peer_rows().show(&step, |_, _| false).expect("step");
        });
        stop.reached();
        let stored = |entity_type: &str, id: &str| {
            ctx.registry
                .get(entity_type)
                .and_then(|rows| rows.get_value(&id.into()))
                .expect("row")
                .to_value()
        };
        assert_eq!(stored("VrDoc", "x")["text"], "SECRET", "the doc is stored");
        assert_eq!(stored("VrTeam", "t")["orgId"], "o", "the team is not");
        let read = scope.spawn(|| ctx.query_snapshot(GetAllVrDocs {}, reader.req.clone()));
        // A read that does not wait ends within this time.
        std::thread::sleep(Duration::from_millis(100));
        stop.go();
        assert_eq!(texts(&read.join().unwrap()), Vec::<String>::new());
        writer.join().unwrap();
    });
}

/// A walk has read the doc. Then a whole step changes the doc and gives the
/// right to read it. The walk goes on to the place that the step gave. It
/// must not pair the older doc with it.
#[test]
fn a_walk_that_a_step_crosses_is_made_again() {
    let _alone = alone();
    let (_server, ctx) = world("t2", "SECRET");
    let reader = reader(&ctx, "r");
    // The second row that the walk reads is the dir, after the doc.
    let (_hooked, stop) = Stop::at(Place::ReadRow, 2);
    std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            stop.me();
            ctx.query_snapshot(GetAllVrDocs {}, reader.req.clone())
        });
        stop.reached();
        let step = [
            event(&doc("x", "d", "open"), MEventType::SET),
            event(&dir("d", "t"), MEventType::SET),
        ];
        ctx.peer_rows().show(&step, |_, _| false).expect("step");
        stop.go();
        assert_eq!(texts(&read.join().unwrap()), ["open"]);
    });
}

/// As the walk of a row, for an edge and its ends.
#[test]
fn an_edge_and_its_ends_are_read_between_the_same_steps() {
    let _alone = alone();
    let (_server, ctx) = world("t2", "x");
    ctx.set(&dir("open", "t")).unwrap();
    ctx.set(&doc("y", "open", "y")).unwrap();
    ctx.set(&arc("a", "y", "x", "SECRET")).unwrap();
    Domain::root().flush();
    let reader = reader(&ctx, "r");
    let texts = |edges: Vec<Arc<VrArc>>| -> Vec<String> {
        edges.iter().map(|edge| edge.text.clone()).collect()
    };
    assert!(texts(reader.edges::<VrArc>().from(&"y".into()).unwrap()).is_empty());
    // The edge row is read first, then its ends.
    let (_hooked, stop) = Stop::at(Place::ReadRow, 2);
    std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            stop.me();
            reader.edges::<VrArc>().from(&"y".into()).unwrap()
        });
        stop.reached();
        let step = [
            event(&arc("a", "y", "x", "open"), MEventType::SET),
            event(&dir("d", "t"), MEventType::SET),
        ];
        ctx.peer_rows().show(&step, |_, _| false).expect("step");
        stop.go();
        assert_eq!(texts(read.join().unwrap()), ["open"]);
    });
}

/// A reader watches the edges of a doc. Then the policy moves and takes the
/// rights of the reader away, and after that the edge is written. The answer
/// is one of the policy before, so it tells nothing of the edge as it is now.
#[test]
fn an_edge_is_not_told_after_the_policy_moved() {
    let _alone = alone();
    let (_server, ctx) = world("t", "x");
    ctx.set(&dir("open", "t")).unwrap();
    ctx.set(&doc("y", "open", "y")).unwrap();
    ctx.set(&arc("a", "y", "x", "one")).unwrap();
    Domain::root().flush();
    let grants = Grants::from([("VrOrg", "o".to_owned())]);
    let policy = Arc::new(Moving::new(access("r", &grants)));
    let reader = context_under(&ctx, "r", policy.clone());
    let edges = reader.edges::<VrArc>().watch_from(&"y".into()).unwrap();
    let text = || edges.get_value(&"a".into()).map(|edge| edge.text.clone());
    assert_eq!(text().as_deref(), Some("one"));
    policy.give(access("r", &Grants::new()));
    ctx.set(&arc("a", "y", "x", "SECRET")).unwrap();
    Domain::root().flush();
    assert_eq!(text().as_deref(), Some("one"));
    // Who asks again has the policy in force.
    assert!(
        reader
            .edges::<VrArc>()
            .from(&"y".into())
            .unwrap()
            .is_empty()
    );
}

/// A writer stores a step each time the read looks at a row. The read still
/// ends: after some tries it keeps the writer out for one run.
#[test]
fn a_read_ends_under_a_writer_that_never_stops() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open");
    let reader = reader(&ctx, "r");
    /// Steps asked for and steps stored.
    #[derive(Default)]
    struct Writer {
        steps: Mutex<(u64, u64)>,
        turn: Condvar,
        done: AtomicBool,
    }
    let writer = Arc::new(Writer::default());
    let thread = Arc::new(Mutex::new(None));
    let kept_out = Arc::new(AtomicUsize::new(0));
    let disturbed = Arc::new(AtomicUsize::new(0));
    let hooked = {
        let (writer, thread) = (writer.clone(), thread.clone());
        let (kept_out, disturbed) = (kept_out.clone(), disturbed.clone());
        hooks::set(move |place| {
            if place != Place::ReadRow
                || *thread.lock().unwrap() != Some(std::thread::current().id())
                || kept_out.load(Ordering::SeqCst) > 0
                || disturbed.load(Ordering::SeqCst) > 64
            {
                return;
            }
            let mut steps = writer.steps.lock().unwrap();
            steps.0 += 1;
            let asked = steps.0;
            writer.turn.notify_all();
            let (steps, late) = writer
                .turn
                .wait_timeout_while(steps, Duration::from_millis(300), |steps| steps.1 < asked)
                .unwrap();
            drop(steps);
            if late.timed_out() {
                kept_out.fetch_add(1, Ordering::SeqCst);
            } else {
                disturbed.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut stored = 0;
            loop {
                let steps = writer.steps.lock().unwrap();
                let steps = writer
                    .turn
                    .wait_while(steps, |steps| {
                        steps.0 == stored && !writer.done.load(Ordering::SeqCst)
                    })
                    .unwrap();
                let asked = steps.0;
                drop(steps);
                if asked == stored {
                    return;
                }
                ctx.set(&team("t", "o")).expect("step");
                stored = asked;
                writer.steps.lock().unwrap().1 = stored;
                writer.turn.notify_all();
            }
        });
        *thread.lock().unwrap() = Some(std::thread::current().id());
        let read = ctx.query_snapshot(GetAllVrDocs {}, reader.req.clone());
        *thread.lock().unwrap() = None;
        writer.done.store(true, Ordering::SeqCst);
        writer.turn.notify_all();
        assert_eq!(texts(&read), ["open"]);
    });
    drop(hooked);
    assert!(
        disturbed.load(Ordering::SeqCst) <= 64,
        "the read tried without end"
    );
    assert!(disturbed.load(Ordering::SeqCst) > 0, "no try was disturbed");
    assert_eq!(
        kept_out.load(Ordering::SeqCst),
        1,
        "the last run keeps the writer out"
    );
}

/// A step that takes a right away is stored and not yet delivered. An answer
/// that is opened now is judged by the stores, so it does not show the row.
/// Another reader's answer has asked for the row before, so its place is
/// kept, and what is kept is older than the step.
#[test]
fn an_answer_opened_after_a_step_is_stored_is_judged_by_that_step() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open");
    let warm = Tap::new(reader(&ctx, "warm").query_map_untyped(GetAllVrDocs {}));
    Domain::root().flush();
    assert!(warm.map.contains_key(&"x".into()));
    let late = reader(&ctx, "late");
    let (_hooked, stop) = Stop::at(Place::Stored, 1);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            stop.me();
            ctx.set(&team("t", "o2")).expect("step");
        });
        stop.reached();
        let opened = Tap::new(late.query_map_untyped(GetAllVrDocs {}));
        assert_eq!(opened.taken(), [], "opened between store and delivery");
        stop.go();
        writer.join().unwrap();
        Domain::root().flush();
        assert!(!opened.map.contains_key(&"x".into()));
        assert!(!warm.map.contains_key(&"x".into()));
    });
}

/// Finding of the review: an answer that is opened while a step is delivered
/// came to rest wrong. The step is stopped where the index of places has
/// taken its change down and has told no answer yet.
#[test]
fn an_answer_opened_while_a_step_is_delivered_comes_to_rest() {
    let _alone = alone();
    for gives in [false, true] {
        let (from, to) = if gives { ("o2", "o") } else { ("o", "o2") };
        let (_server, ctx) = world("t", "open");
        ctx.set(&team("t", from)).unwrap();
        Domain::root().flush();
        let warm = Tap::new(reader(&ctx, "warm").query_map_untyped(GetAllVrDocs {}));
        Domain::root().flush();
        let late = reader(&ctx, "late");
        let (_hooked, stop) = Stop::at(Place::Noted, 1);
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                stop.me();
                ctx.set(&team("t", to)).expect("step");
            });
            stop.reached();
            let opened = Tap::new(late.query_map_untyped(GetAllVrDocs {}));
            let count = late.report(CountAllVrDocs {});
            stop.go();
            writer.join().unwrap();
            Domain::root().flush();
            assert_eq!(opened.map.contains_key(&"x".into()), gives, "gives {gives}");
            assert_eq!(warm.map.contains_key(&"x".into()), gives, "gives {gives}");
            assert_eq!(count.get().count, usize::from(gives), "gives {gives}");
        });
    }
}

/// A reader may read a doc before and after a step that changes it and puts
/// it under another team. A look
/// between the store and the delivery of that step finds another row in the
/// stores than the answer holds. It takes nothing away, so the reader gets
/// the new row and no delete before it.
#[test]
fn a_row_that_stays_readable_is_never_taken_back() {
    let _alone = alone();
    let (_server, ctx) = world("t", "a");
    ctx.set(&team("t3", "o")).expect("step");
    ctx.set(&dir("d3", "t3")).expect("step");
    let tap = Tap::new(reader(&ctx, "r").query_map_untyped(GetAllVrDocs {}));
    Domain::root().flush();
    assert_eq!(tap.taken(), [upsert("x", &doc("x", "d", "a"))]);
    let (_hooked, stop) = Stop::at(Place::Stored, 1);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            stop.me();
            ctx.set(&doc("x", "d3", "b")).expect("step");
        });
        stop.reached();
        // A change of another team makes the answer look at the docs that
        // sit under another team now.
        ctx.set(&team("t9", "o")).expect("step");
        Domain::root().flush();
        assert_eq!(tap.taken(), []);
        stop.go();
        writer.join().unwrap();
        Domain::root().flush();
        assert_eq!(tap.taken(), [upsert("x", &doc("x", "d3", "b"))]);
    });
}

/// A step puts a doc and its dir into the stores, and no batch is open
/// around it. Whoever is told of the doc finds the dir in the stores. A step
/// tells nothing before it is whole.
#[test]
fn a_step_tells_nothing_before_it_is_whole() {
    let _alone = alone();
    let (_server, ctx) = world("t", "a");
    let registry = &ctx.registry;
    let (docs, dirs) = (
        registry.get_or_create("VrDoc"),
        registry.get_or_create("VrDir"),
    );
    let whole = Arc::new(Mutex::new(Vec::new()));
    let (told, there) = (whole.clone(), dirs.clone());
    let _guard = docs.subscribe_diffs(move |diff| {
        if !matches!(diff, MapDiff::Initial { .. }) {
            let dir = there.get_value(&Arc::from("d2"));
            told.lock().unwrap().push(dir.is_some());
        }
    });
    let new_doc: Arc<dyn AnyItem> = Arc::new(doc("y", "d2", "b"));
    let new_dir: Arc<dyn AnyItem> = Arc::new(dir("d2", "t"));
    registry.step(["VrDoc", "VrDir"], || {
        drop(docs.insert(new_doc.id(), new_doc.clone()));
        drop(dirs.insert(new_dir.id(), new_dir.clone()));
    });
    Domain::root().flush();
    assert_eq!(*whole.lock().unwrap(), [true]);
}

/// A step changes a doc and gives the right to read it. A look between the
/// store and the delivery of that step finds the right in the stores, and
/// the answer still holds the doc from before the step. It shows nothing
/// until the doc of the step is delivered.
#[test]
fn a_right_that_comes_with_a_change_never_shows_the_row_from_before() {
    let _alone = alone();
    let (_server, ctx) = world("t2", "SECRET");
    let tap = Tap::new(reader(&ctx, "r").query_map_untyped(GetAllVrDocs {}));
    Domain::root().flush();
    assert_eq!(tap.taken(), []);
    let (_hooked, stop) = Stop::at(Place::Stored, 1);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            stop.me();
            let step = [
                event(&doc("x", "d", "open"), MEventType::SET),
                event(&dir("d", "t"), MEventType::SET),
            ];
            ctx.peer_rows().show(&step, |_, _| false).expect("step");
        });
        stop.reached();
        ctx.set(&team("t9", "o")).expect("step");
        Domain::root().flush();
        assert_eq!(tap.taken(), []);
        stop.go();
        writer.join().unwrap();
        Domain::root().flush();
        assert_eq!(tap.taken(), [upsert("x", &doc("x", "d", "open"))]);
    });
}

/// A subscriber that writes inside its own delivery: the write is a step as
/// any other, and the answer comes to rest on what the reader may read.
#[test]
fn a_subscriber_can_write_in_its_own_delivery() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open");
    let reader = reader(&ctx, "r");
    let answer = reader.query_map_untyped(GetAllVrDocs {});
    let wrote = Arc::new(AtomicUsize::new(0));
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let finished = done.clone();
    let worker = {
        let (ctx, answer, wrote) = (ctx.clone(), answer.clone(), wrote.clone());
        std::thread::spawn(move || {
            let writes = ctx.clone();
            let guard = answer.subscribe_diffs(move |_| {
                match wrote.fetch_add(1, Ordering::SeqCst) {
                    // A row that the reader may read.
                    0 => writes.set(&doc("y", "d", "more")).expect("step"),
                    // Then the step that takes both away.
                    1 => writes.set(&team("t", "o2")).expect("step"),
                    _ => {}
                }
            });
            Domain::root().flush();
            let held = answer.snapshot().len();
            drop(guard);
            *finished.0.lock().unwrap() = true;
            finished.1.notify_all();
            held
        })
    };
    let (ended, late) = done
        .1
        .wait_timeout_while(done.0.lock().unwrap(), SOON, |ended| !*ended)
        .unwrap();
    assert!(!late.timed_out(), "a write inside a delivery does not end");
    drop(ended);
    assert_eq!(worker.join().unwrap(), 0);
    assert!(wrote.load(Ordering::SeqCst) >= 2);
    assert!(texts(&ctx.query_snapshot(GetAllVrDocs {}, reader.req.clone())).is_empty());
}

/// A step gives the right to read a doc and changes its words. Until the step
/// is delivered the index of words has the words from before. A search for
/// them tells nothing of the doc.
#[test]
fn a_search_tells_no_words_from_before_the_right() {
    let _alone = alone();
    let (_server, ctx) = world("t2", "SECRET words");
    let reader = reader(&ctx, "r");
    let found = |words: &str| reader.search("VrDoc", words, 10);
    assert!(found("words").is_empty());
    let (_hooked, stop) = Stop::at(Place::Stored, 1);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            stop.me();
            let step = [
                event(&doc("x", "d", "open words"), MEventType::SET),
                event(&dir("d", "t"), MEventType::SET),
            ];
            ctx.peer_rows().show(&step, |_, _| false).expect("step");
        });
        stop.reached();
        let indexed = ctx.search_index().search("VrDoc", "SECRET", 10);
        assert_eq!(indexed, ["x".into()], "the index is behind the stores");
        assert!(found("SECRET").is_empty());
        assert_eq!(found("words"), ["x".into()], "the doc has this word now");
        stop.go();
        writer.join().unwrap();
    });
    Domain::root().flush();
    assert!(found("SECRET").is_empty());
    assert_eq!(found("open"), ["x".into()]);
}

/// A step has stored new words of a doc and not yet the team that takes the
/// doc away. A search that begins now waits for the whole step, and then the
/// doc is not the caller's to find.
#[test]
fn a_search_waits_for_a_step_that_is_half_stored() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open words");
    let reader = reader(&ctx, "r");
    assert_eq!(reader.search("VrDoc", "open", 10), ["x".into()]);
    let (_hooked, stop) = Stop::at(Place::StoredType, 1);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            stop.me();
            let step = [
                event(&doc("x", "d", "open SECRET"), MEventType::SET),
                event(&team("t", "o2"), MEventType::SET),
            ];
            ctx.peer_rows().show(&step, |_, _| false).expect("step");
        });
        stop.reached();
        let search = scope.spawn(|| reader.search("VrDoc", "open", 10));
        // A search that does not wait ends within this time.
        std::thread::sleep(Duration::from_millis(100));
        stop.go();
        assert!(search.join().unwrap().is_empty());
        writer.join().unwrap();
    });
}

/// A store that loses all its rows at once says so in one change that names
/// no row. Every row that sat under one of them is looked at again.
#[test]
fn rows_under_a_store_that_loses_all_its_rows_are_taken_back() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open");
    let note = VrNote {
        id: "n".into(),
        text: "note".into(),
    };
    let pin = |id: &str| VrPin {
        id: id.into(),
        dir_id: "d".into(),
        note_id: "n".into(),
        text: String::new(),
    };
    ctx.set(&note).unwrap();
    ctx.set(&pin("p")).unwrap();
    ctx.set(&pin("q")).unwrap();
    ctx.set(&doc("y", "d", "open")).unwrap();
    Domain::root().flush();
    let reader = reader(&ctx, "r");
    let notes = Tap::new(reader.query_map_untyped(GetAllVrNotes {}));
    let docs = Tap::new(reader.query_map_untyped(GetAllVrDocs {}));
    Domain::root().flush();
    assert_eq!(notes.taken(), [upsert("n", &note)]);
    assert_eq!(docs.taken().len(), 2);

    // Both pins go in one step, and no pin is left.
    let pins: Vec<Arc<dyn AnyItem>> = vec![Arc::new(pin("p")), Arc::new(pin("q"))];
    ctx.batch_del_dyn(&pins).unwrap();
    Domain::root().flush();
    assert_eq!(notes.taken(), [Frame::Delete("n".into())]);
    assert!(ctx.query_snapshot(GetAllVrNotes {}, reader.req).is_empty());

    // Both docs go the same way.
    let all: Vec<Arc<dyn AnyItem>> = vec![
        Arc::new(doc("x", "d", "open")),
        Arc::new(doc("y", "d", "open")),
    ];
    ctx.batch_del_dyn(&all).unwrap();
    Domain::root().flush();
    let mut gone = docs.taken();
    gone.sort_by_key(|frame| format!("{frame:?}"));
    assert_eq!(gone, [Frame::Delete("x".into()), Frame::Delete("y".into())]);
}

/// The index of places for the docs of `ctx`, and the id of doc `x`.
fn places(ctx: &MykoServerContext) -> (Arc<AncestryIndex>, Arc<str>) {
    let index = AncestryIndex::of(&ctx.registry, "VrDoc").expect("docs are protected");
    (index, "x".into())
}

/// Where doc `x` sits in the stores now.
fn stored_place(ctx: &MykoServerContext) -> Arc<Content> {
    ctx.registry.placed("VrDoc", "x").0.expect("x").content
}

/// One thread has taken up a delivered change and has not read the rows
/// again yet. Another that comes for the same change waits for it. Else it
/// would find nothing moved, and nothing would call it a second time.
#[test]
fn whoever_comes_for_a_change_that_is_taken_up_waits_for_the_rows() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open");
    let (index, x) = places(&ctx);
    let before = index.current(&ctx.registry, &x).expect("x").content;
    ctx.set(&dir("d", "t2")).unwrap();
    Domain::root().flush();
    let (_hooked, stop) = Stop::at(Place::ReadRow, 1);
    let came_back = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            stop.me();
            index.commit(&ctx.registry);
        });
        stop.reached();
        scope.spawn(|| {
            index.commit(&ctx.registry);
            came_back.fetch_add(1, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(came_back.load(Ordering::SeqCst), 0, "it did not wait");
        stop.go();
    });
    let mut seen = 0;
    assert!(matches!(index.moved_since(&mut seen), Moved::Rows(rows) if rows == [x.clone()]));
    let now = index.current(&ctx.registry, &x).expect("x").content;
    assert!(now != before && now == stored_place(&ctx));
}

/// A read of a row began before a step, and the change of that step was
/// taken up before the read was kept. The row is read again, since nothing
/// else would.
#[test]
fn a_row_read_before_a_change_was_taken_up_is_read_again() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open");
    let (index, x) = places(&ctx);
    let (_hooked, stop) = Stop::at(Place::RowRead, 1);
    std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            stop.me();
            index.current(&ctx.registry, &x).expect("x").content
        });
        stop.reached();
        ctx.set(&dir("d", "t2")).unwrap();
        Domain::root().flush();
        index.commit(&ctx.registry);
        stop.go();
        assert_eq!(read.join().unwrap(), stored_place(&ctx));
    });
    assert_eq!(
        index.current(&ctx.registry, &x).expect("x").content,
        stored_place(&ctx)
    );
}

/// Two threads read one row, one before a step and one after it. The one
/// that comes second with the older read gets what the other one kept.
#[test]
fn an_older_read_does_not_replace_a_newer_one() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open");
    let (index, x) = places(&ctx);
    let (_hooked, stop) = Stop::at(Place::RowRead, 1);
    std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            stop.me();
            index.current(&ctx.registry, &x).expect("x").content
        });
        stop.reached();
        // No answer is open, so nobody takes the change up.
        ctx.set(&dir("d", "t2")).unwrap();
        let newer = index.current(&ctx.registry, &x).expect("x").content;
        assert_eq!(newer, stored_place(&ctx));
        stop.go();
        assert_eq!(read.join().unwrap(), newer);
    });
    assert_eq!(
        index.current(&ctx.registry, &x).expect("x").content,
        stored_place(&ctx)
    );
}

/// A row whose parent is of a type that the server has no row of. Nobody
/// but an unrestricted reader has it, and it comes once its parents do.
#[test]
fn a_row_under_a_type_without_rows_is_hidden_until_its_parents_come() {
    let _alone = alone();
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    ctx.set(&doc("x", "d", "open")).unwrap();
    Domain::root().flush();
    let reader = reader(&ctx, "r");
    let tap = Tap::new(reader.query_map_untyped(GetAllVrDocs {}));
    Domain::root().flush();
    assert_eq!(tap.taken(), []);
    assert!(texts(&ctx.query_snapshot(GetAllVrDocs {}, reader.req.clone())).is_empty());
    assert_eq!(
        ctx.query_snapshot(GetAllVrDocs {}, context(&ctx, "all", &Grants::new()).req)
            .len(),
        0,
        "a reader without a grant has nothing"
    );
    ctx.set(&dir("d", "t")).unwrap();
    ctx.set(&team("t", "o")).unwrap();
    Domain::root().flush();
    assert_eq!(tap.taken(), [], "no org yet, so the grant reaches nothing");
    ctx.set(&org("o")).unwrap();
    Domain::root().flush();
    assert_eq!(tap.taken(), [upsert("x", &doc("x", "d", "open"))]);
    assert_eq!(
        texts(&ctx.query_snapshot(GetAllVrDocs {}, reader.req)),
        ["open"]
    );
}

pub mod book {
    use myko::prelude::*;
    #[myko_item]
    #[securable_via(super::mark::ShelfMark, book_id -> dir_id)]
    pub struct ShelfBook {
        pub text: String,
    }
}
pub mod mark {
    use super::{
        book::ShelfBookId,
        row_rights_model::dir::{VrDir, VrDirId},
    };
    use myko::prelude::*;
    /// Places a book. Everybody may read its own rows.
    #[myko_item]
    pub struct ShelfMark {
        pub book_id: ShelfBookId,
        #[belongs_to(VrDir)]
        #[exclude_from_tree]
        pub dir_id: VrDirId,
    }
}

/// Every way to store a row that decides who may read one is a step: a read
/// that it crosses is made again. A row that nobody's rights depend on is
/// none.
#[test]
fn every_way_to_store_a_row_that_decides_is_a_step() {
    let _alone = alone();
    let (_server, ctx) = world("t", "open");
    let steps = |write: &dyn Fn()| {
        let before = ctx.registry.begun();
        write();
        ctx.registry.begun() - before
    };
    let one = steps(&|| ctx.set(&team("t", "o")).expect("set"));
    assert!(one > 0);

    let mark = mark::ShelfMark {
        id: "m".into(),
        book_id: "book".into(),
        dir_id: "d".into(),
    };
    assert_eq!(steps(&|| ctx.set(&mark).expect("set")), one, "a join row");
    assert_eq!(steps(&|| ctx.del(&mark).expect("del")), one, "and its end");

    let load = || {
        let mut load = ctx.load_log();
        load.push(&event(&doc("y", "d", "y"), MEventType::SET));
        assert_eq!(load.finish().expect("load").loaded, 1);
    };
    assert_eq!(steps(&load), one, "rows of the log");

    // Only its id is left of the row that the log says is gone.
    let mut gone = event(&doc("y", "d", "y"), MEventType::DEL);
    gone.item = serde_json::json!({ "id": "y" });
    assert_eq!(steps(&|| ctx.apply_logged(&gone)), one, "a logged end");
    let docs = ctx.registry.get_or_create("VrDoc");
    assert!(docs.get_value(&"y".into()).is_none());

    let mid = VrMid {
        id: "mid".into(),
        text: String::new(),
    };
    assert_eq!(steps(&|| ctx.set(&mid).expect("set")), 0);
}

/// The rule of a row can read any field of it. When such a field changes, an
/// edge to the row is judged again, though the row sits where it sat.
#[test]
fn an_edge_follows_the_rule_of_its_end() {
    let _alone = alone();
    let (_server, ctx) = world("t", "x");
    ctx.set(&dir("open", "t")).unwrap();
    ctx.set(&doc("y", "open", "y")).unwrap();
    ctx.set(&arc("a", "y", "x", "edge")).unwrap();
    Domain::root().flush();
    let reader = reader(&ctx, "r");
    let edges = reader.edges::<VrArc>().watch_from(&"y".into()).unwrap();
    Domain::root().flush();
    let lock = |locked| {
        let row = VrDoc {
            locked,
            ..doc("x", "d", "x")
        };
        ctx.set(&row).unwrap();
        Domain::root().flush();
        edges.contains_key(&"a".into())
    };
    assert!(!lock(true), "the end is locked and the edge is still told");
    assert!(lock(false), "the end is open and the edge is not told");
}
