//! A disk that returns other bytes than it was given, under a closed store and
//! under one that runs. Whatever was damaged, every call answers rightly or
//! with an error, none panics and none hangs. Damage to the index costs the
//! index alone. Damage to the journal is named.
//!
//! The first cases clear the byte that says what kind of page a page of the
//! index is. That made redb panic in the thread that read a history. The next
//! swap a page with the one after it, so that a page can lead back to itself.
//! That made redb panic in the store's thread, and once more as it unwound,
//! which ended the process. The others are drawn.
//!
//! `MYKO_NODE_STORE_DAMAGES` sets how many times a file is damaged, and
//! `MYKO_NODE_STORE_DAMAGE_FROM` the first of them, to repeat one.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

mod common;

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::{BufRead as _, BufReader},
    os::unix::fs::FileExt as _,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, atomic::Ordering, mpsc},
    time::{Duration, Instant, SystemTime},
};

use item::{WornRow, WornRowId};
use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::undo::UndoTransaction,
    identity::UserId,
    prelude::*,
    request::RequestContext,
    server::{HandlerRegistry, HistoryEntityKey},
    wire::QueryWindow,
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};

mod item {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct WornRow {
        pub x: i64,
        pub text: String,
    }
}

const COUNT_ENV: &str = "MYKO_NODE_STORE_DAMAGES";
const FROM_ENV: &str = "MYKO_NODE_STORE_DAMAGE_FROM";
const CHILD_ENV: &str = "MYKO_NODE_STORE_DAMAGE_CHILD";
const JOURNAL: &str = "journal.redb";
const INDEX: &str = "history.redb";
const ROWS: u64 = 9;
const PAGE: usize = 4096;
/// How long one case may take.
const LIMIT: Duration = Duration::from_secs(120);

struct Allow;
impl Authorizer for Allow {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
}

fn command(server: &MykoServer, tx: &str) -> CommandContext {
    let session = AuthSession::new(
        AuthenticatedIdentity {
            user_id: Some("ann".into()),
            principal: Principal {
                issuer: "test".into(),
                subject: "ann".into(),
                kind: PrincipalKind::User,
            },
            client_id: None,
            scopes: vec![],
            delegation: vec![],
            claims: serde_json::Value::Null,
            expires_at: SystemTime::now() + Duration::from_hours(1),
        },
        Arc::new(Allow),
    );
    let request = RequestContext::from_client(tx.into(), "socket".into(), server.host_id)
        .with_auth(Some(session));
    CommandContext::new("Edit".into(), Arc::new(request), Arc::new(server.ctx()))
}

/// `flush_limit` is how long a close goes on with a journal that stays
/// damaged.
fn options(flush_limit: Duration) -> StoreOptions {
    StoreOptions {
        retry_delay: Duration::from_millis(20),
        flush_limit: Some(flush_limit),
        ..StoreOptions::default()
    }
}

fn row(step: u64, at: u64) -> WornRow {
    WornRow {
        id: format!("r{}", (step * 5 + at) % ROWS).as_str().into(),
        x: i64::try_from(step).unwrap(),
        text: "text ".repeat(usize::try_from(step % 40).unwrap()),
    }
}

fn edit(server: &MykoServer, step: u64) {
    let context = command(server, &format!("t{step}"));
    for at in 0..=step % 3 {
        // The rows a server shows are not what this asks about.
        drop(context.emit_set(&row(step, at)));
    }
}

fn undo(server: &MykoServer, step: u64) -> Result<(), String> {
    UndoTransaction {
        transaction_id: format!("t{step}"),
    }
    .execute(command(server, &format!("u{step}")))
    .map(drop)
    .map_err(|error| error.message)
}

fn stopped(why: &str) -> bool {
    why.contains("the node stopped, because its journal cannot be read any more")
}

type Answers = Vec<(String, Result<String, String>)>;

