//! What a reader gets of a query that builds its own answer.
//!
//! Its reader gets a row whose id the stores have only while it may read the
//! stored row. A row whose id no store has goes out only when all that the
//! build read was judged for the reader, and only when the stores never had
//! the row while the build held it. A build that read anything else gives
//! stored rows, as they are stored.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::significant_drop_tightening
)]

mod row_rights_model;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use myko::{
    hyphae::{
        Cell, CellImmutable, CellMap, Definite, MapDiff, MapExt as _, MapQuery, MapValuesExt as _,
        Materialize, Signal, Watchable as _, scheduler::Domain,
    },
    prelude::{
        AnyItem, Gettable as _, QueryBuildArgs, QueryHandler, QueryTestContext, Querying as _,
        ReportHandler,
    },
    query::{
        AnyQuery, FilteredCellMap, QueryFactory as _, QueryRequest, QueryWindowBuildArgs,
        WindowedQuerySource, build_ids_source_map,
    },
    report::ReportContext,
    request::RequestContext,
    server::MykoServerContext,
    store::hooks::{self, Place},
    wire::QueryWindow,
};
use myko_server::MykoServer;
use row_rights_model::{doc::GetAllVrDocs, *};

type Rows = CellMap<Arc<str>, Arc<dyn AnyItem>, CellImmutable>;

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
fn mid(id: &str, text: &str) -> VrMid {
    VrMid {
        id: id.into(),
        text: text.into(),
    }
}

/// The reader of these tests has a grant on org `o`. Dir `mine` is under it
/// and dir `theirs` is not. Docs `m1` and `m2` are in the first, doc `t1` in
/// the second.
fn world() -> (MykoServer, MykoServerContext, ReportContext) {
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    for (o, t, d) in [("o", "t", "mine"), ("o2", "t2", "theirs")] {
        ctx.set(&org(o)).unwrap();
        ctx.set(&team(t, o)).unwrap();
        ctx.set(&dir(d, t)).unwrap();
    }
    for (id, d) in [("m1", "mine"), ("m2", "mine"), ("t1", "theirs")] {
        ctx.set(&doc(id, d, id)).unwrap();
    }
    Domain::root().flush();
    let reader = context(&ctx, "r", &Grants::from([("VrOrg", "o".to_owned())]));
    (server, ctx, reader)
}

fn text(row: &Arc<dyn AnyItem>) -> String {
    let doc = row.as_any().downcast_ref::<VrDoc>();
    let mid = row.as_any().downcast_ref::<VrMid>();
    let card = row.as_any().downcast_ref::<BrCard>();
    doc.map(|row| row.text.clone())
        .or_else(|| mid.map(|row| row.text.clone()))
        .or_else(|| card.map(|row| row.text.clone()))
        .expect("a row with a text")
}

/// The ids and texts in `map` once all is delivered.
fn held(map: &FilteredCellMap) -> BTreeMap<String, String> {
    Domain::root().flush();
    map.snapshot()
        .iter()
        .map(|(id, row)| (id.to_string(), text(row)))
        .collect()
}

fn rows(rows: &[(&str, &str)]) -> BTreeMap<String, String> {
    rows.iter()
        .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
        .collect()
}

/// Docs and dirs as text, read as the system: `id|dir|text`.
#[myko::myko_report(Vec<String>)]
pub struct BrEveryDoc {}
impl ReportHandler for BrEveryDoc {
    type Output = Vec<String>;
    fn compute(&self, ctx: ReportContext) -> impl Materialize<Arc<Vec<String>>, Definite> {
        ctx.as_system("a report for the tests of builds")
            .query_map_by_str(GetAllVrDocs {})
            .entries()
            .map(|rows| {
                let line = |(_, row): &(Arc<str>, Arc<VrDoc>)| {
                    format!("{}|{}|{}", row.id, row.dir_id, row.text)
                };
                Arc::new(rows.iter().map(line).collect())
            })
            .materialize()
    }
}

/// The docs of `lines` with `say` before their text, and one row more that
/// says how many there are.
fn told(lines: &Cell<Arc<Vec<String>>, CellImmutable>, say: &'static str) -> Rows {
    let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
    let to = out.downgrade();
    out.own(lines.subscribe(move |signal| {
        let (Signal::Value(lines), Some(out)) = (signal, to.upgrade()) else {
            return;
        };
        let mut now = BTreeMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        for line in lines.iter() {
            let part: Vec<_> = line.split('|').collect();
            let row = doc(part[0], part[1], &format!("{say}{}", part[2]));
            now.insert(part[0].into(), Arc::new(row));
        }
        let count = doc("count", "nowhere", &format!("{} docs", lines.len()));
        now.insert("count".into(), Arc::new(count));
        for (id, _) in out.snapshot() {
            if !now.contains_key(&id) {
                drop(out.remove(&id));
            }
        }
        for (id, row) in now {
            drop(out.insert(id, row));
        }
    }));
    out.lock()
}

#[myko::myko_query(VrDoc)]
pub struct BrFromReport {}
impl QueryHandler for BrFromReport {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        Some(told(&ctx.query_context.report(BrEveryDoc {}).ok()?, ""))
    }
}

/// As [`BrFromReport`], with a text of its own in every row.
#[myko::myko_query(VrDoc)]
pub struct BrRetold {}
impl QueryHandler for BrRetold {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let report = ctx.query_context.report(BrEveryDoc {}).ok()?;
        Some(told(&report, "told "))
    }
}

