//! A command that was answered is on the disk as a whole, and one of which a
//! part is there without an answer is listed as interrupted:
//! many clients load a server, which is killed at a random moment, many times
//! over. What was answered is then compared with what the journal holds.
//!
//! `MYKO_NODE_STORE_ANSWER_KILLS` sets how many times it is killed, and
//! `MYKO_NODE_STORE_ANSWER_HANGS` how many times its disk hangs before that.
//!
//! The ignored test `delay` measures how long a command takes and how many
//! are answered in a second.
//!
//! A kill leaves the operating system running, so bytes written and not yet
//! flushed to the disk survive it. This does not show that a change survives a
//! power cut.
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
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use common::faults::{self, Draws, Faults};
use many::{DeleteLoadRow, PutRows, SetLoadRowTitle};
use myko::{
    client::{ConnectionStatus, MykoClient},
    command::CommandId,
    hyphae::{Signal, Watchable as _},
    wire::{MEvent, MEventType},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};

mod many {
    use myko::{
        command::{CommandContext, CommandError, CommandHandler},
        prelude::*,
    };

    #[myko_item]
    pub struct LoadRow {
        #[myko_setter]
        pub title: String,
        pub body: String,
    }

    /// Writes some rows one by one, as an application's command does.
    #[myko_command]
    pub struct PutRows {
        pub ids: Vec<String>,
        pub title: String,
    }

    impl CommandHandler for PutRows {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            for id in &self.ids {
                ctx.emit_set(&LoadRow {
                    id: id.as_str().into(),
                    title: self.title.clone(),
                    body: "x".repeat(220),
                })?;
            }
            Ok(())
        }
    }

    /// As [`PutRows`], and counts all rows of the type.
    #[myko_command]
    pub struct PutAndCount {
        pub ids: Vec<String>,
        pub title: String,
    }

    impl CommandHandler for PutAndCount {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            PutRows {
                ids: self.ids,
                title: self.title,
            }
            .execute(ctx.clone())?;
            ctx.exec_report(CountAllLoadRows {}).map(drop)
        }
    }

    /// Hands over so many rows of a type of its own as one batch.
    #[myko_command]
    pub struct PutBatch {
        pub rows: u64,
    }

    impl CommandHandler for PutBatch {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            let rows: Vec<_> = (0..self.rows)
                .map(|number| super::slow::SlowRow {
                    id: format!("batch {number}").as_str().into(),
                    number,
                })
                .collect();
            ctx.emit_set_batch(&rows)
        }
    }

    /// Writes a row, waits, and writes another one.
    #[myko_command]
    pub struct PutAndWait {
        pub id: String,
        pub millis: u64,
    }

    impl CommandHandler for PutAndWait {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            for number in 0..2 {
                ctx.emit_set(&super::slow::SlowRow {
                    id: format!("{} {number}", self.id).as_str().into(),
                    number,
                })?;
                std::thread::sleep(std::time::Duration::from_millis(self.millis));
            }
            Ok(())
        }
    }

    /// Writes a row every ten milliseconds, for so many seconds.
    #[myko_command]
    pub struct PutSlowly {
        pub seconds: u64,
        /// Of the type that the others write.
        pub same: bool,
    }

    impl CommandHandler for PutSlowly {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            for number in 0..self.seconds * 100 {
                let id = format!("slow {number}");
                if self.same {
                    PutRows {
                        ids: vec![id],
                        title: String::new(),
                    }
                    .execute(ctx.clone())?;
                } else {
                    ctx.emit_set(&super::slow::SlowRow {
                        id: id.as_str().into(),
                        number,
                    })?;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(())
        }
    }
}

mod slow {
    use myko::prelude::*;

    #[myko_item]
    pub struct SlowRow {
        pub number: u64,
    }
}

const FOLDER_ENV: &str = "MYKO_NODE_STORE_ANSWER_FOLDER";
const ADDRESS_ENV: &str = "MYKO_NODE_STORE_ANSWER_ADDRESS";
/// The disk of the server hangs once this many milliseconds are over.
const HANG_ENV: &str = "MYKO_NODE_STORE_ANSWER_HANG_AFTER";
const HANGS_ENV: &str = "MYKO_NODE_STORE_ANSWER_HANGS";
const KILLS_ENV: &str = "MYKO_NODE_STORE_ANSWER_KILLS";
const LIMIT: Duration = Duration::from_secs(120);
const CLIENTS: u64 = 16;
/// Kills of one data folder.
const KILLS_EACH: u64 = 10;

