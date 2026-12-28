//! Two server processes on this machine, each on its own journal and with a
//! type the other does not know, joined over loopback by settings alone.
//!
//! `TWO_SERVERS_WAIT_MS` is how long a step may take before the test fails,
//! 0 for no limit. `TWO_SERVERS_KEEP` keeps the folders of a run that passed.

#![allow(
    clippy::panic,
    reason = "a test fails by a panic that says what was wrong"
)]

use std::{
    io::{BufRead as _, BufReader, Write as _},
    net::UdpSocket,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};

const FIRST: &str = "two-servers-first";
const SECOND: &str = "two-servers-second";

/// How long a step may take. `None` is no limit.
fn limit() -> Option<Duration> {
    let millis = std::env::var("TWO_SERVERS_WAIT_MS")
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(30_000);
    (millis > 0).then(|| Duration::from_millis(millis))
}

/// Where cargo puts what this test is built from. The programs go there too.
fn target() -> PathBuf {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    tmp.parent()
        .map_or_else(|| tmp.to_path_buf(), Path::to_path_buf)
}

/// Builds both programs, once for each run of this file.
fn programs() -> (PathBuf, PathBuf) {
    static BUILT: Mutex<bool> = Mutex::new(false);
    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    if !*built {
        let out = Command::new(env!("CARGO"))
            .args(["build", "--offline", "--quiet", "-p", FIRST, "-p", SECOND])
            .arg("--target-dir")
            .arg(target())
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output();
        match out {
            Ok(out) if out.status.success() => *built = true,
            Ok(out) => panic!(
                "the programs do not build: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
            Err(error) => panic!("cargo did not run: {error}"),
        }
    }
    drop(built);
    let folder = target().join("debug");
    (folder.join(FIRST), folder.join(SECOND))
}

/// A port of this machine that nothing has now.
fn free_port() -> u16 {
    let socket = UdpSocket::bind("127.0.0.1:0");
    let port = socket.and_then(|socket| socket.local_addr());
    port.map_or_else(|error| panic!("no free port: {error}"), |at| at.port())
}

/// A folder of this run, under the target folder and never under `/tmp`.
fn scratch(name: &str) -> PathBuf {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let count = COUNT.fetch_add(1, Ordering::SeqCst);
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("two-servers-{}-{count}-{name}", std::process::id()));
    drop(std::fs::remove_dir_all(&folder));
    std::fs::create_dir_all(&folder)
        .unwrap_or_else(|error| panic!("{}: {error}", folder.display()));
    folder
}

/// One of the two programs, and where it keeps its data.
struct Place {
    program: PathBuf,
    folder: PathBuf,
    port: u16,
    key: String,
}

impl Place {
    fn new(program: PathBuf, folder: PathBuf) -> Self {
        let key = myko_network::key_of(folder.join("data"));
        let key = key.unwrap_or_else(|error| panic!("no key: {error}"));
        Self {
            program,
            folder,
            port: free_port(),
            key: key.to_string(),
        }
    }

    /// How another node names this one in its settings.
    fn named(&self) -> String {
        format!("{}@127.0.0.1:{}", self.key, self.port)
    }

    /// Starts the program, with `peers` as the nodes its settings name.
    fn start(&self, peers: &[&Self]) -> Server {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.folder.join("log"))
            .unwrap_or_else(|error| panic!("no log: {error}"));
        let peers: Vec<_> = peers.iter().map(|peer| peer.named()).collect();
        let mut child = Command::new(&self.program)
            .arg("--folder")
            .arg(self.folder.join("data"))
            .env("MYKO_NETWORK", "1")
            .env("MYKO_NETWORK_BIND", "127.0.0.1")
            .env("MYKO_NETWORK_PORT", self.port.to_string())
            .env("MYKO_NETWORK_PEERS", peers.join(","))
            .env_remove("MYKO_NETWORK_RELAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .unwrap_or_else(|error| panic!("{}: {error}", self.program.display()));
        let asks = child.stdin.take().unwrap_or_else(|| panic!("no pipe in"));
        let out = child.stdout.take().unwrap_or_else(|| panic!("no pipe out"));
        let (told, answers) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else {
                    break;
                };
                if told.send(line).is_err() {
                    break;
                }
            }
        });
        let server = Server {
            child,
            asks,
            answers,
            log: self.folder.join("log"),
        };
        let ready = server.next();
        assert_eq!(ready.get("ready"), Some(&json!(true)), "{ready}");
        server
    }
}

/// A server process. Dropping it kills it.
struct Server {
    child: Child,
    asks: ChildStdin,
    answers: std::sync::mpsc::Receiver<String>,
    log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

impl Server {
    fn next(&self) -> Value {
        let line = limit().map_or_else(
            || self.answers.recv().ok(),
            |limit| self.answers.recv_timeout(limit).ok(),
        );
        let line = line.unwrap_or_else(|| panic!("no answer, see {}", self.log.display()));
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{line}: {error}"))
    }

    /// One ask and its answer, whatever it is.
    fn try_ask(&mut self, ask: &Value) -> Value {
        writeln!(self.asks, "{ask}").unwrap_or_else(|error| panic!("{ask}: {error}"));
        self.asks
            .flush()
            .unwrap_or_else(|error| panic!("{ask}: {error}"));
        self.next()
    }

