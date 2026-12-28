//! What a reader is given who asks while earlier changes are still on their
//! way to the open answers.
//!
//! A write has returned and is not delivered yet, because the thread that
//! delivers is busy with something else. The answers that are open still have
//! the rows from before. Whoever asks now is given none of them.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::significant_drop_tightening,
    clippy::type_complexity
)]

mod row_rights_model;

use std::{
    any::Any,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use myko::{
    hyphae::{
        Definite, Gettable as _, MapDiff, MapEntriesExt as _, MapExt as _, MapQuery, Materialize,
        SelectExt as _, Signal, Watchable as _, scheduler::Domain,
    },
    prelude::{
        AnyItem, QueryBuildArgs, QueryHandler, QueryTestContext, Querying as _, ReportHandler,
        Reporting as _, ToValue as _,
    },
    query::FilteredCellMap,
    report::ReportContext,
    server::MykoServerContext,
};
use myko_server::MykoServer;
use row_rights_model::{
    doc::{GetAllVrDocs, GetVrDocsByIds, VrDocId},
    tie::{VrTieGraphFrom, VrTieGraphTargetsFrom},
    *,
};

mod plain {
    use myko::prelude::*;
    /// A type that nothing protects.
    #[myko_item]
    pub struct AlPlain {
        pub text: String,
    }
}
use plain::AlPlain;

/// How often an answer to [`AlSame`] was built.
static BUILT: AtomicUsize = AtomicUsize::new(0);

/// The docs of the judged store as they are.
#[myko::myko_query(VrDoc)]
pub struct AlSame {
    pub n: u32,
}
impl QueryHandler for AlSame {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        BUILT.fetch_add(1, Ordering::SeqCst);
        let docs = ctx.query_context.registry().get_or_create("VrDoc");
        Some((*docs).clone().select(|_| true))
    }
}

/// A copy of each doc, under an id that no store has.
#[myko::myko_query(VrDoc)]
pub struct AlCopies {
    pub n: u32,
}
impl QueryHandler for AlCopies {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let docs = ctx.query_context.registry().get_or_create("VrDoc");
        Some((*docs).clone().map_entries(|id, row| {
            let row = row.as_any().downcast_ref::<VrDoc>().unwrap();
            let id = format!("copy-{id}");
            let copy = VrDoc {
                id: id.as_str().into(),
                ..row.clone()
            };
            (Arc::<str>::from(id), Arc::new(copy) as Arc<dyn AnyItem>)
        }))
    }
}

/// The texts of the docs, as rows of a type that nothing protects. Made of
/// what another query gives.
#[myko::myko_query(AlPlain)]
pub struct AlTexts {
    pub n: u32,
}
impl QueryHandler for AlTexts {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let docs = ctx.query_context.query(GetAllVrDocs {}).unwrap();
        Some(docs.map_entries(|id, row| {
            let row = row.as_any().downcast_ref::<VrDoc>().unwrap();
            let plain = AlPlain {
                id: id.to_string().as_str().into(),
                text: row.text.clone(),
            };
            (id.clone(), Arc::new(plain) as Arc<dyn AnyItem>)
        }))
    }
}

/// The builds of [`AlSlow`] that began, those of now, and the most at a time.
/// None ends before `go` is as high as its number.
static SLOW: (Mutex<Slow>, Condvar) = (
    Mutex::new(Slow {
        began: 0,
        now: 0,
        most: 0,
        go: 0,
    }),
    Condvar::new(),
);
struct Slow {
    began: usize,
    now: usize,
    most: usize,
    go: usize,
}

/// The docs, by a build that ends when it is told to.
#[myko::myko_query(VrDoc)]
pub struct AlSlow {}
impl QueryHandler for AlSlow {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let docs = ctx.query_context.registry().get_or_create("VrDoc");
        let mut slow = SLOW.0.lock().unwrap();
        slow.began += 1;
        slow.now += 1;
        slow.most = slow.most.max(slow.now);
        let me = slow.began;
        SLOW.1.notify_all();
        let limit = Duration::from_secs(30);
        let (mut slow, _) = SLOW
            .1
            .wait_timeout_while(slow, limit, |slow| slow.go < me)
            .unwrap();
        slow.now -= 1;
        drop(slow);
        Some((*docs).clone().select(|_| true))
    }
}