/// The rows of [`BrRetold`] as they were when the answer was built.
#[myko::myko_query(VrDoc)]
pub struct BrRetoldOnce {}
impl QueryHandler for BrRetoldOnce {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let report = ctx.query_context.report(BrEveryDoc {}).ok()?;
        Some(kept(&told(&report, "told ")))
    }
}

/// The rows of [`BrRetold`] as rows of a type that nothing protects.
#[myko::myko_query(VrMid)]
pub struct BrLetOut {}
impl QueryHandler for BrLetOut {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let report = ctx.query_context.report(BrEveryDoc {}).ok()?;
        Some(as_mids(&told(&report, "told ")))
    }
}

/// The rows of `map` as they are now.
fn kept(map: &FilteredCellMap) -> Rows {
    let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
    for (id, row) in map.snapshot() {
        drop(out.insert(id, row));
    }
    out.lock()
}

/// A build over a report that reads as the system gives the stored rows that
/// its reader may read. It cannot show the row that it made up.
#[test]
fn a_build_over_a_system_report_gives_the_rows_its_reader_may_read() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(BrFromReport {}));
    assert_eq!(held(&answer.map), rows(&[("m1", "m1"), ("m2", "m2")]));

    ctx.set(&doc("m1", "theirs", "away")).unwrap();
    assert_eq!(held(&answer.map), rows(&[("m2", "m2")]));

    // The place of a dir moves the docs in it, and no doc is written.
    ctx.set(&dir("theirs", "t")).unwrap();
    let all = rows(&[("m1", "away"), ("m2", "m2"), ("t1", "t1")]);
    assert_eq!(held(&answer.map), all);

    ctx.del(&doc("m2", "mine", "m2")).unwrap();
    assert_eq!(held(&answer.map), rows(&[("m1", "away"), ("t1", "t1")]));
}

/// A report still has a deleted row until the delete reaches it. A reader
/// that could not read the row is told nothing, and so is one that asks after
/// the delete.
#[test]
fn a_deleted_row_of_a_system_report_stays_hidden() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let live = Tap::new(reader.query_map_untyped(BrFromReport {}));
    let retold = Tap::new(reader.query_map_untyped(BrRetold {}));
    let once = Tap::new(reader.query_map_untyped(BrRetoldOnce {}));
    Domain::root().flush();
    for answer in [&live, &retold, &once] {
        drop(answer.taken());
    }
    ctx.del(&doc("t1", "theirs", "t1")).unwrap();
    // Has every row judged again.
    ctx.set(&dir("other", "t")).unwrap();
    Domain::root().flush();
    for answer in [&live, &retold, &once] {
        assert_eq!(answer.taken(), []);
    }
    let later = reader.query_map_untyped(BrFromReport {});
    assert_eq!(held(&later), rows(&[("m1", "m1"), ("m2", "m2")]));
}

/// A row comes within reach in the step that gives it a new text. A report
/// still tells the old text, from when the reader could not read the row, for
/// a while or for good. The reader never gets that text.
#[test]
fn what_a_report_told_of_a_row_before_it_was_readable_stays_hidden() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    ctx.set(&doc("t1", "theirs", "SECRET")).unwrap();
    let answers = [
        Tap::new(reader.query_map_untyped(BrFromReport {})),
        Tap::new(reader.query_map_untyped(BrRetold {})),
        Tap::new(reader.query_map_untyped(BrRetoldOnce {})),
    ];
    Domain::root().flush();
    ctx.set(&doc("t1", "mine", "clean")).unwrap();
    let all = rows(&[("m1", "m1"), ("m2", "m2"), ("t1", "clean")]);
    assert_eq!(held(&answers[0].map), all);
    for answer in answers {
        let told = format!("{:?}", answer.taken());
        assert!(!told.contains("SECRET"), "{told}");
    }
}

/// Whoever writes a report as the system, and a query that gives it as a type
/// that nothing protects, lets out what the report tells.
#[test]
fn a_type_that_nothing_protects_gives_what_a_report_told() {
    let _alone = alone();
    let (_server, _ctx, reader) = world();
    let answer = reader.query_map_untyped(BrLetOut {});
    let all = [
        ("count", "3 docs"),
        ("m1", "told m1"),
        ("m2", "told m2"),
        ("t1", "told t1"),
    ];
    assert_eq!(held(&answer), rows(&all));
}

/// A row that the build made. Once there is a mid, the build asks for a
/// report and gives a row that it makes of that.
#[myko::myko_query(VrDoc)]
pub struct BrLate {}
impl QueryHandler for BrLate {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let build = ctx.query_context;
        let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        drop(out.insert("new".into(), Arc::new(doc("new", "nowhere", "made"))));
        let mids = build.registry().get_or_create("VrMid");
        let to = out.downgrade();
        out.own(mids.subscribe_diffs(move |diff| {
            let (Some(out), MapDiff::Insert { .. }) = (to.upgrade(), diff) else {
                return;
            };
            let lines = build.report(BrEveryDoc {}).unwrap().get();
            let row = doc("late", "nowhere", &lines.join(","));
            drop(out.insert("late".into(), Arc::new(row)));
        }));
        Some(out.lock())
    }
}

