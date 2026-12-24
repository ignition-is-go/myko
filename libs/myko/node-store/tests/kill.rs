//! A server on a data folder is killed while it writes, many times over, and
//! every write it reported is there after each restart.
//!
//! The server is a child process of this test binary. It reports a write
//! only after `flush` returns. The test kills it with SIGKILL at a random
//! moment, starts it again on the same folder, and compares the rows it
//! loads with the writes it reported.
//!
//! `MYKO_NODE_STORE_KILL_ROUNDS` sets how many times it is killed.
//!
//! A kill leaves the operating system running, so bytes written and not yet
//! flushed to the disk survive it. This test therefore shows that a write is
//! never reported before it is written whole and in order. It does not show
//! that a reported write survives a power cut.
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
    collections::BTreeMap,
    io::{BufRead as _, BufReader, Write as _},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use common::note::{StoreNote, StoreNoteId};
use myko_journal::Journal as _;
use myko_journal_redb::{Options, RedbJournal};
use myko_node_store::NodeStore;
use myko_server::MykoServer;

const CHILD_ENV: &str = "MYKO_NODE_STORE_KILL_CHILD";
const ROUNDS_ENV: &str = "MYKO_NODE_STORE_KILL_ROUNDS";
const ROWS: u64 = 40;
const STARTUP: Duration = Duration::from_secs(120);

/// What the server does at step `step`. It depends on the step alone, so the
/// test can work out the rows after any step.
enum Op {
    Set { row: u64, value: u64 },
    Del { row: u64 },
}

const fn op(step: u64) -> Op {
    if step % 13 == 7 {
        // The step before, again. After a SET this changes nothing.
        Op::Set {
            row: (step - 1) % ROWS,
            value: step - 1,
        }
    } else if step % 11 == 5 {
        Op::Del { row: step % ROWS }
    } else {
        Op::Set {
            row: step % ROWS,
            value: step,
        }
    }
}

type Rows = BTreeMap<u64, u64>;

fn apply(rows: &mut Rows, step: u64) {
    match op(step) {
        Op::Set { row, value } => {
            rows.insert(row, value);
        }
        Op::Del { row } => {
            rows.remove(&row);
        }
    }
}

fn note(row: u64, value: u64) -> StoreNote {
    StoreNote {
        id: format!("row-{row}").as_str().into(),
        title: format!("title {}", value % 3),
        body: "body".into(),
        rank: i64::try_from(value).unwrap(),
    }
}

/// The server process. It returns at once in the test run itself.
#[test]
#[ignore = "runs as the server process of the kill test"]
fn child() {
    let Some(folder) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let ctx = server.ctx();

    let loaded: Vec<String> = (0..ROWS)
        .filter_map(|row| {
            let id = StoreNoteId::from(Arc::<str>::from(format!("row-{row}")));
            let held = ctx.entity_snapshot::<StoreNote>(&id)?;
            let value = u64::try_from(held.rank).unwrap();
            assert_eq!(*held, note(row, value), "a row came back changed");
            Some(format!("{row}={value}"))
        })
        .collect();
    println!("STATE {} {}", store.node_id(), loaded.join(","));

    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let Some(first) = line.trim().strip_prefix("GO ") else {
        store.close().unwrap();
        println!("CLOSED");
        return;
    };
    let mut step: u64 = first.parse().unwrap();
    loop {
        // Groups of one to five writes, so a kill lands inside a group too.
        for _ in 0..=step % 5 {
            match op(step) {
                Op::Set { row, value } => ctx.set(&note(row, value)).unwrap(),
                Op::Del { row } => ctx.del(&note(row, 0)).unwrap(),
            }
            step += 1;
        }
        store.flush().unwrap();
        println!("ACK {}", step - 1);
    }
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: flume::Receiver<String>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(folder: &Path) -> Server {
    // The shell turns core files off before it becomes the server.
    let mut child = Command::new("sh")
        .args(["-c", r#"ulimit -c 0; exec "$0" "$@""#])
        .arg(std::env::current_exe().unwrap())
        .args([
            "child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (found, lines) = flume::unbounded();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if found.send(line).is_err() {
                break;
            }
        }
    });
    Server {
        stdin: child.stdin.take().unwrap(),
        child,
        lines,
    }
}

/// The node id and rows a server reports once it has loaded.
fn loaded(server: &Server) -> (String, Rows) {
    let deadline = Instant::now() + STARTUP;
    loop {
        let line = server
            .lines
            .recv_deadline(deadline)
            .expect("the server did not load in time");
        // libtest prints `test child ... ` with no newline before this.
        let Some((_, state)) = line.split_once("STATE ") else {
            continue;
        };
        let (node, rows) = state.split_once(' ').unwrap();
        let rows = rows
            .split(',')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (row, value) = pair.split_once('=').unwrap();
                (row.parse().unwrap(), value.parse().unwrap())
            })
            .collect();
        return (node.to_owned(), rows);
    }
}

