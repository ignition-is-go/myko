//! A flush behind a backlog keeps the rules that it keeps without one: a short
//! command is whole after a crash, a long one holds up nobody for longer than
//! the setting, and with a setting of 0 nothing waits.
//!
//! The first tests look at each commit of a disk in memory. The last one kills
//! a process that runs on a redb journal.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::print_stdout
)]

mod common;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use common::{
    edited::EditedRow,
    held::{self, Control, LIMIT},
    user::command,
};
use myko::{command::CommandContext, prelude::*, server::MykoServerContext};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};

/// More writes than one commit gathers.
const GROUP: usize = 2048;

const fn options(gap: Duration) -> StoreOptions {
    StoreOptions {
        max_pending: None,
        retry_delay: Duration::from_millis(5),
        flush_limit: Some(LIMIT),
        stall_limit: None,
        raise_logged_every: None,
        gap,
    }
}

fn serve(store: &Arc<NodeStore>) -> (MykoServer, Arc<MykoServerContext>) {
    let started = MykoServer::builder().with_store(store.clone()).build();
    started.load_store().unwrap();
    started.establish_relations();
    let server = Arc::new(started.ctx());
    (started, server)
}

fn set(ctx: &CommandContext, id: &str) {
    let id = id.into();
    ctx.emit_set(&EditedRow { value: 1, id }).unwrap();
}

struct Life {
    store: Arc<NodeStore>,
    control: Arc<Control>,
    path: PathBuf,
    started: MykoServer,
    server: Arc<MykoServerContext>,
    gap: Duration,
    /// Commits before the first command.
    before: usize,
    _release: held::Release,
}

impl Life {
    /// A server whose disk holds its next commit.
    fn held(name: &str, gap: Duration) -> Self {
        let (store, control, path) = held::open(name, options(gap));
        let (started, server) = serve(&store);
        let before = control.ends().len();
        let life = Self {
            store,
            _release: held::Release(Arc::clone(&control)),
            control,
            path,
            started,
            server,
            gap,
            before,
        };
        life.control.set(|disk| disk.hold = true);
        life.run("first", |ctx| set(ctx, "first"));
        life.control.until_holds(1);
        life
    }

    fn release(&self) {
        self.control.set(|disk| disk.hold = false);
    }

    /// Runs `work` as a command of ann, and says how long it ran. Nobody waits
    /// for the answer, as a client that sends its next command.
    fn run(&self, tx: &str, work: impl FnOnce(&CommandContext)) -> Duration {
        run(&self.server, tx, work)
    }

    /// How many records there were after each commit.
    fn ends(&self) -> Vec<usize> {
        self.control.ends()[self.before..].to_vec()
    }

    /// For each commit, the commands that a crash there leaves in parts, and
    /// how many rows of them.
    fn in_parts(&self) -> Vec<Vec<(String, usize)>> {
        let mut found = Vec::new();
        for (number, end) in self.ends().into_iter().enumerate() {
            let of = self.path.file_name().unwrap().to_str().unwrap();
            let name = format!("{of}-cut-{number}");
            let (cut, folder) = held::cut(&self.control, &self.path, end, &name);
            let store = held::open_again(&cut, &folder, options(self.gap));
            let (started, server) = serve(&store);
            let listed = server.interrupted_commands();
            let named = listed
                .iter()
                .map(|one| (one.transaction_id.to_string(), one.rows.len()));
            found.push(named.collect());
            drop((started, server));
            held::close(store, &folder);
        }
        found
    }

    fn close(self) {
        drop((self.started, self.server));
        held::close(self.store, &self.path);
    }
}

fn run(server: &Arc<MykoServerContext>, tx: &str, work: impl FnOnce(&CommandContext)) -> Duration {
    let ctx = command(server, "ann", tx);
    let began = Instant::now();
    let ((), unstored) = server.operate(|| {
        work(&ctx);
        drop(ctx);
    });
    let ran = began.elapsed();
    unstored.when_stored(drop);
    ran
}

fn three(server: &Arc<MykoServerContext>, tx: &str) -> Duration {
    run(server, tx, |ctx| {
        for row in ["a", "b", "c"] {
            set(ctx, &format!("{tx}.{row}"));
        }
    })
}

/// A full group ends in the middle of a command that ran for microseconds, and
/// a place between two commands is one or two writes further.
#[test]
fn a_short_command_is_whole_at_every_commit() {
    let gap = Duration::from_millis(5);
    let life = Life::held("backlog-short", gap);
    let ran: HashMap<_, _> = (0..1500)
        .map(|number| format!("t{number}"))
        .map(|tx| (tx.clone(), three(&life.server, &tx)))
        .collect();
    life.release();
    life.store.flush().unwrap();
    assert!(life.ends().len() > 2, "{:?}", life.ends());
    let mut parts: Vec<_> = life.in_parts().into_iter().flatten().collect();
    parts.retain(|(tx, _)| ran[tx] < gap);
    assert!(parts.is_empty(), "{parts:?}");
    life.close();
}