/// What a build reads after it returned counts from then on.
#[test]
fn a_report_that_a_build_asks_for_later_counts() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(BrLate {}));
    assert_eq!(held(&answer.map), rows(&[("new", "made")]));
    drop(answer.taken());
    ctx.set(&mid("go", "go")).unwrap();
    Domain::root().flush();
    let told = format!("{:?}", answer.taken());
    assert!(!told.contains("late"), "{told}");
}

/// The docs as they were when the answer was built, and `new`.
#[myko::myko_query(VrDoc)]
pub struct BrKept {}
impl QueryHandler for BrKept {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        let docs = ctx.query_context.registry().get_or_create("VrDoc");
        for (id, row) in docs.snapshot() {
            drop(out.insert(id, row));
        }
        drop(out.insert("new".into(), Arc::new(doc("new", "nowhere", "made"))));
        Some(out.lock())
    }
}

/// A build that keeps its rows does not bring the changes of the stores. Its
/// reader loses a row all the same when the stored one leaves its reach.
#[test]
fn a_row_that_a_build_keeps_follows_the_stored_row() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(BrKept {}));
    let kept = rows(&[("m1", "m1"), ("m2", "m2"), ("new", "made")]);
    assert_eq!(held(&answer.map), kept);

    ctx.set(&doc("m1", "theirs", "m1")).unwrap();
    assert_eq!(held(&answer.map), rows(&[("m2", "m2"), ("new", "made")]));
    ctx.set(&doc("m1", "mine", "m1")).unwrap();
    assert_eq!(held(&answer.map), kept);

    // A row that the rule of its type takes away, with its place unchanged.
    let locked = VrDoc {
        locked: true,
        ..doc("m2", "mine", "m2")
    };
    ctx.set(&locked).unwrap();
    assert_eq!(held(&answer.map), rows(&[("m1", "m1"), ("new", "made")]));

    // An id that no store had is the id of a stored row from here on.
    ctx.set(&doc("new", "theirs", "stored")).unwrap();
    assert_eq!(held(&answer.map), rows(&[("m1", "m1")]));
    ctx.set(&dir("theirs", "t")).unwrap();
    assert_eq!(held(&answer.map), rows(&[("m1", "m1"), ("new", "made")]));
}

/// The rights go and come under a build that keeps its rows.
#[test]
fn a_row_that_a_build_keeps_follows_the_policy() {
    let _alone = alone();
    let (_server, ctx, _) = world();
    let grants = Grants::from([("VrOrg", "o".to_owned())]);
    let policy = Arc::new(Moving::new(access("r", &grants)));
    let reader = context_under(&ctx, "r", policy.clone());
    let ask = || held(&reader.query_map_untyped(BrKept {}));
    assert_eq!(ask().len(), 3);
    policy.give(access("r", &Grants::new()));
    assert_eq!(ask(), rows(&[("new", "made")]));
}

/// A build keeps a row that then leaves the reach of its reader and is
/// deleted. The id is unknown to the stores from there on, and the row stays
/// away all the same, also from an answer that is opened later.
#[test]
fn a_kept_row_that_was_deleted_stays_hidden() {
    let _alone = alone();
    let (_server, ctx, _) = world();
    let grants = Grants::from([("VrOrg", "o".to_owned())]);
    let policy = Arc::new(Moving::new(access("r", &grants)));
    let reader = context_under(&ctx, "r", policy.clone());
    let answer = Tap::new(reader.query_map_untyped(BrKept {}));
    ctx.set(&doc("m1", "theirs", "m1")).unwrap();
    let fewer = rows(&[("m2", "m2"), ("new", "made")]);
    assert_eq!(held(&answer.map), fewer);
    drop(answer.taken());

    ctx.del(&doc("m1", "theirs", "m1")).unwrap();
    // Has every row judged again.
    ctx.set(&dir("other", "t")).unwrap();
    assert_eq!(held(&answer.map), fewer);
    policy.give(access("r", &Grants::new()));
    ctx.set(&dir("other", "t2")).unwrap();
    Domain::root().flush();
    policy.give(access("r", &grants));
    ctx.set(&dir("other", "t")).unwrap();
    Domain::root().flush();
    let told = format!("{:?}", answer.taken());
    assert!(!told.contains("m1"), "{told}");
    assert_eq!(held(&reader.query_map_untyped(BrKept {})), fewer);
}

/// The policy takes the rights away, and then a kept row is stored where they
/// reached. The answer from before the policy moved does not tell it.
#[test]
fn a_kept_row_is_not_told_under_a_policy_that_has_moved() {
    let _alone = alone();
    let (_server, ctx, _) = world();
    let grants = Grants::from([("VrOrg", "o".to_owned())]);
    let policy = Arc::new(Moving::new(access("r", &grants)));
    let reader = context_under(&ctx, "r", policy.clone());
    let answer = Tap::new(reader.query_map_untyped(BrKept {}));
    ctx.set(&doc("m1", "theirs", "m1")).unwrap();
    Domain::root().flush();
    drop(answer.taken());
    policy.give(access("r", &Grants::new()));
    ctx.set(&doc("m1", "mine", "m1")).unwrap();
    Domain::root().flush();
    assert_eq!(answer.taken(), []);
}

