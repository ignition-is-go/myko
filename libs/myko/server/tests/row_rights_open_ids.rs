//! Open searches and open traversals of readers whose rows are limited. They
//! give ids, and each follows the rows and edges that it rests on.
//!
//! An open one is always what a new one would be, as far as it finds no new
//! hits of a search. A change that none of them rests on costs none of them
//! anything.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod row_rights_model;

use std::{
    collections::BTreeSet,
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    },
};

use myko::{
    graph::{Direction, GraphClientTraversals as _, TraversalReportOptions, TraversalResult},
    hyphae::{Cell, CellImmutable, Gettable as _, MapDiff, scheduler::Domain},
    prelude::{GraphQuerying as _, Reporting as _},
    report::ReportContext,
    search::{EntitySearch, EntitySearchResult},
    server::MykoServerContext,
    store::hooks::{self, Place},
};
use myko_server::MykoServer;
use row_rights_model::*;

const DOCS: usize = 30;
const DIRS: usize = 6;
const TEAMS: usize = 3;

fn dir(d: usize, team: usize) -> VrDir {
    VrDir {
        id: format!("d{d}").as_str().into(),
        team_id: format!("t{team}").as_str().into(),
        parent_id: None,
        text: String::new(),
    }
}

fn doc(n: usize, d: usize, locked: bool) -> VrDoc {
    VrDoc {
        id: format!("x{n}").as_str().into(),
        dir_id: format!("d{d}").as_str().into(),
        locked,
        text: "needle".into(),
    }
}

/// An edge whose own row sits in dir `d`.
fn arc(n: usize, d: usize, from: usize, to: usize) -> VrArc {
    VrArc {
        id: format!("e{n:03}").as_str().into(),
        dir_id: format!("d{d}").as_str().into(),
        from_id: format!("x{from}").as_str().into(),
        to_id: format!("x{to}").as_str().into(),
        text: String::new(),
    }
}

/// Dirs and docs in turn over the teams `t0` to `t2`, each team in an org of
/// its own, and a chain of edges through the docs of each dir.
fn world(docs: usize) -> (MykoServer, MykoServerContext) {
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    for n in 0..TEAMS {
        let id = format!("o{n}");
        ctx.set(&VrOrg {
            id: id.as_str().into(),
            text: String::new(),
        })
        .unwrap();
        ctx.set(&VrTeam {
            id: format!("t{n}").as_str().into(),
            org_id: id.as_str().into(),
            text: String::new(),
        })
        .unwrap();
    }
    for d in 0..DIRS {
        ctx.set(&dir(d, d % TEAMS)).unwrap();
    }
    let rows: Vec<_> = (0..docs).map(|n| doc(n, n % DIRS, false)).collect();
    ctx.batch_set(&rows).unwrap();
    let chain: Vec<_> = (DIRS..docs)
        .map(|n| arc(n, n % DIRS, n - DIRS, n))
        .collect();
    ctx.batch_set(&chain).unwrap();
    Domain::root().flush();
    (server, ctx)
}

fn on_teams(teams: &[usize]) -> Grants {
    teams.iter().map(|n| ("VrTeam", format!("t{n}"))).collect()
}

const fn options(max_nodes: usize) -> TraversalReportOptions {
    TraversalReportOptions {
        direction: Direction::Both,
        max_depth: 3,
        max_nodes,
        max_edges: None,
        include_edges: true,
        scope: None,
    }
}

type Walked = Cell<Arc<TraversalResult>, CellImmutable>;

fn walk_from(reader: &ReportContext, n: usize, max_nodes: usize) -> Walked {
    let start = format!("x{n}");
    reader.report(VrArc::traverse_from_report(
        &start.as_str().into(),
        options(max_nodes),
    ))
}

fn walk_now(reader: &ReportContext, n: usize, max_nodes: usize) -> TraversalResult {
    reader
        .traverse::<VrArc>()
        .start(format!("x{n}").as_str().into())
        .direction(Direction::Both)
        .max_depth(3)
        .max_nodes(max_nodes)
        .execute()
        .unwrap()
}

