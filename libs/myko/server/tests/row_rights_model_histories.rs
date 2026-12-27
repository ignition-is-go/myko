//! Generated histories against a model of who may read what. Two modes.
//!
//! Strict: one thread. After every step each frame of the step must carry the
//! newest content of a row that its reader may read after the step, and what
//! a reader holds must be exactly what it may read.
//!
//! Concurrent: two writers, each with rows of its own, and two readers that
//! come and go on threads of their own. Each writer notes the stored rows
//! after each of its steps. A frame or a one-shot read is a fault when no
//! noted state has that content readable by that reader.
//!
//! What a reader may read is worked out in `row_rights_model::World` from the
//! stored rows alone.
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
    clippy::type_complexity
)]

mod row_rights_model;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use myko::{
    hyphae::{Gettable, MapQuery as _, MapValuesExt as _, scheduler::Domain},
    prelude::{AnyItem, GraphQuerying, Querying, Reporting, ToValue as _},
    query::{FilteredCellMap, IdFilter},
    report::ReportContext,
    server::MykoServerContext,
    wire::{MEvent, MEventType},
};
use myko_server::MykoServer;
use row_rights_model::{
    arc::GetAllVrArcs,
    dir::{GetAllVrDirs, GetVrDirsByQuery, VrDirQuery},
    doc::{CountAllVrDocs, GetAllVrDocs, GetVrDocsByIds, GetVrDocsByQuery, VrDocCount, VrDocQuery},
    note::GetAllVrNotes,
    org::GetAllVrOrgs,
    pin::GetAllVrPins,
    team::GetAllVrTeams,
    tie::GetAllVrTies,
    *,
};

const ORGS: usize = 2;
const TEAMS: usize = 3;
const DIRS: usize = 4;
const DOCS: usize = 5;
const NOTES: usize = 3;
const PINS: usize = 4;
const TIES: usize = 3;

fn change(rng: &mut Rng, island: &str, text: &mut u64) -> MEvent {
    *text += 1;
    let content = format!("{island}c{text}");
    let id = |p: &str, n: usize| format!("{island}{p}{n}");
    let which = rng.below(14);
    let del = |rng: &mut Rng, one_in: usize| {
        if rng.below(one_in) == 0 {
            MEventType::DEL
        } else {
            MEventType::SET
        }
    };
    match which {
        0 => {
            let kind = del(rng, 8);
            event(
                &VrOrg {
                    id: id("o", rng.below(ORGS)).into(),
                    text: content,
                },
                kind,
            )
        }
        1 | 2 => {
            let kind = del(rng, 6);
            event(
                &VrTeam {
                    id: id("t", rng.below(TEAMS)).into(),
                    org_id: id("o", rng.below(ORGS)).into(),
                    text: content,
                },
                kind,
            )
        }
        3..=5 => {
            let kind = del(rng, 6);
            let n = rng.below(DIRS);
            // Only under a dir of a lower number, so no circle of parents.
            let parent = (n > 0 && rng.below(2) == 0).then(|| id("d", rng.below(n)).into());
            event(
                &VrDir {
                    id: id("d", n).into(),
                    team_id: id("t", rng.below(TEAMS)).into(),
                    parent_id: parent,
                    text: content,
                },
                kind,
            )
        }
        6..=8 => {
            let kind = del(rng, 4);
            event(
                &VrDoc {
                    id: id("x", rng.below(DOCS)).into(),
                    dir_id: id("d", rng.below(DIRS)).into(),
                    locked: rng.below(4) == 0,
                    text: content,
                },
                kind,
            )
        }
        9 => {
            let kind = del(rng, 4);
            event(
                &VrNote {
                    id: id("n", rng.below(NOTES)).into(),
                    text: content,
                },
                kind,
            )
        }
        10 | 11 => {
            let kind = del(rng, 3);
            event(
                &VrPin {
                    id: id("p", rng.below(PINS)).into(),
                    dir_id: id("d", rng.below(DIRS)).into(),
                    note_id: id("n", rng.below(NOTES)).into(),
                    text: content,
                },
                kind,
            )
        }
        12 => {
            let kind = del(rng, 4);
            event(
                &VrTie {
                    id: id("e", rng.below(TIES)).into(),
                    dir_id: id("d", rng.below(DIRS)).into(),
                    from_id: id("x", rng.below(2)).into(),
                    to_id: id("x", rng.below(DOCS)).into(),
                    text: content,
                },
                kind,
            )
        }
        _ => {
            let kind = del(rng, 4);
            event(
                &VrArc {
                    id: id("a", rng.below(TIES)).into(),
                    dir_id: id("d", rng.below(DIRS)).into(),
                    from_id: id("x", rng.below(DOCS)).into(),
                    to_id: id("x", rng.below(2)).into(),
                    text: content,
                },
                kind,
            )
        }
    }
}