/// A kept row that is deleted goes, though its reader could read it to the
/// end. It is back once the stores have the row again within reach.
#[test]
fn a_kept_row_that_is_stored_again_is_back() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(BrKept {}));
    let all = rows(&[("m1", "m1"), ("m2", "m2"), ("new", "made")]);
    let fewer = rows(&[("m2", "m2"), ("new", "made")]);
    assert_eq!(held(&answer.map), all);
    ctx.del(&doc("m1", "mine", "m1")).unwrap();
    assert_eq!(held(&answer.map), fewer);
    ctx.set(&doc("m1", "theirs", "again")).unwrap();
    assert_eq!(held(&answer.map), fewer);
    ctx.set(&doc("m1", "mine", "again")).unwrap();
    assert_eq!(held(&answer.map), all);
}

/// `m1` and `t1` as rows of a type that nothing protects.
fn as_mids(
    docs: &FilteredCellMap,
) -> impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>> + use<> {
    docs.clone()
        .map_values(|_, row| -> Arc<dyn AnyItem> { Arc::new(mid(&row.id(), &text(row))) })
}

fn two(ctx: &myko::query::QueryBuildContext) -> FilteredCellMap {
    let docs = ctx.registry().get_or_create("VrDoc");
    build_ids_source_map(&docs, &["m1".into(), "t1".into()])
}

/// A build that takes the stores as they are, and the docs through
/// `registry()`. Nothing judges the rows that it gives.
#[myko::myko_query(VrMid)]
pub struct BrMixed {}
impl QueryHandler for BrMixed {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        drop(ctx.query_context.__stored());
        Some(as_mids(&two(&ctx.query_context)))
    }
}

/// `registry()` gives the rows that the caller may read, whatever else the
/// build was given. The answer keeps following them.
#[test]
fn a_build_that_mixes_stores_gives_the_rows_its_reader_may_read() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(BrMixed {}));
    assert_eq!(held(&answer.map), rows(&[("m1", "m1")]));
    ctx.set(&doc("m1", "mine", "later")).unwrap();
    ctx.set(&doc("t1", "mine", "here")).unwrap();
    let both = rows(&[("m1", "later"), ("t1", "here")]);
    assert_eq!(held(&answer.map), both);
    ctx.set(&doc("m1", "theirs", "SECRET")).unwrap();
    assert_eq!(held(&answer.map), rows(&[("t1", "here")]));
    assert!(!format!("{:?}", answer.taken()).contains("SECRET"));
}

/// As [`BrMixed`], with rows of a type that is judged. The stores are taken
/// after the docs.
#[myko::myko_query(VrDoc)]
pub struct BrMixedDocs {}
impl QueryHandler for BrMixedDocs {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let docs = two(&ctx.query_context);
        drop(ctx.query_context.__stored());
        Some(docs)
    }
}

/// An answer that used both ways goes on after its build.
#[test]
fn an_answer_of_a_build_that_mixes_stores_goes_on() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(BrMixedDocs {}));
    assert_eq!(held(&answer.map), rows(&[("m1", "m1")]));
    ctx.set(&doc("m1", "mine", "later")).unwrap();
    ctx.set(&doc("t1", "mine", "here")).unwrap();
    let both = rows(&[("m1", "later"), ("t1", "here")]);
    assert_eq!(held(&answer.map), both);
}

/// A page of [`as_mids`] that the source makes.
#[myko::myko_query(VrMid)]
pub struct BrPage {}
impl QueryHandler for BrPage {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_window(
        ctx: QueryWindowBuildArgs<Self>,
    ) -> Result<Option<WindowedQuerySource>, String> {
        let mids = as_mids(&two(&ctx.query_context)).materialize();
        Ok(Some(WindowedQuerySource::from_map(&mids, ctx.window)))
    }
}

/// A page that its source makes has the rows that its reader may read, and
/// goes on after its build.
#[test]
fn a_page_that_its_source_makes_goes_on() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let query: Arc<dyn AnyQuery> =
        Arc::new(QueryRequest::with_tx(BrPage {}, reader.req.tx.clone()));
    let window = QueryWindow {
        offset: 0,
        limit: 5,
    };
    let registry = ctx.registry.clone();
    let server = Arc::new(ctx.clone());
    let page = BrPage::window_cell_factory(query, registry, reader.req, server, window)
        .unwrap()
        .expect("a page");
    let shown = || -> BTreeMap<_, _> {
        Domain::root().flush();
        let page = page.snapshots().get();
        let row = |(id, row): &(Arc<str>, Arc<dyn AnyItem>)| (id.to_string(), text(row));
        page.entries.iter().map(row).collect()
    };
    assert_eq!(shown(), rows(&[("m1", "m1")]));
    ctx.set(&doc("m1", "mine", "later")).unwrap();
    ctx.set(&doc("t1", "mine", "here")).unwrap();
    assert_eq!(shown(), rows(&[("m1", "later"), ("t1", "here")]));
    ctx.set(&doc("m1", "theirs", "SECRET")).unwrap();
    assert_eq!(shown(), rows(&[("t1", "here")]));
}

mod card {
    use super::row_rights_model::dir::{VrDir, VrDirId};
    use myko::prelude::*;
    /// A type whose rows are in no store. A registered source makes them.
    #[myko_item]
    pub struct BrCard {
        #[belongs_to(VrDir)]
        pub dir_id: VrDirId,
        pub text: String,
    }
}
use card::{BrCard, GetAllBrCards};

fn cards() -> Rows {
    let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
    for (id, dir) in [("c1", "mine"), ("c2", "theirs")] {
        let card = BrCard {
            id: id.into(),
            dir_id: dir.into(),
            text: id.into(),
        };
        drop(out.insert(id.into(), Arc::new(card)));
    }
    out.lock()
}
myko::inventory::submit! {
    myko::query::EntityQuerySourceRegistration {
        entity_type: "BrCard",
        // What a source asks for says nothing about the build that asks it.
        build: |ctx, _| ctx.report(BrEveryDoc {}).ok().map(|_| cards()),
    }
}

