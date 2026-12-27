//! A server that stops closes its store, with no help from the application:
//! every command a client was answered Ok for is there after a restart.
//!
//! The server is a child process of this test binary. It runs as an
//! application's `main` does, leaves by `process::exit`, and never names its
//! store. The test loads it with clients and sends it the signal.
//!
//! `MYKO_NODE_STORE_STOP_ROUNDS` sets how many times it is stopped, and
//! `MYKO_NODE_STORE_STOP_WRITES` after how many answers in each round.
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
    collections::{BTreeMap, BTreeSet, VecDeque},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use common::{
    faults::{self, Faults},
    held::{self, Release, open_again},
    note::{StoreNote, StoreNoteId},
    put::{PutNote, ReadNoteHistory},
};
use myko::{
    client::{ConnectionStatus, MykoClient},
    entities::{
        client::{Client, ClientId},
        framework_reports::GetPersistHealth,
        server::{Server, ServerId},
    },
    hyphae::Gettable as _,
    request::RequestContext,
};
use myko_node_store::{FLUSH_TIMEOUT_ENV, NodeStore, StoreOptions};
use myko_server::MykoServer;

const FOLDER_ENV: &str = "MYKO_NODE_STORE_STOP_FOLDER";
const ROUNDS_ENV: &str = "MYKO_NODE_STORE_STOP_ROUNDS";
const LIMIT: Duration = Duration::from_secs(120);
const CLIENTS: u64 = 4;
/// Commands each client keeps unanswered, so many writes wait at once.
const IN_FLIGHT: usize = 200;
/// The file beside the data folder that says how the child's disk behaves.
/// `hang` hangs it, `hang-reads` hangs its reads alone, and a number is how long each commit takes at least, in
/// milliseconds. With no such file the store runs on the disk as it is.
const DISK: &str = "disk";

/// The file beside the data folder that makes the child's `main` return, so
/// that its runtime is dropped with the connections that are open.
const RETURNS: &str = "returns";

const WRITES_ENV: &str = "MYKO_NODE_STORE_STOP_WRITES";
/// How many commands are answered before the stop. Each client has more under
/// way, so the close has writes to finish.
const WRITES: u64 = if cfg!(debug_assertions) { 600 } else { 20_000 };

