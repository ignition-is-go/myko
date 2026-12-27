//! Orders in which a reader on another thread meets a
//! step that is being stored.
#![allow(
    dead_code,
    unused_imports,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    clippy::cmp_owned,
    clippy::missing_const_for_fn,
    clippy::derive_partial_eq_without_eq,
    clippy::needless_range_loop,
    clippy::needless_collect,
    clippy::redundant_clone,
    clippy::option_if_let_else,
    clippy::format_push_string,
    clippy::unnested_or_patterns,
    clippy::significant_drop_tightening,
    clippy::or_fun_call,
    clippy::collapsible_if,
    clippy::redundant_closure,
    clippy::type_complexity,
    clippy::items_after_statements
)]

mod row_rights_model;

use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use myko::{
    hyphae::scheduler::Domain,
    prelude::{AnyItem, GraphQuerying, Querying, Reporting, ToValue as _},
    wire::{MEvent, MEventType},
};
use myko_server::MykoServer;
use row_rights_model::{
    dir::GetAllVrDirs, doc::GetAllVrDocs, note::GetAllVrNotes, pin::GetAllVrPins,
    team::GetAllVrTeams, *,
};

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
fn note(id: &str, text: &str) -> VrNote {
    VrNote {
        id: id.into(),
        text: text.into(),
    }
}
fn pin(id: &str, note: &str, dir: &str) -> VrPin {
    VrPin {
        id: id.into(),
        dir_id: dir.into(),
        note_id: note.into(),
        text: String::new(),
    }
}
fn grant(entity_type: &'static str, id: &str) -> Grants {
    Grants::from([(entity_type, id.to_owned())])
}
fn filler(count: usize, round: u64) -> Vec<MEvent> {
    (0..count)
        .map(|n| {
            event(
                &VrMid {
                    id: format!("m{n}").into(),
                    text: format!("{round}"),
                },
                MEventType::SET,
            )
        })
        .collect()
}

/// Probe A. The first restricted reader of a type comes while a step is being
/// stored. The step writes a hidden text into a doc and, in a type that is
/// stored later, takes the doc out of the reader's reach.
#[test]
fn a_first_restricted_reader_in_the_middle_of_a_step() {
    let _alone = alone();
    let trials = number("ROW_RACE_TRIALS", 40);
    let fill = number("ROW_RACE_FILL", 60_000) as usize;
    let mut leaks = 0_u64;
    let mut mid = 0_u64;
    for trial in 0..trials {
        let server = MykoServer::builder().build();
        let ctx = server.ctx();
        ctx.set(&org("o")).unwrap();
        ctx.set(&org("o2")).unwrap();
        ctx.set(&team("t", "o")).unwrap();
        ctx.set(&dir("d", "t")).unwrap();
        ctx.set(&doc("x", "d", "open")).unwrap();
        Domain::root().flush();
        // With ROW_RACE_WARM=1 another restricted reader came first, so the index
        // of places exists and is settled.
        let _warm = (number("ROW_RACE_WARM", 0) == 1).then(|| {
            let warm = context(&ctx, "warm", &grant("VrOrg", "o"));
            let tap = Tap::new(warm.query_map_untyped(GetAllVrDocs {}));
            Domain::root().flush();
            tap
        });
        let mut step = vec![event(&doc("x", "d", "SECRET"), MEventType::SET)];
        step.extend(filler(fill, trial));
        step.push(event(&team("t", "o2"), MEventType::SET));
        let got = std::thread::scope(|scope| {
            let reader = {
                let ctx = ctx.clone();
                scope.spawn(move || {
                    let docs = ctx.registry.get_or_create("VrDoc");
                    let start = Instant::now();
                    loop {
                        let text = docs.get_value(&"x".into()).map(|row| row.to_value());
                        if text.is_some_and(|row| row["text"] == "SECRET") {
                            break;
                        }
                        if start.elapsed() > Duration::from_secs(20) {
                            return (Vec::new(), false);
                        }
                        std::hint::spin_loop();
                    }
                    let reader = context(&ctx, "first", &grant("VrOrg", "o"));
                    let tap = Tap::new(reader.query_map_untyped(GetAllVrDocs {}));
                    let frames = tap.taken();
                    let team_now = ctx
                        .registry
                        .get_or_create("VrTeam")
                        .get_value(&"t".into())
                        .map(|row| row.to_value());
                    let still_storing = team_now.is_some_and(|row| row["orgId"] == "o");
                    (frames, still_storing)
                })
            };
            ctx.peer_rows().show(&step, |_, _| false).expect("step");
            reader.join().expect("reader")
        });
        let (frames, still_storing) = got;
        mid += u64::from(still_storing);
        if frames
            .iter()
            .any(|frame| matches!(frame, Frame::Upsert(_, content) if content.contains("SECRET")))
        {
            leaks += 1;
            if leaks == 1 {
                println!(
                    "trial {trial}: first answer {frames:?}, step still being stored after it: {still_storing}"
                );
            }
        }
    }
    println!(
        "probe A: {leaks} of {trials} first answers carried SECRET; {mid} were built before the step was stored whole"
    );
    assert_eq!(leaks, 0, "a first answer carried the hidden text");
}