/// The rows of a source of its own are in no store. Each is judged by where
/// it says that it sits.
#[test]
fn the_rows_of_a_registered_source_are_judged_by_their_own_place() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(GetAllBrCards {}));
    assert_eq!(held(&answer.map), rows(&[("c1", "c1")]));
    ctx.set(&dir("theirs", "t")).unwrap();
    assert_eq!(held(&answer.map), rows(&[("c1", "c1"), ("c2", "c2")]));
}

/// A doc that the reader may not read is deleted. Before the delete is
/// delivered, something else has every row judged again. The answer still
/// holds the doc then and the stores do not. The reader is told nothing.
#[test]
fn a_row_on_its_way_out_of_the_stores_is_not_told() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(GetAllVrDocs {}));
    assert_eq!(held(&answer.map), rows(&[("m1", "m1"), ("m2", "m2")]));
    drop(answer.taken());
    let at = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let once = AtomicBool::new(false);
    let hooked = {
        let at = at.clone();
        hooks::set(move |place| {
            if place != Place::Stored || once.swap(true, Ordering::SeqCst) {
                return;
            }
            let mut state = at.0.lock().unwrap();
            state.0 = true;
            at.1.notify_all();
            let soon = Duration::from_secs(20);
            let _state = at.1.wait_timeout_while(state, soon, |state| !state.1);
        })
    };
    std::thread::scope(|scope| {
        let delete = scope.spawn(|| ctx.del(&doc("t1", "theirs", "t1")).unwrap());
        let state = at.0.lock().unwrap();
        drop(at.1.wait_while(state, |state| !state.0).unwrap());
        assert!(ctx.registry.placed("VrDoc", "t1").0.is_none());
        ctx.set(&dir("other", "t")).unwrap();
        at.0.lock().unwrap().1 = true;
        at.1.notify_all();
        delete.join().unwrap();
    });
    drop(hooked);
    Domain::root().flush();
    assert_eq!(answer.taken(), []);
}

/// Cards that a build makes itself after it read a report.
#[myko::myko_query(BrCard)]
pub struct BrToldCards {}
impl QueryHandler for BrToldCards {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        ctx.query_context.report(BrEveryDoc {}).ok()?;
        Some(cards())
    }
}

/// The rows of a source are judged by where they say that they sit. A build
/// that read a report can have put anything into such a row, so where its
/// rows say that they sit counts for nothing.
#[test]
fn a_build_over_a_report_does_not_place_the_rows_of_a_source() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(BrToldCards {}));
    assert_eq!(held(&answer.map), rows(&[]));
    ctx.set(&dir("theirs", "t")).unwrap();
    assert_eq!(held(&answer.map), rows(&[]));
}

/// A page of docs that its source makes over a report.
#[myko::myko_query(VrDoc)]
pub struct BrDocPage {}
impl QueryHandler for BrDocPage {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_window(
        ctx: QueryWindowBuildArgs<Self>,
    ) -> Result<Option<WindowedQuerySource>, String> {
        let report = ctx.query_context.report(BrEveryDoc {})?;
        let docs = told(&report, "");
        Ok(Some(WindowedQuerySource::from_map(&docs, ctx.window)))
    }
}

/// Nothing judges a page that its source makes. So a reader that may not read
/// every row of the type gets no such page.
#[test]
fn a_page_of_a_protected_type_that_its_source_makes_is_for_who_reads_every_row() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let page = |request: &Arc<RequestContext>| {
        let query: Arc<dyn AnyQuery> =
            Arc::new(QueryRequest::with_tx(BrDocPage {}, request.tx.clone()));
        let window = QueryWindow {
            offset: 0,
            limit: 5,
        };
        let (registry, server) = (ctx.registry.clone(), Arc::new(ctx.clone()));
        BrDocPage::window_cell_factory(query, registry, request.clone(), server, window).unwrap()
    };
    assert!(page(&reader.req).is_none());
    let system = Arc::new(RequestContext::internal(
        "tx".into(),
        ctx.host_id,
        "a test of pages",
    ));
    let whole = page(&system).expect("a page").snapshots().get();
    assert_eq!(whole.total_count, 4, "three docs and their count");
}

/// Doc `x` with the text `made` while mid `x` is stored. With `replace` the
/// build says all its rows at each change, else only what came or went.
fn made_while_asked(ctx: &myko::query::QueryBuildContext, replace: bool) -> Rows {
    let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
    let to = out.downgrade();
    let mids = ctx.registry().get_or_create("VrMid");
    let watched = mids.clone();
    out.own(mids.subscribe_diffs(move |_| {
        let Some(out) = to.upgrade() else {
            return;
        };
        let id = Arc::<str>::from("x");
        let row = || -> Arc<dyn AnyItem> { Arc::new(doc("x", "nowhere", "made")) };
        let asked = watched.get_value(&id).is_some();
        if replace {
            let entries = asked.then(|| (id, row())).into_iter().collect();
            out.apply_diff_owned(MapDiff::Initial { entries });
        } else if !asked {
            drop(out.remove(&id));
        } else if out.get_value(&id).is_none() {
            drop(out.insert(id, row()));
        }
    }));
    out.lock()
}

