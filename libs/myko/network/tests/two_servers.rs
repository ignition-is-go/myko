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

    /// The same program and data at another port, where no peer looks for it.
    fn elsewhere(&self) -> Self {
        Self {
            program: self.program.clone(),
            folder: self.folder.clone(),
            port: free_port(),
            key: self.key.clone(),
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

    /// One ask whose answer nobody waits for.
    fn send(&mut self, ask: &Value) {
        writeln!(self.asks, "{ask}").unwrap_or_else(|error| panic!("{ask}: {error}"));
        self.asks
            .flush()
            .unwrap_or_else(|error| panic!("{ask}: {error}"));
    }

    /// One ask and its answer, whatever it is.
    fn try_ask(&mut self, ask: &Value) -> Value {
        self.send(ask);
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
            if is_late {
                let status = self.ask(&json!({ "do": "status" }));
                let log = self.log.display();
                panic!("not in time: {what}, see {log}. The store says {status}");
            }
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

fn take(from: &Place, root: &str, item_type: Option<&str>) -> Value {
    json!({
        "do": "remove",
        "rootType": "ConnectProject",
        "rootId": root,
        "to": from.key,
        "itemType": item_type,
    })
}

/// Whether the server says that the node of `other` is connected.
fn is_connected(server: &mut Server, other: &Place) -> bool {
    let health = server.health();
    let peers = health.get("peers").and_then(Value::as_array).cloned();
    let mut peers = peers.unwrap_or_default().into_iter();
    peers.any(|peer| {
        peer.get("key") == Some(&json!(other.key)) && peer.get("connected") == Some(&json!(true))
    })
}

/// Every row of the types that both programs know, as the server shows them.
fn all_rows(server: &mut Server) -> Vec<Vec<Value>> {
    let types = ["ConnectProject", "ConnectNote", "ConnectFile"];
    types.iter().map(|ty| server.rows(ty)).collect()
}

fn project(id: &str, name: &str) -> Value {
    json!({ "id": id, "name": name })
}

fn note(id: &str, project: &str, text: &str) -> Value {
    json!({ "id": id, "projectId": project, "text": text })
}

fn file(id: &str, project: Option<&str>, name: &str) -> Value {
    json!({ "id": id, "projectId": project, "name": name })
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

/// Waits until both servers show the same row, and gives it.
fn same_row(first: &mut Server, second: &mut Server, ty: &str, id: &str) -> Value {
    let mut shown = None;
    first.until(&format!("both show the same {ty} {id}"), |first| {
        shown = first.row(ty, id);
        shown.is_some() && shown == second.row(ty, id)
    });
    shown.unwrap_or_default()
}

/// What a server answers to a write that it refuses.
fn refusal(server: &mut Server, ty: &str, row: &Value) -> String {
    let answer = server.try_ask(&json!({ "do": "set", "type": ty, "row": row }));
    let error = answer.get("error").and_then(Value::as_str);
    error.map_or_else(
        || panic!("{ty} {row} was written: {answer}"),
        ToOwned::to_owned,
    )
}

#[test]
fn a_write_grant_sends_the_holders_changes_back() {
    let run = Run::new("write");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // On a whole root.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.ask(&give(&run.second, "p1", false, None));
    second.until("the second shows the note", |second| {
        second.row("ConnectNote", "n1").is_some()
    });
    // Reading is not writing.
    let why = refusal(&mut second, "ConnectNote", &note("n1", "p1", "not allowed"));
    assert!(why.contains("another principal owns"), "{why}");
    assert_eq!(
        second.row("ConnectNote", "n1"),
        first.row("ConnectNote", "n1")
    );
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second may write the note", |second| {
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("n1", "p1", "changed at the second") });
        second.try_ask(&ask).get("error").is_none()
    });
    let shown = same_row(&mut first, &mut second, "ConnectNote", "n1");
    assert_eq!(shown, note("n1", "p1", "changed at the second"));
    // A type of a package that only the holder links: the owner did not
    // open the project for it, and only the owner does that.
    let light = json!({ "id": "h1", "projectId": "p1", "name": "of the second alone" });
    let why = refusal(&mut second, "HouseLight", &light);
    assert!(
        why.contains("has not opened the root for the package"),
        "{why}"
    );
    assert_eq!(second.row("HouseLight", "h1"), None);
    // A row that the holder makes, the root row itself, and a removal.
    second.set("ConnectNote", &note("n2", "p1", "made at the second"));
    second.set("ConnectProject", &project("p1", "renamed at the second"));
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectNote", "n2"),
        note("n2", "p1", "made at the second")
    );
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectProject", "p1"),
        project("p1", "renamed at the second")
    );
    second.del("ConnectNote", "n2");
    first.until("the first shows the removal", |first| {
        first.row("ConnectNote", "n2").is_none()
    });
    // Both change one row at once, and end on the same one.
    first.set("ConnectNote", &note("n1", "p1", "at once, the first"));
    second.set("ConnectNote", &note("n1", "p1", "at once, the second"));
    first.set("ConnectNote", &note("n3", "p1", "after it"));
    second.until("the second shows what came after", |second| {
        second.row("ConnectNote", "n3").is_some()
    });
    second.set("ConnectNote", &note("n4", "p1", "and after that"));
    first.until("the first shows what came after", |first| {
        first.row("ConnectNote", "n4").is_some()
    });
    let shown = same_row(&mut first, &mut second, "ConnectNote", "n1");
    let text = shown
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(text.starts_with("at once, the "), "{shown}");

    // On one type of a root.
    first.set("ConnectProject", &project("p2", "of the first"));
    first.set("ConnectNote", &note("m1", "p2", "written at the first"));
    first.ask(&give(&run.second, "p2", false, None));
    first.ask(&give(&run.second, "p2", true, Some("ConnectNote")));
    second.until("the second may write a note of the project", |second| {
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("m1", "p2", "changed at the second") });
        second.row("ConnectNote", "m1").is_some() && second.try_ask(&ask).get("error").is_none()
    });
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectNote", "m1"),
        note("m1", "p2", "changed at the second")
    );
    let renamed = project("p2", "renamed at the second");
    let why = refusal(&mut second, "ConnectProject", &renamed);
    assert!(why.contains("another principal owns"), "{why}");
    assert_eq!(
        first.row("ConnectProject", "p2"),
        Some(project("p2", "of the first"))
    );

    first.kill();
    second.kill();
    run.end();
}

