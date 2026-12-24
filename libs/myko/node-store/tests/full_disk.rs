//! A store on a real journal file whose writes the operating system refuses
//! for a while, as a full disk does.
//!
//! The store runs in a child process whose files may not grow past a limit.
//! The test raises the limit once the store has failed, and asks the store
//! for nothing.
#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

mod common;

use std::{
    io::{BufRead as _, BufReader},
    process::{Child, Command, Stdio},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use common::{held::spawn, note::StoreNote};
use myko::{prelude::*, wire::MEvent};
use myko_node_store::{NodeStore, RETRY_DELAY_ENV};
use myko_server::DurableStore as _;

const CHILD_ENV: &str = "MYKO_NODE_STORE_FULL_CHILD";
const LIMIT: Duration = Duration::from_secs(60);
/// What the child's files may grow to at first, then, and at the very most.
const SMALL: u64 = 6 << 20;
const LARGE: u64 = 128 << 20;
const MOST: u64 = 256 << 20;

fn note(id: &str) -> MEvent {
    let row = StoreNote {
        id: id.into(),
        title: id.into(),
        body: "x".repeat(20_000),
        rank: 1,
    };
    MEvent::set_from_value(
        StoreNote::entity_name_static(),
        serde_json::to_value(row).unwrap(),
        "test",
    )
}

#[test]
#[ignore = "runs as the process whose disk is full"]
fn child() {
    let Some(folder) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let started = Instant::now();
    let store = NodeStore::open(folder).unwrap();
    let persister = store.persister();
    let mut accepted = 0;
    let failure = loop {
        assert!(accepted < 5000, "the disk never filled");
        if persister.persist(note(&format!("n{accepted}"))).is_ok() {
            accepted += 1;
        }
        // The status does not wait for the disk, so this waits for the writes.
        let failure = loop {
            let status = store.status();
            if status.failure.is_some() || status.pending < 100 {
                break status.failure;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        if let Some(failure) = failure {
            break failure;
        }
    };
    println!("\nFULL {failure}");
    // The health is read from memory, so nothing wakes the store here.
    let health = persister.health();
    while health.consecutive_errors.load(Ordering::SeqCst) > 0 {
        assert!(started.elapsed() < LIMIT, "the store did not recover");
        std::thread::sleep(Duration::from_millis(10));
    }
    persister.persist(note(&format!("n{accepted}"))).unwrap();
    store.close().unwrap();
    println!("\nCLOSED {}", accepted + 1);
}

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_store_whose_disk_was_full_goes_on_by_itself_and_loses_no_write() {
    let folder = common::folder("full-disk");
    // A write past the limit returns an error once its signal is ignored.
    let mut child = Kill(
        Command::new("sh")
            .args([
                "-c",
                r#"ulimit -c 0; trap '' XFSZ; exec prlimit "$0" "$@""#,
                &format!("--fsize={SMALL}:{MOST}"),
            ])
            .arg(std::env::current_exe().unwrap())
            .args(["child", "--exact", "--ignored", "--nocapture"])
            .env(CHILD_ENV, &folder)
            .env(RETRY_DELAY_ENV, "50")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(child.0.stdout.take().unwrap()).lines();
    let id = child.0.id();
    let run = spawn(move || {
        let mut line_with = |mark: &str| {
            lines
                .by_ref()
                .map(Result::unwrap)
                .find_map(|line| line.strip_prefix(mark).map(str::to_owned))
                .unwrap_or_else(|| panic!("the child ended before {mark}"))
        };
        let failure = line_with("FULL ");
        // Several tries fail first.
        std::thread::sleep(Duration::from_millis(300));
        let raised = Command::new("prlimit")
            .args([format!("--pid={id}"), format!("--fsize={LARGE}:{MOST}")])
            .status()
            .unwrap();
        assert!(raised.success());
        let accepted = line_with("CLOSED ").parse::<usize>().unwrap();
        // The child still prints its result.
        lines.for_each(drop);
        (failure, accepted)
    });
    let (failure, accepted) = run.recv_timeout(LIMIT).expect("the child did not finish");
    println!("{accepted} writes accepted; the disk failed with: {failure}");
    assert!(child.0.wait().unwrap().success());
    let expected: Vec<String> = (0..accepted).map(|number| format!("n{number}")).collect();
    assert_eq!(common::ids_on_disk(&folder), expected);
    std::fs::remove_dir_all(&folder).unwrap();
}