/// The docs as lines of text.
#[myko::myko_report(Vec<String>)]
pub struct AlLines {
    pub n: u32,
}
impl ReportHandler for AlLines {
    type Output = Vec<String>;
    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<Vec<String>>, Definite> {
        ctx.query_map(GetAllVrDocs {})
            .entries()
            .map(|rows| {
                Arc::new(
                    rows.iter()
                        .map(|(_, row)| line(&row.id, &row.text))
                        .collect(),
                )
            })
            .materialize()
    }
}

fn line(id: &impl ToString, text: &str) -> String {
    format!("{}={text}", id.to_string())
}

/// The rows that `diff` brings.
fn brought(diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>, to: &mut Vec<String>) {
    let mut one = |id: &Arc<str>, row: &Arc<dyn AnyItem>| {
        to.push(line(id, row.to_value()["text"].as_str().unwrap()));
    };
    match diff {
        MapDiff::Initial { entries } => entries.iter().for_each(|(id, row)| one(id, row)),
        MapDiff::Insert { key, value } => one(key, value),
        MapDiff::Update { key, new_value, .. } => one(key, new_value),
        MapDiff::Remove { .. } => {}
        MapDiff::Batch { changes } => changes.iter().for_each(|change| brought(change, to)),
    }
}

/// An answer that is open, and everything that it ever told.
struct Open {
    name: &'static str,
    told: Arc<Mutex<Vec<String>>>,
    now: Box<dyn Fn() -> Vec<String>>,
    _follows: Box<dyn Any>,
}

fn rows(name: &'static str, map: FilteredCellMap) -> Open {
    let told = Arc::new(Mutex::new(Vec::new()));
    let to = told.clone();
    let follows = map.subscribe_diffs(move |diff| brought(diff, &mut to.lock().unwrap()));
    let now = move || {
        let mut now = Vec::new();
        let entries = map.snapshot();
        brought(&MapDiff::Initial { entries }, &mut now);
        now
    };
    Open {
        name,
        told,
        now: Box::new(now),
        _follows: Box::new(follows),
    }
}

/// One answer of each kind for `reader`. Another `n` makes those that take one
/// different queries.
fn ask(reader: &ReportContext, n: u32) -> Vec<Open> {
    let ids = ["a", "b", "c"].map(VrDocId::from).to_vec();
    let mut open = vec![
        rows("every doc", reader.query_map_untyped(GetAllVrDocs {})),
        rows("by id", reader.query_map_untyped(GetVrDocsByIds { ids })),
        rows("the same", reader.query_map_untyped(AlSame { n })),
        rows("copies", reader.query_map_untyped(AlCopies { n })),
        rows("texts", reader.query_map_untyped(AlTexts { n })),
        rows(
            "edges",
            reader.query_map_untyped(VrTieGraphFrom::new("b".into())),
        ),
        rows(
            "far ends",
            reader.query_map_untyped(VrTieGraphTargetsFrom::new("b".into())),
        ),
    ];
    let lines = reader.report(AlLines { n });
    let told = Arc::new(Mutex::new(Vec::new()));
    let to = told.clone();
    let follows = lines.subscribe(move |signal| {
        if let Signal::Value(lines) = signal {
            to.lock().unwrap().extend(lines.iter().cloned());
        }
    });
    open.push(Open {
        name: "a report",
        told,
        now: Box::new(move || lines.get().to_vec()),
        _follows: Box::new(follows),
    });
    open
}

/// The same questions, each answered once.
fn ask_once(
    ctx: &MykoServerContext,
    reader: &ReportContext,
    n: u32,
) -> Vec<(&'static str, Vec<String>)> {
    let req = &reader.req;
    let docs = |rows: Vec<Arc<VrDoc>>| rows.iter().map(|row| line(&row.id, &row.text)).collect();
    let ids = ["a", "b", "c"].map(VrDocId::from).to_vec();
    let texts = ctx.query_snapshot(AlTexts { n }, req.clone());
    let edges = ctx.query_snapshot(VrTieGraphFrom::new("b".into()), req.clone());
    let ends = VrTieGraphTargetsFrom::new("b".into());
    vec![
        (
            "every doc",
            docs(ctx.query_snapshot(GetAllVrDocs {}, req.clone())),
        ),
        (
            "by id",
            docs(ctx.query_snapshot(GetVrDocsByIds { ids }, req.clone())),
        ),
        (
            "the same",
            docs(ctx.query_snapshot(AlSame { n }, req.clone())),
        ),
        (
            "copies",
            docs(ctx.query_snapshot(AlCopies { n }, req.clone())),
        ),
        (
            "texts",
            texts.iter().map(|row| line(&row.id, &row.text)).collect(),
        ),
        (
            "edges",
            edges.iter().map(|row| line(&row.id, &row.text)).collect(),
        ),
        ("far ends", docs(ctx.query_snapshot(ends, req.clone()))),
    ]
}