#[test]
fn a_row_below_an_optional_field_is_shared_only_with_a_parent() {
    let run = Run::new("below");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // The first owns the projects. The second may read one, and write the
    // files of it and nothing else.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectProject", &project("p2", "another of the first"));
    first.ask(&give(&run.second, "p1", false, None));
    first.ask(&give(&run.second, "p1", true, Some("ConnectFile")));
    first.ask(&give(&run.second, "p2", false, None));
    first.ask(&give(&run.second, "p2", true, Some("ConnectFile")));
    second.until("the second shows the projects", |second| {
        second.row("ConnectProject", "p1").is_some() && second.row("ConnectProject", "p2").is_some()
    });

    // A file with no project stays where it was made.
    second.set("ConnectFile", &file("f0", None, "of nobody"));
    // A file of the project, made by the side that does not own the project.
    second.until("the second may write a file of the project", |second| {
        let ask = json!({ "do": "set", "type": "ConnectFile", "row": file("f1", Some("p1"), "of the project") });
        second.try_ask(&ask).get("error").is_none()
    });
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectFile", "f1"),
        file("f1", Some("p1"), "of the project")
    );
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "renamed by the owner"),
    );
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectFile", "f1"),
        file("f1", Some("p1"), "renamed by the owner")
    );
    assert_eq!(first.row("ConnectFile", "f0"), None);
    assert_eq!(
        second.row("ConnectFile", "f0"),
        Some(file("f0", None, "of nobody"))
    );

    // A file does not change its root in silence: a first project, another
    // project and no project any more are each refused, and say why.
    for moved in [
        file("f0", Some("p1"), "of nobody"),
        file("f1", Some("p2"), "renamed by the owner"),
        file("f1", None, "renamed by the owner"),
    ] {
        let why = refusal(&mut second, "ConnectFile", &moved);
        assert!(why.contains("keeps its root"), "{moved}: {why}");
    }
    assert_eq!(
        second.row("ConnectFile", "f0"),
        Some(file("f0", None, "of nobody"))
    );
    assert_eq!(
        second.row("ConnectFile", "f1"),
        Some(file("f1", Some("p1"), "renamed by the owner"))
    );

    // The removal of the project removes no file.
    first.del("ConnectProject", "p1");
    second.until("the second shows the removal of the project", |second| {
        second.row("ConnectProject", "p1").is_none()
    });
    first.set("ConnectProject", &project("p3", "a later one"));
    first.ask(&give(&run.second, "p3", false, None));
    second.until("the second shows what came later", |second| {
        second.row("ConnectProject", "p3").is_some()
    });
    for server in [&mut first, &mut second] {
        assert_eq!(
            server.row("ConnectFile", "f1"),
            Some(file("f1", Some("p1"), "renamed by the owner"))
        );
    }

    first.kill();
    second.kill();
    run.end();
}