struct Ladder {
    server: MykoServer,
}

/// Rows for probes B and C. The reader holds org `o1`.
/// Note `n` is never in reach after a whole step. Note `m` always is.
fn ladder() -> (MykoServer, myko::server::MykoServerContext) {
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    for row in [org("o0"), org("o1")] {
        ctx.set(&row).unwrap();
    }
    ctx.set(&team("t0", "o0")).unwrap();
    ctx.set(&team("t1", "o1")).unwrap();
    for (id, t) in [("d0", "t0"), ("d2", "t0"), ("d1", "t1"), ("d3", "t1")] {
        ctx.set(&dir(id, t)).unwrap();
    }
    ctx.set(&note("n", "PRIVATE")).unwrap();
    ctx.set(&pin("p", "n", "d0")).unwrap();
    ctx.set(&note("m", "steady")).unwrap();
    ctx.set(&pin("q", "m", "d1")).unwrap();
    Domain::root().flush();
    (server, ctx)
}

/// Probe B. A step gives a place to a reader and, in a type stored later,
/// takes a note out of that place. The note itself is not written. Probe C.
/// A step takes a place away and, in a type stored later, moves a note that
/// the reader may read to another place that the reader may read.
#[test]
fn a_walk_that_meets_a_step_that_does_not_write_the_row() {
    let _alone = alone();
    let rounds = number("ROW_RACE_ROUNDS", 20_000);
    let (_server, ctx) = ladder();
    let grants = grant("VrOrg", "o1");
    // The indexes exist and are settled before the race.
    let warm = context(&ctx, "warm", &grants);
    let _warm: Vec<Tap> = vec![
        Tap::new(warm.query_map_untyped(GetAllVrNotes {})),
        Tap::new(warm.query_map_untyped(GetAllVrPins {})),
        Tap::new(warm.query_map_untyped(GetAllVrDirs {})),
    ];
    Domain::root().flush();
    let done = Arc::new(AtomicBool::new(false));
    let results = std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3)
            .map(|n| {
                let (ctx, done, grants) = (ctx.clone(), done.clone(), grants.clone());
                scope.spawn(move || {
                    let mut faults = std::collections::BTreeMap::<String, u64>::new();
                    let mut reads = 0_u64;
                    while !done.load(Ordering::SeqCst) {
                        reads += 1;
                        let reader = context(&ctx, &format!("r{n}-{reads}"), &grants);
                        let read = ctx.query_snapshot(GetAllVrNotes {}, reader.req.clone());
                        if read.iter().any(|row| &*row.id.0 == "n") {
                            *faults
                                .entry("B one-shot read gave note n".into())
                                .or_default() += 1;
                        }
                        if !read.iter().any(|row| &*row.id.0 == "m") {
                            *faults
                                .entry("C one-shot read missed note m".into())
                                .or_default() += 1;
                        }
                        if n == 0 {
                            let tap = Tap::new(reader.query_map_untyped(GetAllVrNotes {}));
                            let first = tap.taken();
                            if first
                                .iter()
                                .any(|f| matches!(f, Frame::Upsert(id, _) if id == "n"))
                            {
                                *faults
                                    .entry("B first answer gave note n".into())
                                    .or_default() += 1;
                            }
                            std::thread::yield_now();
                            if tap
                                .taken()
                                .iter()
                                .any(|f| matches!(f, Frame::Upsert(id, _) if id == "n"))
                            {
                                *faults
                                    .entry("B later frame gave note n".into())
                                    .or_default() += 1;
                            }
                        }
                        if n == 1 {
                            let exported = myko::report::export_tree::export_tree_checked(
                                "VrNote",
                                "n",
                                &ctx.registry,
                                &reader.req.read_access(),
                                &[],
                            );
                            if exported.is_ok_and(|rows| !rows.is_empty()) {
                                *faults.entry("B export gave note n".into()).or_default() += 1;
                            }
                        }
                    }
                    (faults, reads)
                })
            })
            .collect();
        for _ in 0..rounds {
            // B: half way, d0 is in t1 and p still pins n to d0.
            let give = [
                event(&dir("d0", "t1"), MEventType::SET),
                event(&pin("p", "n", "d2"), MEventType::SET),
            ];
            let back = [
                event(&dir("d0", "t0"), MEventType::SET),
                event(&pin("p", "n", "d0"), MEventType::SET),
            ];
            // C: half way, d1 is in t0 and q still pins m to d1.
            let lose = [
                event(&dir("d1", "t0"), MEventType::SET),
                event(&pin("q", "m", "d3"), MEventType::SET),
            ];
            let regain = [
                event(&dir("d1", "t1"), MEventType::SET),
                event(&pin("q", "m", "d1"), MEventType::SET),
            ];
            for step in [&give[..], &back[..], &lose[..], &regain[..]] {
                ctx.peer_rows().show(step, |_, _| false).expect("step");
            }
        }
        done.store(true, Ordering::SeqCst);
        readers
            .into_iter()
            .map(|reader| reader.join().expect("reader"))
            .collect::<Vec<_>>()
    });
    let mut all = std::collections::BTreeMap::<String, u64>::new();
    let mut reads = 0;
    for (faults, n) in results {
        reads += n;
        for (fault, count) in faults {
            *all.entry(fault).or_default() += count;
        }
    }
    println!("probe B/C: {rounds} rounds, {reads} reader rounds, faults {all:?}");
    assert!(all.is_empty(), "{all:?}");
}