/// A small generator of the kill moments. Its seed is printed, so a run can
/// be read back.
struct Moments(u64);

impl Moments {
    const fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn every_reported_write_survives_a_kill() {
    let rounds: u64 =
        std::env::var(ROUNDS_ENV).map_or(3, |rounds| rounds.parse().expect("a number of rounds"));
    let folder = common::folder("kill");
    let seed = u64::from(std::process::id()) << 20 | 1;
    let mut moments = Moments(seed);

    // `rows` is what the folder must hold after step `reported`.
    let mut rows = Rows::new();
    let mut reported: u64 = 0;
    let mut node: Option<String> = None;
    let (mut during_start, mut while_writing, mut past_report) = (0_u64, 0_u64, 0_u64);

    for round in 0..=rounds {
        let mut server = spawn(&folder);
        let last = round == rounds;
        if !last && moments.next().is_multiple_of(6) {
            // Killed while it opens the folder, perhaps before the node exists.
            std::thread::sleep(Duration::from_micros(moments.next() % 60_000));
            server.child.kill().unwrap();
            server.child.wait().unwrap();
            during_start += 1;
            continue;
        }

        let (opened_as, held) = loaded(&server);
        assert_eq!(*node.get_or_insert_with(|| opened_as.clone()), opened_as);
        // The folder holds every reported write when its rows are the rows
        // after some step at or past the last one reported.
        let mut step = reported;
        while rows != held {
            step += 1;
            apply(&mut rows, step);
            assert!(
                step - reported <= 1_000_000,
                "round {round}: the rows after the kill match no step at or past {reported}. \
                 Loaded: {held:?}"
            );
        }
        past_report += u64::from(step > reported);
        reported = step;
        if round == 0 {
            let refused = NodeStore::open(&folder).err().unwrap().to_string();
            assert!(refused.contains("another process holds"), "{refused}");
        }
        if last {
            writeln!(server.stdin, "QUIT").unwrap();
            let deadline = Instant::now() + STARTUP;
            while !server
                .lines
                .recv_deadline(deadline)
                .unwrap()
                .contains("CLOSED")
            {}
            break;
        }

        writeln!(server.stdin, "GO {}", reported + 1).unwrap();
        std::thread::sleep(Duration::from_micros(500 + moments.next() % 150_000));
        server.child.kill().unwrap();
        server.child.wait().unwrap();
        while_writing += 1;
        while let Ok(line) = server.lines.recv_timeout(Duration::from_secs(5)) {
            if let Some((_, step)) = line.split_once("ACK ") {
                let step: u64 = step.parse().unwrap();
                for step in reported + 1..=step {
                    apply(&mut rows, step);
                }
                reported = step;
            }
        }
    }

    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let [chain] = journal.chains().unwrap()[..] else {
        panic!("the journal holds more than the node's one chain");
    };
    assert!(journal.forks().unwrap().is_empty());
    let entries = journal.top(&chain).unwrap().unwrap().get();
    println!(
        "kill test: seed {seed}, {} kills ({while_writing} while writing, {during_start} while \
         starting), {reported} writes reported, {past_report} restarts held writes past the \
         last report, {entries} entries in the chain, node {}",
        while_writing + during_start,
        node.unwrap()
    );
    drop(journal);
    common::assert_all_stand(&folder);
    std::fs::remove_dir_all(&folder).unwrap();
}