/// The ask that runs the command of the row types.
fn write_notes(project: &str, notes: &[&str], text: &str, file: &str, secret: &str) -> Value {
    write_notes_in_parts(project, notes, text, (file, secret), None)
}

/// The same, and the command rests for `pause` milliseconds after the notes,
/// so that a commit of the store falls between its writes.
fn write_notes_in_parts(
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
fn has_written(server: &mut Server, project: &str, notes: &[&str], text: &str, file: &str) -> bool {
    notes
        .iter()
        .all(|id| server.row("ConnectNote", id) == Some(note(id, project, text)))
        && server.row("ConnectFile", file) == Some(self::file(file, Some(project), text))
}

/// The lines of a server's log that say a write was not stored.
fn not_stored(place: &Place) -> Vec<String> {
    let log = std::fs::read_to_string(place.folder.join("log")).unwrap_or_default();
    let lines = log.lines().filter(|line| {
        line.contains("would not accept its own entry") || line.contains("the node refused")
    });
    lines.map(ToOwned::to_owned).collect()
}

#[test]
fn a_command_of_a_holder_writes_under_the_root_of_the_owner_and_its_own() {
    let run = Run::new("command");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // The owner writes the root row and nothing else, and its own command.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.ask(&give(&run.second, "p1", true, None));
    first.ask(&write_notes(
        "p1",
        &["a1", "a2"],
        "by the owner",
        "af",
        "as",
    ));
    second.until(
        "the second shows what the owner's command wrote",
        |second| has_written(second, "p1", &["a1", "a2"], "by the owner", "af"),
    );

    // The holder writes with a command: several rows under the root of the
    // owner, and one that stays under its own.
    let ask = write_notes("p1", &["b1", "b2", "b3"], "by the holder", "bf", "bs");
    second.until("the second may write under the project", |second| {
        second.try_ask(&ask).get("error").is_none()
    });
    assert!(has_written(
        &mut second,
        "p1",
        &["b1", "b2", "b3"],
        "by the holder",
        "bf"
    ));
    first.until("the first shows what the holder's command wrote", |first| {
        has_written(first, "p1", &["b1", "b2", "b3"], "by the holder", "bf")
    });
    let secret = json!({ "id": "bs", "text": "by the holder" });
    assert_eq!(second.row("ConnectSecret", "bs"), Some(secret.clone()));
    assert_eq!(first.row("ConnectSecret", "bs"), None);

    // What was answered is there after a kill, at the holder and the owner.
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert!(has_written(
        &mut second,
        "p1",
        &["b1", "b2", "b3"],
        "by the holder",
        "bf"
    ));
    assert_eq!(second.row("ConnectSecret", "bs"), Some(secret));
    first.kill();
    let mut first = run.first.start(&[&run.second]);
    assert!(has_written(
        &mut first,
        "p1",
        &["b1", "b2", "b3"],
        "by the holder",
        "bf"
    ));
    assert!(has_written(
        &mut first,
        "p1",
        &["a1", "a2"],
        "by the owner",
        "af"
    ));
    // And a command after the start is taken as before.
    let ask = write_notes("p1", &["b4"], "after the start", "bf", "bs");
    second.until("the second may write again", |second| {
        second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows the later command", |first| {
        has_written(first, "p1", &["b4"], "after the start", "bf")
    });

    // No store said that it kept something back.
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());

    first.kill();
    second.kill();
    run.end();
}

