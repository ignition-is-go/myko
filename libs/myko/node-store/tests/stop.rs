//! A server that stops closes its store, with no help from the application:
//! every command a client was answered Ok for is there after a restart.
//!
//! The server is a child process of this test binary. It runs as an
//! application's `main` does, leaves by `process::exit`, and never names its
//! store. The test loads it with clients and sends it the signal.
//!
//! `MYKO_NODE_STORE_STOP_ROUNDS` sets how many times it is stopped.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::exit,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

mod common;

use std::{
    collections::{BTreeMap, VecDeque},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use common::{
    held::{self, Release, open_again},
    note::{StoreNote, StoreNoteId},
    put::PutNote,
};
use myko::{
    client::{ConnectionStatus, MykoClient},
    entities::framework_reports::GetPersistHealth,
    hyphae::Gettable as _,
    request::RequestContext,
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;

const FOLDER_ENV: &str = "MYKO_NODE_STORE_STOP_FOLDER";
const ADDRESS_ENV: &str = "MYKO_NODE_STORE_STOP_ADDRESS";
const ROUNDS_ENV: &str = "MYKO_NODE_STORE_STOP_ROUNDS";
const LIMIT: Duration = Duration::from_secs(120);
const CLIENTS: u64 = 4;
/// Commands each client keeps unanswered, so many writes wait at once.
const IN_FLIGHT: usize = 200;
/// How long the clients write before the stop, in milliseconds. The server
/// answers commands many times faster than the store signs entries, so the
/// close has seconds of writes to finish. More so in an unoptimized build.
const WINDOW: u64 = if cfg!(debug_assertions) { 20 } else { 150 };

/// The server process. It returns at once in the test run itself.
#[test]
#[ignore = "runs as the server process of the stop test"]
fn child() {
    let Some(folder) = std::env::var_os(FOLDER_ENV) else {
        return;
    };
    let address: SocketAddr = std::env::var(ADDRESS_ENV).unwrap().parse().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = MykoServer::builder()
        .with_bind_addr(address)
        .with_store(Arc::new(NodeStore::open(folder).unwrap()))
        .build();
    let ended = runtime.block_on(server.run());
    // No destructor runs from here on.
    std::process::exit(i32::from(ended.is_err()));
}

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(folder: &Path, address: SocketAddr) -> Kill {
    let child = Kill(
        Command::new("sh")
            .args(["-c", r#"ulimit -c 0; ulimit -f 4194304; exec "$0" "$@""#])
            .arg(std::env::current_exe().unwrap())
            .args(["child", "--exact", "--ignored", "--nocapture"])
            .env(FOLDER_ENV, folder)
            .env(ADDRESS_ENV, address.to_string())
            .env("MYKO_NODE_STORE_FLUSH_TIMEOUT_SECS", "0")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + LIMIT;
    while TcpStream::connect(address).is_err() {
        assert!(Instant::now() < deadline, "the server did not listen");
        std::thread::sleep(Duration::from_millis(10));
    }
    child
}

fn connected(client: &MykoClient) -> bool {
    matches!(
        client.connection_status_sync(),
        ConnectionStatus::Connected(_)
    )
}

/// Sends commands until the server is gone, and returns the title of every
/// row whose command was answered Ok, the newest for each row.
fn load(address: SocketAddr, round: u64, client: u64) -> (BTreeMap<String, String>, u64) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _entered = runtime.enter();
    let connection = MykoClient::new_with_auto_reconnect(false);
    connection.set_address(Some(format!("ws://{address}/myko")));
    let deadline = Instant::now() + LIMIT;
    while !connected(&connection) {
        assert!(Instant::now() < deadline, "a client did not connect");
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut ok = BTreeMap::new();
    let mut answered = 0;
    let mut waiting = VecDeque::new();
    let mut number: u64 = 0;
    loop {
        // Rows of its own, each written many times over.
        let id = format!("{client}-{}", number % 300);
        let title = format!("round {round} write {number}");
        let command = PutNote {
            id: id.clone(),
            title: title.clone(),
        };
        number += 1;
        waiting.push_back((connection.send_command::<_, ()>(&command), id, title));
        while waiting.len() >= IN_FLIGHT {
            let (answer, id, title) = waiting.pop_front().unwrap();
            let answer = loop {
                if let Some(answer) = answer.get() {
                    break Some(answer);
                }
                if !connected(&connection) {
                    break answer.get();
                }
                std::thread::sleep(Duration::from_micros(200));
            };
            match answer {
                Some(Ok(())) => {
                    ok.insert(id, title);
                    answered += 1;
                }
                // The store was closed, or the server is gone.
                Some(Err(_)) => {}
                None => {
                    for (answer, id, title) in waiting {
                        if answer.get() == Some(Ok(())) {
                            ok.insert(id, title);
                            answered += 1;
                        }
                    }
                    return (ok, answered);
                }
            }
        }
    }
}

/// The number at the end of a title.
fn number(title: &str) -> (u64, u64) {
    let words: Vec<_> = title.split(' ').collect();
    let [_, round, _, write] = words.as_slice() else {
        panic!("not a title of this test: {title}");
    };
    (round.parse().unwrap(), write.parse().unwrap())
}

#[test]
fn every_command_answered_ok_before_a_stop_is_there_after_it() {
    let rounds: u64 = std::env::var(ROUNDS_ENV).map_or(2, |rounds| rounds.parse().unwrap());
    let folder = common::folder("stop");
    let mut ok: BTreeMap<String, String> = BTreeMap::new();
    let mut answered = 0;
    for round in 0..rounds {
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut server = spawn(&folder, address);
        let clients: Vec<_> = (0..CLIENTS)
            .map(|client| std::thread::spawn(move || load(address, round, client)))
            .collect();
        std::thread::sleep(Duration::from_millis(WINDOW + round * 13 % 50));
        let signal = if round % 2 == 0 { "-TERM" } else { "-INT" };
        let sent = Command::new("kill")
            .args([signal, &server.0.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        let asked = Instant::now();
        let ended = loop {
            if let Some(ended) = server.0.try_wait().unwrap() {
                break ended;
            }
            assert!(asked.elapsed() < LIMIT, "round {round}: it did not stop");
            std::thread::sleep(Duration::from_millis(5));
        };
        let took = asked.elapsed();
        assert!(ended.success(), "round {round}: {ended}");
        let mut in_round = 0;
        for client in clients {
            let (rows, count) = client.join().unwrap();
            ok.extend(rows);
            in_round += count;
        }
        assert!(in_round > 0, "round {round}: nothing was answered");
        answered += in_round;

        let store = Arc::new(NodeStore::open(&folder).unwrap());
        let reader = MykoServer::builder().with_store(store.clone()).build();
        reader.load_store().unwrap();
        let mut lost = Vec::new();
        for (id, title) in &ok {
            let row = reader
                .ctx()
                .entity_snapshot::<StoreNote>(&StoreNoteId::from(Arc::<str>::from(id.as_str())));
            // A later write of the row can have landed unanswered.
            if row.is_none_or(|row| number(&row.title) < number(title)) {
                lost.push(id);
            }
        }
        println!(
            "round {round}: {signal}, stopped in {took:?}, {in_round} commands answered Ok, {} \
             of {} rows lost",
            lost.len(),
            ok.len()
        );
        assert!(lost.is_empty(), "round {round}: {lost:?}");
        drop(reader);
        store.close().unwrap();
    }
    println!("stop test: {rounds} stops, {answered} commands answered Ok, 0 lost");
    std::fs::remove_dir_all(&folder).unwrap();
}

/// An application that drops the serving future, as `select!` with its own
/// signal does, gets the same close. This one meets a disk that hangs.
#[test]
fn a_server_whose_future_is_dropped_closes_its_store_and_logs_what_is_not_stored() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_millis(300)),
        ..StoreOptions::default()
    };
    let (store, control, path) = held::open("stop-late", options);
    let _release = Release(Arc::clone(&control));
    let server = MykoServer::builder()
        .with_bind_addr(([127, 0, 0, 1], 0).into())
        .with_store(store.clone())
        .build();
    let ((), lines) = common::logged(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let serving = server.run();
            tokio::pin!(serving);
            // Long enough to listen.
            let early = tokio::time::timeout(Duration::from_millis(500), &mut serving).await;
            assert!(early.is_err(), "the server ended: {early:?}");
            store.flush().unwrap();
            control.set(|disk| disk.hold = true);
            for id in ["n1", "n2"] {
                server.ctx().set(&row(id)).unwrap();
            }
        });
    });
    let reported = lines
        .iter()
        .filter(|line| line.contains("ERROR") && line.contains("2 accepted write(s) are not on"))
        .count();
    assert_eq!(reported, 1, "{lines:#?}");
    assert!(store.close().is_err(), "the server did not close the store");
    drop(server);
    drop(store);
    std::fs::remove_dir_all(&path).unwrap();
}

fn row(id: &str) -> StoreNote {
    StoreNote {
        id: id.into(),
        title: "title".into(),
        body: String::new(),
        rank: 1,
    }
}

/// While the disk fails, the server answers Ok and shows the rows, its health
/// report says what is wrong, and a restart after the disk is back finds
/// them.
#[test]
fn rows_written_while_the_disk_fails_are_there_after_it_recovers_and_the_health_says_so() {
    let options = StoreOptions {
        retry_delay: Duration::from_millis(20),
        ..StoreOptions::default()
    };
    let (store, control, path) = held::open("health", options);
    let _release = Release(Arc::clone(&control));
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let request = Arc::new(RequestContext::internal(
        "health".into(),
        server.host_id,
        "test",
    ));
    let health = server.ctx().report(GetPersistHealth {}, request);
    let until = |what: &str, healthy: bool| {
        let deadline = Instant::now() + LIMIT;
        loop {
            let now = health.get();
            if now.healthy == healthy {
                return now;
            }
            assert!(Instant::now() < deadline, "{what}: {now:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    until("before", true);
    control.set(|disk| disk.fail = true);
    server.ctx().set(&row("first")).unwrap();
    control.until_failures(2);
    server.ctx().set(&row("during")).unwrap();
    let failing = until("while the disk fails", false);
    let error = failing.last_error.clone().unwrap();
    assert!(error.contains("refused the commit"), "{error}");
    assert_eq!(
        server.ctx().persist_health().queued.load(Ordering::SeqCst),
        2
    );
    control.set(|disk| disk.fail = false);
    let recovered = until("after the disk is back", true);
    assert_eq!(recovered.last_error, None);
    store.flush().unwrap();
    drop(server);
    store.close().unwrap();
    drop(store);

    let store = open_again(&control, &path, options);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    for id in ["first", "during"] {
        let held = server
            .ctx()
            .entity_snapshot::<StoreNote>(&StoreNoteId::from(Arc::<str>::from(id)));
        assert_eq!(held.as_deref(), Some(&row(id)));
    }
    drop(server);
    held::close(store, &path);
}