/// A long command is open all the time, and so no place is free of commands. A
/// group then ends where only the long one is open.
#[test]
fn a_short_command_beside_a_long_one_is_whole_at_every_commit() {
    let gap = Duration::from_millis(100);
    let life = Life::held("backlog-beside", gap);
    let mut ran = HashMap::new();
    let long = life.run("long", |ctx| {
        set(ctx, "long.a");
        std::thread::sleep(gap * 2);
        std::thread::scope(|scope| {
            let beside = scope.spawn(|| {
                for number in 0..1500 {
                    let tx = format!("t{number}");
                    let took = three(&life.server, &tx);
                    ran.insert(tx, took);
                }
            });
            beside.join().unwrap();
        });
        std::thread::sleep(gap * 2);
        set(ctx, "long.b");
    });
    assert!(long > gap);
    life.release();
    life.store.flush().unwrap();
    assert!(life.ends().len() > 2, "{:?}", life.ends());
    let mut parts: Vec<_> = life.in_parts().into_iter().flatten().collect();
    assert!(parts.contains(&("long".to_owned(), 1)), "{parts:?}");
    parts.retain(|(tx, _)| ran.get(tx).is_some_and(|ran| *ran < gap));
    assert!(parts.is_empty(), "{parts:?}");
    life.close();
}

/// Writes have waited for long behind a slow commit when a short command
/// begins. How long they waited says nothing of that command.
#[test]
fn a_command_that_just_began_is_not_cut_because_others_waited() {
    let gap = Duration::from_millis(400);
    let life = Life::held("backlog-began", gap);
    let (go_long, goes_long) = flume::bounded::<()>(1);
    let (go_short, goes_short) = flume::bounded::<()>(1);
    let (began, begins) = flume::bounded::<()>(2);
    std::thread::scope(|scope| {
        let (life, began) = (&life, &began);
        scope.spawn(move || {
            life.run("long", |ctx| {
                set(ctx, "long.a");
                began.send(()).unwrap();
                goes_long.recv().unwrap();
                set(ctx, "long.b");
            })
        });
        begins.recv().unwrap();
        std::thread::sleep(gap * 2);
        scope.spawn(move || {
            life.run("short", |ctx| {
                set(ctx, "short.a");
                began.send(()).unwrap();
                goes_short.recv().unwrap();
                set(ctx, "short.b");
            })
        });
        begins.recv().unwrap();
        let commits = life.ends().len();
        life.release();
        // The held one, and one that goes through the long command.
        let deadline = Instant::now() + LIMIT;
        while life.ends().len() < commits + 2 {
            assert!(Instant::now() < deadline, "nothing was stored");
            std::thread::sleep(Duration::from_millis(1));
        }
        go_short.send(()).unwrap();
        go_long.send(()).unwrap();
    });
    life.store.flush().unwrap();
    let parts: Vec<_> = life.in_parts().into_iter().flatten().collect();
    assert!(parts.contains(&("long".to_owned(), 1)), "{parts:?}");
    assert!(parts.iter().all(|(tx, _)| tx == "long"), "{parts:?}");
    life.close();
}

/// The store took over the first write of a short command, and then stored for
/// longer than the setting. The rest of the command was queued meanwhile.
#[test]
fn a_command_that_ended_during_a_commit_is_not_cut() {
    let gap = Duration::from_millis(50);
    let life = Life::held("backlog-ended", gap);
    three(&life.server, "whole");
    let (go, goes) = flume::bounded::<()>(1);
    let (began, begins) = flume::bounded::<()>(1);
    std::thread::scope(|scope| {
        let life = &life;
        let ran = scope.spawn(move || {
            life.run("short", |ctx| {
                set(ctx, "short.a");
                began.send(()).unwrap();
                goes.recv().unwrap();
                set(ctx, "short.b");
            })
        });
        begins.recv().unwrap();
        // The held commit ends, and the one of `whole` is held.
        life.control.set(|disk| disk.passes = 1);
        life.control.until_holds(2);
        go.send(()).unwrap();
        ran.join().unwrap();
    });
    std::thread::sleep(gap * 2);
    life.release();
    life.store.flush().unwrap();
    let parts: Vec<_> = life.in_parts().into_iter().flatten().collect();
    assert!(parts.is_empty(), "{parts:?}");
    life.close();
}

/// A command whose whole took long ends right after it. A group that is full
/// with the whole takes the end with it.
#[test]
fn a_command_whose_whole_took_long_is_one_commit() {
    let gap = Duration::from_millis(50);
    let life = Life::held("backlog-whole", gap);
    let persister = life.store.persister();
    let ran = life.run("whole", |ctx| {
        persister.begin_whole();
        for number in 0..GROUP + 10 {
            set(ctx, &format!("w{number}"));
        }
        std::thread::sleep(gap * 2);
        persister.end_whole(None).unwrap();
    });
    assert!(ran > gap);
    three(&life.server, "after");
    life.release();
    life.store.flush().unwrap();
    let parts: Vec<_> = life.in_parts().into_iter().flatten().collect();
    assert!(parts.is_empty(), "{parts:?}");
    drop(persister);
    life.close();
}