#[test]
fn a_command_of_a_holder_that_is_stored_in_two_commits_is_stated_and_kept() {
    let run = Run::new("parts");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.ask(&give(&run.second, "p1", true, None));
    let probe = write_notes("p1", &["c0"], "the grant is here", "cf", "cs");
    second.until("the second may write under the project", |second| {
        second.try_ask(&probe).get("error").is_none()
    });

    // A command whose writes fall into two commits of the store is named in
    // the journal as one that is stored in parts. The holder states that
    // under its own root, also for what it wrote under the owner's.
    let parts = Some(700);
    let ask = write_notes_in_parts("p1", &["c1", "c2"], "in two parts", ("cf", "cs"), parts);
    assert_eq!(second.try_ask(&ask).get("error"), None);
    assert!(has_written(
        &mut second,
        "p1",
        &["c1", "c2"],
        "in two parts",
        "cf"
    ));
    first.until("the first shows the command in two parts", |first| {
        has_written(first, "p1", &["c1", "c2"], "in two parts", "cf")
    });
    let secret = json!({ "id": "cs", "text": "in two parts" });
    assert_eq!(second.row("ConnectSecret", "cs"), Some(secret.clone()));
    // The owner does the same, where it states it under the project too.
    let ask = write_notes_in_parts("p1", &["d1"], "of the owner in parts", ("df", "ds"), parts);
    assert_eq!(first.try_ask(&ask).get("error"), None);
    second.until(
        "the second shows the owner's command in two parts",
        |second| has_written(second, "p1", &["d1"], "of the owner in parts", "df"),
    );
    // Both start again with all of it.
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert!(has_written(
        &mut second,
        "p1",
        &["c1", "c2"],
        "in two parts",
        "cf"
    ));
    assert_eq!(second.row("ConnectSecret", "cs"), Some(secret));
    first.kill();
    let mut first = run.first.start(&[&run.second]);
    assert!(has_written(
        &mut first,
        "p1",
        &["c1", "c2"],
        "in two parts",
        "cf"
    ));
    assert!(has_written(
        &mut first,
        "p1",
        &["d1"],
        "of the owner in parts",
        "df"
    ));

    // No store said that it kept something back.
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());

    first.kill();
    second.kill();
    run.end();
}

#[test]
fn a_command_of_a_holder_that_a_kill_cuts_is_named_with_its_rows() {
    let run = Run::new("cut");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.ask(&give(&run.second, "p1", true, None));
    let probe = write_notes("p1", &["e0"], "the grant is here", "ef", "es");
    second.until("the second may write under the project", |second| {
        second.try_ask(&probe).get("error").is_none()
    });

    // The command writes two notes under the root of the owner and rests.
    // The store commits them, and the holder is killed before the rest.
    let ask = write_notes_in_parts("p1", &["e1", "e2"], "cut", ("ef", "es"), Some(600_000));
    second.send(&ask);
    first.until("the first shows the part that was stored", |first| {
        ["e1", "e2"]
            .iter()
            .all(|id| first.row("ConnectNote", id) == Some(note(id, "p1", "cut")))
    });
    second.kill();

    // The holder names the command with the rows that it wrote under the
    // owner's root, which it could state only under its own.
    let mut second = run.second.start(&[&run.first]);
    let interrupted = second.ask(&json!({ "do": "interrupted" }));
    let expected = json!([{
        "command": "WriteConnectNotes",
        "rows": ["ConnectNote e1", "ConnectNote e2"],
    }]);
    assert_eq!(interrupted.get("interrupted"), Some(&expected));
    // The rows stay, here and at the owner, and what came after the rest was
    // never written.
    assert_eq!(
        second.row("ConnectNote", "e1"),
        Some(note("e1", "p1", "cut"))
    );
    assert_eq!(
        second.row("ConnectFile", "ef"),
        Some(file("ef", Some("p1"), "the grant is here"))
    );
    assert_eq!(
        first.row("ConnectNote", "e2"),
        Some(note("e2", "p1", "cut"))
    );
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());

    first.kill();
    second.kill();
    run.end();
}