/// Write `events` in one step. A step that the server refuses has written
/// nothing or a part, and the stores say which.
fn write(ctx: &MykoServerContext, way: usize, events: &[MEvent]) {
    match way {
        0 => drop(ctx.peer_rows().show(events, |_, _| false)),
        1 => {
            for event in events.iter().take(1) {
                let _ = match event.change_type {
                    MEventType::SET => ctx.set_dyn(parse(event)),
                    MEventType::DEL => ctx.del_dyn(parse(event)),
                };
            }
        }
        _ => {
            let kind = events[0].change_type;
            let mut seen = BTreeSet::new();
            let rows: Vec<_> = events
                .iter()
                .rev()
                .filter(|event| event.change_type == kind)
                .filter(|event| {
                    seen.insert((event.item_type.clone(), event.item["id"].to_string()))
                })
                .map(parse)
                .collect();
            let _ = match kind {
                MEventType::SET => ctx.batch_set_dyn(&rows),
                MEventType::DEL => ctx.batch_del_dyn(&rows),
            };
        }
    }
}

#[derive(Clone, Debug)]
enum Kind {
    All(&'static str),
    DocsOfDir(String),
    DocsByIds(Vec<String>),
    DirsOfTeam(String),
    TiesFrom(String),
    ArcsTo(String),
}

impl Kind {
    fn entity_type(&self) -> &'static str {
        match self {
            Self::All(t) => t,
            Self::DocsOfDir(_) | Self::DocsByIds(_) => "VrDoc",
            Self::DirsOfTeam(_) => "VrDir",
            Self::TiesFrom(_) => "VrTie",
            Self::ArcsTo(_) => "VrArc",
        }
    }

    /// Whether the answer is about row `id` of `world`, and its reader may
    /// have it.
    fn shows(&self, world: &World, id: &str, who: &str, grants: &Grants) -> bool {
        let t = self.entity_type();
        let Some(row) = world.stores[t].get(id) else {
            return false;
        };
        match self {
            Self::All(_) => world.may_read(t, id, who, grants),
            Self::DocsOfDir(dir) => {
                row["dirId"] == dir.as_str() && world.may_read(t, id, who, grants)
            }
            Self::DocsByIds(ids) => {
                ids.iter().any(|it| it == id) && world.may_read(t, id, who, grants)
            }
            Self::DirsOfTeam(team) => {
                row["teamId"] == team.as_str() && world.may_read(t, id, who, grants)
            }
            Self::TiesFrom(doc) => {
                row["fromId"] == doc.as_str() && world.may_see_edge(t, id, who, grants)
            }
            Self::ArcsTo(doc) => {
                row["toId"] == doc.as_str() && world.may_see_edge(t, id, who, grants)
            }
        }
    }

    fn random(rng: &mut Rng, islands: &[&str]) -> Self {
        let island = islands[rng.below(islands.len())];
        let id = |p: &str, n: usize| format!("{island}{p}{n}");
        match rng.below(14) {
            0 => Self::All("VrOrg"),
            1 => Self::All("VrTeam"),
            2 => Self::All("VrDir"),
            3 | 4 => Self::All("VrDoc"),
            5 => Self::All("VrNote"),
            6 => Self::All("VrPin"),
            7 => Self::All("VrTie"),
            8 => Self::DocsOfDir(id("d", rng.below(DIRS))),
            9 => Self::DocsByIds(vec![id("x", 0), id("x", 1), id("x", rng.below(DOCS))]),
            10 => Self::DirsOfTeam(id("t", rng.below(TEAMS))),
            11 | 12 => Self::TiesFrom(id("x", rng.below(2))),
            _ => Self::ArcsTo(id("x", rng.below(2))),
        }
    }

