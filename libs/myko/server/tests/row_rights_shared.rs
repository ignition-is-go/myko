//! Many answers of one reader share what the reader may read.
//!
//! What is worked out for one answer serves the others, so it must not
//! outlive the row, the place and the policy that it is about. A change is
//! told to the answers that hold the row, so none of them may be forgotten.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::significant_drop_tightening,
    clippy::arithmetic_side_effects,
    clippy::string_slice
)]

mod row_rights_model;

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Barrier, Condvar, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use myko::{
    hyphae::{CellMap, MapDiff, MapQuery, SelectExt as _, scheduler::Domain},
    prelude::{
        AnyItem, QueryBuildArgs, QueryHandler, QueryTestContext, Querying as _, ToValue as _,
    },
    query::FilteredCellMap,
    report::ReportContext,
    server::MykoServerContext,
};
use myko_auth::{Access, Capability, EntityAction, EntityScope, ResourceRef, SubjectRef, Who};
use myko_server::MykoServer;
use row_rights_model::{
    doc::{GetAllVrDocs, GetVrDocsByIds, GetVrDocsByQuery, VrDocId, VrDocQuery},
    *,
};

const DOCS: usize = 40;
const DIRS: usize = 6;
const TEAMS: usize = 3;

/// Every doc that the reader may read, by a build over the judged stores.
#[myko::myko_query(VrDoc)]
pub struct ShBuilt {
    pub n: u32,
}
impl QueryHandler for ShBuilt {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        Some(
            (*ctx.query_context.registry().get_or_create("VrDoc"))
                .clone()
                .select(|_| true),
        )
    }
}

fn dir(d: usize, team: usize) -> VrDir {
    VrDir {
        id: format!("d{d}").as_str().into(),
        team_id: format!("t{team}").as_str().into(),
        parent_id: None,
        text: String::new(),
    }
}

fn doc(n: usize, d: usize, locked: bool, text: &str) -> VrDoc {
    VrDoc {
        id: format!("x{n}").as_str().into(),
        dir_id: format!("d{d}").as_str().into(),
        locked,
        text: text.into(),
    }
}

/// Teams `t0` to `t2`, each in an org of its own. Every dir and doc is in
/// the first.
fn world() -> (MykoServer, MykoServerContext) {
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    for n in 0..TEAMS {
        ctx.set(&VrOrg {
            id: format!("o{n}").as_str().into(),
            text: String::new(),
        })
        .unwrap();
        ctx.set(&VrTeam {
            id: format!("t{n}").as_str().into(),
            org_id: format!("o{n}").as_str().into(),
            text: String::new(),
        })
        .unwrap();
    }
    for d in 0..DIRS {
        ctx.set(&dir(d, 0)).unwrap();
    }
    let docs: Vec<_> = (0..DOCS).map(|n| doc(n, n % DIRS, false, "0")).collect();
    ctx.batch_set(&docs).unwrap();
    Domain::root().flush();
    (server, ctx)
}

fn on_teams(teams: &[usize]) -> Grants {
    teams.iter().map(|n| ("VrTeam", format!("t{n}"))).collect()
}

/// What an answer holds when the reader may read everything.
type Wants = Box<dyn Fn(usize, &serde_json::Value) -> bool + Send + Sync>;

struct Held {
    name: String,
    map: FilteredCellMap,
    wants: Wants,
}

/// One answer for each doc, for some sets of docs and for each dir, and four
/// for every doc.
fn open(reader: &ReportContext) -> Vec<Held> {
    let id = |n: usize| VrDocId::from(format!("x{}", n % DOCS).as_str());
    let mut held = Vec::new();
    let mut add = |name: String, map, wants: Wants| held.push(Held { name, map, wants });
    for n in 0..DOCS {
        let one = GetVrDocsByIds { ids: vec![id(n)] };
        add(
            format!("doc {n}"),
            reader.query_map_untyped(one),
            Box::new(move |i, _| i == n),
        );
    }
    for n in (0..DOCS).step_by(5) {
        let some = GetVrDocsByIds {
            ids: (n..n + 8).map(id).collect(),
        };
        add(
            format!("docs from {n}"),
            reader.query_map_untyped(some),
            Box::new(move |i, _| (i + DOCS - n) % DOCS < 8),
        );
    }
    for d in 0..DIRS {
        let name = format!("d{d}");
        let under = GetVrDocsByQuery(VrDocQuery {
            dir_id: Some(dir::VrDirId::from(name.as_str()).into()),
            ..Default::default()
        });
        add(
            format!("docs in {d}"),
            reader.query_map_untyped(under),
            Box::new(move |_, row| row["dirId"] == name.as_str()),
        );
    }
    let all = reader.query_map_untyped(GetAllVrDocs {});
    add("all".to_owned(), all, Box::new(|_, _| true));
    for n in 0..3 {
        let built = reader.query_map_untyped(ShBuilt { n });
        add(format!("built {n}"), built, Box::new(|_, _| true));
    }
    held
}

