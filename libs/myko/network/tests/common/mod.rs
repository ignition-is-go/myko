//! Two server processes on this machine, each on its own journal and with a
//! type the other does not know, joined over loopback by settings alone.
//!
//! `TWO_SERVERS_WAIT_MS` is how long a step may take before the test fails,
//! 0 for no limit. `TWO_SERVERS_KEEP` keeps the folders of a run that passed.

#![allow(
    dead_code,
    reason = "each file of tests uses a part of what all of them share"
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

pub const FIRST: &str = "two-servers-first";

pub const SECOND: &str = "two-servers-second";

/// How long a step may take. `None` is no limit.
pub fn limit() -> Option<Duration> {
    let millis = std::env::var("TWO_SERVERS_WAIT_MS")
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(30_000);
    (millis > 0).then(|| Duration::from_millis(millis))
}

/// Where cargo puts what this test is built from. The programs go there too.
pub fn target() -> PathBuf {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    tmp.parent()
        .map_or_else(|| tmp.to_path_buf(), Path::to_path_buf)
}

/// Builds both programs, once for each run of this file.
pub fn programs() -> (PathBuf, PathBuf) {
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
pub fn free_port() -> u16 {
    let socket = UdpSocket::bind("127.0.0.1:0");
    let port = socket.and_then(|socket| socket.local_addr());
    port.map_or_else(|error| panic!("no free port: {error}"), |at| at.port())
}

/// A folder of this run, under the target folder and never under `/tmp`.
pub fn scratch(name: &str) -> PathBuf {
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
pub struct Place {
    pub program: PathBuf,
    pub folder: PathBuf,
    pub port: u16,
    pub key: String,
}

impl Place {
    pub fn new(program: PathBuf, folder: PathBuf) -> Self {
        let key = myko_network::key_of(folder.join("data"));
        let key = key.unwrap_or_else(|error| panic!("no key: {error}"));
        Self {
            program,
            folder,
            port: free_port(),
            key: key.to_string(),
        }
    }

    /// The same program and data at another port, where no peer looks for it.
    pub fn elsewhere(&self) -> Self {
        Self {
            program: self.program.clone(),
            folder: self.folder.clone(),
            port: free_port(),
            key: self.key.clone(),
        }
    }

    /// How another node names this one in its settings.
    pub fn named(&self) -> String {
        format!("{}@127.0.0.1:{}", self.key, self.port)
    }

    /// Starts the program, with `peers` as the nodes its settings name.
    pub fn start(&self, peers: &[&Self]) -> Server {
        self.start_with(Some(peers))
    }

    /// Starts the program with the network off.
    pub fn start_alone(&self) -> Server {
        self.start_with(None)
    }

    fn start_with(&self, peers: Option<&[&Self]>) -> Server {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.folder.join("log"))
            .unwrap_or_else(|error| panic!("no log: {error}"));
        let mut program = Command::new(&self.program);
        program.arg("--folder").arg(self.folder.join("data"));
        program.env_remove("MYKO_NETWORK_RELAY");
        match peers {
            Some(peers) => {
                let peers: Vec<_> = peers.iter().map(|peer| peer.named()).collect();
                program
                    .env("MYKO_NETWORK", "1")
                    .env("MYKO_NETWORK_BIND", "127.0.0.1")
                    .env("MYKO_NETWORK_PORT", self.port.to_string())
                    .env("MYKO_NETWORK_PEERS", peers.join(","));
            }
            None => {
                program.env_remove("MYKO_NETWORK");
            }
        }
        let mut child = program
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
pub struct Server {
    pub child: Child,
    pub asks: ChildStdin,
    pub answers: std::sync::mpsc::Receiver<String>,
    pub log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

impl Server {
    pub fn next(&self) -> Value {
        let line = limit().map_or_else(
            || self.answers.recv().ok(),
            |limit| self.answers.recv_timeout(limit).ok(),
        );
        let line = line.unwrap_or_else(|| panic!("no answer, see {}", self.log.display()));
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{line}: {error}"))
    }

    /// One ask whose answer nobody waits for.
    pub fn send(&mut self, ask: &Value) {
        writeln!(self.asks, "{ask}").unwrap_or_else(|error| panic!("{ask}: {error}"));
        self.asks
            .flush()
            .unwrap_or_else(|error| panic!("{ask}: {error}"));
    }

    /// One ask and its answer, whatever it is.
    pub fn try_ask(&mut self, ask: &Value) -> Value {
        self.send(ask);
        self.next()
    }

    /// One ask that must be done.
    pub fn ask(&mut self, ask: &Value) -> Value {
        let answer = self.try_ask(ask);
        assert!(answer.get("error").is_none(), "{ask} was answered {answer}");
        answer
    }

    pub fn set(&mut self, ty: &str, row: &Value) {
        self.ask(&json!({ "do": "set", "type": ty, "row": row }));
    }

    pub fn del(&mut self, ty: &str, id: &str) {
        self.ask(&json!({ "do": "del", "type": ty, "id": id }));
    }

    /// The rows of a type that the server shows, in the order of their ids.
    pub fn rows(&mut self, ty: &str) -> Vec<Value> {
        let answer = self.ask(&json!({ "do": "rows", "type": ty }));
        let rows = answer.get("rows").and_then(Value::as_array);
        rows.cloned().unwrap_or_default()
    }

    pub fn row(&mut self, ty: &str, id: &str) -> Option<Value> {
        let rows = self.rows(ty).into_iter();
        rows.into_iter()
            .find(|row| row.get("id") == Some(&json!(id)))
    }

    pub fn health(&mut self) -> Value {
        let answer = self.ask(&json!({ "do": "health" }));
        answer.get("health").cloned().unwrap_or_default()
    }

    /// Waits until `check` holds.
    pub fn until(&mut self, what: &str, mut check: impl FnMut(&mut Self) -> bool) {
        let since = Instant::now();
        while !check(self) {
            let is_late = limit().is_some_and(|limit| since.elapsed() > limit);
            if is_late {
                let status = self.ask(&json!({ "do": "status" }));
                let log = self.log.display();
                panic!("not in time: {what}, see {log}. The store says {status}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Ends the process as a power cut does: nothing is flushed or closed.
    pub fn kill(mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

pub fn give(to: &Place, root: &str, write: bool, item_type: Option<&str>) -> Value {
    json!({
        "do": "give",
        "rootType": "ConnectProject",
        "rootId": root,
        "to": to.key,
        "write": write,
        "itemType": item_type,
    })
}

pub fn take(from: &Place, root: &str, item_type: Option<&str>) -> Value {
    json!({
        "do": "remove",
        "rootType": "ConnectProject",
        "rootId": root,
        "to": from.key,
        "itemType": item_type,
    })
}

/// The same change of access, run beside what is asked next. Its answer is
/// among [`besides`] once it has one.
pub fn beside(change: &Value) -> Value {
    let mut ask = change.clone();
    if let Some(ask) = ask.as_object_mut() {
        let kind = ask.insert("do".to_owned(), json!("beside"));
        ask.insert("beside".to_owned(), kind.unwrap_or_default());
    }
    ask
}

/// The answers to the changes that were asked with [`beside`], in the order
/// in which they were answered.
pub fn besides(server: &mut Server) -> Vec<Value> {
    let answer = server.ask(&json!({ "do": "besides" }));
    let answers = answer.get("answers").and_then(Value::as_array);
    answers.cloned().unwrap_or_default()
}

/// Whether the server says that the node of `other` is connected.
pub fn is_connected(server: &mut Server, other: &Place) -> bool {
    let health = server.health();
    let peers = health.get("peers").and_then(Value::as_array).cloned();
    let mut peers = peers.unwrap_or_default().into_iter();
    peers.any(|peer| {
        peer.get("key") == Some(&json!(other.key)) && peer.get("connected") == Some(&json!(true))
    })
}

/// Every row of the types that both programs know, as the server shows them.
pub fn all_rows(server: &mut Server) -> Vec<Vec<Value>> {
    let types = ["ConnectProject", "ConnectNote", "ConnectFile"];
    types.iter().map(|ty| server.rows(ty)).collect()
}

pub fn project(id: &str, name: &str) -> Value {
    json!({ "id": id, "name": name })
}

pub fn note(id: &str, project: &str, text: &str) -> Value {
    json!({ "id": id, "projectId": project, "text": text })
}

pub fn file(id: &str, project: Option<&str>, name: &str) -> Value {
    json!({ "id": id, "projectId": project, "name": name })
}

/// Both places of one run, and its folder.
pub struct Run {
    pub folder: PathBuf,
    pub first: Place,
    pub second: Place,
}

impl Run {
    pub fn new(name: &str) -> Self {
        let (first, second) = programs();
        let folder = scratch(name);
        Self {
            first: Place::new(first, folder.join("first")),
            second: Place::new(second, folder.join("second")),
            folder,
        }
    }

    /// Removes what a run that passed left, unless it is to be kept.
    pub fn end(self) {
        if std::env::var_os("TWO_SERVERS_KEEP").is_none() {
            drop(std::fs::remove_dir_all(&self.folder));
        }
    }
}

/// Waits until both servers show the same row, and gives it.
pub fn same_row(first: &mut Server, second: &mut Server, ty: &str, id: &str) -> Value {
    let mut shown = None;
    first.until(&format!("both show the same {ty} {id}"), |first| {
        shown = first.row(ty, id);
        shown.is_some() && shown == second.row(ty, id)
    });
    shown.unwrap_or_default()
}

/// What a server answers to a write that it refuses.
pub fn refusal(server: &mut Server, ty: &str, row: &Value) -> String {
    let answer = server.try_ask(&json!({ "do": "set", "type": ty, "row": row }));
    let error = answer.get("error").and_then(Value::as_str);
    error.map_or_else(
        || panic!("{ty} {row} was written: {answer}"),
        ToOwned::to_owned,
    )
}

/// The ask that runs the command of the row types.
pub fn write_notes(project: &str, notes: &[&str], text: &str, file: &str, secret: &str) -> Value {
    write_notes_in_parts(project, notes, text, (file, secret), None)
}

/// The same, and the command rests for `pause` milliseconds after the notes,
/// so that a commit of the store falls between its writes.
pub fn write_notes_in_parts(
    project: &str,
    notes: &[&str],
    text: &str,
    (file, secret): (&str, &str),
    pause: Option<u64>,
) -> Value {
    json!({
        "do": "command",
        "name": "WriteConnectNotes",
        "args": {
            "projectId": project,
            "notes": notes,
            "text": text,
            "file": file,
            "secret": secret,
            "pauseMs": pause,
        },
    })
}

/// Whether the server shows every row that the command wrote under a
/// project.
pub fn has_written(
    server: &mut Server,
    project: &str,
    notes: &[&str],
    text: &str,
    file: &str,
) -> bool {
    notes
        .iter()
        .all(|id| server.row("ConnectNote", id) == Some(note(id, project, text)))
        && server.row("ConnectFile", file) == Some(self::file(file, Some(project), text))
}

/// The lines of a server's log that say a write was not stored.
pub fn not_stored(place: &Place) -> Vec<String> {
    let log = std::fs::read_to_string(place.folder.join("log")).unwrap_or_default();
    let lines = log.lines().filter(|line| {
        line.contains("would not accept its own entry") || line.contains("the node refused")
    });
    lines.map(ToOwned::to_owned).collect()
}

/// What the health of a server says of the roots that it did not found
/// and may read no more.
pub fn withdrawn(server: &mut Server) -> Vec<Value> {
    let health = server.health();
    let roots = health.get("roots").and_then(Value::as_array).cloned();
    let roots = roots.unwrap_or_default().into_iter();
    roots
        .filter(|root| root.get("withdrawn") == Some(&json!(true)))
        .collect()
}

/// The rows that the health of `roots` names as changed in vain, as `Type
/// id`, in their order.
pub fn not_counted(roots: &[Value]) -> Vec<String> {
    let named = roots.iter().filter_map(|root| root.get("notCounted"));
    let named = named.filter_map(Value::as_array).flatten();
    let mut rows: Vec<_> = named
        .filter_map(Value::as_str)
        .filter_map(|row| row.split_once(": "))
        .map(|(row, _)| row.to_owned())
        .collect();
    rows.sort();
    rows
}

/// Whether the log of a server says of the row `id` that a change of it does
/// not count.
pub fn log_names(place: &Place, id: &str) -> bool {
    let log = std::fs::read_to_string(place.folder.join("log")).unwrap_or_default();
    log.lines()
        .any(|line| line.contains("does not count") && line.contains(&format!("id={id} ")))
}

/// One write, and why it was refused.
pub fn try_set(server: &mut Server, ty: &str, row: &Value) -> Result<(), String> {
    let answer = server.try_ask(&json!({ "do": "set", "type": ty, "row": row }));
    answer
        .get("error")
        .map_or(Ok(()), |why| Err(why.to_string()))
}

pub fn rest(millis: u64) {
    std::thread::sleep(Duration::from_millis(millis));
}

/// Whether a server has the project `id`. A row that names a project which
/// the server does not have stays with that server for good, so a holder
/// writes below a project only once it has it.
pub fn knows(server: &mut Server, id: &str) -> bool {
    server.row("ConnectProject", id).is_some()
}

/// Whether a server shows the note `id`.
pub fn shows(server: &mut Server, id: &str) -> bool {
    server.row("ConnectNote", id).is_some()
}

/// Sends a signal to a server, as `-STOP`.
pub fn signal(server: &Server, name: &str) {
    let pid = server.child.id().to_string();
    let done = Command::new("kill").arg(name).arg(pid).status();
    assert!(done.is_ok_and(|status| status.success()), "kill {name}");
}

/// Both servers with the project `p1` and its note `n1` of the first, which
/// the second may write and has written `n2` to.
pub fn shared(run: &Run) -> (Server, Server) {
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second may write", |second| {
        if !knows(second, "p1") {
            return false;
        }
        try_set(second, "ConnectNote", &note("n2", "p1", "of the second")).is_ok()
    });
    first.until("the first shows it", |first| shows(first, "n2"));
    (first, second)
}

/// The lines of a server's log that say a change of access was stated
/// before a holder had answered.
pub fn not_answered(place: &Place) -> Vec<String> {
    let log = std::fs::read_to_string(place.folder.join("log")).unwrap_or_default();
    let lines = log.lines().filter(|line| line.contains("is stated now"));
    lines.map(ToOwned::to_owned).collect()
}