#[myko::myko_query(VrDoc)]
pub struct BrMadeWhileAsked {
    pub replace: bool,
}
impl QueryHandler for BrMadeWhileAsked {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        Some(made_while_asked(&ctx.query_context, ctx.query.replace))
    }
}

/// A made row stays hidden once the stores had a row with its id, for as long
/// as the build holds it. When the build drops it and makes it again, it goes
/// out.
#[test]
fn a_made_row_that_was_dropped_and_made_again_goes_out() {
    let _alone = alone();
    for replace in [false, true] {
        let (_server, ctx, reader) = world();
        let answer = Tap::new(reader.query_map_untyped(BrMadeWhileAsked { replace }));
        for round in 0..3 {
            ctx.set(&mid("x", "ask")).unwrap();
            assert_eq!(
                held(&answer.map),
                rows(&[("x", "made")]),
                "{replace} {round}"
            );
            ctx.set(&doc("x", "theirs", "SECRET")).unwrap();
            assert_eq!(held(&answer.map), rows(&[]), "{replace} {round}");
            ctx.del(&doc("x", "theirs", "SECRET")).unwrap();
            ctx.set(&dir("other", "t")).unwrap();
            assert_eq!(held(&answer.map), rows(&[]), "{replace} {round}");
            ctx.del(&mid("x", "ask")).unwrap();
            assert_eq!(held(&answer.map), rows(&[]), "{replace} {round}");
        }
        let told = format!("{:?}", answer.taken());
        assert!(!told.contains("SECRET"), "{told}");
    }
}

/// The docs that the reader could read when the answer was built, given out
/// when the first mid comes.
#[myko::myko_query(VrDoc)]
pub struct BrLateKept {}
impl QueryHandler for BrLateKept {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let registry = ctx.query_context.registry();
        let taken = registry.get_or_create("VrDoc").snapshot();
        let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        let to = out.downgrade();
        let mids = registry.get_or_create("VrMid");
        let watched = mids.clone();
        out.own(mids.subscribe_diffs(move |_| {
            if let Some(out) = to.upgrade().filter(|_| !watched.snapshot().is_empty()) {
                for (id, row) in &taken {
                    drop(out.insert(id.clone(), row.clone()));
                }
            }
        }));
        Some(out.lock())
    }
}

/// A build gives rows out later than it took them. A row that left reach
/// since is hidden, and one that is gone goes out as the reader could read it.
#[test]
fn a_kept_row_that_is_given_out_late_is_judged_then() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let answer = Tap::new(reader.query_map_untyped(BrLateKept {}));
    assert_eq!(held(&answer.map), rows(&[]));
    ctx.set(&doc("m1", "theirs", "SECRET")).unwrap();
    ctx.set(&doc("m2", "theirs", "SECRET")).unwrap();
    ctx.del(&doc("m2", "theirs", "SECRET")).unwrap();
    Domain::root().flush();
    ctx.set(&mid("go", "go")).unwrap();
    assert_eq!(held(&answer.map), rows(&[("m2", "m2")]));
    let told = format!("{:?}", answer.taken());
    assert!(!told.contains("SECRET"), "{told}");
}

/// A one-shot read of a build has the rows that a live answer would have.
#[test]
fn a_one_shot_read_of_a_build_has_the_rows_of_a_live_answer() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let system = Arc::new(RequestContext::internal(
        "tx".into(),
        ctx.host_id,
        "a test of builds",
    ));
    macro_rules! same_rows {
        ($($query:expr),* $(,)?) => {$(
            for request in [&reader.req, &system] {
                let live = ctx.query_map_untyped($query, request.clone());
                let once: BTreeMap<_, _> = ctx
                    .query_snapshot($query, request.clone())
                    .into_iter()
                    .map(|row| (row.id.to_string(), row.text.clone()))
                    .collect();
                assert_eq!(once, held(&live), "{}", stringify!($query));
            }
        )*};
    }
    ctx.set(&mid("x", "ask")).unwrap();
    for _ in 0..2 {
        same_rows!(
            GetAllVrDocs {},
            BrFromReport {},
            BrLetOut {},
            BrMadeWhileAsked { replace: false },
            GetAllBrCards {},
            BrToldCards {},
        );
        ctx.set(&dir("theirs", "t")).unwrap();
        ctx.set(&doc("x", "mine", "stored")).unwrap();
    }
}

thread_local! {
    /// Where [`BrWrittenMeanwhile`] writes.
    static STORES: RefCell<Option<MykoServerContext>> = const { RefCell::new(None) };
}

/// The rows of [`BrFromReport`] as they were when the answer was built. The
/// first build gives doc `m1` a new text before anybody looks at its rows.
#[myko::myko_query(VrDoc)]
pub struct BrWrittenMeanwhile {}
impl QueryHandler for BrWrittenMeanwhile {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let report = ctx.query_context.report(BrEveryDoc {}).ok()?;
        let taken = told(&report, "").snapshot();
        if let Some(stores) = STORES.take() {
            stores.set(&doc("m1", "mine", "new")).unwrap();
        }
        let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        for (id, row) in taken {
            drop(out.insert(id, row));
        }
        Some(out.lock())
    }
}