    fn open(&self, context: &ReportContext) -> FilteredCellMap {
        match self {
            Self::All("VrOrg") => context.query_map_untyped(GetAllVrOrgs {}),
            Self::All("VrTeam") => context.query_map_untyped(GetAllVrTeams {}),
            Self::All("VrDir") => context.query_map_untyped(GetAllVrDirs {}),
            Self::All("VrDoc") => context.query_map_untyped(GetAllVrDocs {}),
            Self::All("VrNote") => context.query_map_untyped(GetAllVrNotes {}),
            Self::All("VrPin") => context.query_map_untyped(GetAllVrPins {}),
            Self::All(_) => context.query_map_untyped(GetAllVrTies {}),
            Self::DocsOfDir(dir) => context.query_map_untyped(GetVrDocsByQuery(VrDocQuery {
                dir_id: Some(IdFilter::Eq(dir.as_str().into())),
                ..VrDocQuery::default()
            })),
            Self::DocsByIds(ids) => context.query_map_untyped(GetVrDocsByIds {
                ids: ids.iter().map(|id| id.as_str().into()).collect(),
            }),
            Self::DirsOfTeam(team) => context.query_map_untyped(GetVrDirsByQuery(VrDirQuery {
                team_id: Some(IdFilter::Eq(team.as_str().into())),
                ..VrDirQuery::default()
            })),
            Self::TiesFrom(doc) => {
                let ties = context
                    .edges::<VrTie>()
                    .watch_from(&doc.as_str().into())
                    .expect("watch");
                ties.map_values(|_, tie: &Arc<VrTie>| -> Arc<dyn AnyItem> { tie.clone() })
                    .materialize()
            }
            Self::ArcsTo(doc) => {
                let arcs = context
                    .edges::<VrArc>()
                    .watch_to(&doc.as_str().into())
                    .expect("watch");
                arcs.map_values(|_, arc: &Arc<VrArc>| -> Arc<dyn AnyItem> { arc.clone() })
                    .materialize()
            }
        }
    }
}

fn random_grants(rng: &mut Rng, islands: &[&str]) -> Grants {
    let mut grants = Grants::new();
    if rng.below(5) == 0 {
        return grants;
    }
    for island in islands {
        for n in 0..ORGS {
            if rng.below(3) == 0 {
                grants.insert(("VrOrg", format!("{island}o{n}")));
            }
        }
        for n in 0..TEAMS {
            if rng.below(3) == 0 {
                grants.insert(("VrTeam", format!("{island}t{n}")));
            }
        }
        if rng.below(2) == 0 {
            grants.insert(("VrOrg", format!("{island}so")));
        }
    }
    grants
}

fn name(rng: &mut Rng, n: u64) -> String {
    if rng.below(4) == 0 {
        KEEPER.to_owned()
    } else {
        format!("r{n}")
    }
}

struct Answer {
    kind: Kind,
    tap: Tap,
    held: BTreeMap<String, String>,
}

// ---------------------------------------------------------------- strict

struct Reader {
    who: String,
    grants: Grants,
    context: ReportContext,
    answers: Vec<Answer>,
    count: Option<myko::hyphae::Cell<Arc<VrDocCount>, myko::hyphae::CellImmutable>>,
}

static UPSERTS: AtomicU64 = AtomicU64::new(0);
static DELETES: AtomicU64 = AtomicU64::new(0);
static HELD: AtomicU64 = AtomicU64::new(0);
static EXPORTED: AtomicU64 = AtomicU64::new(0);

