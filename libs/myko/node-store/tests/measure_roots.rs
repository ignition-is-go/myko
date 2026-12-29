//! By hand: what writes cost under roots, with no network.
//!
//! `MEASURE_FOLDER` names the data folder, and `MEASURE` what is done there:
//! `fill`, `single`, `rate`, `move`, `found`, `again`, `start` or `disk`. Each prints lines
//! that begin with `M`. Nothing is asserted but that each write is stored.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::as_conversions,
    clippy::unchecked_time_subtraction
)]

use std::{
    io::Write as _,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use myko::{
    server::MykoServerContext,
    wire::{MEvent, MEventType},
};
use myko_node_store::{NodeStore, Status};
use myko_permissions as _;
use myko_server::{DurableStore as _, MykoServer};

mod project {
    use myko::prelude::*;

    #[myko_item(shared(root))]
    pub struct MeasProject {
        pub name: String,
    }
}
mod scene {
    use super::project::{MeasProject, MeasProjectId};
    use myko::prelude::*;

    #[myko_item(shared(below = project_id))]
    pub struct MeasScene {
        #[belongs_to(MeasProject)]
        pub project_id: MeasProjectId,
        pub name: String,
    }
}
mod node {
    use super::scene::{MeasScene, MeasSceneId};
    use myko::prelude::*;

    #[myko_item(shared(below = scene_id))]
    pub struct MeasNode {
        #[belongs_to(MeasScene)]
        pub scene_id: MeasSceneId,
        pub name: String,
    }
}
mod part {
    use super::node::{MeasNode, MeasNodeId};
    use myko::prelude::*;

    #[myko_item(shared(below = node_id))]
    pub struct MeasPart {
        #[belongs_to(MeasNode)]
        pub node_id: MeasNodeId,
        pub name: String,
    }
}
mod plain {
    use myko::prelude::*;

    #[myko_item(local)]
    pub struct MeasPlain {
        pub name: String,
    }
}
use node::MeasNode;
use part::MeasPart;
use plain::MeasPlain;
use project::MeasProject;
use scene::MeasScene;

fn project(id: &str) -> MeasProject {
    MeasProject {
        id: id.into(),
        name: "a project".into(),
    }
}
fn scene(project: &str) -> MeasScene {
    MeasScene {
        id: format!("s-{project}").as_str().into(),
        project_id: project.into(),
        name: "a scene".into(),
    }
}
fn node(project: &str) -> MeasNode {
    MeasNode {
        id: format!("n-{project}").as_str().into(),
        scene_id: format!("s-{project}").as_str().into(),
        name: "a node".into(),
    }
}
fn part(id: &str, project: &str, name: &str) -> MeasPart {
    MeasPart {
        id: id.into(),
        node_id: format!("n-{project}").as_str().into(),
        name: name.into(),
    }
}
fn plain(id: &str, name: &str) -> MeasPlain {
    MeasPlain {
        id: id.into(),
        name: name.into(),
    }
}

fn number(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(default)
}

struct Site {
    store: Arc<NodeStore>,
    server: MykoServer,
    ctx: MykoServerContext,
}

fn open() -> (Site, Duration) {
    let folder = PathBuf::from(std::env::var("MEASURE_FOLDER").unwrap());
    let began = Instant::now();
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    server.establish_relations();
    let took = began.elapsed();
    let ctx = server.ctx();
    (Site { store, server, ctx }, took)
}

impl Site {
    /// Runs `work` as one operation, and gives how long it took until the
    /// disk had it.
    fn one(&self, work: impl FnOnce(&MykoServerContext)) -> Duration {
        let began = Instant::now();
        let ((), unstored) = self.ctx.operate(|| work(&self.ctx));
        let (told, answer) = std::sync::mpsc::channel();
        unstored.when_stored(move |stored| {
            told.send(stored.is_ok()).ok();
        });
        assert!(answer.recv().unwrap(), "not stored");
        began.elapsed()
    }

    /// Runs `work` `times` times, each one operation, and says what it cost.
    fn many(&self, name: &str, times: usize, work: impl Fn(&MykoServerContext, usize)) {
        let before = self.store.status();
        let mut took: Vec<_> = (0..times).map(|at| self.one(|ctx| work(ctx, at))).collect();
        said(name, &mut took, &before, &self.store.status());
    }

    /// Hands `rows` to the store past the server, and waits for the disk.
    fn bulk(&self, name: &str, rows: Vec<MEvent>) {
        let (count, before) = (rows.len(), self.store.status());
        let began = Instant::now();
        for row in rows {
            self.store.persister().persist(row).unwrap();
        }
        let called = began.elapsed();
        self.store.flush().unwrap();
        let stored = began.elapsed();
        let after = self.store.status();
        println!(
            "M {name}: rows {count}, handed over in {:.1} us each, stored at {:.0} rows a second, \
             commits {}, writing {:.1} us a row, waiting for the disk {:.0} ms in all",
            called.as_secs_f64() * 1e6 / count as f64,
            count as f64 / stored.as_secs_f64(),
            after.commits - before.commits,
            (after.writing - before.writing).as_secs_f64() * 1e6 / count as f64,
            (after.committing - before.committing).as_secs_f64() * 1e3,
        );
    }
}

fn said(name: &str, took: &mut [Duration], before: &Status, after: &Status) {
    took.sort_unstable();
    let at = |part: f64| took[((took.len() - 1) as f64 * part) as usize].as_secs_f64() * 1e6;
    let count = took.len() as f64;
    println!(
        "M {name}: n {}, p50 {:.0} us, p95 {:.0} us, max {:.0} us, entries {:.1} each, commits \
         {:.2} each, writing {:.0} us each, waiting for the disk {:.0} us each",
        took.len(),
        at(0.5),
        at(0.95),
        at(1.0),
        (after.entries - before.entries) as f64 / count,
        (after.commits - before.commits) as f64 / count,
        (after.writing - before.writing).as_secs_f64() * 1e6 / count,
        (after.committing - before.committing).as_secs_f64() * 1e6 / count,
    );
}

fn set<T: myko::item::Eventable + myko::item::AnyItem>(row: &T) -> MEvent {
    MEvent::from_item(row, MEventType::SET, "h")
}

/// Projects with a scene and a node each, parts below each node, one large
/// project, and as many plain rows as there are parts.
fn fill(site: &Site) {
    let (projects, each, large) = (
        number("MEASURE_PROJECTS", 200),
        number("MEASURE_EACH", 100),
        number("MEASURE_LARGE", 100_000),
    );
    let names: Vec<String> = (0..projects).map(|at| format!("p{at}")).collect();
    let began = Instant::now();
    site.bulk(
        "new projects in one flush",
        names.iter().map(|name| set(&project(name))).collect(),
    );
    println!(
        "M new projects: {:.0} us each",
        began.elapsed().as_secs_f64() * 1e6 / projects as f64
    );
    let mut above = Vec::new();
    for name in names.iter().map(String::as_str).chain(["big"]) {
        if name == "big" {
            above.push(set(&project(name)));
        }
        above.push(set(&scene(name)));
        above.push(set(&node(name)));
    }
    site.bulk("scenes and nodes", above);
    let parts = |project: &str, count: usize| -> Vec<MEvent> {
        (0..count)
            .map(|at| set(&part(&format!("{project}-{at}"), project, "filled")))
            .collect()
    };
    site.bulk(
        "parts below the projects",
        names.iter().flat_map(|name| parts(name, each)).collect(),
    );
    site.bulk("parts below the large project", parts("big", large));
    let count = projects * each + large;
    site.bulk(
        "plain rows",
        (0..count)
            .map(|at| set(&plain(&format!("l{at}"), "filled")))
            .collect(),
    );
}

fn single(site: &Site) {
    let (times, projects) = (
        number("MEASURE_TIMES", 300),
        number("MEASURE_PROJECTS", 200),
    );
    let run = number("MEASURE_RUN", 0);
    let of = |at: usize| format!("p{}", at % projects);
    let other = |at: usize| format!("p{}", (at + 1) % projects);
    let id = |kind: &str, at: usize| format!("{kind}{run}-{at}");
    site.many("a plain row", times, |ctx, at| {
        ctx.set(&plain(&id("one-l", at), "one")).unwrap();
    });
    site.many("a row three below a project", times, |ctx, at| {
        ctx.set(&part(&id("one-d", at), &of(at), "one")).unwrap();
    });
    site.many("a row three below the large project", times, |ctx, at| {
        ctx.set(&part(&id("one-b", at), "big", "one")).unwrap();
    });
    site.many("the same row written again", times, |ctx, at| {
        ctx.set(&part(&id("one-d", at), &of(at), "again")).unwrap();
    });
    site.many("two plain rows", times, |ctx, at| {
        ctx.set(&plain(&id("two-la", at), "one")).unwrap();
        ctx.set(&plain(&id("two-lb", at), "one")).unwrap();
    });
    site.many("two rows below one project", times, |ctx, at| {
        ctx.set(&part(&id("two-a", at), &of(at), "one")).unwrap();
        ctx.set(&part(&id("two-b", at), &of(at), "one")).unwrap();
    });
    site.many("two rows below two projects", times, |ctx, at| {
        ctx.set(&part(&id("two-c", at), &of(at), "one")).unwrap();
        ctx.set(&part(&id("two-d", at), &other(at), "one")).unwrap();
    });
    site.many("a row below a project and a plain row", times, |ctx, at| {
        ctx.set(&part(&id("two-e", at), &of(at), "one")).unwrap();
        ctx.set(&plain(&id("two-f", at), "one")).unwrap();
    });
    site.many("rows below eight projects", times, |ctx, at| {
        for step in 0..8 {
            let below = format!("p{}", (at + step) % projects);
            ctx.set(&part(&id(&format!("eight-{step}-"), at), &below, "one"))
                .unwrap();
        }
    });
    site.many("a new project", times, |ctx, at| {
        ctx.set(&project(&id("new-p", at))).unwrap();
    });
}

/// The memory that the process holds, in KiB.
fn held() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find(|line| line.starts_with("VmRSS:"));
    line.and_then(|line| line.split_whitespace().nth(1)?.parse().ok())
        .unwrap_or(0)
}