/// What the history says of every row and of every transaction.
fn answers(store: &NodeStore) -> Answers {
    let history = store.history().unwrap();
    let user = UserId::from("ann");
    let mut said = Vec::new();
    let page = history.user_transaction_page(&user, None, 200);
    for tx in page.iter().flatten().step_by(5) {
        let found = history.user_transaction_history(&user, &tx.transaction_id, &[]);
        said.push((
            format!("history {}", tx.transaction_id),
            found.map(|found| format!("{found:?}")),
        ));
    }
    said.push(("page".to_owned(), page.map(|page| format!("{page:?}"))));
    for id in 0..ROWS {
        let key = HistoryEntityKey::new(WornRow::ENTITY_NAME_STATIC, format!("r{id}"));
        let window = QueryWindow {
            offset: 0,
            limit: 4,
        };
        let page = history.entity_history_page(&key, &window);
        said.push((format!("row {id}"), page.map(|page| format!("{page:?}"))));
    }
    let now = chrono::Utc::now().to_rfc3339();
    let past = history.replay_to_store(&now, &HandlerRegistry::new());
    said.push((
        "replay".to_owned(),
        past.map(|past| {
            (0..ROWS).fold(String::new(), |mut text, id| {
                let row = past
                    .get(WornRow::ENTITY_NAME_STATIC)
                    .and_then(|rows| rows.get_value(&Arc::from(format!("r{id}"))))
                    .map(|row| row.to_value().to_string());
                write!(text, "{row:?} ").unwrap();
                text
            })
        }),
    ));
    said
}

fn shown(server: &MykoServer) -> Vec<Option<(i64, String)>> {
    (0..ROWS)
        .map(|id| {
            let id = WornRowId::from(Arc::<str>::from(format!("r{id}")));
            let row = server.ctx().entity_snapshot::<WornRow>(&id)?;
            Some((row.x, row.text.clone()))
        })
        .collect()
}

fn draw(state: &mut u64) -> usize {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(0x9e37_79b9_7f4a_7c15);
    usize::try_from(*state >> 33).unwrap()
}

/// The pages of `bytes` that hold anything.
fn used(bytes: &[u8]) -> Vec<usize> {
    let pages = bytes.chunks(PAGE).enumerate();
    pages
        .filter(|(_, page)| page.iter().any(|byte| *byte != 0))
        .map(|(at, _)| at)
        .collect()
}

/// Puts each of two pages of `whole` where the other one is.
fn swap(out: &mut [u8], whole: &[u8], first: usize, second: usize) {
    out[first..first + PAGE].copy_from_slice(&whole[second..second + PAGE]);
    out[second..second + PAGE].copy_from_slice(&whole[first..first + PAGE]);
}

/// `bytes` with one damage, and what it was.
fn damaged(bytes: &[u8], state: &mut u64) -> (Vec<u8>, String) {
    let used = used(bytes);
    let mut out = bytes.to_vec();
    let page = |state: &mut u64| used[draw(state) % used.len()] * PAGE;
    let first = page(state);
    let what = match draw(state) % 5 {
        0 => {
            // Half of them where a page says what it is.
            let within = if draw(state).is_multiple_of(2) {
                320
            } else {
                PAGE
            };
            let (at, bit) = (first + draw(state) % within, draw(state) % 8);
            out[at] ^= 1 << bit;
            format!("bit {bit} of byte {at} flipped")
        }
        1 => {
            let mask = u8::try_from(draw(state) % 255 + 1).unwrap();
            for byte in &mut out[first..first + PAGE] {
                *byte ^= mask;
            }
            format!("page {} turned by {mask:#x}", first / PAGE)
        }
        2 => {
            let at = first + draw(state) % PAGE;
            out.truncate(at);
            format!("cut at {at}")
        }
        3 => {
            out[first..first + PAGE].fill(0);
            format!("page {} without data", first / PAGE)
        }
        _ => {
            let second = page(state);
            swap(&mut out, bytes, first, second);
            format!("pages {} and {} swapped", first / PAGE, second / PAGE)
        }
    };
    (out, what)
}

/// The cases of each of the two kinds that come first. The index has fewer
/// pages in use.
const EACH: u64 = 80;

struct Damage {
    journal: bool,
    /// Whether the store runs when the file is damaged.
    running: bool,
    bytes: Vec<u8>,
    what: String,
}

impl Damage {
    fn of(number: u64, base: &Base) -> Self {
        if number < 2 * EACH {
            let whole = &base.files[INDEX];
            let mut bytes = whole.clone();
            let used = used(whole);
            let at = usize::try_from(number % EACH).unwrap() % used.len();
            let page = used[at];
            let what = if number < EACH {
                bytes[page * PAGE] = 0;
                format!("page {page} of no kind")
            } else {
                let next = used[(at + 1) % used.len()];
                swap(&mut bytes, whole, page * PAGE, next * PAGE);
                format!("pages {page} and {next} swapped")
            };
            return Self {
                journal: false,
                running: true,
                bytes,
                what,
            };
        }
        let mut state = number.wrapping_mul(0x5851_f42d_4c95_7f2d);
        let journal = number.is_multiple_of(2);
        let (bytes, what) = damaged(&base.files[file_of(journal)], &mut state);
        Self {
            journal,
            running: (number / 2).is_multiple_of(2),
            bytes,
            what,
        }
    }