/// The rows that a write reads while it is delivered, beside `answers` open
/// searches or traversals of one reader.
fn rows_read(kind: &str, answers: usize, write: impl Fn(&MykoServerContext)) -> usize {
    let docs = answers * DIRS * 4;
    let (_server, ctx) = world(docs);
    let reader = context(&ctx, "r", &on_teams(&[0]));
    let mut searches: Vec<Cell<Arc<EntitySearchResult>, CellImmutable>> = Vec::new();
    let mut walks = Vec::new();
    for n in 0..answers {
        if kind == "search" {
            // Every doc is found. A limit of its own makes it an answer of its
            // own.
            let query = EntitySearch::for_type_with_limit::<VrDoc>("needle", docs + n);
            searches.push(reader.report(query));
        } else {
            walks.push(walk_from(&reader, n * DIRS * 4, 2));
        }
    }
    Domain::root().flush();
    let read = Arc::new(AtomicUsize::new(0));
    let count = read.clone();
    let hooked = hooks::set(move |place| {
        if place == Place::ReadRow {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    write(&ctx);
    Domain::root().flush();
    drop(hooked);
    drop((searches, walks));
    read.load(Ordering::SeqCst)
}

type Write = fn(&MykoServerContext);

/// A new row, a row that nobody found, an edge between rows where nobody
/// walked, and a new text for a row that is found and stays where it is. The
/// number of open answers makes no difference to any of them.
#[test]
fn a_change_that_no_answer_rests_on_costs_none_of_them_anything() {
    let _alone = alone();
    let writes: [(&str, Write); 4] = [
        ("a new row", |ctx| ctx.set(&doc(9000, 0, false)).unwrap()),
        ("a row that moves", |ctx| {
            ctx.set(&doc(9001, 0, false)).unwrap();
            ctx.set(&doc(9001, 1, false)).unwrap();
        }),
        ("an edge", |ctx| {
            ctx.set(&doc(9002, 0, false)).unwrap();
            ctx.set(&doc(9003, 0, false)).unwrap();
            ctx.set(&arc(900, 0, 9002, 9003)).unwrap();
        }),
        ("a new text", |ctx| {
            let mut found = doc(0, 0, false);
            found.text.push_str(" again");
            ctx.set(&found).unwrap();
        }),
    ];
    for kind in ["search", "walk"] {
        for (name, write) in writes {
            let few = rows_read(kind, 4, write);
            let many = rows_read(kind, 40, write);
            assert_eq!(few, many, "{kind}, {name}");
        }
    }
}

/// A move of a row that one traversal found is brought to that one alone.
#[test]
fn a_moved_row_is_looked_at_by_the_traversals_that_met_it() {
    let _alone = alone();
    let write = |ctx: &MykoServerContext| ctx.set(&doc(DIRS, 1, false)).unwrap();
    let few = rows_read("walk", 4, write);
    let many = rows_read("walk", 40, write);
    assert_eq!(few, many);
}

/// The parent of a row brings it into reach, a traversal opens and meets the
/// row, and the parent takes it back, all in one batch. Whoever compares the
/// place of the row before the batch with the one after it sees no move.
#[test]
fn a_row_that_goes_back_in_the_batch_of_a_walk_is_not_in_its_answer() {
    let _alone = alone();
    let (_server, ctx) = world(DIRS * 4);
    let reader = context(&ctx, "r", &on_teams(&[0]));
    ctx.set(&doc(DIRS, 1, false)).unwrap();
    Domain::root().flush();
    // Somebody asked for the row before, so its place is known.
    let before = walk_from(&reader, 0, 16);
    let walk = myko::hyphae::batch(|| {
        ctx.set(&dir(1, 0)).unwrap();
        let walk = walk_from(&reader, 0, 15);
        ctx.set(&dir(1, 1)).unwrap();
        walk
    });
    Domain::root().flush();
    assert_eq!(*walk.get(), walk_now(&reader, 0, 15));
    assert_eq!(*before.get(), walk_now(&reader, 0, 16));
}

/// An edge goes and comes back while its removal is still being delivered.
/// The answer without the edge is on its way then, and the one with it has to
/// follow it, though it is the one that the reader still has.
#[test]
fn an_edge_that_comes_back_during_a_delivery_is_in_the_answer() {
    let _alone = alone();
    let (_server, ctx) = world(DIRS * 4);
    let reader = context(&ctx, "r", &on_teams(&[0]));
    let walk = walk_from(&reader, 0, 16);
    let whole = walk.get();
    assert!(!whole.edge_ids.is_empty());
    let edge = arc(DIRS, 0, 0, DIRS);
    let edges = ctx.registry.get_or_create("VrArc");
    let (back, again) = (ctx.clone(), edge.clone());
    let guard = edges.subscribe_diffs(move |diff| {
        if matches!(diff, MapDiff::Remove { .. }) {
            back.set(&again).unwrap();
        }
    });
    myko::hyphae::batch(|| ctx.del(&edge)).unwrap();
    Domain::root().flush();
    drop(guard);
    assert_eq!(walk.get(), whole);
}

struct Open {
    reader: ReportContext,
    who: &'static str,
    grants: Grants,
    walks: Vec<(usize, usize, Walked)>,
    search: Cell<Arc<EntitySearchResult>, CellImmutable>,
    found: BTreeSet<String>,
}

fn open(ctx: &MykoServerContext, who: &'static str, teams: &[usize]) -> Open {
    let grants = on_teams(teams);
    let reader = context(ctx, who, &grants);
    let search = reader.report(EntitySearch::for_type_with_limit::<VrDoc>("needle", DOCS));
    let mut walks = Vec::new();
    for n in 0..DOCS {
        for max_nodes in [2, 16] {
            walks.push((n, max_nodes, walk_from(&reader, n, max_nodes)));
        }
    }
    let found = search.get().ids.iter().map(ToString::to_string).collect();
    Open {
        reader,
        who,
        grants,
        walks,
        search,
        found,
    }
}

fn check(ctx: &MykoServerContext, open: &Open, at: &str) {
    let world = World::read(ctx, "");
    for (n, max_nodes, walk) in &open.walks {
        assert_eq!(
            *walk.get(),
            walk_now(&open.reader, *n, *max_nodes),
            "{at}: {} from x{n}, at most {max_nodes}",
            open.who
        );
    }
    let has: BTreeSet<_> = open
        .search
        .get()
        .ids
        .iter()
        .map(ToString::to_string)
        .collect();
    let wants: BTreeSet<_> = open
        .found
        .iter()
        .filter(|id| world.stores["VrDoc"].contains_key(*id))
        .filter(|id| world.may_read("VrDoc", id, open.who, &open.grants))
        .cloned()
        .collect();
    assert_eq!(has, wants, "{at}: search of {}", open.who);
}

/// Parents, rows, locks and edges change at once beside the open answers. At
/// rest each is right, and after one more change of each kind too.
#[test]
fn an_open_answer_is_what_a_new_one_would_be() {
    let _alone = alone();
    let (_server, ctx) = world(DOCS);
    let open = [
        open(&ctx, "r", &[0, 1]),
        open(&ctx, KEEPER, &[0]),
        open(&ctx, "s", &[2]),
    ];
    let mut rng = Rng(number("OI_SEED", 7));
    for round in 0..number("OI_ROUNDS", 60) {
        let seed = rng.next();
        let together = Barrier::new(3);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut rng = Rng(seed);
                together.wait();
                for _ in 0..8 {
                    ctx.set(&dir(rng.below(DIRS), rng.below(TEAMS))).unwrap();
                }
            });
            scope.spawn(|| {
                let mut rng = Rng(seed ^ 1);
                together.wait();
                for step in 0..6 {
                    let row = doc(rng.below(DOCS), rng.below(DIRS), rng.below(3) == 0);
                    if step == 4 {
                        // There can be no such row.
                        drop(ctx.del(&row));
                    } else {
                        ctx.set(&row).unwrap();
                    }
                }
            });
            scope.spawn(|| {
                let mut rng = Rng(seed ^ 2);
                together.wait();
                for step in 0..8 {
                    let edge = arc(
                        rng.below(2 * DOCS),
                        rng.below(DIRS),
                        rng.below(DOCS),
                        rng.below(DOCS),
                    );
                    if step % 4 == 3 {
                        // There can be no such edge.
                        drop(ctx.del(&edge));
                    } else {
                        drop(ctx.set(&edge));
                    }
                }
            });
        });
        let all = |at: &str| {
            Domain::root().flush();
            for open in &open {
                check(&ctx, open, &format!("round {round} {at}"));
            }
        };
        all("at rest");
        ctx.set(&dir(rng.below(DIRS), rng.below(TEAMS))).unwrap();
        all("after a parent");
        ctx.set(&doc(rng.below(DOCS), rng.below(DIRS), rng.below(3) == 0))
            .unwrap();
        all("after a row");
        let edge = arc(
            rng.below(2 * DOCS),
            rng.below(DIRS),
            rng.below(DOCS),
            rng.below(DOCS),
        );
        drop(ctx.set(&edge));
        all("after an edge");
        drop(ctx.del(&edge));
        all("after an edge went");
    }
}