/// A write between a build and the look at its rows does not take a readable
/// row out of a one-shot answer.
#[test]
fn a_one_shot_read_has_a_row_that_was_written_meanwhile() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    STORES.set(Some(ctx.clone()));
    let once: BTreeMap<_, _> = ctx
        .query_snapshot(BrWrittenMeanwhile {}, reader.req)
        .into_iter()
        .map(|row| (row.id.to_string(), row.text.clone()))
        .collect();
    assert_eq!(once, rows(&[("m1", "new"), ("m2", "m2")]));
}

/// [`BrWrittenMeanwhile`] over the rows of the stores, as a generated query
/// takes them.
#[myko::myko_query(VrDoc)]
pub struct BrStoredMeanwhile {}
impl QueryHandler for BrStoredMeanwhile {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let taken = ctx
            .query_context
            .__stored()
            .get_or_create("VrDoc")
            .snapshot();
        if let Some(stores) = STORES.take() {
            stores.set(&doc("m1", "mine", "new")).unwrap();
        }
        let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        for (id, row) in taken {
            drop(out.insert(id, row));
        }
        Some(out.lock())
    }
}

#[test]
fn a_one_shot_read_of_stored_rows_has_one_that_was_written_meanwhile() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    STORES.set(Some(ctx.clone()));
    let got = once(&ctx, BrStoredMeanwhile {}, &reader);
    assert_eq!(got, rows(&[("m1", "new"), ("m2", "m2")]));
}

/// The ids and texts that a one-shot read gives.
fn once<Q>(ctx: &MykoServerContext, query: Q, reader: &ReportContext) -> BTreeMap<String, String>
where
    Q: QueryHandler<Item = VrDoc> + myko::query::QueryParams + Clone + Send + Sync + 'static,
{
    ctx.query_snapshot(query, reader.req.clone())
        .into_iter()
        .map(|row| (row.id.to_string(), row.text.clone()))
        .collect()
}

/// The docs that the caller may read, as rows of a type that nothing
/// protects.
#[myko::myko_query(VrMid)]
pub struct BrReadableNames {}
impl QueryHandler for BrReadableNames {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let docs = ctx.query_context.registry().get_or_create("VrDoc");
        Some(as_mids(&docs.as_ref().clone().lock()))
    }
}

/// An open answer has the rows of its reader as far as they were delivered.
/// A one-shot read beside it has them as they are stored.
#[test]
fn a_one_shot_read_does_not_wait_for_the_delivery_to_an_open_answer() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let open = reader.query_map_untyped(BrReadableNames {});
    let names = || {
        ctx.query_snapshot(BrReadableNames {}, reader.req.clone())
            .into_iter()
            .map(|row| row.id.to_string())
            .collect::<Vec<_>>()
    };
    let within = myko::hyphae::batch(|| {
        ctx.set(&doc("m1", "theirs", "m1")).unwrap();
        names()
    });
    assert_eq!(within, ["m2"]);
    assert_eq!(held(&open).into_keys().collect::<Vec<_>>(), ["m2"]);
    assert_eq!(names(), ["m2"]);
}

/// A build over a report changed the rows that it picked. A one-shot read
/// gives them as they are stored. It cannot tell such a row from one that was
/// written after the report told of it.
#[test]
fn a_one_shot_read_gives_the_stored_row_for_one_that_differs() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    let stored = rows(&[("m1", "m1"), ("m2", "m2")]);
    assert_eq!(once(&ctx, BrRetold {}, &reader), stored);
}

/// Doc `t1` as a report told of it when it was in dir `theirs`.
#[myko::myko_query(VrDoc)]
pub struct BrFromBefore {}
impl QueryHandler for BrFromBefore {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        ctx.query_context.report(BrEveryDoc {}).ok()?;
        let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
        drop(out.insert("t1".into(), Arc::new(doc("t1", "theirs", "SECRET"))));
        Some(out.lock())
    }
}

/// That a build picked a row for what it was before the reader could read it
/// tells the reader what it was.
#[test]
fn a_one_shot_read_tells_of_no_pick_from_before_the_right() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    ctx.set(&doc("t1", "mine", "clean")).unwrap();
    Domain::root().flush();
    assert_eq!(once(&ctx, BrFromBefore {}, &reader), rows(&[]));
}

thread_local! {
    /// Where [`BrWrittenAtEachBuild`] writes, and how often it was built.
    static EACH: RefCell<Option<(MykoServerContext, u32)>> = const { RefCell::new(None) };
}

/// The rows of [`BrFromReport`] as they were when the answer was built. Each
/// build gives doc `m1` another text before anybody looks at its rows.
#[myko::myko_query(VrDoc)]
pub struct BrWrittenAtEachBuild {}
impl QueryHandler for BrWrittenAtEachBuild {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let report = ctx.query_context.report(BrEveryDoc {}).ok()?;
        let out = kept(&told(&report, ""));
        EACH.with_borrow_mut(|each| {
            if let Some((stores, built)) = each {
                *built += 1;
                stores.set(&doc("m1", "mine", &built.to_string())).unwrap();
            }
        });
        Some(out)
    }
}

/// A row that is written during every build is in the answer all the same,
/// as it is stored.
#[test]
fn a_one_shot_read_has_a_row_that_is_written_during_every_build() {
    let _alone = alone();
    let (_server, ctx, reader) = world();
    EACH.set(Some((ctx.clone(), 0)));
    let got = once(&ctx, BrWrittenAtEachBuild {}, &reader);
    let (_, built) = EACH.take().unwrap();
    assert_eq!(got, rows(&[("m1", &built.to_string()), ("m2", "m2")]));
}