/// Probe D. One-shot reads other than a query, in the middle of a step that
/// writes a hidden text and, in a type stored later, takes the right away.
#[test]
fn other_one_shot_reads_in_the_middle_of_a_step() {
    let _alone = alone();
    let rounds = number("ROW_RACE_ROUNDS_D", 60);
    let fill = number("ROW_RACE_FILL", 20_000) as usize;
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    ctx.set(&org("o")).unwrap();
    ctx.set(&org("o2")).unwrap();
    ctx.set(&team("t", "o")).unwrap();
    ctx.set(&dir("d", "t")).unwrap();
    ctx.set(&doc("x", "d", "open")).unwrap();
    ctx.set(&doc("y", "d", "end")).unwrap();
    ctx.set(&VrArc {
        id: "e".into(),
        dir_id: "d".into(),
        from_id: "x".into(),
        to_id: "y".into(),
        text: "open".into(),
    })
    .unwrap();
    Domain::root().flush();
    let grants = grant("VrOrg", "o");
    let warm = context(&ctx, "warm", &grants);
    let _warm = Tap::new(warm.query_map_untyped(GetAllVrDocs {}));
    Domain::root().flush();
    let done = Arc::new(AtomicBool::new(false));
    let results = std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3)
            .map(|n| {
                let (ctx, done, grants) = (ctx.clone(), done.clone(), grants.clone());
                scope.spawn(move || {
                    let mut faults = std::collections::BTreeMap::<String, u64>::new();
                    let mut reads = 0_u64;
                    while !done.load(Ordering::SeqCst) {
                        reads += 1;
                        let reader = context(&ctx, &format!("r{n}-{reads}"), &grants);
                        match n {
                            0 => {
                                let read = ctx.query_snapshot(GetAllVrDocs {}, reader.req.clone());
                                if read.iter().any(|row| row.text.contains("hidden")) {
                                    *faults
                                        .entry("query_snapshot gave hidden".into())
                                        .or_default() += 1;
                                }
                            }
                            1 => {
                                let exported = myko::report::export_tree::export_tree_checked(
                                    "VrDoc",
                                    "x",
                                    &ctx.registry,
                                    &reader.req.read_access(),
                                    &[],
                                );
                                if exported.is_ok_and(|rows| {
                                    rows.iter()
                                        .any(|row| row.data.to_string().contains("hidden"))
                                }) {
                                    *faults.entry("export gave hidden".into()).or_default() += 1;
                                }
                            }
                            _ => {
                                let ties = reader.edges::<VrArc>().from(&"x".into());
                                if ties.is_ok_and(|ties| {
                                    ties.iter().any(|tie| tie.text.contains("hidden"))
                                }) {
                                    *faults.entry("graph read gave hidden".into()).or_default() +=
                                        1;
                                }
                            }
                        }
                    }
                    (faults, reads)
                })
            })
            .collect();
        for round in 0..rounds {
            let mut hide = vec![event(
                &doc("x", "d", &format!("hidden-{round}")),
                MEventType::SET,
            )];
            hide.push(event(
                &VrArc {
                    id: "e".into(),
                    dir_id: "d".into(),
                    from_id: "x".into(),
                    to_id: "y".into(),
                    text: format!("hidden-{round}"),
                },
                MEventType::SET,
            ));
            hide.extend(filler(fill, round));
            hide.push(event(&team("t", "o2"), MEventType::SET));
            let mut open = vec![
                event(&doc("x", "d", &format!("open-{round}")), MEventType::SET),
                event(
                    &VrArc {
                        id: "e".into(),
                        dir_id: "d".into(),
                        from_id: "x".into(),
                        to_id: "y".into(),
                        text: format!("open-{round}"),
                    },
                    MEventType::SET,
                ),
            ];
            open.extend(filler(fill, round));
            open.push(event(&team("t", "o"), MEventType::SET));
            ctx.peer_rows().show(&hide, |_, _| false).expect("hide");
            ctx.peer_rows().show(&open, |_, _| false).expect("open");
        }
        done.store(true, Ordering::SeqCst);
        readers
            .into_iter()
            .map(|reader| reader.join().expect("reader"))
            .collect::<Vec<_>>()
    });
    let mut all = std::collections::BTreeMap::<String, u64>::new();
    let mut reads = 0;
    for (faults, n) in results {
        reads += n;
        for (fault, count) in faults {
            *all.entry(fault).or_default() += count;
        }
    }
    println!("probe D: {rounds} rounds, {reads} reader rounds, faults {all:?}");
    assert!(all.is_empty(), "{all:?}");
}