/// Every answer holds the stored rows that `who` may read with `grants`, and
/// no other. All changes must be delivered.
fn check(ctx: &MykoServerContext, held: &[Held], who: &str, grants: &Grants, at: &str) {
    let world = World::read(ctx, "");
    let readable: BTreeMap<_, _> = world.stores["VrDoc"]
        .iter()
        .filter(|(id, _)| world.may_read("VrDoc", id, who, grants))
        .collect();
    for answer in held {
        let has: BTreeMap<String, serde_json::Value> = answer
            .map
            .snapshot()
            .iter()
            .map(|(id, row)| (id.to_string(), row.to_value()))
            .collect();
        let wants: BTreeMap<String, serde_json::Value> = readable
            .iter()
            .filter(|(id, row)| (answer.wants)(id[1..].parse().unwrap(), row))
            .map(|(id, row)| ((*id).clone(), (*row).clone()))
            .collect();
        assert_eq!(has, wants, "{at}: {who}, {}", answer.name);
    }
}

/// The policy, the parents and the rows change at once, beside many answers
/// of readers who share their rights and of readers who do not. At rest each
/// answer is right, also after one more change of each kind.
#[test]
fn what_is_shared_is_never_older_than_the_policy_the_parent_and_the_row() {
    let _alone = alone();
    let (_server, ctx) = world();
    let first = on_teams(&[0]);
    let policy = Arc::new(Moving::new(access("r", &first)));
    // Two connections of one person, one who may read locked docs, and one
    // with other grants.
    let fixed = [
        ("r", on_teams(&[0, 1])),
        ("r", on_teams(&[0, 1])),
        (KEEPER, on_teams(&[0, 1])),
        ("s", on_teams(&[2])),
    ];
    let staying: Vec<_> = fixed
        .iter()
        .map(|(who, grants)| (*who, grants, open(&context(&ctx, who, grants))))
        .collect();
    let mut rng = Rng(number("SH_SEED", 11));
    // Those of earlier policies stay open.
    let mut earlier = Vec::new();
    for round in 0..number("SH_ROUNDS", 60) {
        let seed = rng.next();
        let grants = on_teams(&[rng.below(TEAMS), rng.below(TEAMS)]);
        let together = Barrier::new(3);
        let opened = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut rng = Rng(seed);
                together.wait();
                for _ in 0..6 {
                    let moved = dir(rng.below(DIRS), rng.below(TEAMS));
                    ctx.set(&moved).unwrap();
                }
            });
            scope.spawn(|| {
                let mut rng = Rng(seed ^ 1);
                together.wait();
                for step in 0..6 {
                    let text = format!("{round}.{step}");
                    let rows: Vec<_> = (0..=rng.below(DOCS))
                        .map(|n| doc(n, rng.below(DIRS), rng.below(3) == 0, &text))
                        .collect();
                    if step % 3 == 2 {
                        ctx.del(&rows[0]).unwrap();
                    } else {
                        ctx.batch_set(&rows).unwrap();
                    }
                }
            });
            let reader = scope.spawn(|| {
                together.wait();
                policy.give(access("r", &grants));
                open(&context_under(&ctx, "r", policy.clone()))
            });
            reader.join().unwrap()
        });
        let all = |at: &str| {
            Domain::root().flush();
            check(&ctx, &opened, "r", &grants, &format!("round {round} {at}"));
            for (who, grants, held) in &staying {
                check(&ctx, held, who, grants, &format!("round {round} {at}"));
            }
        };
        all("at rest");
        ctx.set(&dir(rng.below(DIRS), rng.below(TEAMS))).unwrap();
        all("after a parent");
        ctx.set(&doc(rng.below(DOCS), rng.below(DIRS), false, "one"))
            .unwrap();
        all("after a row");
        ctx.set(&doc(rng.below(DOCS), rng.below(DIRS), true, "SECRET"))
            .unwrap();
        all("after a lock");
        earlier.push(opened);
        if earlier.len() > 3 {
            earlier.remove(0);
        }
    }
}