/// Whether a line is about doc `id`, a copy of it or the edge that leads to it.
fn is_about(id: &str, line: &str) -> bool {
    let about = line.split('=').next().unwrap();
    [id.to_owned(), format!("copy-{id}"), format!("to-{id}")].contains(&about.to_owned())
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

/// A team that the reader has a grant on and one that it has none on. Doc `a`
/// and doc `b` are in dirs of the first, doc `c` in the second. An edge leads
/// from `b` to each of the others.
fn world() -> (MykoServer, MykoServerContext) {
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    ctx.set(&VrOrg {
        id: "o".into(),
        text: String::new(),
    })
    .unwrap();
    for team in ["mine", "theirs"] {
        ctx.set(&VrTeam {
            id: team.into(),
            org_id: "o".into(),
            text: String::new(),
        })
        .unwrap();
    }
    ctx.batch_set(&[dir("da", "mine"), dir("db", "mine"), dir("dc", "theirs")])
        .unwrap();
    ctx.batch_set(&[
        doc("a", "da", "old"),
        doc("b", "db", "old"),
        doc("c", "dc", "old"),
    ])
    .unwrap();
    for to in ["a", "c"] {
        ctx.set(&VrTie {
            id: format!("to-{to}").as_str().into(),
            dir_id: "db".into(),
            from_id: "b".into(),
            to_id: to.into(),
            text: "tie".into(),
        })
        .unwrap();
    }
    Domain::root().flush();
    (server, ctx)
}

/// Run `f` while a thread is delivering something else and does not come to
/// an end, so that nothing else is delivered.
fn while_nothing_is_delivered(ctx: &MykoServerContext, f: impl FnOnce()) {
    let mids = ctx.registry.get_or_create("VrMid");
    let (reached, at) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let (armed, wait) = (AtomicBool::new(false), Mutex::new(wait));
    let armed = Arc::new(armed);
    let on = armed.clone();
    let _busy = mids.subscribe_diffs(move |_| {
        if on.swap(false, Ordering::SeqCst) {
            let _ = reached.send(());
            // Ends also when `f` panics.
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(60));
        }
    });
    armed.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            Domain::root().batch(|| {
                ctx.set(&VrMid {
                    id: "busy".into(),
                    text: String::new(),
                })
                .unwrap();
            });
        });
        at.recv_timeout(Duration::from_secs(20)).unwrap();
        // Moved in, so that it goes and the thread goes on also after a panic.
        let _go = go;
        f();
    });
}

/// The ways in which doc `a` leaves the reach of the reader. Each also brings
/// doc `c` into it.
const WAYS: [(&str, fn(&MykoServerContext)); 4] = [
    ("it moves", |ctx| {
        ctx.set(&doc("a", "dc", "new")).unwrap();
        ctx.set(&doc("c", "db", "new")).unwrap();
    }),
    ("its dir moves", |ctx| {
        ctx.set(&dir("da", "theirs")).unwrap();
        ctx.set(&dir("dc", "mine")).unwrap();
    }),
    ("a rule takes it", |ctx| {
        ctx.set(&VrDoc {
            locked: true,
            ..doc("a", "da", "new")
        })
        .unwrap();
        ctx.set(&doc("c", "db", "new")).unwrap();
    }),
    ("it moves and is deleted", |ctx| {
        ctx.set(&doc("a", "dc", "new")).unwrap();
        ctx.del(&doc("a", "dc", "new")).unwrap();
        ctx.set(&doc("c", "db", "new")).unwrap();
    }),
];