/// What one more write of a row that is there costs in memory: every row is
/// written `MEASURE_TIMES` times.
fn again(site: &Site) {
    let (rows, times) = (number("MEASURE_ROWS", 2_000), number("MEASURE_TIMES", 50));
    let run = number("MEASURE_RUN", 0);
    for below in [false, true, false, true] {
        let before = held();
        for time in 0..times {
            let name = format!("again {time}");
            let events = (0..rows).map(|at| {
                if below {
                    set(&part(&format!("again{run}-d{at}"), "p0", &name))
                } else {
                    set(&plain(&format!("again{run}-l{at}"), &name))
                }
            });
            for event in events {
                site.store.persister().persist(event).unwrap();
            }
            site.store.flush().unwrap();
        }
        let after = held();
        println!(
            "M {} writes of {rows} rows {}: {:.0} bytes of memory a write",
            rows * times,
            if below {
                "three below a project"
            } else {
                "that are plain"
            },
            (after as f64 - before as f64) * 1024.0 / (rows * times) as f64
        );
    }
}

fn rate(site: &Site) {
    let (count, projects) = (
        number("MEASURE_ROWS", 20_000),
        number("MEASURE_PROJECTS", 200),
    );
    let run = number("MEASURE_RUN", 0);
    let plains = (0..count).map(|at| set(&plain(&format!("rate{run}-l{at}"), "rate")));
    site.bulk("rate of plain rows", plains.collect());
    let deep = (0..count).map(|at| {
        let below = format!("p{}", at % projects);
        set(&part(&format!("rate{run}-d{at}"), &below, "rate"))
    });
    site.bulk("rate of rows three below 200 projects", deep.collect());
    let large = (0..count).map(|at| set(&part(&format!("rate{run}-b{at}"), "big", "rate")));
    site.bulk(
        "rate of rows three below the large project",
        large.collect(),
    );
}