/// The rights of a reader, what was decided with them and the rows that it
/// is about go with the last answer that is for the reader.
#[test]
fn what_is_shared_goes_with_the_last_answer() {
    let _alone = alone();
    let (_server, ctx) = world();
    let grants = on_teams(&[0]);
    let rights: Arc<Access> = access("r", &grants);
    let rights_left: Weak<Access> = Arc::downgrade(&rights);
    let reader = context_under(&ctx, "r", Arc::new(Moving::new(rights)));
    let mut held = open(&reader);
    drop(reader);
    check(&ctx, &held, "r", &grants, "opened");
    let last = held.remove(0);
    drop(held);
    Domain::root().flush();
    assert!(rights_left.upgrade().is_some());
    ctx.set(&doc(0, 1, false, "later")).unwrap();
    let last = [last];
    Domain::root().flush();
    check(&ctx, &last, "r", &grants, "the last one");
    drop(last);
    Domain::root().flush();
    assert!(rights_left.upgrade().is_none(), "the rights are still held");
}

/// A row that was judged and is gone from the stores is let go by the next
/// verdict, while the reader stays.
#[test]
fn a_deleted_row_is_not_kept_for_its_verdict() {
    let _alone = alone();
    let (_server, ctx) = world();
    let grants = on_teams(&[0]);
    // An answer keeps its last change. So only those that get a later one.
    let mut held = open(&context(&ctx, "r", &grants));
    held.retain(|answer| answer.name == "all" || answer.name.starts_with("built"));
    assert_eq!(held.len(), 4);
    let row = Arc::downgrade(&ctx.registry.placed("VrDoc", "x3").0.unwrap().row);
    ctx.del(&doc(3, 3, false, "")).unwrap();
    ctx.set(&doc(4, 4, false, "later")).unwrap();
    Domain::root().flush();
    check(&ctx, &held, "r", &grants, "at rest");
    assert!(row.upgrade().is_none(), "the row is still held");
}

mod slip {
    use super::row_rights_model::dir::{VrDir, VrDirId};
    use myko::prelude::*;
    /// A row whose rule can take as long as a test wants.
    #[myko_item(row_rule = super::slip_rule)]
    pub struct ShSlip {
        #[belongs_to(VrDir)]
        pub dir_id: VrDirId,
        pub text: String,
    }
}
use slip::{GetShSlipsByIds, ShSlip};

const SLOW: &str = "slow";

/// Whether the rule of [`SLOW`] is at the slip `a`, and whether it may end.
static AT: (Mutex<(bool, bool)>, Condvar) = (Mutex::new((false, false)), Condvar::new());

/// Its rule fails for a slip with the text `fail`.
const FAILING: &str = "failing";

/// How often the rule ran for the reader [`COUNTED`].
static RAN: AtomicUsize = AtomicUsize::new(0);
const COUNTED: &str = "counted";

fn slip_rule(row: &ShSlip, _: EntityAction, who: &Who) -> bool {
    if &*who.principal == COUNTED {
        RAN.fetch_add(1, Ordering::SeqCst);
    }
    assert!(
        &*who.principal != FAILING || row.text != "fail",
        "the rule failed"
    );
    if &*who.principal == SLOW && row.text == "wait" {
        let mut at = AT.0.lock().unwrap();
        at.0 = true;
        AT.1.notify_all();
        let _at = AT.1.wait_while(at, |at| !at.1).unwrap();
    }
    true
}

fn slip(id: &str, text: &str) -> ShSlip {
    ShSlip {
        id: id.into(),
        dir_id: "d0".into(),
        text: text.into(),
    }
}