#[test]
fn a_removed_grant_stops_the_copying_and_hides_the_rows() {
    let run = Run::new("removed");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    let of_p1 = [
        ("ConnectProject", "p1"),
        ("ConnectNote", "n1"),
        ("ConnectFile", "f1"),
    ];

    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "a file of the project"),
    );
    first.ask(&give(&run.second, "p1", true, None));
    second.until(
        "the second shows the project and what is below it",
        |second| of_p1.iter().all(|(ty, id)| second.row(ty, id).is_some()),
    );
    second.until("the second may write", |second| {
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("n2", "p1", "made at the second") });
        second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows what the second made", |first| {
        first.row("ConnectNote", "n2").is_some()
    });

    // The access goes while both run. The holder shows none of the rows, the
    // file below the project included, and writes none.
    first.ask(&take(&run.second, "p1", None));
    second.until("the second shows nothing of the project", |second| {
        of_p1.iter().all(|(ty, id)| second.row(ty, id).is_none())
            && second.row("ConnectNote", "n2").is_none()
    });
    let why = refusal(&mut second, "ConnectNote", &note("n3", "p1", "too late"));
    assert!(
        why.contains("another principal owns") || why.contains("no such row"),
        "{why}"
    );

    // What comes later is not copied. A later root, which the second may
    // read, shows that it had the time to.
    first.set(
        "ConnectNote",
        &note("n1", "p1", "changed after the removal"),
    );
    first.set("ConnectNote", &note("n4", "p1", "made after the removal"));
    first.set(
        "ConnectFile",
        &file("f2", Some("p1"), "a file after the removal"),
    );
    first.set("ConnectProject", &project("p2", "a later one"));
    first.set("ConnectNote", &note("m1", "p2", "of the later one"));
    first.ask(&give(&run.second, "p2", false, None));
    second.until("the second shows the later project", |second| {
        second.row("ConnectNote", "m1").is_some()
    });
    assert_eq!(
        second.rows("ConnectProject"),
        vec![project("p2", "a later one")]
    );
    assert_eq!(
        second.rows("ConnectNote"),
        vec![note("m1", "p2", "of the later one")]
    );
    assert_eq!(second.rows("ConnectFile"), Vec::<Value>::new());
    // What the holder wrote while it could stays with the owner.
    assert_eq!(
        first.row("ConnectNote", "n2"),
        Some(note("n2", "p1", "made at the second"))
    );

    // Access that is given again brings the rows back as they are now.
    first.ask(&give(&run.second, "p1", false, None));
    second.until("the second shows the project again", |second| {
        second.row("ConnectNote", "n1") == Some(note("n1", "p1", "changed after the removal"))
            && second.row("ConnectNote", "n4").is_some()
            && second.row("ConnectFile", "f2").is_some()
    });
    assert_eq!(all_rows(&mut second), all_rows(&mut first));

    first.kill();
    second.kill();
    run.end();
}

/// What the health of a server says of the roots that it did not found
/// and may read no more.
fn withdrawn(server: &mut Server) -> Vec<Value> {
    let health = server.health();
    let roots = health.get("roots").and_then(Value::as_array).cloned();
    let roots = roots.unwrap_or_default().into_iter();
    roots
        .filter(|root| root.get("withdrawn") == Some(&json!(true)))
        .collect()
}