/// Probe E. One step takes a right away or gives it, with one row. On another
/// thread an answer is opened at the same moment. Once all is delivered the
/// answer must be what its reader may read.
#[test]
fn an_answer_opened_while_a_step_is_delivered_comes_to_rest() {
    let _alone = alone();
    use myko::hyphae::Gettable as _;
    use row_rights_model::doc::CountAllVrDocs;
    let trials = number("ROW_RACE_TRIALS_E", 100_000);
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    ctx.set(&org("o")).unwrap();
    ctx.set(&org("o2")).unwrap();
    ctx.set(&team("t", "o")).unwrap();
    ctx.set(&dir("d", "t")).unwrap();
    ctx.set(&doc("x", "d", "open")).unwrap();
    Domain::root().flush();
    let grants = grant("VrOrg", "o");
    let warm = context(&ctx, "warm", &grants);
    let _warm = Tap::new(warm.query_map_untyped(GetAllVrDocs {}));
    Domain::root().flush();
    let go = AtomicU64::new(0);
    let wrote = AtomicU64::new(0);
    let mut stale_kept = 0_u64;
    let mut stale_missing = 0_u64;
    let mut count_wrong = 0_u64;
    let mut first = None;
    std::thread::scope(|scope| {
        let writer = {
            let (ctx, go, wrote) = (ctx.clone(), &go, &wrote);
            scope.spawn(move || {
                for trial in 1..=trials {
                    while go.load(Ordering::Acquire) != trial {
                        std::hint::spin_loop();
                    }
                    // Odd trials take the right away, even ones give it back.
                    let to = if trial % 2 == 1 { "o2" } else { "o" };
                    ctx.set(&team("t", to)).expect("step");
                    wrote.store(trial, Ordering::Release);
                }
            })
        };
        let mut rng = Rng(number("ROW_RACE_SEED_E", 42));
        let spin = number("ROW_RACE_SPIN", 400) as usize;
        for trial in 1..=trials {
            let reader = context(&ctx, &format!("r{trial}"), &grants);
            let spins = rng.below(spin);
            go.store(trial, Ordering::Release);
            for _ in 0..spins {
                std::hint::spin_loop();
            }
            let tap = Tap::new(reader.query_map_untyped(GetAllVrDocs {}));
            let count = (trial % 4 < 2).then(|| reader.report(CountAllVrDocs {}));
            while wrote.load(Ordering::Acquire) != trial {
                std::hint::spin_loop();
            }
            Domain::root().flush();
            let may = trial % 2 == 0;
            let has = tap.map.contains_key(&"x".into());
            if has && !may {
                stale_kept += 1;
                first.get_or_insert(format!(
                    "trial {trial}: holds x after the right was taken, frames {:?}",
                    tap.taken()
                ));
            } else if !has && may {
                stale_missing += 1;
                first.get_or_insert(format!(
                    "trial {trial}: lacks x after the right was given, frames {:?}",
                    tap.taken()
                ));
            }
            if let Some(count) = count
                && count.get().count != usize::from(may)
            {
                count_wrong += 1;
            }
        }
        writer.join().expect("writer");
    });
    println!(
        "probe E: {trials} trials, {stale_kept} answers kept the row, {stale_missing} lacked it, {count_wrong} counts wrong; first: {first:?}"
    );
    assert_eq!(stale_kept + stale_missing + count_wrong, 0);
}