/// What a move of rows from one root to another writes: each row is removed
/// under the one and written under the other, in one operation.
fn moves(site: &Site) {
    let run = number("MEASURE_RUN", 0);
    for count in [10, 1_000, 10_000] {
        let id = |at: usize| format!("mv{run}-{count}-{at}");
        let rows: Vec<MEvent> = (0..count)
            .map(|at| set(&part(&id(at), "p0", "to move")))
            .collect();
        site.bulk("rows to move", rows);
        site.server.ctx().settle();
        let before = site.store.status();
        let took = site.one(|ctx| {
            for at in 0..count {
                ctx.del(&part(&id(at), "p0", "to move")).unwrap();
                ctx.set(&part(&format!("{}-there", id(at)), "p1", "moved"))
                    .unwrap();
            }
        });
        let after = site.store.status();
        println!(
            "M {count} rows removed under one project and written under another, one operation: \
             {:.1} ms, {:.1} us a row, entries {}, commits {}, writing {:.1} ms, waiting for the \
             disk {:.1} ms",
            took.as_secs_f64() * 1e3,
            took.as_secs_f64() * 1e6 / count as f64,
            after.entries - before.entries,
            after.commits - before.commits,
            (after.writing - before.writing).as_secs_f64() * 1e3,
            (after.committing - before.committing).as_secs_f64() * 1e3,
        );
        let before = site.store.status();
        let took = site.one(|ctx| {
            for at in 0..count {
                ctx.del(&plain(&format!("l{}", count + at), "filled"))
                    .unwrap();
                ctx.set(&plain(&format!("mvl{run}-{count}-{at}"), "moved"))
                    .unwrap();
            }
        });
        let after = site.store.status();
        println!(
            "M {count} plain rows removed and as many written, one operation: {:.1} ms, {:.1} us \
             a row, entries {}, commits {}",
            took.as_secs_f64() * 1e3,
            took.as_secs_f64() * 1e6 / count as f64,
            after.entries - before.entries,
            after.commits - before.commits,
        );
    }
}