#[test]
fn a_holder_that_was_away_learns_that_its_grant_is_gone() {
    let run = Run::new("away");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    let of_p1 = [
        ("ConnectProject", "p1"),
        ("ConnectNote", "n1"),
        ("ConnectNote", "n2"),
        ("ConnectNote", "n3"),
        ("ConnectFile", "f1"),
    ];

    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "a file of the project"),
    );
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second may write", |second| {
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("n2", "p1", "made at the second") });
        second.row("ConnectFile", "f1").is_some() && second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows what the second made", |first| {
        first.row("ConnectNote", "n2").is_some()
    });
    assert_eq!(withdrawn(&mut second), Vec::<Value>::new());

    // The access goes while the holder does not run.
    second.kill();
    first.ask(&take(&run.second, "p1", None));
    first.set("ConnectNote", &note("n4", "p1", "made after the removal"));

    // The holder runs where the owner does not find it. It knows of no
    // removal, so it shows the rows and writes below the project.
    let away = run.second.elsewhere();
    let mut second = away.start(&[]);
    assert!(second.row("ConnectNote", "n1").is_some());
    second.set("ConnectNote", &note("n3", "p1", "made while away"));
    second.set("ConnectNote", &note("n2", "p1", "changed while away"));
    second.kill();

    // It comes back and learns of the removal. It shows none of the rows,
    // the ones that it wrote while away included.
    let mut second = run.second.start(&[&run.first]);
    second.until("the second shows nothing of the project", |second| {
        of_p1.iter().all(|(ty, id)| second.row(ty, id).is_none())
    });
    let why = refusal(&mut second, "ConnectNote", &note("n5", "p1", "too late"));
    assert!(
        why.contains("another principal owns") || why.contains("no such row"),
        "{why}"
    );
    // Its health names the root and what nobody took.
    let mut health = Vec::new();
    second.until("the health of the second names the removal", |second| {
        health = withdrawn(second);
        !health.is_empty()
    });
    let not_taken: Vec<_> = health.iter().map(|root| root.get("notTaken")).collect();
    assert_eq!(
        not_taken,
        [Some(&json!(["ConnectNote n2", "ConnectNote n3"]))],
        "{health:?}"
    );

    // Nothing comes later, and nobody takes what it wrote while away. A
    // later root, which the second may read, shows that there was the time.
    first.set(
        "ConnectNote",
        &note("n1", "p1", "changed after the removal"),
    );
    first.set("ConnectProject", &project("p2", "a later one"));
    first.set("ConnectNote", &note("m1", "p2", "of the later one"));
    first.ask(&give(&run.second, "p2", true, None));
    second.until("the second writes below the later project", |second| {
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("m2", "p2", "made at the second") });
        second.row("ConnectNote", "m1").is_some() && second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows what the second made later", |first| {
        first.row("ConnectNote", "m2").is_some()
    });
    assert_eq!(
        second.rows("ConnectNote"),
        vec![
            note("m1", "p2", "of the later one"),
            note("m2", "p2", "made at the second"),
        ]
    );
    assert_eq!(first.row("ConnectNote", "n3"), None);
    assert_eq!(
        first.row("ConnectNote", "n2"),
        Some(note("n2", "p1", "made at the second"))
    );

    // The removal is known after another start as well.
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    second.until("the second shows the later project again", |second| {
        second.row("ConnectNote", "m2").is_some()
    });
    assert!(of_p1.iter().all(|(ty, id)| second.row(ty, id).is_none()));
    second.until("the health names the removal after a start", |second| {
        withdrawn(second).len() == 1
    });
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
}