fn strict_check(
    ctx: &MykoServerContext,
    readers: &mut [Reader],
    rng: &mut Rng,
) -> Result<(), String> {
    let world = World::read(ctx, "");
    for reader in readers.iter_mut() {
        let (who, grants) = (reader.who.clone(), reader.grants.clone());
        for answer in &mut reader.answers {
            let t = answer.kind.entity_type();
            let frames = answer.tap.taken();
            let mut sent = BTreeSet::new();
            for frame in &frames {
                match frame {
                    Frame::Upsert(id, content) => {
                        let newest = world.stores[t]
                            .get(id)
                            .is_some_and(|row| row.to_string() == *content);
                        if !newest || !answer.kind.shows(&world, id, &who, &grants) {
                            return Err(format!(
                                "{who} {:?}: got {content}, in {frames:?}",
                                answer.kind
                            ));
                        }
                        UPSERTS.fetch_add(1, Ordering::Relaxed);
                        if !sent.insert(id.clone()) {
                            return Err(format!(
                                "{who} {:?}: {id} twice in {frames:?}",
                                answer.kind
                            ));
                        }
                        if answer.held.insert(id.clone(), content.clone()).as_ref() == Some(content)
                        {
                            return Err(format!(
                                "{who} {:?}: {id} again with the same content",
                                answer.kind
                            ));
                        }
                    }
                    Frame::Delete(id) => {
                        DELETES.fetch_add(1, Ordering::Relaxed);
                        if answer.held.remove(id).is_none() {
                            return Err(format!(
                                "{who} {:?}: delete of {id}, never sent",
                                answer.kind
                            ));
                        }
                    }
                }
            }
            let expected: BTreeMap<String, String> = world.stores[t]
                .iter()
                .filter(|(id, _)| answer.kind.shows(&world, id, &who, &grants))
                .map(|(id, row)| (id.clone(), row.to_string()))
                .collect();
            HELD.fetch_add(expected.len() as u64, Ordering::Relaxed);
            if answer.held != expected {
                return Err(format!(
                    "{who} {:?}: holds {:?}, should hold {expected:?}",
                    answer.kind, answer.held
                ));
            }
        }
        let docs: BTreeSet<String> = world.stores["VrDoc"]
            .keys()
            .filter(|id| world.may_read("VrDoc", id, &who, &grants))
            .cloned()
            .collect();
        if let Some(count) = &reader.count
            && count.get().count != docs.len()
        {
            return Err(format!(
                "{who} counts {} docs of {}",
                count.get().count,
                docs.len()
            ));
        }
        let read: BTreeSet<String> = ctx
            .query_snapshot(GetAllVrDocs {}, reader.context.req.clone())
            .iter()
            .map(|row| row.id.0.to_string())
            .collect();
        if read != docs {
            return Err(format!("{who} reads docs {read:?}, not {docs:?}"));
        }
        let notes: BTreeSet<String> = world.stores["VrNote"]
            .keys()
            .filter(|id| world.may_read("VrNote", id, &who, &grants))
            .cloned()
            .collect();
        let read: BTreeSet<String> = ctx
            .query_snapshot(GetAllVrNotes {}, reader.context.req.clone())
            .iter()
            .map(|row| row.id.0.to_string())
            .collect();
        if read != notes {
            return Err(format!("{who} reads notes {read:?}, not {notes:?}"));
        }
        // A one-hop graph read.
        let from = format!("x{}", rng.below(2));
        let ties: BTreeSet<String> = reader
            .context
            .edges::<VrTie>()
            .from(&from.as_str().into())
            .map_err(|e| format!("{e}"))?
            .iter()
            .map(|tie| tie.id.0.to_string())
            .collect();
        let expected: BTreeSet<String> = world.stores["VrTie"]
            .iter()
            .filter(|(id, row)| {
                row["fromId"] == from.as_str() && world.may_see_edge("VrTie", id, &who, &grants)
            })
            .map(|(id, _)| id.clone())
            .collect();
        if ties != expected {
            return Err(format!(
                "{who} reads ties from {from} {ties:?}, not {expected:?}"
            ));
        }
        // An export gives all of a tree or nothing.
        let root = format!("t{}", rng.below(TEAMS));
        if let Ok(rows) = myko::report::export_tree::export_tree_checked(
            "VrTeam",
            &root,
            &ctx.registry,
            &reader.context.req.read_access(),
            &[],
        ) {
            for row in rows {
                EXPORTED.fetch_add(1, Ordering::Relaxed);
                let t: &'static str = PROTECTED
                    .iter()
                    .copied()
                    .find(|t| *t == &*row.entity_type)
                    .ok_or("exported an unknown type")?;
                let id = row.data["id"].as_str().unwrap_or_default();
                if !world.may_read(t, id, &who, &grants) {
                    return Err(format!("{who} exported {t} {id} under {root}"));
                }
            }
        }
    }
    Ok(())
}