/// A command that writes for long is behind the backlog, whole. It is stored in
/// steps all the same, and with a setting of 0 each group ends when it is full.
#[test]
fn a_long_command_is_stored_in_steps() {
    for gap in [Duration::from_millis(5), Duration::ZERO] {
        let life = Life::held("backlog-long", gap);
        life.control.forget_largest();
        let many = GROUP * 8;
        let ran = life.run("long", |ctx| {
            for number in 0..many {
                set(ctx, &format!("l{number}"));
            }
        });
        assert!(ran > gap * 4, "{ran:?}");
        life.release();
        life.store.flush().unwrap();
        let largest = life.control.largest();
        if gap.is_zero() {
            // Its writes, and what says that it is in parts.
            assert!(largest <= GROUP + 2, "{largest}");
        } else {
            assert!(largest < many / 2, "{largest} of {many}");
        }
        life.close();
    }
}

#[cfg(unix)]
mod kills {
    use std::{
        io::{BufRead as _, BufReader},
        process::{Command, Stdio},
        sync::Mutex,
    };

    use super::*;
    use crate::common::faults::Draws;

    const FOLDER_ENV: &str = "MYKO_NODE_STORE_BACKLOG_FOLDER";
    const GAP: Duration = Duration::from_millis(5);

    fn count(name: &str, default: u64) -> u64 {
        std::env::var(name).map_or(default, |set| set.parse().unwrap())
    }

    /// The process that is killed. One client sends commands and waits for no
    /// answer, so a place where no command is open follows every command. It
    /// says how long each command ran, and how many writes wait.
    #[test]
    #[ignore = "runs as the process that the other test kills"]
    fn child() {
        let Some(folder) = std::env::var_os(FOLDER_ENV) else {
            return;
        };
        let store = Arc::new(NodeStore::open_with(PathBuf::from(folder), options(GAP)).unwrap());
        let (_started, server) = serve(&store);
        println!("\nready");
        let out = Mutex::new(());
        for number in 0..60_000 {
            let tx = format!("k{number}");
            let ran = three(&server, &tx);
            let _one = out.lock().unwrap();
            println!("e {tx} {} {}", ran.as_micros(), store.status().pending);
        }
    }

    /// `MYKO_NODE_STORE_BACKLOG_KILLS` says how many, from the seed
    /// `MYKO_NODE_STORE_BACKLOG_SEED`.
    #[test]
    fn a_kill_leaves_no_part_of_a_short_command() {
        let kills = count("MYKO_NODE_STORE_BACKLOG_KILLS", 5);
        let draws = Draws::new(count("MYKO_NODE_STORE_BACKLOG_SEED", 0xb4c));
        let mut cut_short = Vec::new();
        let mut behind = 0;
        for round in 0..kills {
            let folder = common::folder(&format!("backlog-kill-{round}"));
            let mut child = Command::new("sh")
                .args(["-c", r#"ulimit -c 0; ulimit -f 4194304; exec "$0" "$@""#])
                .arg(std::env::current_exe().unwrap())
                .args(["kills::child", "--exact", "--ignored", "--nocapture"])
                .env(FOLDER_ENV, &folder)
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let lines = 3000 + draws.below(12_000);
            let mut ran: HashMap<String, u64> = HashMap::new();
            let (mut ready, mut waits) = (false, 0);
            for line in BufReader::new(child.stdout.take().unwrap()).lines() {
                let Ok(line) = line else { break };
                ready |= line == "ready";
                let words: Vec<&str> = line.split(' ').collect();
                if let ["e", tx, micros, pending] = words[..]
                    && let (Ok(micros), Ok(pending)) = (micros.parse(), pending.parse())
                {
                    ran.insert(tx.to_owned(), micros);
                    waits = pending;
                }
                if u64::try_from(ran.len()).unwrap() == lines {
                    child.kill().unwrap();
                }
            }
            child.kill().ok();
            child.wait().unwrap();
            assert!(ready, "the process did not start");
            behind += u64::from(waits > u64::try_from(GROUP).unwrap());
            let store = Arc::new(NodeStore::open_with(&folder, options(GAP)).unwrap());
            let (started, server) = serve(&store);
            for command in server.interrupted_commands() {
                // One that had not said how long it ran was running at the kill.
                if let Some(micros) = ran.get(&*command.transaction_id)
                    && u128::from(*micros) < GAP.as_micros()
                {
                    cut_short.push((round, command.transaction_id, command.rows.len(), *micros));
                }
            }
            drop((started, server));
            store.close().unwrap();
            drop(store);
            std::fs::remove_dir_all(&folder).unwrap();
        }
        println!("{kills} kills, {behind} of them behind more than {GROUP} writes");
        assert!(behind * 2 >= kills, "{behind} of {kills} had a backlog");
        assert!(
            cut_short.is_empty(),
            "in parts (round, transaction, rows, microseconds): {cut_short:?}"
        );
    }
}