    /// Damages the file, and leaves every page alone that the damage is not
    /// in. A store that runs has written some of them since.
    fn lay(&self, folder: &Path, base: &Base) {
        let name = file_of(self.journal);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(folder.join(name))
            .unwrap();
        let pages = self.bytes.chunks(PAGE).zip(base.files[name].chunks(PAGE));
        for (at, (page, whole)) in pages.enumerate() {
            if page != &whole[..page.len()] {
                file.write_all_at(page, u64::try_from(at * PAGE).unwrap())
                    .unwrap();
            }
        }
        if self.bytes.len() < base.files[name].len() {
            file.set_len(u64::try_from(self.bytes.len()).unwrap())
                .unwrap();
        }
    }
}

const fn file_of(journal: bool) -> &'static str {
    if journal { JOURNAL } else { INDEX }
}

struct Base {
    files: BTreeMap<String, Vec<u8>>,
    answers: Answers,
    shown: Vec<Option<(i64, String)>>,
}

/// The transactions of the store that is damaged.
const FIRST: u64 = 60;
/// The first transaction after the damage.
const WRITTEN: u64 = 1000;

impl Base {
    fn make(folder: &Path) -> Self {
        let store = Arc::new(NodeStore::open_with(folder, options(LIMIT)).unwrap());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        for step in 0..FIRST {
            edit(&server, step);
            if step % 7 == 0 {
                undo(&server, step).unwrap();
            }
        }
        store.flush().unwrap();
        let (answers, shown) = (answers(&store), shown(&server));
        assert!(answers.iter().all(|(_, said)| said.is_ok()));
        drop(server);
        store.close().unwrap();
        let files = std::fs::read_dir(folder)
            .unwrap()
            .map(|file| {
                let file = file.unwrap();
                let name = file.file_name().into_string().unwrap();
                (name, std::fs::read(file.path()).unwrap())
            })
            .collect();
        Self {
            files,
            answers,
            shown,
        }
    }

    fn lay_out(&self, folder: &Path) {
        for (name, bytes) in &self.files {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(folder.join(name))
                .unwrap();
            file.set_len(0).unwrap();
            file.write_all_at(bytes, 0).unwrap();
        }
    }
}

/// The answers that are neither right nor an error.
fn wrong(said: &Answers, expected: &Answers) -> Vec<String> {
    let right = |asked: &str| {
        let found = expected.iter().find(|(name, _)| name == asked);
        found.and_then(|(_, right)| right.as_ref().ok())
    };
    said.iter()
        .filter_map(|(asked, answer)| Some((asked, answer.as_ref().ok()?)))
        .filter(|(asked, answer)| right(asked) != Some(answer))
        .map(|(asked, answer)| format!("a wrong answer to {asked}: {answer:.300}"))
        .collect()
}

/// One damage, and what was wrong about what came after it.
struct Case<'a> {
    damage: Damage,
    base: &'a Base,
    folder: &'a Path,
    options: StoreOptions,
    faults: Vec<String>,
}

/// What the store said for as long as it ran.
struct Life {
    /// The flush after a write.
    stored: Result<(), String>,
    closed: Result<(), String>,
    /// The history once it answered everything, if it did.
    last: Option<Answers>,
    rows: Vec<Option<(i64, String)>>,
}