fn strict_history(seed: u64) -> Result<(), String> {
    let mut rng = Rng(seed);
    let mut text = 0;
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    for _ in 0..rng.below(30) {
        write(&ctx, 1, &[change(&mut rng, "", &mut text)]);
    }
    Domain::root().flush();
    let mut next = 0_u64;
    let mut reader = |rng: &mut Rng, ctx: &MykoServerContext| {
        next += 1;
        let who = name(rng, next);
        let grants = random_grants(rng, &[""]);
        let context = context(ctx, &who, &grants);
        Reader {
            who,
            grants,
            context,
            answers: Vec::new(),
            count: None,
        }
    };
    let mut readers: Vec<Reader> = (0..3).map(|_| reader(&mut rng, &ctx)).collect();
    for step in 0..14 {
        for slot in 0..readers.len() {
            // A reader goes, and another comes with other grants.
            if rng.below(10) == 0 {
                readers[slot] = reader(&mut rng, &ctx);
            }
            let it = &mut readers[slot];
            if !it.answers.is_empty() && rng.below(6) == 0 {
                let gone = rng.below(it.answers.len());
                it.answers.swap_remove(gone);
            }
            if rng.below(2) == 0 {
                let kind = Kind::random(&mut rng, &[""]);
                let tap = Tap::new(kind.open(&it.context));
                it.answers.push(Answer {
                    kind,
                    tap,
                    held: BTreeMap::new(),
                });
            }
            if it.count.is_none() && rng.below(4) == 0 {
                it.count = Some(it.context.report(CountAllVrDocs {}));
            }
        }
        let events: Vec<_> = (0..=rng.below(6))
            .map(|_| change(&mut rng, "", &mut text))
            .collect();
        Domain::root().flush();
        strict_check(&ctx, &mut readers, &mut rng)
            .map_err(|e| format!("before step {step}: {e}"))?;
        let way = rng.below(3);
        write(&ctx, way, &events);
        Domain::root().flush();
        strict_check(&ctx, &mut readers, &mut rng)
            .map_err(|e| format!("step {step}, way {way}, {events:?}: {e}"))?;
    }
    Ok(())
}

#[test]
fn strict_histories() {
    let _alone = alone();
    let histories = number("ROW_MODEL_HISTORIES", 300);
    let start = number("ROW_MODEL_SEED", 7_000_000);
    let mut faults = Vec::new();
    for seed in start..start + histories {
        if let Err(error) = strict_history(seed) {
            faults.push(format!("ROW_MODEL_SEED={seed}: {error}"));
            if faults.len() >= 5 {
                break;
            }
        }
    }
    println!(
        "strict: {histories} histories from seed {start}, {} faults, {} upsert frames, {} delete frames, {} rows held at checks, {} rows exported",
        faults.len(),
        UPSERTS.load(Ordering::Relaxed),
        DELETES.load(Ordering::Relaxed),
        HELD.load(Ordering::Relaxed),
        EXPORTED.load(Ordering::Relaxed),
    );
    for fault in &faults {
        println!("FAULT {fault}");
    }
    assert!(faults.is_empty());
}

// ------------------------------------------------------------ concurrent

/// What one reader got from one answer, to be judged once every state is
/// known.
struct Got {
    who: String,
    grants: Grants,
    kind: Kind,
    frames: Vec<Frame>,
    /// Whether the answer was still open when the writers had ended.
    at_rest: bool,
}

struct Read {
    who: String,
    grants: Grants,
    entity_type: &'static str,
    rows: Vec<(String, String)>,
}

fn steady(island: &str, round: u64) -> MEvent {
    event(
        &VrDoc {
            id: format!("{island}xs").into(),
            dir_id: format!("{island}sd").into(),
            locked: false,
            text: format!("{island}steady{round}"),
        },
        MEventType::SET,
    )
}

/// The threads that open answers and read while the writers write.
const READERS: usize = 2;