/// What the disk takes for one small write that is made durable.
fn disk() {
    let folder = PathBuf::from(std::env::var("MEASURE_FOLDER").unwrap());
    std::fs::create_dir_all(&folder).unwrap();
    let mut file = std::fs::File::create(folder.join("disk-probe")).unwrap();
    let mut took: Vec<Duration> = (0..300)
        .map(|_| {
            let began = Instant::now();
            file.write_all(&[7; 4096]).unwrap();
            file.sync_data().unwrap();
            began.elapsed()
        })
        .collect();
    took.sort_unstable();
    println!(
        "M one durable write of 4 KiB: p50 {:.0} us, p95 {:.0} us",
        took[150].as_secs_f64() * 1e6,
        took[285].as_secs_f64() * 1e6
    );
    std::fs::remove_file(folder.join("disk-probe")).unwrap();
}

#[test]
#[ignore = "by hand"]
fn measure() {
    let what = std::env::var("MEASURE").unwrap();
    if what == "disk" {
        return disk();
    }
    let (site, opened) = open();
    let rows: usize = site
        .ctx
        .registry
        .entity_types()
        .iter()
        .map(|ty| site.ctx.registry.get_or_create(ty).snapshot().len())
        .sum();
    println!(
        "M start: {:.0} ms until the rows are loaded, {rows} rows, {} entries",
        opened.as_secs_f64() * 1e3,
        site.store.status().entries
    );
    match what.as_str() {
        "fill" => fill(&site),
        "single" => single(&site),
        "rate" => rate(&site),
        "move" => moves(&site),
        "found" => {
            let run = number("MEASURE_RUN", 0);
            site.many("a new project", number("MEASURE_TIMES", 300), |ctx, at| {
                ctx.set(&project(&format!("found{run}-{at}"))).unwrap();
            });
        }
        "again" => again(&site),
        "start" => {}
        other => panic!("unknown MEASURE {other}"),
    }
    let Site { store, server, ctx } = site;
    drop((ctx, server));
    store.close().unwrap();
}