    /// One ask that must be done.
    fn ask(&mut self, ask: &Value) -> Value {
        let answer = self.try_ask(ask);
        assert!(answer.get("error").is_none(), "{ask} was answered {answer}");
        answer
    }

    fn set(&mut self, ty: &str, row: &Value) {
        self.ask(&json!({ "do": "set", "type": ty, "row": row }));
    }

    fn del(&mut self, ty: &str, id: &str) {
        self.ask(&json!({ "do": "del", "type": ty, "id": id }));
    }

    /// The rows of a type that the server shows, in the order of their ids.
    fn rows(&mut self, ty: &str) -> Vec<Value> {
        let answer = self.ask(&json!({ "do": "rows", "type": ty }));
        let rows = answer.get("rows").and_then(Value::as_array);
        rows.cloned().unwrap_or_default()
    }

    fn row(&mut self, ty: &str, id: &str) -> Option<Value> {
        let rows = self.rows(ty).into_iter();
        rows.into_iter()
            .find(|row| row.get("id") == Some(&json!(id)))
    }

    fn health(&mut self) -> Value {
        let answer = self.ask(&json!({ "do": "health" }));
        answer.get("health").cloned().unwrap_or_default()
    }

    /// Waits until `check` holds.
    fn until(&mut self, what: &str, mut check: impl FnMut(&mut Self) -> bool) {
        let since = Instant::now();
        while !check(self) {
            let is_late = limit().is_some_and(|limit| since.elapsed() > limit);
            assert!(!is_late, "not in time: {what}, see {}", self.log.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Ends the process as a power cut does: nothing is flushed or closed.
    fn kill(mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

fn give(to: &Place, root: &str, write: bool, item_type: Option<&str>) -> Value {
    json!({
        "do": "give",
        "rootType": "ConnectProject",
        "rootId": root,
        "to": to.key,
        "write": write,
        "itemType": item_type,
    })
}

fn project(id: &str, name: &str) -> Value {
    json!({ "id": id, "name": name })
}

fn note(id: &str, project: &str, text: &str) -> Value {
    json!({ "id": id, "projectId": project, "text": text })
}

/// Both places of one run, and its folder.
struct Run {
    folder: PathBuf,
    first: Place,
    second: Place,
}

impl Run {
    fn new(name: &str) -> Self {
        let (first, second) = programs();
        let folder = scratch(name);
        Self {
            first: Place::new(first, folder.join("first")),
            second: Place::new(second, folder.join("second")),
            folder,
        }
    }

    /// Removes what a run that passed left, unless it is to be kept.
    fn end(self) {
        if std::env::var_os("TWO_SERVERS_KEEP").is_none() {
            drop(std::fs::remove_dir_all(&self.folder));
        }
    }
}

#[test]
fn rows_cross_both_ways_while_both_run() {
    let run = Run::new("cross");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // The first server founds a root and lets the second one read it.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.set("ConnectSecret", &json!({ "id": "s1", "text": "stays" }));
    first.ask(&give(&run.second, "p1", false, None));
    second.until("the second shows the project and its note", |second| {
        second.row("ConnectProject", "p1").is_some() && second.row("ConnectNote", "n1").is_some()
    });
    assert_eq!(
        second.row("ConnectNote", "n1"),
        first.row("ConnectNote", "n1")
    );

    // And the other way round, with a root that the second one founds.
    second.set("ConnectProject", &project("p2", "of the second"));
    second.set("ConnectNote", &note("n2", "p2", "written at the second"));
    second.ask(&give(&run.first, "p2", false, None));
    first.until("the first shows the project and its note", |first| {
        first.row("ConnectProject", "p2").is_some() && first.row("ConnectNote", "n2").is_some()
    });
    assert_eq!(
        first.row("ConnectNote", "n2"),
        second.row("ConnectNote", "n2")
    );

    // A later change and a removal arrive while both run.
    first.set("ConnectNote", &note("n1", "p1", "changed at the first"));
    first.set("ConnectNote", &note("n3", "p1", "a second note"));
    second.until("the second shows the change", |second| {
        second.row("ConnectNote", "n1") == Some(note("n1", "p1", "changed at the first"))
            && second.row("ConnectNote", "n3").is_some()
    });
    first.del("ConnectNote", "n3");
    second.until("the second shows the removal", |second| {
        second.row("ConnectNote", "n3").is_none()
    });

    // A row of a type with no path to a root never leaves.
    assert_eq!(second.rows("ConnectSecret"), Vec::<Value>::new());
    assert_eq!(first.rows("ConnectSecret").len(), 1);

    // Each says that the other is connected.
    let health = first.health();
    let peers = health.get("peers").and_then(Value::as_array).cloned();
    let peers = peers.unwrap_or_default();
    let other = peers
        .iter()
        .find(|peer| peer.get("key") == Some(&json!(run.second.key)));
    assert_eq!(
        other.and_then(|peer| peer.get("connected")),
        Some(&json!(true)),
        "{health}"
    );

    first.kill();
    second.kill();
    run.end();
}