fn concurrent_history(seed: u64, counts: &mut BTreeMap<String, u64>) -> Result<(), String> {
    let islands = ["a", "b"];
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    let mut rng = Rng(seed);
    let mut texts = [0_u64, 0_u64];
    for (n, island) in islands.iter().enumerate() {
        ctx.set(&VrOrg {
            id: format!("{island}so").into(),
            text: String::new(),
        })
        .unwrap();
        ctx.set(&VrTeam {
            id: format!("{island}st").into(),
            org_id: format!("{island}so").into(),
            text: String::new(),
        })
        .unwrap();
        ctx.set(&VrDir {
            id: format!("{island}sd").into(),
            team_id: format!("{island}st").into(),
            parent_id: None,
            text: String::new(),
        })
        .unwrap();
        write(&ctx, 1, &[steady(island, 0)]);
        for _ in 0..rng.below(30) {
            write(&ctx, 1, &[change(&mut rng, island, &mut texts[n])]);
        }
    }
    Domain::root().flush();
    // With ROW_MODEL_WARMUP=1 a restricted reader of every type came before the
    // race, so every index of places exists and is settled.
    let _warm: Vec<Tap> = if number("ROW_MODEL_WARMUP", 0) == 1 {
        let warm = context(&ctx, "warm", &Grants::from([("VrOrg", "aso".to_owned())]));
        let taps = [
            "VrOrg", "VrTeam", "VrDir", "VrDoc", "VrNote", "VrPin", "VrTie",
        ]
        .into_iter()
        .map(|t| Tap::new(Kind::All(t).open(&warm)))
        .chain([
            Tap::new(Kind::TiesFrom("ax0".into()).open(&warm)),
            Tap::new(Kind::ArcsTo("ax0".into()).open(&warm)),
        ])
        .collect();
        Domain::root().flush();
        taps
    } else {
        Vec::new()
    };
    let done = AtomicBool::new(false);
    // The readers that open no more answers.
    let ended = std::sync::atomic::AtomicUsize::new(0);
    let steps = number("ROW_MODEL_STEPS", 10);
    let (states, gots, reads) = std::thread::scope(|scope| {
        let writers: Vec<_> = islands
            .iter()
            .enumerate()
            .map(|(n, island)| {
                let ctx = ctx.clone();
                let mut rng = Rng(seed.wrapping_mul(31).wrapping_add(n as u64));
                let mut text = texts[n];
                scope.spawn(move || {
                    let mut states = vec![World::read(&ctx, island)];
                    for step in 0..steps {
                        let mut events: Vec<_> = (0..=rng.below(6))
                            .map(|_| change(&mut rng, island, &mut text))
                            .collect();
                        let way = rng.below(3);
                        if way != 1 && events[0].change_type == MEventType::SET {
                            events.push(steady(island, step + 1));
                        }
                        write(&ctx, way, &events);
                        states.push(World::read(&ctx, island));
                    }
                    states
                })
            })
            .collect();
        let readers: Vec<_> = (0..READERS as u64)
            .map(|n| {
                let ctx = ctx.clone();
                let mut rng = Rng(seed.wrapping_mul(131).wrapping_add(n));
                let done = &done;
                let ended = &ended;
                scope.spawn(move || {
                    let mut gots = Vec::new();
                    let mut reads = Vec::new();
                    let mut round = 0_u64;
                    let mut open: Vec<(String, Grants, Kind, Tap)> = Vec::new();
                    loop {
                        let ending = done.load(Ordering::SeqCst);
                        round += 1;
                        let who = if rng.below(4) == 0 {
                            KEEPER.to_owned()
                        } else {
                            format!("r{n}-{round}")
                        };
                        let grants = random_grants(&mut rng, &islands);
                        let reader = context(&ctx, &who, &grants);
                        for _ in 0..=rng.below(3) {
                            let kind = Kind::random(&mut rng, &islands);
                            let tap = Tap::new(kind.open(&reader));
                            open.push((who.clone(), grants.clone(), kind, tap));
                        }
                        let docs = ctx.query_snapshot(GetAllVrDocs {}, reader.req.clone());
                        reads.push(Read {
                            who: who.clone(),
                            grants: grants.clone(),
                            entity_type: "VrDoc",
                            rows: docs
                                .iter()
                                .map(|row| (row.id.0.to_string(), row.to_value().to_string()))
                                .collect(),
                        });
                        let notes = ctx.query_snapshot(GetAllVrNotes {}, reader.req.clone());
                        reads.push(Read {
                            who: who.clone(),
                            grants: grants.clone(),
                            entity_type: "VrNote",
                            rows: notes
                                .iter()
                                .map(|row| (row.id.0.to_string(), row.to_value().to_string()))
                                .collect(),
                        });
                        if ending {
                            break;
                        }
                        // Some answers stay for a while, some go at once.
                        while open.len() > 4 || (!open.is_empty() && rng.below(3) == 0) {
                            let gone = rng.below(open.len());
                            let (who, grants, kind, tap) = open.swap_remove(gone);
                            gots.push(Got {
                                who,
                                grants,
                                kind,
                                frames: tap.taken(),
                                at_rest: false,
                            });
                        }
                        std::thread::yield_now();
                    }
                    // The writers have ended. No reader flushes while another
                    // still opens an answer, for the reason given at `alone`
                    // (measured here: 17 answers wrong at rest in 28,000
                    // histories on new servers without this wait, and none
                    // with it, on the same seeds).
                    ended.fetch_add(1, Ordering::SeqCst);
                    while ended.load(Ordering::SeqCst) < READERS {
                        std::thread::yield_now();
                    }
                    Domain::root().flush();
                    for (who, grants, kind, tap) in open {
                        gots.push(Got {
                            who,
                            grants,
                            kind,
                            frames: tap.taken(),
                            at_rest: true,
                        });
                    }
                    (gots, reads)
                })
            })
            .collect();
        let states: Vec<Vec<World>> = writers
            .into_iter()
            .map(|w| w.join().expect("writer"))
            .collect();
        done.store(true, Ordering::SeqCst);
        let mut gots = Vec::new();
        let mut reads = Vec::new();
        for reader in readers {
            let (g, r) = reader.join().expect("reader");
            gots.extend(g);
            reads.extend(r);
        }
        (states, gots, reads)
    });
    let island_of = |id: &str| usize::from(id.starts_with('b'));
    // The first noted state in which row `id` has `content`, if the reader
    // may have it from the answer in one such state.
    let legit = |kind: Option<&Kind>,
                 t: &'static str,
                 id: &str,
                 content: &str,
                 who: &str,
                 grants: &Grants| {
        let mut first = None;
        let mut readable = false;
        for (n, state) in states[island_of(id)].iter().enumerate() {
            if state.stores[t]
                .get(id)
                .is_some_and(|row| row.to_string() == content)
            {
                first.get_or_insert(n);
                readable |= match kind {
                    Some(kind) => kind.shows(state, id, who, grants),
                    None => state.may_read(t, id, who, grants),
                };
            }
        }
        readable.then_some(first).flatten()
    };
    let mut bump = |what: &str| *counts.entry(what.to_owned()).or_default() += 1;
    let mut first_fault = None;
    let mut fault = |what: &str, detail: String, bump: &mut dyn FnMut(&str)| {
        bump(what);
        match &mut first_fault {
            None => first_fault = Some(format!("{what}: {detail}")),
            Some(all) => all.push_str(&format!(" || {what}: {detail}")),
        }
    };
    for got in &gots {
        let t = got.kind.entity_type();
        let mut held = BTreeMap::<String, (String, usize)>::new();
        bump("answers");
        for frame in &got.frames {
            bump("frames");
            match frame {
                Frame::Upsert(id, content) => {
                    let Some(at) = legit(Some(&got.kind), t, id, content, &got.who, &got.grants)
                    else {
                        let trail: Vec<String> = states[island_of(id)]
                            .iter()
                            .enumerate()
                            .map(|(n, state)| {
                                format!(
                                    "{n}:{}:{:?}",
                                    state.stores[t].get(id).map_or("-".to_owned(), |row| {
                                        if row.to_string() == *content {
                                            "SAME".to_owned()
                                        } else {
                                            row["text"].to_string()
                                        }
                                    }),
                                    state.securables(t, id)
                                )
                            })
                            .collect();
                        fault(
                            "hidden content in a frame",
                            format!(
                                "{} grants {:?} {:?} {content} in {:?}; states {trail:?}",
                                got.who, got.grants, got.kind, got.frames
                            ),
                            &mut bump,
                        );
                        held.insert(id.clone(), (content.clone(), usize::MAX));
                        continue;
                    };
                    if let Some((before, was)) = held.get(id) {
                        if before == content {
                            fault(
                                "same content twice",
                                format!(
                                    "{} {:?} {content} at_rest={} in {:?}",
                                    got.who, got.kind, got.at_rest, got.frames
                                ),
                                &mut bump,
                            );
                        } else if *was > at {
                            fault(
                                "older content after newer",
                                format!("{} {:?} {content}", got.who, got.kind),
                                &mut bump,
                            );
                        }
                    }
                    held.insert(id.clone(), (content.clone(), at));
                }
                Frame::Delete(id) => {
                    if held.remove(id).is_none() {
                        fault(
                            "delete of a row never sent",
                            format!(
                                "{} {:?} {id} at_rest={} in {:?}",
                                got.who, got.kind, got.at_rest, got.frames
                            ),
                            &mut bump,
                        );
                    }
                }
            }
        }
        if got.at_rest {
            bump("answers at rest");
            let mut expected = BTreeMap::new();
            for island in &states {
                let last = island.last().expect("state");
                for (id, row) in &last.stores[t] {
                    if got.kind.shows(last, id, &got.who, &got.grants) {
                        expected.insert(id.clone(), row.to_string());
                    }
                }
            }
            let held: BTreeMap<String, String> = held
                .into_iter()
                .map(|(id, (content, _))| (id, content))
                .collect();
            if held != expected {
                let mut trails = Vec::new();
                for id in held.keys().chain(expected.keys()) {
                    if held.get(id) == expected.get(id) {
                        continue;
                    }
                    let trail: Vec<String> = states[island_of(id)]
                        .iter()
                        .enumerate()
                        .map(|(n, state)| {
                            format!(
                                "{n}:{}:{:?}",
                                state.stores[t]
                                    .get(id)
                                    .map_or("-".to_owned(), ToString::to_string),
                                state.securables(t, id)
                            )
                        })
                        .collect();
                    trails.push(format!("{id} => {trail:?}"));
                }
                fault(
                    "wrong at rest",
                    format!(
                        "{} grants {:?} {:?} holds {held:?}, should hold {expected:?}; frames {:?}; trails {trails:?}",
                        got.who, got.grants, got.kind, got.frames
                    ),
                    &mut bump,
                );
            }
        }
    }
    for read in &reads {
        bump("one-shot reads");
        for (id, content) in &read.rows {
            if legit(None, read.entity_type, id, content, &read.who, &read.grants).is_none() {
                fault(
                    "hidden content in a one-shot read",
                    format!("{} {content}", read.who),
                    &mut bump,
                );
            }
        }
        if read.entity_type == "VrDoc" {
            for island in islands {
                if read.grants.contains(&("VrOrg", format!("{island}so")))
                    && !read.rows.iter().any(|(id, _)| *id == format!("{island}xs"))
                {
                    fault(
                        "one-shot read without the steady doc",
                        read.who.clone(),
                        &mut bump,
                    );
                }
            }
        }
    }
    first_fault.map_or(Ok(()), Err)
}

#[test]
fn concurrent_histories() {
    let _alone = alone();
    let histories = number("ROW_MODEL_HISTORIES", 300);
    let start = number("ROW_MODEL_SEED", 8_000_000);
    let mut counts = BTreeMap::new();
    let mut faults = Vec::new();
    for seed in start..start + histories {
        if let Err(error) = concurrent_history(seed, &mut counts) {
            if faults.len() < 5 {
                faults.push(format!("ROW_MODEL_SEED={seed}: {error}"));
            }
        }
    }
    println!("concurrent: {histories} histories from seed {start}, counts {counts:?}");
    for fault in &faults {
        println!("FAULT {fault}");
    }
    assert!(faults.is_empty());
}