/// The server process. It returns at once in the test run itself.
#[test]
#[ignore = "runs as the server process of the stop test"]
fn child() {
    let Some(folder) = std::env::var_os(FOLDER_ENV).map(PathBuf::from) else {
        return;
    };
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing_subscriber::filter::LevelFilter::INFO)
        .with_writer(std::io::stderr)
        .init();
    let returns = folder.with_extension(RETURNS).exists();
    let disk = folder.with_extension(DISK);
    let store = if disk.exists() {
        let faults = Faults::new(0);
        let store = faults::open(&folder, &faults, StoreOptions::from_env().unwrap());
        std::thread::spawn(move || {
            loop {
                let says = std::fs::read_to_string(&disk).unwrap_or_default();
                faults.hang.store(says == "hang", Ordering::SeqCst);
                let reads = says == "hang-reads";
                faults.hang_reads.store(reads, Ordering::SeqCst);
                faults
                    .delay
                    .store(says.parse().unwrap_or(0), Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        store
    } else {
        NodeStore::open(folder).unwrap()
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = MykoServer::builder()
        .with_bind_addr(([127, 0, 0, 1], 0).into())
        .with_store(Arc::new(store))
        .build();
    let ended = runtime.block_on(server.run());
    if let Err(error) = &ended {
        eprintln!("ENDED {error}");
    }
    if returns {
        drop(runtime);
    }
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

/// Starts a server with the limits a server has when nothing sets them.
fn spawn(folder: &Path) -> (Kill, SocketAddr) {
    spawn_with(folder, None)
}

/// As [`spawn`], where a disk that stores nothing is given up after `limit`.
/// The log goes to a file beside the folder, and says where the server listens.
/// The system picks the port, so no other program can take it before.
fn spawn_with(folder: &Path, limit: Option<Duration>) -> (Kill, SocketAddr) {
    const LISTENS: &str = "MykoServer listening on ";
    let log_file = std::fs::File::create(folder.with_extension("log")).unwrap();
    let mut command = Command::new("sh");
    command
        .args(["-c", r#"ulimit -c 0; ulimit -f 4194304; exec "$0" "$@""#])
        .arg(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--ignored", "--nocapture"])
        .env(FOLDER_ENV, folder)
        .env_remove(FLUSH_TIMEOUT_ENV)
        .stdout(Stdio::null())
        .stderr(log_file);
    if let Some(limit) = limit {
        command.env(FLUSH_TIMEOUT_ENV, limit.as_secs().to_string());
    }
    let mut child = Kill(command.spawn().unwrap());
    let deadline = Instant::now() + LIMIT;
    loop {
        let log = log(folder);
        let listens = log.iter().find_map(|line| line.split_once(LISTENS));
        if let Some(address) = listens.and_then(|(_, address)| address.trim().parse().ok()) {
            return (child, address);
        }
        let ended = child.0.try_wait().unwrap();
        assert!(ended.is_none(), "the server ended: {log:#?}");
        assert!(Instant::now() < deadline, "the server did not listen");
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Kill {
    fn signal(&self, signal: &str) {
        let sent = Command::new("kill")
            .args([signal, &self.0.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    fn ended(&mut self) -> ExitStatus {
        let asked = Instant::now();
        loop {
            if let Some(ended) = self.0.try_wait().unwrap() {
                return ended;
            }
            assert!(asked.elapsed() < LIMIT, "the server did not stop");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// What a server's log says so far.
fn log(folder: &Path) -> Vec<String> {
    std::fs::read_to_string(folder.with_extension("log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn lines_with<'a>(log: &'a [String], part: &str) -> Vec<&'a String> {
    log.iter().filter(|line| line.contains(part)).collect()
}

/// Waits for a line of the server's log.
fn until_logged(folder: &Path, part: &str) {
    let deadline = Instant::now() + LIMIT;
    while lines_with(&log(folder), part).is_empty() {
        assert!(Instant::now() < deadline, "never logged: {part}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Clients that load a server until it is gone.
struct Load {
    connected: Arc<AtomicU64>,
    clients: Vec<std::thread::JoinHandle<BTreeSet<String>>>,
    answered: Arc<AtomicU64>,
    enough: Arc<AtomicBool>,
}

impl Load {
    /// Returns once every client is connected. A client tries once, and a
    /// server that was asked to stop takes no connection. The others can bring
    /// about that stop while one of them has not begun.
    fn start(address: SocketAddr, round: u64) -> Self {
        let connected = Arc::new(AtomicU64::new(0));
        let answered = Arc::new(AtomicU64::new(0));
        let enough = Arc::new(AtomicBool::new(false));
        let clients = (0..CLIENTS)
            .map(|client| {
                let (answered, enough) = (Arc::clone(&answered), Arc::clone(&enough));
                let connected = Arc::clone(&connected);
                std::thread::spawn(move || {
                    load(address, round, client, (&connected, &answered), &enough)
                })
            })
            .collect();
        let load = Self {
            connected,
            clients,
            answered,
            enough,
        };
        load.until_connected();
        load
    }

    /// However slow the disk is, as long as there are answers.
    fn until(&self, writes: u64) {
        let (mut last, mut deadline) = (0, Instant::now() + LIMIT);
        loop {
            let answered = self.answered.load(Ordering::SeqCst);
            if answered >= writes {
                return;
            }
            if answered > last {
                (last, deadline) = (answered, Instant::now() + LIMIT);
            }
            assert!(Instant::now() < deadline, "no more answers");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A server that stops lets nobody in, so a stop comes after this.
    fn until_connected(&self) {
        let deadline = Instant::now() + LIMIT;
        while self.connected.load(Ordering::SeqCst) < CLIENTS {
            assert!(Instant::now() < deadline, "a client did not connect");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Hangs the disk. From then on nobody is answered, and the commands that
    /// are under way wait.
    fn hang(&self, disk: &Path) {
        std::fs::write(disk, "hang").unwrap();
        // What was committed before is still answered, and the clients can take
        // long to hear it.
        let deadline = Instant::now() + LIMIT;
        let mut before = self.answered.load(Ordering::SeqCst);
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let after = self.answered.load(Ordering::SeqCst);
            if after == before {
                return;
            }
            assert!(Instant::now() < deadline, "answered while the disk hangs");
            before = after;
        }
    }

    /// The title of every write a client was answered Ok for.
    fn finish(self) -> BTreeSet<String> {
        self.enough.store(true, Ordering::SeqCst);
        self.clients
            .into_iter()
            .flat_map(|client| client.join().unwrap())
            .collect()
    }
}

/// Those of `ok` that no change on the disk has as its title.
fn missing(folder: &Path, ok: &BTreeSet<String>) -> BTreeSet<String> {
    let stored = common::changes_on_disk(folder)
        .into_iter()
        .filter_map(|(_, title)| title)
        .collect();
    ok.difference(&stored).cloned().collect()
}

fn remove(folder: &Path) {
    std::fs::remove_dir_all(folder).unwrap();
    for beside in [DISK, RETURNS, "log"] {
        let _ = std::fs::remove_file(folder.with_extension(beside));
    }
}

fn connected(client: &MykoClient) -> bool {
    matches!(
        client.connection_status_sync(),
        ConnectionStatus::Connected(_)
    )
}

/// Sends commands until the server is gone, and returns the title of every
/// one that was answered Ok. No two have the same title. Once it is `enough`
/// it sends no more, and waits for the answers.
fn load(
    address: SocketAddr,
    round: u64,
    client: u64,
    (connections, answered): (&AtomicU64, &AtomicU64),
    enough: &AtomicBool,
) -> BTreeSet<String> {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _entered = runtime.enter();
    let connection = MykoClient::new_with_auto_reconnect(false);
    connection.set_address(Some(format!("ws://{address}/myko")));
    let deadline = Instant::now() + LIMIT;
    while !connected(&connection) {
        let status = connection.connection_status_sync();
        assert!(
            Instant::now() < deadline,
            "client {client} did not connect: {status:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    connections.fetch_add(1, Ordering::SeqCst);
    let mut ok = BTreeSet::new();
    let mut waiting = VecDeque::new();
    let mut number: u64 = 0;
    loop {
        while waiting.len() < IN_FLIGHT && !enough.load(Ordering::SeqCst) {
            // Rows of its own, each written many times over.
            let title = format!("round {round} client {client} write {number}");
            let command = PutNote {
                id: format!("{client}-{}", number % 300),
                title: title.clone(),
            };
            number += 1;
            waiting.push_back((connection.send_command::<_, ()>(&command), title));
        }
        let Some((answer, title)) = waiting.pop_front() else {
            return ok;
        };
        let answer = loop {
            // The connection first, so an answer that came before its end
            // is not missed.
            let open = connected(&connection);
            let answer = answer.get();
            if answer.is_some() || !open {
                break answer;
            }
            std::thread::sleep(Duration::from_micros(200));
        };
        match answer {
            Some(Ok(())) => {
                ok.insert(title);
                answered.fetch_add(1, Ordering::SeqCst);
            }
            // The store was closed, or the server is gone. What was sent
            // before can still have been answered.
            Some(Err(_)) | None => enough.store(true, Ordering::SeqCst),
        }
    }
}

#[test]
fn every_command_answered_ok_before_a_stop_is_there_after_it() {
    let number = |env: &str, or: u64| std::env::var(env).map_or(or, |set| set.parse().unwrap());
    let (rounds, writes) = (number(ROUNDS_ENV, 2), number(WRITES_ENV, WRITES));
    let folder = common::folder("stop");
    let mut ok = BTreeSet::new();
    for round in 0..rounds {
        // One commit of a busy disk can take longer than the default limit, and
        // the clients end at the first error.
        let (mut server, address) = spawn_with(&folder, Some(LIMIT));
        let load = Load::start(address, round);
        load.until(writes);
        let signal = if round % 2 == 0 { "-TERM" } else { "-INT" };
        server.signal(signal);
        let asked = Instant::now();
        let ended = server.ended();
        let took = asked.elapsed();
        let answered = load.finish();
        assert!(ended.success(), "round {round}: {ended}");
        assert!(!answered.is_empty(), "round {round}: nothing was answered");
        let count = answered.len();
        ok.extend(answered);
        let lost = missing(&folder, &ok);
        let log = log(&folder);
        println!(
            "round {round}: {signal}, stopped in {took:?}, {count} commands answered Ok, {} of \
             {} lost; the log: {:#?}",
            lost.len(),
            ok.len(),
            lines_with(&log, "clos"),
        );
        assert!(lost.is_empty(), "round {round}: {lost:?}");

        // What the disk holds is what a server shows.
        let store = Arc::new(NodeStore::open(&folder).unwrap());
        let reader = MykoServer::builder().with_store(store.clone()).build();
        reader.load_store().unwrap();
        let newest = shown(&reader);
        drop(reader);
        store.close().unwrap();
        drop(store);
        // The last change of each row.
        let final_titles: BTreeMap<_, _> = common::changes_on_disk(&folder).into_iter().collect();
        for (id, title) in final_titles {
            assert_eq!(newest.get(&id), title.as_ref(), "row {id}");
        }
    }
    println!(
        "stop test: {rounds} stops, {} commands answered Ok, 0 lost",
        ok.len()
    );
    remove(&folder);
}

/// The title of every row a server shows.
fn shown(server: &MykoServer) -> BTreeMap<String, String> {
    (0..CLIENTS)
        .flat_map(|client| (0..300).map(move |row| format!("{client}-{row}")))
        .filter_map(|id| {
            let key = StoreNoteId::from(Arc::<str>::from(id.as_str()));
            let row = server.ctx().entity_snapshot::<StoreNote>(&key)?;
            Some((id, row.title.clone()))
        })
        .collect()
}

/// Every limit is the default. Each commit takes 7 seconds, and the stop comes
/// when one has begun and more writes wait for the next. So the close goes on
/// for longer than the 10 seconds after which a disk that stores nothing is
/// given up. A second and a third signal do not cut it short.
#[test]
fn a_stop_takes_longer_than_the_limit_while_the_disk_stores_and_more_signals_change_nothing() {
    let folder = common::folder_in_memory("stop-slow");
    let disk = folder.with_extension(DISK);
    std::fs::write(&disk, "0").unwrap();
    let (mut server, address) = spawn(&folder);
    let load = Load::start(address, 0);
    load.until(500);
    std::fs::write(&disk, "7000").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    // A slow commit answers those that waited for it, and the next one begins.
    load.until(load.answered.load(Ordering::SeqCst) + 1);
    std::thread::sleep(Duration::from_millis(500));
    // It can have the writes of all of them, so others write now.
    let more = Load::start(address, 1);
    // They can take long to connect. So the stop comes when the next commit has
    // just begun, and one more follows it.
    load.until(load.answered.load(Ordering::SeqCst) + 1);
    std::thread::sleep(Duration::from_millis(500));
    server.signal("-TERM");
    let asked = Instant::now();
    until_logged(&folder, "closing the node store");
    server.signal("-TERM");
    until_logged(&folder, "asked again to stop");
    std::thread::sleep(Duration::from_secs(1));
    server.signal("-INT");
    std::thread::sleep(Duration::from_secs(12).saturating_sub(asked.elapsed()));
    assert!(server.0.try_wait().unwrap().is_none(), "it ended early");
    std::fs::write(&disk, "0").unwrap();
    let ended = server.ended();
    let took = asked.elapsed();
    let mut ok = load.finish();
    ok.append(&mut more.finish());
    let log = log(&folder);
    println!("stopped in {took:?}, {} answered Ok: {log:#?}", ok.len());
    assert!(ended.success(), "{ended}");
    assert!(took > Duration::from_secs(10), "too fast to show anything");
    assert_eq!(missing(&folder, &ok), BTreeSet::new());
    assert!(!lines_with(&log, "closing the node store; writes are reaching").is_empty());
    assert_eq!(lines_with(&log, "asked again to stop").len(), 2);
    assert!(lines_with(&log, "are not on the disk").is_empty());
    remove(&folder);
}

/// The disk hangs for good. With the default limits the server gives up, says
/// how many writes are lost, and exits with a failure. No client was answered Ok
/// for one of them.
#[test]
fn a_stop_on_a_disk_that_hangs_gives_up_counts_the_lost_writes_and_fails() {
    let folder = common::folder_in_memory("stop-hangs");
    let disk = folder.with_extension(DISK);
    std::fs::write(&disk, "0").unwrap();
    let (mut server, address) = spawn(&folder);
    let load = Load::start(address, 0);
    load.until(500);
    load.hang(&disk);
    server.signal("-TERM");
    let asked = Instant::now();
    let ended = server.ended();
    let took = asked.elapsed();
    let ok = load.finish();
    let lost = missing(&folder, &ok);
    let log = log(&folder);
    println!(
        "gave up in {took:?}, {} answered Ok, {} of them lost: {log:#?}",
        ok.len(),
        lost.len()
    );
    assert_eq!(ended.code(), Some(1));
    assert!(took > Duration::from_secs(9) && took < Duration::from_secs(20));
    assert_eq!(lost, BTreeSet::new());
    let errors = lines_with(&log, "ERROR");
    let counted: usize = errors
        .iter()
        .find_map(|line| {
            let (before, _) = line.split_once(" accepted write(s) are not on the disk")?;
            before.rsplit(['=', ' ', '"']).next()?.parse().ok()
        })
        .unwrap_or_else(|| panic!("no count: {errors:#?}"));
    // Those whose commands were under way, and the few rows that a server
    // writes itself when it starts and a client connects.
    let most = 4 * IN_FLIGHT + 10;
    assert!((1..=most).contains(&counted), "{counted} counted");
    remove(&folder);
}

/// It hangs for less than the limit, and then works again. The limit leaves the
/// disk time for what it does once it is back.
#[test]
fn a_stop_on_a_disk_that_hangs_and_comes_back_stores_everything() {
    let folder = common::folder_in_memory("stop-back");
    let disk = folder.with_extension(DISK);
    std::fs::write(&disk, "0").unwrap();
    let (mut server, address) = spawn_with(&folder, Some(LIMIT));
    let load = Load::start(address, 0);
    load.until(500);
    load.hang(&disk);
    server.signal("-TERM");
    let asked = Instant::now();
    std::thread::sleep(Duration::from_secs(5));
    assert!(server.0.try_wait().unwrap().is_none(), "it gave up early");
    std::fs::write(&disk, "0").unwrap();
    let ended = server.ended();
    let took = asked.elapsed();
    let ok = load.finish();
    let log = log(&folder);
    println!("stopped in {took:?}, {} answered Ok: {log:#?}", ok.len());
    assert!(ended.success(), "{ended}");
    assert_eq!(missing(&folder, &ok), BTreeSet::new());
    assert!(lines_with(&log, "are not on the disk").is_empty());
    remove(&folder);
}

fn until_stored(store: &NodeStore) {
    let deadline = Instant::now() + LIMIT;
    while store.status().pending > 0 {
        assert!(Instant::now() < deadline, "the writes are not stored");
        std::thread::sleep(Duration::from_millis(1));
    }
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
            // Long enough to listen, also on a machine with much to do.
            let early = tokio::time::timeout(Duration::from_secs(3), &mut serving).await;
            assert!(early.is_err(), "the server ended: {early:?}");
            // Not a flush: that one would give up after the short limit, which a
            // disk that is only slow can pass.
            until_stored(&store);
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

/// The connection of a client is open when the server stops. That is no
/// fault, and the server writes no ERROR line for it.
#[test]
fn a_stop_with_a_client_connected_logs_no_error() {
    let folder = common::folder("stop-quiet");
    std::fs::write(folder.with_extension(RETURNS), "").unwrap();
    let (mut server, address) = spawn(&folder);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _entered = runtime.enter();
    let connection = MykoClient::new_with_auto_reconnect(false);
    connection.set_address(Some(format!("ws://{address}/myko")));
    let answer = {
        let deadline = Instant::now() + LIMIT;
        while !connected(&connection) {
            assert!(Instant::now() < deadline, "the client did not connect");
            std::thread::sleep(Duration::from_millis(5));
        }
        connection.send_command::<_, ()>(&PutNote {
            id: "n1".into(),
            title: "one".into(),
        })
    };
    let deadline = Instant::now() + LIMIT;
    while answer.get().is_none() {
        assert!(Instant::now() < deadline, "no answer");
        std::thread::sleep(Duration::from_millis(5));
    }
    server.signal("-TERM");
    let ended = server.ended();
    let log = log(&folder);
    assert!(ended.success(), "{ended}: {log:#?}");
    assert_eq!(lines_with(&log, "ERROR"), Vec::<&String>::new());
    remove(&folder);
}

/// A command reads the history while the disk hangs, on a thread that the
/// application's runtime waits for as it is dropped. The server stops anyway,
/// and says why with a failure.
#[test]
fn a_stop_does_not_wait_for_a_reader_that_the_disk_blocks() {
    let folder = common::folder("stop-reader");
    std::fs::write(folder.with_extension(RETURNS), "").unwrap();
    let disk = folder.with_extension(DISK);
    std::fs::write(&disk, "0").unwrap();
    let (mut server, address) = spawn(&folder);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _entered = runtime.enter();
    let connection = MykoClient::new_with_auto_reconnect(false);
    connection.set_address(Some(format!("ws://{address}/myko")));
    let deadline = Instant::now() + LIMIT;
    while !connected(&connection) {
        assert!(Instant::now() < deadline, "the client did not connect");
        std::thread::sleep(Duration::from_millis(5));
    }
    let put = connection.send_command::<_, ()>(&PutNote {
        id: "n1".into(),
        title: "one".into(),
    });
    while put.get().is_none() {
        assert!(Instant::now() < deadline, "no answer");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::write(&disk, "hang-reads").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let _read = connection.send_command::<_, usize>(&ReadNoteHistory { id: "n1".into() });
    until_logged(&folder, "reading the history of a row");
    std::thread::sleep(Duration::from_millis(500));
    let before = log(&folder);
    assert!(
        lines_with(&before, "the read of the history ended").is_empty(),
        "nothing blocked it: {before:#?}"
    );
    server.signal("-TERM");
    let asked = Instant::now();
    let ended = server.ended();
    let took = asked.elapsed();
    let log = log(&folder);
    println!("stopped in {took:?}: {log:#?}");
    assert_eq!(ended.code(), Some(1));
    // One limit, which is 10 seconds when nothing sets it.
    assert!(took > Duration::from_secs(9) && took < Duration::from_secs(20));
    let ends = lines_with(&log, "ENDED ");
    assert!(ends.iter().any(|line| line.contains("journal")), "{log:#?}");
    remove(&folder);
}

/// Where a peer registry keeps the server's own row, a client of the last run
/// has its parent. Its connection ended all the same.
#[test]
fn a_start_clears_the_clients_of_the_last_run_and_keeps_those_of_other_servers() {
    let (store, control, path) = held::open("ended-clients", StoreOptions::default());
    let build = |store: &Arc<NodeStore>| {
        MykoServer::builder()
            .with_bind_addr(([127, 0, 0, 1], 0).into())
            .with_store(store.clone())
            .build()
    };
    let server = build(&store);
    server.load_store().unwrap();
    let here = server.host_id.to_string();
    for (of, client) in [(here.as_str(), "ended"), ("peer", "of-a-peer")] {
        server
            .ctx()
            .set(&Server {
                id: ServerId(of.into()),
                version: "1".into(),
                address: "127.0.0.1".into(),
                port: 1,
                started_at: "t".into(),
            })
            .unwrap();
        server
            .ctx()
            .set(&Client {
                id: ClientId(client.into()),
                server_id: ServerId(of.into()),
                address: None,
                windback: None,
            })
            .unwrap();
    }
    drop(server);
    store.close().unwrap();
    drop(store);

    let store = open_again(&control, &path, StoreOptions::default());
    let server = build(&store);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let serving = server.run();
        tokio::pin!(serving);
        // Long enough to listen.
        let early = tokio::time::timeout(Duration::from_millis(500), &mut serving).await;
        assert!(early.is_err(), "the server ended: {early:?}");
    });
    let has = |id: &str| {
        server
            .ctx()
            .entity_snapshot::<Client>(&ClientId(id.into()))
            .is_some()
    };
    assert!(!has("ended"), "the client of the last run is still there");
    assert!(has("of-a-peer"));
    drop(server);
    held::close(store, &path);
}

fn row(id: &str) -> StoreNote {
    StoreNote {
        id: id.into(),
        title: "title".into(),
        body: String::new(),
        rank: 1,
    }
}

/// While the disk fails, the server takes writes and shows the rows, its health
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