/// A reader of the slips under each of `teams`.
fn reads_slips(ctx: &MykoServerContext, who: &str, teams: &[&str]) -> ReportContext {
    let grant = |team: &&str| {
        let team = ResourceRef {
            entity_type: "VrTeam",
            id: (*team).into(),
        };
        let read = Capability::new(vec![EntityScope {
            entity_type: "ShSlip",
            action: EntityAction::Read,
        }]);
        (team, SubjectRef::Principal(who.to_owned().into()), read)
    };
    let access = Access::compile(
        Who {
            principal: who.to_owned().into(),
            roles: Arc::from([]),
        },
        [],
        teams.iter().map(grant),
    );
    context_under(ctx, who, Arc::new(Moving::new(access)))
}

/// The rule of one reader runs and does not end. No lock that others need is
/// held for it: another reader opens the same row, the same reader opens
/// another one, and a write of that one reaches both.
#[test]
fn a_rule_that_takes_long_holds_up_nobody_else() {
    let _alone = alone();
    let (_server, ctx) = world();
    ctx.set(&slip("a", "wait")).unwrap();
    ctx.set(&slip("b", "0")).unwrap();
    Domain::root().flush();
    let by_id = |id: &str| GetShSlipsByIds {
        ids: vec![id.into()],
    };
    let texts = |map: &FilteredCellMap| -> Vec<serde_json::Value> {
        let rows = map.snapshot();
        rows.iter()
            .map(|(_, row)| row.to_value()["text"].clone())
            .collect()
    };
    std::thread::scope(|scope| {
        let waits =
            scope.spawn(|| texts(&reads_slips(&ctx, SLOW, &["t0"]).query_map_untyped(by_id("a"))));
        let at = AT.0.lock().unwrap();
        drop(AT.1.wait_while(at, |at| !at.0).unwrap());
        let (done, others) = mpsc::channel();
        scope.spawn(|| {
            let done = done;
            let other = reads_slips(&ctx, "other", &["t0"]);
            let (a, b) = (
                other.query_map_untyped(by_id("a")),
                other.query_map_untyped(by_id("b")),
            );
            let same = reads_slips(&ctx, SLOW, &["t0"]).query_map_untyped(by_id("b"));
            ctx.set(&slip("b", "1")).unwrap();
            let _ = done.send([texts(&a), texts(&b), texts(&same)]);
        });
        let got = others.recv_timeout(Duration::from_secs(20));
        AT.0.lock().unwrap().1 = true;
        AT.1.notify_all();
        assert_eq!(
            got.expect("they waited for the rule"),
            [["wait"], ["1"], ["1"]]
        );
        assert_eq!(waits.join().unwrap(), ["wait"]);
    });
}

/// The rule of one reader panics when a change is told. The answers of the
/// others are told all the same: they lose a row that they may not read any
/// more, and they get the row as it is now.
#[test]
fn a_rule_that_panics_keeps_no_change_from_the_others() {
    let _alone = alone();
    let (_server, ctx) = world();
    let rows = [slip("a", "0"), slip("b", "0")];
    ctx.batch_set(&rows).unwrap();
    Domain::root().flush();
    let by_id = |who: &str, teams: &[&str]| {
        let ids = vec!["a".into(), "b".into()];
        reads_slips(&ctx, who, teams).query_map_untyped(GetShSlipsByIds { ids })
    };
    let first: Vec<_> = (0..4)
        .map(|n| by_id(&format!("first{n}"), &["t0"]))
        .collect();
    // More than one, since the answers are told in no order.
    let _failing = [
        &["t0", "t1"][..],
        &["t0", "t1", "t2"],
        &["t0", "t1", "none"],
    ]
    .map(|teams| by_id(FAILING, teams));
    let last: Vec<_> = (0..4)
        .map(|n| by_id(&format!("last{n}"), &["t0"]))
        .collect();
    let texts = |map: &FilteredCellMap| -> Vec<serde_json::Value> {
        let rows = map.snapshot();
        rows.iter()
            .map(|(_, row)| row.to_value()["text"].clone())
            .collect()
    };
    let change = |change: &dyn Fn()| {
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            change();
            Domain::root().flush();
        }));
        assert!(ran.is_err(), "the rule did not fail");
    };
    change(&|| {
        let _ = ctx.batch_set(&[slip("a", "fail"), slip("b", "fail")]);
    });
    for answer in first.iter().chain(&last) {
        assert_eq!(texts(answer), ["fail", "fail"]);
    }
    // Their dir goes to a team that only the failing reader has a grant on,
    // so its rule is asked again.
    change(&|| {
        let _ = ctx.set(&dir(0, 1));
    });
    for answer in first.iter().chain(&last) {
        assert!(texts(answer).is_empty(), "a row was kept");
    }
}