#[test]
fn a_grant_for_one_type_goes_while_the_one_for_another_stays() {
    let run = Run::new("one-type");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "a file of the project"),
    );
    first.ask(&give(&run.second, "p1", false, Some("ConnectProject")));
    first.ask(&give(&run.second, "p1", true, Some("ConnectNote")));
    first.ask(&give(&run.second, "p1", true, Some("ConnectFile")));
    second.until("the second writes a note and a file", |second| {
        let note = json!({ "do": "set", "type": "ConnectNote", "row": note("n2", "p1", "made at the second") });
        let file = json!({ "do": "set", "type": "ConnectFile", "row": file("f2", Some("p1"), "made at the second") });
        second.row("ConnectNote", "n1").is_some()
            && second.row("ConnectFile", "f1").is_some()
            && second.try_ask(&note).get("error").is_none()
            && second.try_ask(&file).get("error").is_none()
    });
    first.until("the first shows both", |first| {
        first.row("ConnectNote", "n2").is_some() && first.row("ConnectFile", "f2").is_some()
    });

    // The grant for the notes goes. The holder shows no note and writes
    // none. The files are as before.
    first.ask(&take(&run.second, "p1", Some("ConnectNote")));
    second.until("the second shows no note", |second| {
        second.rows("ConnectNote").is_empty()
    });
    let why = refusal(&mut second, "ConnectNote", &note("n3", "p1", "too late"));
    assert!(
        why.contains("another principal owns") || why.contains("no such row"),
        "{why}"
    );
    assert_eq!(second.rows("ConnectFile").len(), 2);
    assert_eq!(withdrawn(&mut second), Vec::<Value>::new());

    // A file still goes both ways, and no change of a note reaches the holder.
    first.set(
        "ConnectNote",
        &note("n1", "p1", "changed after the removal"),
    );
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "changed after the removal"),
    );
    second.until("the second shows the changed file", |second| {
        second.row("ConnectFile", "f1") == Some(file("f1", Some("p1"), "changed after the removal"))
    });
    second.set(
        "ConnectFile",
        &file("f3", Some("p1"), "made after the removal"),
    );
    first.until("the first shows the later file of the second", |first| {
        first.row("ConnectFile", "f3").is_some()
    });
    assert_eq!(second.rows("ConnectNote"), Vec::<Value>::new());
    assert_eq!(first.rows("ConnectNote").len(), 2);
    assert_eq!(first.row("ConnectNote", "n3"), None);
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());
}