/// Probe F. Rows whose parents are absent, in a ring, or of a team that is
/// absent: nobody but an unrestricted reader has them, and nothing hangs.
#[test]
fn rows_with_broken_parents_are_hidden() {
    let _alone = alone();
    use row_rights_model::dir::GetAllVrDirs;
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    ctx.set(&org("o")).unwrap();
    ctx.set(&team("t", "o")).unwrap();
    // No dir "gone" exists.
    ctx.set(&doc("orphan", "gone", "ORPHAN")).unwrap();
    // A dir of a team that does not exist, and a doc under it.
    ctx.set(&dir("lost", "noteam")).unwrap();
    ctx.set(&doc("under-lost", "lost", "LOST")).unwrap();
    // A ring of dirs, of a team that does not exist, and a doc in it.
    let ring = |id: &str, parent: &str, team: &str| VrDir {
        id: id.into(),
        team_id: team.into(),
        parent_id: Some(parent.into()),
        text: String::new(),
    };
    ctx.set(&ring("r0", "r1", "noteam")).unwrap();
    ctx.set(&ring("r1", "r0", "noteam")).unwrap();
    ctx.set(&doc("in-ring", "r0", "RING")).unwrap();
    // A ring of dirs of a team the reader has: the model says readable.
    ctx.set(&ring("s0", "s1", "t")).unwrap();
    ctx.set(&ring("s1", "s0", "t")).unwrap();
    ctx.set(&doc("in-granted-ring", "s0", "GRANTED")).unwrap();
    // A dir that names itself.
    ctx.set(&ring("self", "self", "noteam")).unwrap();
    ctx.set(&doc("in-self", "self", "SELF")).unwrap();
    Domain::root().flush();
    let grants = grant("VrOrg", "o");
    let reader = context(&ctx, "reader", &grants);
    let docs = Tap::new(reader.query_map_untyped(GetAllVrDocs {}));
    let dirs = Tap::new(reader.query_map_untyped(GetAllVrDirs {}));
    Domain::root().flush();
    let mut held: Vec<String> = docs
        .map
        .snapshot()
        .into_iter()
        .map(|(id, _)| id.to_string())
        .collect();
    held.sort();
    let mut held_dirs: Vec<String> = dirs
        .map
        .snapshot()
        .into_iter()
        .map(|(id, _)| id.to_string())
        .collect();
    held_dirs.sort();
    let mut once: Vec<String> = ctx
        .query_snapshot(GetAllVrDocs {}, reader.req.clone())
        .iter()
        .map(|row| row.id.to_string())
        .collect();
    once.sort();
    println!("probe F: docs held {held:?}, dirs held {held_dirs:?}, one-shot {once:?}");
    assert_eq!(held, ["in-granted-ring"]);
    assert_eq!(once, ["in-granted-ring"]);
    assert_eq!(held_dirs, ["s0", "s1"]);
    // The parent arrives: the orphan comes into reach, once.
    ctx.set(&dir("gone", "t")).unwrap();
    Domain::root().flush();
    assert!(docs.map.contains_key(&"orphan".into()));
    // The ring is broken open into a team the reader has.
    ctx.set(&ring("r1", "r0", "t")).unwrap();
    Domain::root().flush();
    let mut held: Vec<String> = docs
        .map
        .snapshot()
        .into_iter()
        .map(|(id, _)| id.to_string())
        .collect();
    held.sort();
    println!("probe F: after repair docs held {held:?}");
    assert_eq!(held, ["in-granted-ring", "in-ring", "orphan"]);
}