/// The reader asks while it has the answers of [`ask`] with 0 open, and asks
/// with `n`. Every answer that is wrong is named.
fn asked_late(n: u32) {
    let _alone = alone();
    let mut wrong = Vec::new();
    for (way, leave) in WAYS {
        let mut check = |name: &str, lines: &[String], has_c: bool, when: &str| {
            let has = |id| lines.iter().any(|line| is_about(id, line));
            if has("a") {
                wrong.push(format!("{way}: {name} {when} has the row: {lines:?}"));
            }
            if has_c && !has("c") {
                wrong.push(format!("{way}: {name} {when} lacks a row: {lines:?}"));
            }
        };
        let (_server, ctx) = world();
        let grants = Grants::from([("VrTeam", "mine".to_owned())]);
        let held = ask(&context(&ctx, "r", &grants), 0);
        Domain::root().flush();
        let has_a = |open: &Open| (open.now)().iter().any(|line| is_about("a", line));
        for open in &held {
            assert!(has_a(open), "{way}: {} is not open", open.name);
        }
        let mut late = Vec::new();
        while_nothing_is_delivered(&ctx, || {
            leave(&ctx);
            // Else the rest would show nothing.
            assert!(has_a(&held[0]), "{way}: the change was delivered");
            let reader = context(&ctx, "r", &grants);
            for (name, lines) in ask_once(&ctx, &reader, 2) {
                check(name, &lines, true, "asked once");
            }
            late = ask(&reader, n);
            for open in &late {
                check(open.name, &open.told.lock().unwrap(), false, "at first");
            }
        });
        Domain::root().flush();
        for open in held.iter().chain(&late) {
            check(open.name, &(open.now)(), true, "at rest");
        }
        for open in &late {
            check(open.name, &open.told.lock().unwrap(), false, "in between");
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The answers of one reader have nothing from each other. A build that opens
/// is made of rows that are judged then.
#[test]
fn a_new_answer_has_no_row_that_has_left_reach() {
    asked_late(1);
}

/// An open answer is given to who asks the same, but not while it is behind.
#[test]
fn an_open_answer_that_is_behind_is_given_to_nobody_else() {
    asked_late(0);
}

/// With nothing on its way, all who ask the same have one answer. That holds
/// after a change too.
#[test]
fn an_open_answer_is_shared_while_nothing_is_on_its_way() {
    let _alone = alone();
    let (_server, ctx) = world();
    let grants = Grants::from([("VrTeam", "mine".to_owned())]);
    let reader = context(&ctx, "r", &grants);
    let open = || reader.query_map_untyped(AlSame { n: 0 });
    BUILT.store(0, Ordering::SeqCst);
    let first = open();
    let second = open();
    assert_eq!(BUILT.load(Ordering::SeqCst), 1);
    ctx.set(&doc("a", "da", "new")).unwrap();
    Domain::root().flush();
    let third = open();
    assert_eq!(BUILT.load(Ordering::SeqCst), 1);
    for answer in [first, second, third] {
        assert_eq!(answer.snapshot().len(), 2);
    }
}

/// Builds for the same question are made one after the other, also when the
/// first is behind before it is done. So the last one that is kept for others
/// is the one with the newest rows.
#[test]
fn answers_to_the_same_question_are_built_one_after_the_other() {
    let _alone = alone();
    let (_server, ctx) = world();
    let grants = Grants::from([("VrTeam", "mine".to_owned())]);
    let ask = || context(&ctx, "r", &grants).query_map(AlSlow {});
    let limit = Duration::from_secs(20);
    let began = |n: usize, limit| {
        let slow = SLOW.0.lock().unwrap();
        let (slow, _) = SLOW
            .1
            .wait_timeout_while(slow, limit, |slow| slow.began < n)
            .unwrap();
        slow.began >= n
    };
    let go = |n: usize| {
        SLOW.0.lock().unwrap().go = n;
        SLOW.1.notify_all();
    };
    while_nothing_is_delivered(&ctx, || {
        std::thread::scope(|scope| {
            let first = scope.spawn(ask);
            assert!(began(1, limit));
            let second = scope.spawn(ask);
            // Has the second wait for the first. Were it late, the test would
            // show less and still be right.
            std::thread::sleep(Duration::from_millis(200));
            ctx.set(&doc("a", "dc", "new")).unwrap();
            go(1);
            assert!(began(2, limit));
            let _first = first.join().unwrap();
            let third = scope.spawn(ask);
            began(3, Duration::from_millis(500));
            go(3);
            let (second, third) = (second.join().unwrap(), third.join().unwrap());
            assert!(!second.contains_key(&"a".into()));
            assert!(!third.contains_key(&"a".into()));
        });
    });
    assert_eq!(SLOW.0.lock().unwrap().most, 1);
}