/// The server process. It returns at once in the test run itself.
#[test]
#[ignore = "runs as the server process of the other tests"]
fn child() {
    let Some(folder) = std::env::var_os(FOLDER_ENV) else {
        return;
    };
    let address: SocketAddr = std::env::var(ADDRESS_ENV).unwrap().parse().unwrap();
    let folder = PathBuf::from(folder);
    let store = match std::env::var(HANG_ENV) {
        Err(_) => NodeStore::open(folder).unwrap(),
        Ok(after) => {
            let after = Duration::from_millis(after.parse().unwrap());
            let faults = Faults::new(1);
            let store = faults::open(&folder, &faults, StoreOptions::default());
            std::thread::spawn(move || {
                std::thread::sleep(after);
                faults.hang.store(true, Ordering::SeqCst);
            });
            store
        }
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = MykoServer::builder()
        .with_bind_addr(address)
        .with_store(Arc::new(store))
        .build();
    runtime.block_on(server.run()).unwrap();
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Another program can take the port before the server does, and it then takes
/// another one.
fn spawn(folder: &Path, hang_after: Option<Duration>) -> (Server, SocketAddr) {
    (0..10)
        .find_map(|_| try_spawn(folder, hang_after))
        .expect("the server ends before it listens")
}

fn try_spawn(folder: &Path, hang_after: Option<Duration>) -> Option<(Server, SocketAddr)> {
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut command = Command::new("sh");
    if let Some(after) = hang_after {
        command.env(HANG_ENV, after.as_millis().to_string());
    }
    let mut server = Server(
        command
            .args(["-c", r#"ulimit -c 0; ulimit -f 4194304; exec "$0" "$@""#])
            .arg(std::env::current_exe().unwrap())
            .args(["child", "--exact", "--ignored"])
            .env(FOLDER_ENV, folder)
            .env(ADDRESS_ENV, address.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + LIMIT;
    while TcpStream::connect(address).is_err() {
        assert!(Instant::now() < deadline, "the server did not listen");
        if server.0.try_wait().unwrap().is_some() {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Some((server, address))
}

struct Caller(MykoClient);

impl Caller {
    /// `None` when the server is gone before: the others can have had enough
    /// answers by then.
    fn connect(address: SocketAddr, gone: &AtomicBool) -> Option<Self> {
        let client = MykoClient::new_with_auto_reconnect(false);
        client.set_address(Some(format!("ws://{address}/myko")));
        let caller = Self(client);
        let deadline = Instant::now() + LIMIT;
        while !caller.is_connected() {
            if gone.load(Ordering::SeqCst) {
                return None;
            }
            assert!(Instant::now() < deadline, "a client did not connect");
            std::thread::sleep(Duration::from_millis(5));
        }
        Some(caller)
    }

    fn is_connected(&self) -> bool {
        matches!(
            self.0.connection_status_sync(),
            ConnectionStatus::Connected(_)
        )
    }

    /// The answer, or `None` when the server is gone before it.
    fn call<C>(&self, command: &C) -> Option<Result<(), String>>
    where
        C: serde::Serialize + Clone + CommandId,
    {
        let (told, answer) = flume::unbounded();
        let cell = self.0.send_command::<_, serde_json::Value>(command);
        let _listens = cell.subscribe(move |signal| {
            if let Signal::Value(value) = signal
                && let Some(value) = &**value
            {
                drop(told.send(value.clone().map(drop)));
            }
        });
        loop {
            // The connection first, so an answer that came before its end is
            // not missed.
            let open = self.is_connected();
            match answer.recv_timeout(Duration::from_millis(20)) {
                Ok(answer) => return Some(answer),
                Err(_) if open => {}
                Err(_) => return None,
            }
        }
    }
}

/// What one command was to leave on the disk.
enum Sent {
    /// So many rows with this title.
    Rows(String, usize),
    Removal(String),
}

/// What a client did until the server was gone, and whether each was answered.
fn load(
    address: SocketAddr,
    round: u64,
    client: u64,
    answered: &AtomicU64,
    gone: &AtomicBool,
) -> Vec<(Sent, bool)> {
    let Some(caller) = Caller::connect(address, gone) else {
        return Vec::new();
    };
    let draws = Draws::new(round * 1000 + client);
    let mut sent = Vec::new();
    for number in 0_u64.. {
        let title = format!("{round} {client} {number}");
        let own = |row: u64| format!("{round}-{client}-{row}");
        let (what, answer) = match draws.below(8) {
            0 => {
                let id = format!("gone {title}");
                let put = PutRows {
                    ids: vec![id.clone()],
                    title: title.clone(),
                };
                let put = caller.call(&put);
                sent.push((Sent::Rows(title, 1), put.is_some()));
                if put.is_none() {
                    return sent;
                }
                let delete = DeleteLoadRow {
                    id: id.as_str().into(),
                };
                (Sent::Removal(id), caller.call(&delete))
            }
            1 if number > 0 => {
                let retitle = SetLoadRowTitle {
                    id: format!("shared {}", draws.below(3)).as_str().into(),
                    title: title.as_str().into(),
                };
                let answer = caller.call(&retitle);
                if matches!(answer, Some(Err(_))) {
                    // The row was not written yet.
                    continue;
                }
                (Sent::Rows(title, 1), answer)
            }
            many => {
                // Rows of its own, and one that every client writes.
                let mut ids: Vec<_> = (0..many * 2).map(own).collect();
                ids.insert(
                    usize::try_from(draws.below(many * 2 + 1)).unwrap(),
                    format!("shared {}", draws.below(3)),
                );
                let rows = ids.len();
                let title_of_all = title.clone();
                let put = PutRows {
                    ids,
                    title: title_of_all,
                };
                (Sent::Rows(title, rows), caller.call(&put))
            }
        };
        match answer {
            Some(Ok(())) => {
                sent.push((what, true));
                answered.fetch_add(1, Ordering::SeqCst);
            }
            Some(Err(error)) => panic!("a command failed: {error}"),
            None => {
                sent.push((what, false));
                return sent;
            }
        }
    }
    sent
}

/// Waits until `answered` is `count` or more, or has not moved for a while.
fn until_answered(answered: &AtomicU64, count: u64, still: Duration) {
    let (mut last, mut since) = (0, Instant::now());
    loop {
        let now = answered.load(Ordering::SeqCst);
        if now >= count || since.elapsed() > still {
            return;
        }
        if now != last {
            (last, since) = (now, Instant::now());
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// The kill comes after a number of answers and not after a time, so a slow
/// machine changes nothing about what the round shows.
#[test]
fn a_kill_loses_no_answered_command_and_hides_no_half_of_one() {
    let kills: u64 = std::env::var(KILLS_ENV).map_or(10, |set| set.parse().unwrap());
    run(
        "answered-kills",
        kills,
        |_| None,
        |draws, answered| {
            // An unoptimized build signs slowly.
            let count = 1 + draws.below(if cfg!(debug_assertions) { 40 } else { 400 });
            until_answered(answered, count, LIMIT);
            assert!(answered.load(Ordering::SeqCst) >= count, "no answers");
        },
    );
}

/// A disk that hangs answers nobody. What was answered before is there after
/// the kill, and what was not is there as a whole, or listed as interrupted, or
/// not at all.
#[test]
fn a_kill_while_the_disk_hangs_loses_no_answered_command() {
    let hangs: u64 = std::env::var(HANGS_ENV).map_or(4, |set| set.parse().unwrap());
    run(
        "answered-hangs",
        hangs,
        |draws| Some(Duration::from_millis(draws.below(1500))),
        |_, answered| until_answered(answered, u64::MAX, Duration::from_secs(2)),
    );
}

/// The rows of the commands that a start lists as interrupted.
fn listed(folder: &Path) -> BTreeSet<String> {
    let store = NodeStore::open(folder).unwrap();
    let commands = store.persister().interrupted();
    let rows = commands.iter().flat_map(|command| &command.rows);
    rows.map(|row| row.id.to_string()).collect()
}

fn run(
    name: &str,
    kills: u64,
    hang_after: impl Fn(&Draws) -> Option<Duration>,
    until: impl Fn(&Draws, &AtomicU64),
) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let draws = Draws::new(u64::from(std::process::id()));
    let mut folder = common::folder(name);
    let mut sent = Vec::new();
    let (mut answered, mut whole, mut absent, mut in_part) = (0_u64, 0_u64, 0_u64, 0_u64);
    for round in 0..kills {
        if round % KILLS_EACH == 0 {
            let _ = std::fs::remove_dir_all(&folder);
            folder = common::folder(name);
            sent.clear();
        }
        let (server, address) = spawn(&folder, hang_after(&draws));
        let answers = Arc::new(AtomicU64::new(0));
        let gone = Arc::new(AtomicBool::new(false));
        let clients: Vec<_> = (0..CLIENTS)
            .map(|client| {
                let (handle, answers) = (runtime.handle().clone(), Arc::clone(&answers));
                let gone = Arc::clone(&gone);
                std::thread::spawn(move || {
                    let _entered = handle.enter();
                    load(address, round, client, &answers, &gone)
                })
            })
            .collect();
        until(&draws, &answers);
        drop(server);
        gone.store(true, Ordering::SeqCst);
        for client in clients {
            for (what, ok) in client.join().unwrap() {
                answered += u64::from(ok);
                sent.push((what, ok));
            }
        }
        let listed = listed(&folder);
        let mut rows = BTreeMap::<String, Vec<String>>::new();
        let mut removed = BTreeSet::new();
        for (id, title) in common::changes_on_disk(&folder) {
            match title {
                Some(title) => rows.entry(title).or_default().push(id),
                None => drop(removed.insert(id)),
            }
        }
        for (what, ok) in &sent {
            match what {
                Sent::Rows(title, count) => {
                    let ids = rows.get(title).map_or(&[][..], Vec::as_slice);
                    let stored = ids.len();
                    let without_an_end = ids.iter().filter(|id| listed.contains(*id)).count();
                    assert!(
                        stored > 0 || !ok,
                        "round {round}: {title} was answered and is lost"
                    );
                    assert!(
                        stored == 0 || stored == *count || (!ok && without_an_end == stored),
                        "round {round}: {stored} of the {count} rows of {title} are stored, and \
                         {without_an_end} of them listed"
                    );
                    in_part += u64::from(stored > 0 && stored < *count);
                    if !ok {
                        whole += u64::from(stored > 0);
                        absent += u64::from(stored == 0);
                    }
                }
                Sent::Removal(id) => {
                    assert!(removed.contains(id) || !ok, "round {round}: {id} came back");
                }
            }
        }
    }
    println!(
        "{kills} kills, {CLIENTS} clients, {answered} commands answered, 0 lost; of those \
         not answered {whole} were found stored, {in_part} of them in part and listed, and \
         {absent} not, counted at each kill"
    );
    std::fs::remove_dir_all(&folder).unwrap();
}

/// `MYKO_NODE_STORE_DELAY_CLIENTS`, `_ROWS`, `_SECONDS` and `_ROUNDS`. `_LIVE`
/// is how many values a second a sender writes beside them that nobody waits
/// for. `_LONG` is a command that runs all the time beside them: `other` writes
/// rows of another type, `same` rows of the same one, and with `counted` the
/// clients count the rows of that type as well. With `batch` it writes
/// `_BATCH` rows once, as one batch. `_OPEN` is how many callers beside them have
/// a command open for `_OPEN_MS` milliseconds, one after the other.
#[test]
#[ignore = "a measurement"]
#[allow(clippy::too_many_lines)]
fn delay() {
    let number = |name: &str, or: u64| {
        std::env::var(format!("MYKO_NODE_STORE_DELAY_{name}"))
            .map_or(or, |set| set.parse().unwrap())
    };
    let (clients, rows) = (number("CLIENTS", 16), number("ROWS", 1));
    let seconds = number("SECONDS", 5);
    let long = std::env::var("MYKO_NODE_STORE_DELAY_LONG").unwrap_or_default();
    let counted = long == "counted";
    let batch = if long == "batch" {
        number("BATCH", 100_000)
    } else {
        0
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    for round in 0..number("ROUNDS", 1) {
        let folder = common::folder("delay");
        let (server, address) = spawn(&folder, None);
        let (measures, ends) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let ready = Arc::new(AtomicU64::new(0));
        let callers: Vec<_> = (0..clients)
            .map(|client| {
                let (measures, ends) = (Arc::clone(&measures), Arc::clone(&ends));
                let (handle, ready) = (runtime.handle().clone(), Arc::clone(&ready));
                std::thread::spawn(move || {
                    let _entered = handle.enter();
                    let caller = Caller::connect(address, &AtomicBool::new(false)).unwrap();
                    ready.fetch_add(1, Ordering::SeqCst);
                    let mut took = Vec::new();
                    let mut late = 0_u64;
                    let mut number = 0;
                    while !ends.load(Ordering::SeqCst) {
                        let put = PutRows {
                            ids: (0..rows)
                                .map(|row| format!("{client}-{}", (number + row) % 300))
                                .collect(),
                            title: number.to_string(),
                        };
                        number += rows;
                        let counts = measures.load(Ordering::SeqCst);
                        let began = Instant::now();
                        let answer = if counted {
                            let PutRows { ids, title } = put;
                            caller.call(&many::PutAndCount { ids, title })
                        } else {
                            caller.call(&put)
                        };
                        if answer.unwrap().is_err() {
                            late += 1;
                        } else if counts {
                            took.push(began.elapsed());
                        }
                    }
                    (took, late)
                })
            })
            .collect();
        let sender = {
            let (live, ends, handle) = (
                number("LIVE", 0),
                Arc::clone(&ends),
                runtime.handle().clone(),
            );
            std::thread::spawn(move || {
                let _entered = handle.enter();
                let sender = Caller::connect(address, &AtomicBool::new(false)).unwrap();
                let (began, mut sent) = (Instant::now(), 0_u64);
                while live > 0 && !ends.load(Ordering::SeqCst) {
                    let due = u64::try_from(began.elapsed().as_millis()).unwrap() * live / 1000;
                    let events = (sent..due)
                        .map(|number| {
                            let row = many::LoadRow {
                                id: format!("live {}", number % 1000).as_str().into(),
                                title: number.to_string(),
                                body: String::new(),
                            };
                            MEvent::from_item(&row, MEventType::SET, "sender")
                        })
                        .collect();
                    sender.0.send_event_batch(events).unwrap();
                    sent = due;
                    std::thread::sleep(Duration::from_millis(2));
                }
            })
        };
        let millis = number("OPEN_MS", 10) / 2;
        let open: Vec<_> = (0..number("OPEN", 0))
            .map(|of| {
                let (ends, handle) = (Arc::clone(&ends), runtime.handle().clone());
                std::thread::spawn(move || {
                    let _entered = handle.enter();
                    let caller = Caller::connect(address, &AtomicBool::new(false)).unwrap();
                    while !ends.load(Ordering::SeqCst) {
                        let id = format!("open {of}");
                        caller
                            .call(&many::PutAndWait { id, millis })
                            .unwrap()
                            .unwrap();
                    }
                })
            })
            .collect();
        while ready.load(Ordering::SeqCst) < clients {
            std::thread::sleep(Duration::from_millis(5));
        }
        let slow = (!long.is_empty()).then(|| {
            let put = many::PutSlowly {
                seconds: seconds + 1,
                same: long != "other",
            };
            let handle = runtime.handle().clone();
            std::thread::spawn(move || {
                let _entered = handle.enter();
                let caller = Caller::connect(address, &AtomicBool::new(false)).unwrap();
                if batch > 0 {
                    std::thread::sleep(Duration::from_millis(1_500));
                    let began = Instant::now();
                    let answer = caller.call(&many::PutBatch { rows: batch });
                    println!("BATCH {batch} rows: {:?} {answer:?}", began.elapsed());
                } else {
                    caller.call(&put).unwrap().unwrap();
                }
            })
        });
        std::thread::sleep(Duration::from_secs(1));
        measures.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_secs(seconds));
        ends.store(true, Ordering::SeqCst);
        let (mut took, mut late) = (Vec::new(), 0);
        for caller in callers {
            let (each, of_it) = caller.join().unwrap();
            took.extend(each);
            late += of_it;
        }
        sender.join().unwrap();
        for caller in open {
            caller.join().unwrap();
        }
        if let Some(slow) = slow {
            slow.join().unwrap();
        }
        took.sort_unstable();
        let at = |of: usize| took.get(took.len() * of / 100).copied();
        println!(
            "DELAY round {round} clients {clients} rows {rows} median {:?} p99 {:?} max {:?} rate {} late {late}",
            at(50),
            at(99),
            took.last(),
            u64::try_from(took.len()).unwrap() / seconds,
        );
        drop(server);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