impl Case<'_> {
    /// Runs the case, and gives the words it is counted under.
    fn run(&mut self) -> &'static str {
        self.base.lay_out(self.folder);
        if !self.damage.running {
            self.damage.lay(self.folder, self.base);
        }
        let store = match self.open() {
            None => return "?",
            Some(Err(error)) => {
                self.refused(&error);
                return "refused at the open";
            }
            Some(Ok(store)) => store,
        };
        let life = self.live(&store);
        drop(store);
        self.next(&life)
    }

    fn fault(&mut self, what: impl Into<String>) {
        self.faults.push(what.into());
    }

    fn open(&mut self) -> Option<Result<Arc<NodeStore>, String>> {
        let opened = catch_unwind(|| NodeStore::open_with(self.folder, self.options));
        if opened.is_err() {
            self.fault("the open panicked");
        }
        let opened = opened.ok()?;
        Some(opened.map(Arc::new).map_err(|error| error.to_string()))
    }

    /// Only a journal that was damaged before the open is refused, by name, and
    /// is left as it was.
    fn refused(&mut self, error: &str) {
        if self.damage.running || !self.damage.journal {
            self.fault(format!("it did not open: {error}"));
        }
        let named = ["damaged", "not a redb database", "header is not one"];
        if !named.iter().any(|named| error.contains(named)) {
            self.fault(format!("the refusal names no damage: {error}"));
        }
        let left = std::fs::read(self.folder.join(file_of(self.damage.journal))).unwrap();
        if left != self.damage.bytes {
            self.fault(format!("the refused file changed: {error}"));
        }
    }

    /// Runs `call`, which a panic must not leave.
    fn call<T>(&mut self, what: &str, call: impl FnOnce() -> T) -> Option<T> {
        let done = catch_unwind(AssertUnwindSafe(call)).ok();
        if done.is_none() {
            self.fault(format!("{what} panicked"));
        }
        done
    }

    /// Reads, writes and undoes, and closes the store.
    fn live(&mut self, store: &Arc<NodeStore>) -> Life {
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        if shown(&server) != self.base.shown {
            self.fault("the rows are wrong after the open");
        }
        if self.damage.running {
            self.damage.lay(self.folder, self.base);
        }
        if let Some(said) = self.call("a read", || answers(store)) {
            let wrong = wrong(&said, &self.base.answers);
            self.faults.extend(wrong);
        }
        let stored = self.call("a write", || {
            edit(&server, WRITTEN);
            store.flush()
        });
        let stored = stored.unwrap_or(Ok(()));
        self.call("an undo", || {
            edit(&server, WRITTEN + 1);
            undo(&server, WRITTEN + 1)
        });
        let last = self.settled(store);
        let rows = shown(&server);
        let health = store.persister().health();
        let healthy = health.consecutive_errors.load(Ordering::Relaxed) == 0;
        if let Some(why) = store.status().failure
            && healthy
        {
            self.fault(format!("the health is good, and the store says {why}"));
        }
        if store.status().failure.is_some_and(|why| stopped(&why)) {
            let late = command(&server, "late").emit_set(&row(WRITTEN + 2, 0));
            for refused in [late.map(drop).map_err(|e| e.message), store.flush()] {
                if !refused.as_ref().is_err_and(|why| stopped(why)) {
                    self.fault(format!("a node that stopped says {refused:?}"));
                }
            }
        }
        drop(server);
        let closed = store.close();
        for error in [&stored, &closed]
            .into_iter()
            .filter_map(|a| a.as_ref().err())
        {
            if !self.damage.journal {
                self.fault(format!("damage to the index stopped a write: {error}"));
            } else if !error.contains("file is damaged") && !stopped(error) {
                self.fault(format!("an error names no damage: {error}"));
            }
        }
        Life {
            stored,
            closed,
            last,
            rows,
        }
    }

    /// Waits until the history answers everything, or the store says that it
    /// lost its journal. An index is made again beside the store.
    fn settled(&mut self, store: &NodeStore) -> Option<Answers> {
        let until = Instant::now() + LIMIT / 2;
        loop {
            let said = self.call("a later read", || answers(store))?;
            let Some(why) = said.iter().find_map(|(_, said)| said.clone().err()) else {
                return Some(said);
            };
            if self.damage.journal && store.status().failure.is_some() {
                return None;
            }
            if Instant::now() > until {
                self.fault(format!("the history never came back: {why}"));
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// What the next start finds.
    fn next(&mut self, life: &Life) -> &'static str {
        let good = life.closed.is_ok();
        let store = match self.open() {
            None => return "?",
            Some(Err(error)) => {
                if !self.damage.journal {
                    self.fault(format!("the next open failed: {error}"));
                }
                if life.closed.as_ref().is_err_and(|why| !stopped(why)) {
                    self.fault(format!("it did not stop: {:?}", life.closed));
                }
                return if good {
                    "it closed well, and the next open refused"
                } else {
                    "it said so, and the next open refused"
                };
            }
            Some(Ok(store)) => store,
        };
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        let after = shown(&server);
        if good && after != life.rows {
            self.fault("the next start shows other rows");
        }
        let written = i64::try_from(WRITTEN).unwrap();
        if life.stored.is_ok() && !after.iter().flatten().any(|(x, _)| *x == written) {
            self.fault("a write that was stored is gone");
        }
        if good && let Some(last) = &life.last {
            self.faults.extend(wrong(last, &answers(&store)));
        }
        drop(server);
        store.close().unwrap();
        if good {
            "it went on"
        } else {
            "it said so, and the next open was good"
        }
    }
}

/// The process whose files are damaged. It says each case before it begins,
/// so its parent knows which one ended it.
#[test]
#[ignore = "runs as the process whose files are damaged"]
fn child() {
    let Some(folder) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    std::panic::set_hook(Box::new(|panic| {
        println!("\nPANIC {}", panic.to_string().replace('\n', " "));
    }));
    let number = |name: &str| std::env::var(name).unwrap().parse::<u64>().unwrap();
    let folder = PathBuf::from(folder);
    let base = Base::make(&folder);
    for number in number(FROM_ENV)..number(COUNT_ENV) {
        let damage = Damage::of(number, &base);
        let kind = if damage.journal { "journal" } else { "index" };
        let when = if damage.running { "running" } else { "closed" };
        println!("\nCASE {number} {kind}, {when}: {}", damage.what);
        // How long a close goes on with a journal that stays damaged.
        let limit = if damage.journal {
            LIMIT / 60
        } else {
            LIMIT / 2
        };
        let mut case = Case {
            damage,
            base: &base,
            folder: &folder,
            options: options(limit),
            faults: Vec::new(),
        };
        let end = case.run();
        for fault in case.faults {
            println!("\nFAULT {}", fault.replace('\n', " "));
        }
        println!("\nEND {kind}, {when}: {end}");
    }
    println!("\nALL");
}

#[derive(Default)]
struct Told {
    ends: BTreeMap<String, u64>,
    faults: Vec<String>,
    /// Those that some caller caught are here too.
    panics: Vec<String>,
}

/// Runs the cases from `from` up to `to` in one process, and gives the case
/// that ended it, if one did.
fn run(folder: &Path, from: u64, to: u64, told: &mut Told) -> Option<u64> {
    let mut child = Command::new("sh")
        .args(["-c", r#"ulimit -c 0; ulimit -f 262144; exec "$0" "$@""#])
        .arg(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ENV, folder)
        .env(FROM_ENV, from.to_string())
        .env(COUNT_ENV, to.to_string())
        // No page stays in memory, so every read meets the damage.
        .env("MYKO_NODE_STORE_HISTORY_CACHE_BYTES", "0")
        .env("MYKO_JOURNAL_CACHE_BYTES", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (lines, said) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let (mut at, mut case, mut all, mut why) = (from, String::new(), false, "ended the process");
    loop {
        let line = match said.recv_timeout(LIMIT) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                why = "hung";
                break;
            }
        };
        if let Some(line) = line.strip_prefix("CASE ") {
            at = line.split(' ').next().unwrap().parse().unwrap();
            line.clone_into(&mut case);
        } else if line.starts_with("FAULT ") {
            told.faults.push(format!("{line} [{case}]"));
        } else if let Some(panic) = line.strip_prefix("PANIC ") {
            told.panics.push(format!("{panic:.300} [{case}]"));
        } else if let Some(end) = line.strip_prefix("END ") {
            *told.ends.entry(end.to_owned()).or_default() += 1;
        }
        all |= line == "ALL";
    }
    drop(child.kill());
    child.wait().unwrap();
    drop(said);
    reader.join().unwrap();
    if all {
        return None;
    }
    told.faults.push(format!("{why} [{case}]"));
    Some(at)
}

#[test]
fn no_damage_gives_a_wrong_answer_a_panic_or_a_hang() {
    let number = |name: &str, or| std::env::var(name).map_or(or, |text| text.parse().unwrap());
    let mut from: u64 = number(FROM_ENV, 0);
    let to = from + number(COUNT_ENV, 240);
    let folder = common::folder("damage");
    let mut told = Told::default();
    while from < to {
        drop(std::fs::remove_dir_all(&folder));
        let Some(at) = run(&folder, from, to, &mut told) else {
            break;
        };
        from = at + 1;
    }
    drop(std::fs::remove_dir_all(&folder));
    for (end, count) in &told.ends {
        println!("{count:6} {end}");
    }
    let Told { faults, panics, .. } = &told;
    assert!(faults.is_empty(), "{} faults: {faults:#?}", faults.len());
    assert!(panics.is_empty(), "{} panics: {panics:#?}", panics.len());
}
