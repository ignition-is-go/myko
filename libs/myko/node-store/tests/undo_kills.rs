//! A node is killed while a person writes over shared rows and rooms and takes
//! that back, many times over. After each start a command is there with all of
//! its rows or with none, or the node says that it was interrupted and it can
//! be undone. An undo is never there in part.
//!
//! The writes run inside [`Operation::run`], as every command of a server
//! does. That is where the store learns that a command is open. Code that
//! writes on a bare context has no such place, and a crash can cut it unsaid.
//!
//! `MYKO_NODE_STORE_UNDO_KILLS` sets how many times it is killed.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

#[path = "common/mod.rs"]
mod support;
#[path = "common/workshop.rs"]
mod workshop;

use std::{
    io::{BufRead as _, BufReader},
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use myko::{item::AnyItem, prelude::EventPublishing as _, server::Operation};
use support::user;
use workshop::*;

const CHILD_ENV: &str = "MYKO_NODE_STORE_UNDO_KILL_CHILD";
const KILLS_ENV: &str = "MYKO_NODE_STORE_UNDO_KILLS";
const PER_KIND: u64 = 5;

/// What command `n` writes: shared rows, and rows of two rooms.
fn written(n: u64) -> Vec<Arc<dyn AnyItem>> {
    let mut rows: Vec<Arc<dyn AnyItem>> = Vec::new();
    for i in 0..PER_KIND {
        let id = format!("{n}-{i}");
        rows.push(Arc::new(QKind {
            id: id.as_str().into(),
            n,
        }));
        for room in ["a", "b"] {
            rows.push(Arc::new(QBox {
                id: format!("{room}{id}").as_str().into(),
                room_id: room.into(),
                n,
            }));
        }
    }
    rows
}

/// How many rows of command `n` the node has.
fn found(world: &World, n: u64) -> usize {
    let snap = world.snap();
    let key = |row: &Arc<dyn AnyItem>| (row.entity_type().to_owned(), row.id().to_string());
    let has = |row: &&Arc<dyn AnyItem>| snap.contains_key(&key(row));
    written(n).iter().filter(has).count()
}

/// The node process. It returns at once in the test run itself.
#[test]
#[ignore = "runs as the node process of the kill test"]
fn child() {
    let Some(folder) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let world = World::on(Path::new(&folder));
    for room in ["a", "b"] {
        let row = QRoom {
            id: room.into(),
            n: 0,
        };
        world.set("carol", room, "", row).unwrap();
    }
    println!("READY");
    for n in 0..u64::MAX {
        let ((), _unstored) = Operation::run(|| {
            let command = user::command(world.ctx(), "alice", &format!("make{n}"));
            command.emit_set_any_batch(written(n)).unwrap();
        });
        println!("MADE {n}");
        world
            .undo("alice", &format!("undo{n}"), &[&format!("make{n}")])
            .unwrap();
        println!("UNDONE {n}");
    }
}

#[test]
fn a_kill_leaves_no_part_of_a_command_unsaid_and_no_part_of_an_undo() {
    let kills: u64 = std::env::var(KILLS_ENV).map_or(4, |kills| kills.parse().unwrap());
    let mut moment = u64::from(std::process::id()) | 1;
    let (mut whole, mut interrupted) = (0, 0);
    for kill in 0..kills {
        let folder = support::folder(&format!("undo-kill-{kill}"));
        // The shell turns core files off before it becomes the node.
        let mut child = Command::new("sh")
            .args(["-c", r#"ulimit -c 0; exec "$0" "$@""#])
            .arg(std::env::current_exe().unwrap())
            .args(["child", "--exact", "--ignored", "--nocapture"])
            .env(CHILD_ENV, &folder)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.by_ref().any(|line| line.unwrap().contains("READY")));
        moment ^= moment << 13;
        moment ^= moment >> 7;
        moment ^= moment << 17;
        std::thread::sleep(Duration::from_micros(500 + moment % 200_000));
        child.kill().unwrap();
        child.wait().unwrap();
        let said: Vec<_> = lines.map_while(Result::ok).collect();
        let last = |what: &str| {
            let numbers = said.iter().filter_map(|line| line.strip_prefix(what));
            numbers.filter_map(|n| n.parse::<u64>().ok()).max()
        };
        let next = last("UNDONE ").map_or(0, |n| n + 1);

        let mut world = World::on(&folder);
        for n in 0..next {
            assert_eq!(found(&world, n), 0, "kill {kill}: undo {n} was answered");
        }
        let there = found(&world, next);
        if there == 0 || there == written(next).len() {
            whole += 1;
        } else {
            let make = format!("make{next}");
            let named = world.ctx().interrupted_commands();
            assert!(
                named.iter().any(|command| *command.transaction_id == *make),
                "kill {kill}: {there} rows of command {next} are there and nothing says so"
            );
            interrupted += 1;
        }
        if there > 0 {
            let make = format!("make{next}");
            world.undo("alice", "after", &[&make]).unwrap();
            assert_eq!(found(&world, next), 0);
        }
        world.restart().unwrap();
        assert_eq!(found(&world, next), 0);
    }
    println!("{kills} kills: {whole} whole, {interrupted} interrupted and named");
}