/// A reader that can read every doc, until its policy limits it for good.
/// Before that each move gives it other rights that reach as far: every row,
/// or both organizations.
struct Falling {
    fallen: AtomicBool,
    revision: std::sync::atomic::AtomicU64,
    both: Arc<myko_auth::Access>,
    limited: Arc<myko_auth::Access>,
}
impl Falling {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            fallen: AtomicBool::new(false),
            revision: std::sync::atomic::AtomicU64::new(0),
            both: access(
                "r",
                &Grants::from([("VrOrg", "o".to_owned()), ("VrOrg", "o2".to_owned())]),
            ),
            limited: access("r", &Grants::from([("VrOrg", "o".to_owned())])),
        })
    }
    /// The policy moves. With `limit` the reader is limited from now on.
    fn step(&self, limit: bool) {
        self.fallen.fetch_or(limit, Ordering::SeqCst);
        self.revision.fetch_add(1, Ordering::SeqCst);
    }
}
impl myko_auth::Authorizer for Falling {
    fn authorize(
        &self,
        _: &myko_auth::AuthenticatedIdentity,
        _: myko_auth::AuthorizationRequest<'_>,
    ) -> Result<(), myko_auth::AuthError> {
        Ok(())
    }
    fn row_access(
        &self,
        _: Option<&myko_auth::AuthenticatedIdentity>,
    ) -> Option<Arc<myko_auth::Access>> {
        if self.fallen.load(Ordering::SeqCst) {
            return Some(self.limited.clone());
        }
        (self.revision() % 2 == 1).then(|| self.both.clone())
    }
    fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }
}

/// The policy that [`BrPolicyMoves`] moves, the stores it writes, how often it
/// was built, and at which build the reader is limited.
type Falls = (Arc<Falling>, MykoServerContext, u32, u32);

thread_local! {
    static FALLS: RefCell<Option<Falls>> = const { RefCell::new(None) };
}

/// Every doc as the build finds it. It takes its store, then the policy moves.
/// At one build the move takes dir `theirs` away from the reader, and doc `t1`
/// gets a new text after it.
#[myko::myko_query(VrDoc)]
pub struct BrPolicyMoves {}
impl QueryHandler for BrPolicyMoves {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let docs = ctx.query_context.registry().get_or_create("VrDoc");
        FALLS.with_borrow_mut(|falls| {
            if let Some((policy, stores, built, at)) = falls {
                *built += 1;
                if *built <= *at {
                    policy.step(built == at);
                }
                if built == at {
                    stores.set(&doc("t1", "theirs", "SECRET")).unwrap();
                }
            }
        });
        Some(kept(&docs.as_ref().clone().lock()))
    }
}

/// The rights that hold when a one-shot read returns are those that it is
/// judged with, however often they moved before.
#[test]
fn a_one_shot_read_is_judged_with_the_rights_that_hold_when_it_returns() {
    let _alone = alone();
    for at in 1..=8 {
        let (_server, ctx, _) = world();
        let policy = Falling::new();
        let reader = context_under(&ctx, "r", policy.clone());
        FALLS.set(Some((policy, ctx.clone(), 0, at)));
        let got = once(&ctx, BrPolicyMoves {}, &reader);
        let (_, _, built, _) = FALLS.take().unwrap();
        assert_eq!(built, at + 1, "one more build after the last move");
        assert_eq!(got, rows(&[("m1", "m1"), ("m2", "m2")]), "at build {at}");
    }
}

/// A policy can move without the rights of a caller. Its answer is good then,
/// and nothing is built again for it.
#[test]
fn a_one_shot_read_is_built_once_while_the_rights_stay() {
    let _alone = alone();
    let (_server, ctx, _) = world();
    let policy = Falling::new();
    policy.step(true);
    let reader = context_under(&ctx, "r", policy.clone());
    FALLS.set(Some((policy, ctx.clone(), 0, 1)));
    let got = once(&ctx, BrPolicyMoves {}, &reader);
    let (_, _, built, _) = FALLS.take().unwrap();
    assert_eq!(built, 1);
    assert_eq!(got, rows(&[("m1", "m1"), ("m2", "m2")]));
}

/// The policy takes a right away while a one-shot read of a generated query
/// judges its rows. A row that was judged before goes with the others.
#[test]
fn rows_that_were_judged_before_the_policy_moved_do_not_go_out() {
    let _alone = alone();
    let ids = || vec!["m1".into(), "m2".into(), "t1".into()];
    for by_id in [false, true] {
        for at in 1..=12 {
            let (_server, ctx, _) = world();
            let all = Grants::from([("VrOrg", "o".to_owned()), ("VrOrg", "o2".to_owned())]);
            let policy = Arc::new(Moving::new(access("r", &all)));
            let reader = context_under(&ctx, "r", policy.clone());
            let left = std::sync::atomic::AtomicUsize::new(at);
            let hooked = hooks::set(move |place| {
                if place == Place::ReadRow && left.fetch_sub(1, Ordering::SeqCst) == 1 {
                    policy.give(access("r", &Grants::new()));
                }
            });
            let got = if by_id {
                once(
                    &ctx,
                    row_rights_model::doc::GetVrDocsByIds { ids: ids() },
                    &reader,
                )
            } else {
                once(&ctx, GetAllVrDocs {}, &reader)
            };
            drop(hooked);
            assert_eq!(got, rows(&[]), "by id {by_id}, at read {at}");
        }
    }
}