type Rows = CellMap<Arc<str>, Arc<dyn AnyItem>>;
/// The rows that [`ShGiven`] gives. A test changes them.
static GIVEN: Mutex<Option<Rows>> = Mutex::new(None);

#[myko::myko_query(VrDoc)]
pub struct ShGiven {}
impl QueryHandler for ShGiven {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        _: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        GIVEN.lock().unwrap().clone().map(CellMap::lock)
    }
}

/// A source takes a row away and gives it again in one change. The answer
/// still holds the row, so it is told when the stored one leaves its reach.
#[test]
fn a_row_that_goes_and_comes_in_one_change_is_still_followed() {
    let _alone = alone();
    let (_server, ctx) = world();
    let id: Arc<str> = "x0".into();
    let row: Arc<dyn AnyItem> = Arc::new(doc(0, 0, false, "0"));
    let given = CellMap::new();
    drop(given.insert(id.clone(), row.clone()));
    *GIVEN.lock().unwrap() = Some(given.clone());
    let reader = context(&ctx, "r", &on_teams(&[0]));
    let answer = reader.query_map_untyped(ShGiven {});
    Domain::root().flush();
    assert!(answer.contains_key(&id));
    given.apply_batch(vec![
        MapDiff::Remove {
            key: id.clone(),
            old_value: row.clone(),
        },
        MapDiff::Insert {
            key: id.clone(),
            value: row,
        },
    ]);
    Domain::root().flush();
    assert!(answer.contains_key(&id));
    ctx.set(&doc(0, 0, true, "0")).unwrap();
    Domain::root().flush();
    assert!(
        !answer.contains_key(&id),
        "the row is locked and still told"
    );
}

/// A store can replace all its rows in one change that names none. An answer
/// that keeps a row by itself is told of it all the same. The row is where it
/// was, so nothing else tells.
#[test]
fn an_answer_that_keeps_a_row_is_told_when_the_store_replaces_all() {
    let _alone = alone();
    let (_server, ctx) = world();
    let id: Arc<str> = "x0".into();
    let given = CellMap::new();
    let row: Arc<dyn AnyItem> = Arc::new(doc(0, 0, false, "0"));
    drop(given.insert(id.clone(), row));
    *GIVEN.lock().unwrap() = Some(given);
    let answer = context(&ctx, "r", &on_teams(&[0])).query_map_untyped(ShGiven {});
    Domain::root().flush();
    assert!(answer.contains_key(&id));
    let locked: Arc<dyn AnyItem> = Arc::new(doc(0, 0, true, "0"));
    let store = ctx.registry.get_or_create("VrDoc");
    ctx.registry.step(["VrDoc"], || {
        store.apply_diff_owned(MapDiff::Initial {
            entries: vec![(id.clone(), locked)],
        });
    });
    Domain::root().flush();
    assert!(
        !answer.contains_key(&id),
        "the row is locked and still told"
    );
}

/// Many answers of one reader hold the same row. Its rule runs once for a
/// change of it, and not once for each.
#[test]
fn a_rule_runs_once_for_all_answers_of_a_reader() {
    let _alone = alone();
    let (_server, ctx) = world();
    ctx.set(&slip("a", "0")).unwrap();
    Domain::root().flush();
    let reader = reads_slips(&ctx, COUNTED, &["t0"]);
    let answers: Vec<_> = (0..10)
        .map(|n| {
            reader.query_map_untyped(GetShSlipsByIds {
                ids: vec!["a".into(), format!("none-{n}").as_str().into()],
            })
        })
        .collect();
    Domain::root().flush();
    RAN.store(0, Ordering::SeqCst);
    ctx.set(&slip("a", "1")).unwrap();
    Domain::root().flush();
    for answer in &answers {
        assert_eq!(answer.snapshot()[0].1.to_value()["text"], "1");
    }
    assert_eq!(RAN.load(Ordering::SeqCst), 1);
}
