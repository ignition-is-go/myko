//! Processes that are killed while clients publish removals as events. What
//! belongs to a removed row goes with it: at once, or by the next start, which
//! lists the removal.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead as _, BufReader},
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use common::{
    faults::Draws,
    user::{command, session},
};
use leaf::PkLeaf;
use myko::{
    prelude::*,
    server::{MykoServerContext, WriteAuthority},
    wire::{MEvent, MEventType},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use tree::{PkTree, PkTreeId};
use vine::PkVine;

mod tree {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct PkTree {
        pub n: u64,
    }
}

mod leaf {
    use myko::prelude::*;

    use super::tree::{PkTree, PkTreeId};

    #[myko_item(undoable)]
    pub struct PkLeaf {
        #[belongs_to(PkTree)]
        pub tree_id: PkTreeId,
    }
}

mod vine {
    use myko::{
        graph::{ConcreteEndpoint, Directed, GraphEdge},
        prelude::*,
    };

    use super::tree::{PkTree, PkTreeId};

    #[myko_item(undoable)]
    pub struct PkVine {
        pub from_id: PkTreeId,
        pub to_id: PkTreeId,
    }

    #[myko_edge]
    impl GraphEdge for PkVine {
        type Ends = Directed<ConcreteEndpoint<PkTree>, ConcreteEndpoint<PkTree>>;

        fn ends(&self) -> (PkTreeId, PkTreeId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}

const FOLDER_ENV: &str = "MYKO_NODE_STORE_PUBLISHED_FOLDER";
const WAITS_ENV: &str = "MYKO_NODE_STORE_PUBLISHED_WAITS";
const EACH: usize = 6;

/// No flush looks for a gap, so that many go through a removal.
const OPTIONS: StoreOptions = StoreOptions {
    max_pending: None,
    retry_delay: Duration::from_millis(5),
    flush_limit: Some(Duration::from_secs(120)),
    stall_limit: None,
    raise_logged_every: None,
    gap: Duration::ZERO,
};

fn serve(store: &Arc<NodeStore>) -> (MykoServer, Arc<MykoServerContext>) {
    let started = MykoServer::builder().with_store(store.clone()).build();
    started.load_store().unwrap();
    started.establish_relations();
    let server = Arc::new(started.ctx());
    (started, server)
}

fn plant(server: &Arc<MykoServerContext>, id: &str) -> PkTree {
    let tree = PkTree {
        id: id.into(),
        n: 1,
    };
    let ctx = command(server, "ann", &format!("plant-{id}"));
    let ((), unstored) = server.operate(|| {
        ctx.emit_set(&tree).unwrap();
        for number in 0..EACH {
            let part = format!("{id}.{number}");
            ctx.emit_set(&PkLeaf {
                id: part.as_str().into(),
                tree_id: tree.id.clone(),
            })
            .unwrap();
            ctx.emit_set(&PkVine {
                id: part.as_str().into(),
                from_id: tree.id.clone(),
                to_id: PkTreeId::from("root"),
            })
            .unwrap();
        }
        drop(ctx);
    });
    unstored.when_stored(drop);
    tree
}

/// The process that is killed.
#[test]
#[ignore = "runs as the process that the other test kills"]
fn child() {
    let Some(folder) = std::env::var_os(FOLDER_ENV) else {
        return;
    };
    let waits = std::env::var_os(WAITS_ENV).is_some();
    let store = Arc::new(NodeStore::open_with(PathBuf::from(folder), OPTIONS).unwrap());
    let (_started, server) = serve(&store);
    plant(&server, "root");
    println!("\nready");
    let writer = WriteAuthority::Caller(session("ann"));
    for number in 0..100_000 {
        let tree = plant(&server, &format!("t{number}"));
        let event = MEvent::from_item(&tree, MEventType::DEL, "client");
        let events = server.parse_events(vec![event]);
        server.apply_item_event_batch_as(&writer, events).unwrap();
        println!("r {number} {}", store.status().pending);
        if waits {
            store.flush().unwrap();
        }
    }
}

fn ids(server: &MykoServerContext, ty: &str) -> BTreeSet<String> {
    let rows = server.registry.get(ty).map(|rows| rows.snapshot());
    let ids = rows.into_iter().flatten().map(|(id, _)| id.to_string());
    ids.collect()
}

/// `MYKO_NODE_STORE_PUBLISHED_KILLS` says how many. Every other one is behind a
/// backlog.
#[test]
fn a_kill_leaves_no_part_of_a_removal_that_a_client_published() {
    let number =
        |name: &str, default: u64| std::env::var(name).map_or(default, |set| set.parse().unwrap());
    let kills = number("MYKO_NODE_STORE_PUBLISHED_KILLS", 10);
    let draws = Draws::new(number("MYKO_NODE_STORE_PUBLISHED_SEED", 77));
    let (mut behind, mut cut) = (0, 0);
    for round in 0..kills {
        let folder = common::folder(&format!("published-kill-{round}"));
        let mut child = Command::new("sh");
        if round % 2 == 0 {
            child.env(WAITS_ENV, "1");
        }
        let mut child = child
            .args(["-c", r#"ulimit -c 0; ulimit -f 4194304; exec "$0" "$@""#])
            .arg(std::env::current_exe().unwrap())
            .args(["child", "--exact", "--ignored", "--nocapture"])
            .env(FOLDER_ENV, &folder)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let lines = 1 + draws.below(if round % 2 == 0 { 60 } else { 4_000 });
        let lines = lines + if round % 2 == 0 { 0 } else { 1_000 };
        let (mut ready, mut said, mut waits) = (false, 0, 0);
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let Ok(line) = line else { break };
            ready |= line == "ready";
            let words: Vec<&str> = line.split(' ').collect();
            if let ["r", _, pending] = words[..]
                && let Ok(pending) = pending.parse::<u64>()
            {
                said += 1;
                waits = pending;
            }
            if said == lines {
                child.kill().unwrap();
            }
        }
        child.kill().ok();
        child.wait().unwrap();
        assert!(ready, "the process did not start");
        behind += u64::from(waits > 2048);
        let store = Arc::new(NodeStore::open_with(&folder, OPTIONS).unwrap());
        let (started, server) = serve(&store);
        let listed = server.interrupted_commands();
        let planted: BTreeSet<_> = listed
            .iter()
            .filter_map(|one| one.transaction_id.strip_prefix("plant-"))
            .collect();
        cut += listed
            .iter()
            .filter(|one| &*one.command == "DEL PkTree")
            .count();
        let trees = ids(&server, "PkTree");
        for ty in ["PkLeaf", "PkVine"] {
            let mut of: BTreeMap<String, usize> = BTreeMap::new();
            for id in ids(&server, ty) {
                let tree = id.split('.').next().unwrap().to_owned();
                *of.entry(tree).or_default() += 1;
            }
            for tree in of.keys() {
                assert!(trees.contains(tree), "kill {round}: {ty} of {tree} is left");
            }
            for tree in trees.iter().filter(|tree| !planted.contains(tree.as_str())) {
                let count = of.get(tree).copied().unwrap_or_default();
                assert_eq!(count, EACH, "kill {round}: {ty} of {tree}");
            }
        }
        drop((started, server));
        store.close().unwrap();
        drop(store);
        std::fs::remove_dir_all(&folder).unwrap();
    }
    println!("{kills} kills, {behind} behind a backlog, {cut} removals cut, listed and ended");
    assert!(behind * 3 >= kills, "{behind} of {kills} had a backlog");
    assert!(kills < 100 || cut > 0);
}