#[test]
fn a_read_grant_over_a_write_grant_takes_the_writing_away() {
    let run = Run::new("read-over-write");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    let may_write = |second: &mut Server, id: &str| {
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note(id, "p1", "made at the second") });
        second.try_ask(&ask).get("error").is_none()
    };

    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second may write", |second| {
        second.row("ConnectNote", "n1").is_some() && may_write(second, "n2")
    });
    first.until("the first shows what the second made", |first| {
        first.row("ConnectNote", "n2").is_some()
    });

    // A holder has one grant for a scope, and the later one counts. The
    // holder reads on and writes no more.
    // The command is answered when the holder has stopped, so its next
    // write is refused at once.
    first.ask(&give(&run.second, "p1", false, None));
    let why = refusal(&mut second, "ConnectNote", &note("n3", "p1", "too late"));
    assert!(why.contains("another principal owns"), "{why}");
    first.set("ConnectNote", &note("n1", "p1", "changed after the change"));
    second.until("the second still reads", |second| {
        second.row("ConnectNote", "n1") == Some(note("n1", "p1", "changed after the change"))
    });
    assert_eq!(second.row("ConnectNote", "n3"), None);
    assert_eq!(first.row("ConnectNote", "n3"), None);
    assert_eq!(second.rows("ConnectNote").len(), 2);

    // A write grant over the read grant gives the writing back.
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second may write again", |second| {
        may_write(second, "n4")
    });
    first.until("the first shows what the second made then", |first| {
        first.row("ConnectNote", "n4").is_some()
    });
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one course of kills and starts, read from top to bottom"
)]
fn both_catch_up_after_a_kill_and_a_restart() {
    let run = Run::new("restart");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // The first owns `p1` and lets the second write it. The second owns `p2`
    // and lets the first read it.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.ask(&give(&run.second, "p1", true, None));
    second.set("ConnectProject", &project("p2", "of the second"));
    second.set("ConnectNote", &note("m1", "p2", "written at the second"));
    second.ask(&give(&run.first, "p2", false, None));
    second.until("the second may write under the first's project", |second| {
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("n2", "p1", "made at the second") });
        second.row("ConnectNote", "n1").is_some() && second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows all of it", |first| {
        first.row("ConnectNote", "m1").is_some() && first.row("ConnectNote", "n2").is_some()
    });

    // The second is killed. The first goes on writing.
    second.kill();
    first.set(
        "ConnectNote",
        &note("n1", "p1", "changed while the second was down"),
    );
    first.set(
        "ConnectNote",
        &note("n3", "p1", "made while the second was down"),
    );
    first.del("ConnectNote", "n2");
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "made while the second was down"),
    );
    let mut second = run.second.start(&[&run.first]);
    // What it held is there at once, its own rows and those of the first.
    assert_eq!(
        second.row("ConnectNote", "m1"),
        Some(note("m1", "p2", "written at the second"))
    );
    assert_eq!(
        second.row("ConnectProject", "p1"),
        Some(project("p1", "of the first"))
    );
    second.until("the second caught up", |second| {
        second.row("ConnectNote", "n3").is_some()
            && second.row("ConnectNote", "n2").is_none()
            && second.row("ConnectFile", "f1").is_some()
            && second.row("ConnectNote", "n1")
                == Some(note("n1", "p1", "changed while the second was down"))
    });
    first.until("the first says that the second is back", |first| {
        is_connected(first, &run.second)
    });

    // The first is killed. The second goes on writing, under its own root and
    // under the one of the first.
    first.kill();
    second.set(
        "ConnectNote",
        &note("m2", "p2", "made while the first was down"),
    );
    second.set(
        "ConnectNote",
        &note("m1", "p2", "changed while the first was down"),
    );
    second.set(
        "ConnectNote",
        &note("n4", "p1", "made under the first's root"),
    );
    second.set(
        "ConnectNote",
        &note("n3", "p1", "changed under the first's root"),
    );
    second.del("ConnectFile", "f1");
    let mut first = run.first.start(&[&run.second]);
    assert_eq!(
        first.row("ConnectNote", "n1"),
        Some(note("n1", "p1", "changed while the second was down"))
    );
    assert_eq!(
        first.row("ConnectProject", "p2"),
        Some(project("p2", "of the second"))
    );
    first.until("the first caught up", |first| {
        first.row("ConnectNote", "m2").is_some()
            && first.row("ConnectNote", "n4").is_some()
            && first.row("ConnectFile", "f1").is_none()
            && first.row("ConnectNote", "m1")
                == Some(note("m1", "p2", "changed while the first was down"))
            && first.row("ConnectNote", "n3")
                == Some(note("n3", "p1", "changed under the first's root"))
    });
    second.until("the second says that the first is back", |second| {
        is_connected(second, &run.first)
    });

    // Nothing that was answered is missing, and both show the same.
    let expected = vec![
        vec![
            project("p1", "of the first"),
            project("p2", "of the second"),
        ],
        vec![
            note("m1", "p2", "changed while the first was down"),
            note("m2", "p2", "made while the first was down"),
            note("n1", "p1", "changed while the second was down"),
            note("n3", "p1", "changed under the first's root"),
            note("n4", "p1", "made under the first's root"),
        ],
        vec![],
    ];
    assert_eq!(all_rows(&mut first), expected);
    assert_eq!(all_rows(&mut second), expected);

    // Both are killed, and each starts alone with what it held.
    first.kill();
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert_eq!(all_rows(&mut second), expected);
    second.kill();
    let mut first = run.first.start(&[&run.second]);
    assert_eq!(all_rows(&mut first), expected);
    first.kill();
    run.end();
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
    assert!(is_connected(&mut first, &run.second), "{}", first.health());
    assert!(is_connected(&mut second, &run.first), "{}", second.health());

    first.kill();
    second.kill();
    run.end();
}
