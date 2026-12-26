//! Random commands that read and write a few rows at the same time, call each
//! other, end in the middle, run for longer than others, and undo what others
//! did, on a disk that is slow, hangs, fails and comes back.
//!
//! A plain model says what may be on the disk. It knows nothing of the store:
//! only what each command wrote and saw, in the order it happened.
//!
//! 1. The disk holds a beginning of the order in which the writes were made.
//! 2. When a command is answered, all it wrote and saw is on the disk.
//! 3. A command of which the disk holds a part is listed as interrupted by a
//!    start on that disk, and no other one is. All that an undo wrote is in one
//!    commit.
//! 4. Everybody has an answer or an error within twice the flush time.
//!
//! The first test looks at each commit, so it covers a kill at any of them, and
//! starts a server on some. In the second one the process is killed.
//!
//! `MYKO_NODE_STORE_ANY_HISTORIES` and `MYKO_NODE_STORE_ANY_KILLS` set how many,
//! and `MYKO_NODE_STORE_ANY_SEED` the first of them.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::panic_in_result_fn,
    clippy::print_stdout
)]

mod common;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{BufRead as _, BufReader, Write as _},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use common::{
    edited::{CountAllEditedRows, EditedRow, EditedRowId, GetAllEditedRows},
    faults::Draws,
    held::{self, Control, spawn},
    user::command,
};
use myko::{
    command::{CommandContext, CommandHandler as _},
    core::capability::{CommandSending as _, EventPublishing as _},
    entities::undo::UndoTransaction,
    item::AnyItem,
    server::{MykoServerContext, NotStored},
    wire::{MEvent, MEventType},
};
use myko_entry::{CONTROL, Content, Delivery, Edit, Opened, Sequence, Subject};
use myko_journal::Journal;
use myko_journal_redb::RedbJournal;
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use part::{GetPartsByIds, Part, PartId};
use whole::{Whole, WholeId};

mod whole {
    use myko::prelude::*;

    #[myko_item]
    pub struct Whole {
        pub n: u64,
    }
}

mod part {
    use myko::prelude::*;

    use super::whole::{Whole, WholeId};

    #[myko_item]
    pub struct Part {
        #[belongs_to(Whole)]
        pub whole_id: WholeId,
        pub n: u64,
    }
}

mod called {
    use myko::{
        command::{CommandContext, CommandError, CommandHandler},
        prelude::*,
    };

    /// A command that another one calls. `script` finds what it does.
    #[myko_command]
    pub struct Called {
        pub script: u64,
    }

    impl CommandHandler for Called {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            let work = super::CALLED.lock().unwrap().remove(&self.script);
            work.map_or(Ok(()), |work: super::Work| {
                work(&ctx);
                Ok(())
            })
        }
    }
}

static CLOCK: AtomicU64 = AtomicU64::new(0);

type Work = Box<dyn FnOnce(&CommandContext) + Send>;
static SCRIPTS: AtomicU64 = AtomicU64::new(0);
static CALLED: Mutex<BTreeMap<u64, Work>> = Mutex::new(BTreeMap::new());

type Row = (&'static str, String);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    /// The write with the number `n`. `by` is `None` for one of no command.
    /// Those of one step have the same number `step`. `at` is the time on a
    /// clock of all histories, just before it was made.
    Write {
        n: u64,
        by: Option<String>,
        step: u64,
        at: u64,
        row: Row,
        removes: bool,
    },
    /// The command saw the write `n`.
    Saw { by: String, n: u64 },
    /// It undid something, and this many writes of it are to be there.
    Undid { by: String, writes: usize },
    /// Its answer was "done", when the disk had made so many commits.
    Answered { by: String, commits: usize },
}

const TYPES: [&str; 3] = ["Whole", "Part", "EditedRow"];

impl Event {
    fn line(&self) -> String {
        match self {
            Self::Write {
                n,
                by,
                step,
                at,
                row,
                removes,
            } => {
                let by = by.as_deref().unwrap_or("-");
                format!("w {n} {by} {step} {at} {} {} {removes}", row.0, row.1)
            }
            Self::Saw { by, n } => format!("s {by} {n}"),
            Self::Undid { by, writes } => format!("u {by} {writes}"),
            Self::Answered { by, .. } => format!("a {by}"),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let words: Vec<&str> = line.split(' ').collect();
        Some(match words[..] {
            ["w", n, by, step, at, ty, id, removes] => Self::Write {
                n: n.parse().ok()?,
                by: (by != "-").then(|| by.to_owned()),
                step: step.parse().ok()?,
                at: at.parse().ok()?,
                row: (TYPES.into_iter().find(|name| *name == ty)?, id.to_owned()),
                removes: removes.parse().ok()?,
            },
            ["s", by, n] => Self::Saw {
                by: by.to_owned(),
                n: n.parse().ok()?,
            },
            ["u", by, writes] => Self::Undid {
                by: by.to_owned(),
                writes: writes.parse().ok()?,
            },
            // After a kill the disk is as it was found.
            ["a", by] => Self::Answered {
                by: by.to_owned(),
                commits: usize::MAX,
            },
            _ => return None,
        })
    }
}

/// What happened, in the order in which it did. Each write and each read is
/// made with this locked, so the order is the one that the commands saw. What
/// they do is mixed all the same, because each does many.
struct Trace {
    events: Vec<Event>,
    /// The last write of each row.
    last: HashMap<Row, (u64, bool)>,
    /// The next number of a write.
    next: u64,
    step: u64,
    /// A process that is to be killed says at once what it does.
    says: bool,
}

impl Trace {
    fn push(&mut self, event: Event) {
        if self.says {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{}", event.line()).unwrap();
            out.flush().unwrap();
        }
        self.events.push(event);
    }

    fn write(&mut self, by: Option<&Actor>, row: Row, removes: bool) -> u64 {
        let n = self.next;
        self.next += 1;
        self.last.insert(row.clone(), (n, removes));
        self.push(Event::Write {
            n,
            by: by.map(|by| by.tx.clone()),
            step: self.step,
            at: CLOCK.fetch_add(1, Ordering::SeqCst),
            row,
            removes,
        });
        n
    }

    /// `n` is what the row shows, `None` when it is not there.
    fn saw(&mut self, by: &Actor, row: &Row, n: Option<u64>) {
        let last = self.last.get(row).copied();
        let ((Some(n), _) | (None, Some((n, true)))) = (n, last) else {
            // It was never there, or an undo took it away.
            return;
        };
        self.push(Event::Saw {
            by: by.tx.clone(),
            n,
        });
    }
}

type World = Arc<Mutex<Trace>>;

/// One command and all that it calls.
struct Actor {
    tx: String,
}

/// What the commands of one history share.
struct Scene {
    server: Arc<MykoServerContext>,
    world: World,
    /// Begins the id of each row, so that histories do not mix.
    name: String,
    draws: Arc<Draws>,
    /// The disk, unless it is one of another process.
    control: Option<Arc<Control>>,
    /// Commands that got an error.
    failed: Arc<AtomicU64>,
}

impl Clone for Scene {
    fn clone(&self) -> Self {
        Self {
            server: Arc::clone(&self.server),
            world: Arc::clone(&self.world),
            name: self.name.clone(),
            draws: Arc::clone(&self.draws),
            control: self.control.clone(),
            failed: Arc::clone(&self.failed),
        }
    }
}

impl Scene {
    fn row(&self) -> Row {
        let ty = TYPES[usize::try_from(self.draws.below(3)).unwrap()];
        (ty, format!("{}.{}", self.name, self.draws.below(3)))
    }

    fn shown(&self, row: &Row) -> Option<Arc<dyn AnyItem>> {
        let store = self.server.registry.get(row.0)?;
        store.get_value(&Arc::from(row.1.as_str()))
    }

    /// Notes all rows of a type, which the command counted or listed.
    fn saw_type(&self, trace: &mut Trace, by: &Actor, ty: &'static str) {
        let ids: Vec<_> = trace
            .last
            .keys()
            .filter(|row| row.0 == ty)
            .cloned()
            .collect();
        for row in ids {
            let shown = self.shown(&row).map(|row| number(row.as_ref()));
            trace.saw(by, &row, shown);
        }
    }

    fn step(&self, ctx: &CommandContext, by: &Arc<Actor>, may_call: bool) {
        let mut trace = self.world.lock().unwrap();
        trace.step += 1;
        let row = self.row();
        let id: Arc<str> = row.1.as_str().into();
        match self.draws.below(20) {
            // One row, in each way that names it.
            0..=2 => {
                let n = match (row.0, self.draws.below(2)) {
                    ("Whole", _) => {
                        let id = WholeId::from(id);
                        let row = self.server.entity_snapshot::<Whole>(&id);
                        row.map(|row| row.n)
                    }
                    ("Part", 0) => {
                        let id = PartId::from(id);
                        let row = self.server.entity_snapshot::<Part>(&id);
                        row.map(|row| row.n)
                    }
                    ("Part", _) => {
                        let ids = vec![PartId::from(id)];
                        let rows = ctx.exec_query(GetPartsByIds { ids }).unwrap();
                        rows.first().map(|row| row.n)
                    }
                    _ => {
                        let id = EditedRowId::from(id);
                        let row = self.server.entity_snapshot::<EditedRow>(&id);
                        row.map(|row| u64::try_from(row.value).unwrap())
                    }
                };
                trace.saw(by, &row, n);
            }
            3 => {
                drop(ctx.exec_query(whole::GetAllWholes {}).unwrap());
                self.saw_type(&mut trace, by, "Whole");
            }
            4 => {
                ctx.exec_report(part::CountAllParts {}).unwrap();
                self.saw_type(&mut trace, by, "Part");
            }
            5 => {
                if self.draws.below(2) == 0 {
                    ctx.exec_report(CountAllEditedRows {}).unwrap();
                } else {
                    drop(ctx.exec_query(GetAllEditedRows {}).unwrap());
                }
                self.saw_type(&mut trace, by, "EditedRow");
            }
            6..=8 => self.remove(ctx, &mut trace, by, &row),
            9 if may_call => {
                drop(trace);
                let (scene, actor) = (self.clone(), Arc::clone(by));
                let steps = self.draws.below(4);
                let script = SCRIPTS.fetch_add(1, Ordering::SeqCst);
                let work: Work = Box::new(move |ctx| {
                    for _ in 0..steps {
                        scene.step(ctx, &actor, false);
                    }
                });
                CALLED.lock().unwrap().insert(script, work);
                ctx.execute_command(called::Called { script }).unwrap();
            }
            10 if self.draws.below(20) == 0 => {
                // It runs for longer than a flush looks for a gap.
                drop(trace);
                std::thread::sleep(Duration::from_millis(30 + self.draws.below(60)));
            }
            10..=12 => {
                drop(trace);
                std::thread::sleep(Duration::from_micros(self.draws.below(1500)));
            }
            _ => self.set(ctx, &mut trace, by, &row),
        }
    }

    fn set(&self, ctx: &CommandContext, trace: &mut Trace, by: &Actor, row: &Row) {
        let id = row.1.as_str();
        match row.0 {
            "Whole" => {
                let n = trace.write(Some(by), row.clone(), false);
                ctx.emit_set(&Whole { id: id.into(), n }).unwrap();
            }
            "Part" => {
                // It is in one that is there, or it goes at the next start.
                let whole = ("Whole", format!("{}.{}", self.name, self.draws.below(3)));
                let Some(shown) = self.shown(&whole) else {
                    return;
                };
                trace.saw(by, &whole, Some(number(shown.as_ref())));
                let n = trace.write(Some(by), row.clone(), false);
                ctx.emit_set(&Part {
                    id: id.into(),
                    whole_id: whole.1.as_str().into(),
                    n,
                })
                .unwrap();
            }
            _ => {
                let n = trace.write(Some(by), row.clone(), false);
                let value = i64::try_from(n).unwrap();
                ctx.emit_set(&EditedRow {
                    id: id.into(),
                    value,
                })
                .unwrap();
            }
        }
    }

    fn remove(&self, ctx: &CommandContext, trace: &mut Trace, by: &Actor, row: &Row) {
        let Some(shown) = self.shown(row) else {
            return;
        };
        // Its parts go with it.
        if row.0 == "Whole" {
            let rows: Vec<Row> = trace.last.keys().cloned().collect();
            for part in rows {
                let is_of = |item: Arc<dyn AnyItem>| {
                    let part = item.as_any().downcast_ref::<Part>();
                    part.is_some_and(|part| part.whole_id.0.as_ref() == row.1)
                };
                if part.0 == "Part" && self.shown(&part).is_some_and(is_of) {
                    trace.write(Some(by), part, true);
                }
            }
        }
        trace.write(Some(by), row.clone(), true);
        let any = shown.as_any();
        if let Some(row) = any.downcast_ref::<Whole>() {
            ctx.emit_del(row).unwrap();
        } else if let Some(row) = any.downcast_ref::<Part>() {
            ctx.emit_del(row).unwrap();
        } else {
            let row = any.downcast_ref::<EditedRow>().unwrap();
            ctx.emit_del(row).unwrap();
        }
    }

    /// Runs one command to its answer.
    fn command(&self, number: u64) -> Result<(), NotStored> {
        let by = Arc::new(Actor {
            tx: format!("{}.{number}", self.name),
        });
        let user = ["ann", "ben"][usize::try_from(self.draws.below(2)).unwrap()];
        let ctx = command(&self.server, user, &by.tx);
        let steps = 1 + self.draws.below(7);
        let ((), unstored) = self.server.operate(|| {
            for _ in 0..steps {
                self.step(&ctx, &by, true);
            }
        });
        drop(ctx);
        let ended = Instant::now();
        let stored = unstored.wait();
        assert!(
            ended.elapsed() < FLUSH * 2,
            "{}: {:?}",
            by.tx,
            ended.elapsed()
        );
        stored?;
        self.answered(&by.tx);
        Ok(())
    }

    fn answered(&self, tx: &str) {
        // Counted now, so that a commit that comes later is too late.
        let commits = self.control.as_ref();
        let commits = commits.map_or(usize::MAX, |control| control.ends().len());
        self.world.lock().unwrap().push(Event::Answered {
            by: tx.to_owned(),
            commits,
        });
    }

    /// Undoes a command of this history, if nobody is in the way.
    fn undo(&self, number: u64) {
        let of = self.draws.below(number.max(1));
        let tx = format!("{}.{number}", self.name);
        for user in ["ann", "ben"] {
            let ctx = command(&self.server, user, &tx);
            let transaction_id = format!("{}.{of}", self.name);
            if let Ok(undone) = (UndoTransaction { transaction_id }).execute(ctx) {
                let mut trace = self.world.lock().unwrap();
                trace.push(Event::Undid {
                    by: tx.clone(),
                    writes: undone.events_applied,
                });
                drop(trace);
                self.answered(&tx);
                return;
            }
        }
    }

    /// A value that no command and no user made, such as that of a device.
    fn live(&self) {
        let mut trace = self.world.lock().unwrap();
        trace.step += 1;
        let id = format!("{}.{}", self.name, self.draws.below(3));
        let n = trace.write(None, ("Whole", id.clone()), false);
        let row = Whole {
            id: id.as_str().into(),
            n,
        };
        let event = MEvent::from_item(&row, MEventType::SET, "device");
        self.server.apply_event(event).unwrap();
        drop(trace);
    }

    /// A few commands at the same time.
    fn play(&self) {
        let commands = 2 + self.draws.below(4);
        std::thread::scope(|scope| {
            for number in 0..commands {
                let scene = self.clone();
                scope.spawn(move || {
                    if scene.draws.below(6) == 0 {
                        scene.undo(number);
                    } else {
                        // The disk can be late.
                        let answer = scene.command(number);
                        assert!(scene.control.is_some() || answer.is_ok(), "{answer:?}");
                        scene
                            .failed
                            .fetch_add(u64::from(answer.is_err()), Ordering::SeqCst);
                    }
                    for _ in 0..scene.draws.below(3) {
                        scene.live();
                    }
                });
            }
        });
    }
}

/// The number of the write that a row shows.
fn number(row: &dyn AnyItem) -> u64 {
    let any = row.as_any();
    let whole = any.downcast_ref::<Whole>().map(|row| row.n);
    let part = any.downcast_ref::<Part>().map(|row| row.n);
    whole.or(part).unwrap_or_else(|| {
        let row = any.downcast_ref::<EditedRow>().unwrap();
        u64::try_from(row.value).unwrap()
    })
}

/// A change on the disk.
#[derive(Debug, Clone)]
struct Found {
    /// The commit it is in, from 1.
    commit: usize,
    tx: Option<String>,
    row: (String, String),
    /// `None` for a removal.
    n: Option<u64>,
}

/// What the disk says of commands in parts.
#[derive(Debug, Default)]
struct Parts {
    /// The command, and the commits that hold its first statement and its end.
    listed: HashMap<String, (usize, Option<usize>)>,
    /// The commits that came after one that failed.
    retried: BTreeSet<usize>,
}

/// All changes in the journal, of which `ends` says where each commit ends.
fn found(journal: &impl Journal, ends: &[usize]) -> (Vec<Found>, Parts) {
    let mut found = Vec::new();
    let mut parts = Parts::default();
    let mut names = HashMap::new();
    for chain in journal.chains().unwrap() {
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at {
            let records = journal.at(&chain, number).unwrap();
            let Some(record) = records.first() else {
                break;
            };
            let place = usize::try_from(number.get()).unwrap();
            let commit = ends.partition_point(|end| *end < place) + 1;
            if let Delivery::Full(entry) = record.delivery()
                && let Opened::Content(Content::Commands(commands)) = entry.open().unwrap()
            {
                for began in commands.began() {
                    let tx = began.transaction.to_string();
                    assert!(!began.entries.is_empty(), "{began:?}");
                    names.insert(began.command, tx.clone());
                    let first = parts.listed.insert(tx, (commit, None));
                    assert!(first.is_none(), "{began:?} began twice");
                }
                for ended in commands.ended() {
                    let end = &mut parts.listed.get_mut(&names[ended]).unwrap().1;
                    assert!(end.replace(commit).is_none(), "it ended twice");
                }
            }
            if let Delivery::Full(entry) = record.delivery()
                && let Opened::Content(Content::Change(change)) = entry.open().unwrap()
                && &*change.ty.package != CONTROL
                && let Subject::Entity(id) = &change.subject
                && TYPES.contains(&&*change.ty.name)
            {
                let n = match &change.edit {
                    Edit::Remove(_) => None,
                    Edit::Fields(fields) => fields.edits().iter().find_map(|edit| {
                        let field = ["n", "value"].contains(&&*edit.field);
                        let value = edit.value.as_ref().filter(|_| field)?;
                        serde_json::from_slice(value.as_bytes()).ok()
                    }),
                };
                let tx = change.origin.as_ref().map(|origin| {
                    let made = origin.operation.is_some();
                    if made {
                        origin.transaction.to_string()
                    } else {
                        String::new()
                    }
                });
                found.push(Found {
                    commit,
                    tx: tx.filter(|tx| !tx.is_empty()),
                    row: (change.ty.name.to_string(), id.to_string()),
                    n,
                });
            }
            at = number.next();
        }
    }
    (found, parts)
}

/// Checks what is on the disk by the rules at the top. A failure comes with all
/// that happened.
fn check(events: &[Event], disk: &[Found], parts: &Parts, what: &str) {
    let checked = std::panic::catch_unwind(|| {
        check_order(&[(events, commits_of(events, disk))], what);
        check_all(events, disk, parts, what);
    });
    if let Err(failure) = checked {
        for event in events {
            println!("{what}: {}", event.line());
        }
        for found in disk {
            println!("{what}: {found:?}");
        }
        for (tx, listed) in &parts.listed {
            println!("{what}: {tx} is in parts: {listed:?}");
        }
        std::panic::resume_unwind(failure);
    }
}

/// The first commit that has each write, or a later value of its row when no
/// command made it. While the disk is late only the last of those is kept.
fn commits_of(events: &[Event], disk: &[Found]) -> HashMap<u64, usize> {
    // A removal has no number on the disk, so those of a command are taken in
    // their order.
    let mut commits: HashMap<u64, usize> = HashMap::new();
    let mut removals: HashMap<(Option<&str>, &str, &str), Vec<usize>> = HashMap::new();
    for found in disk {
        if let Some(n) = found.n {
            // An undo writes a number again.
            commits.entry(n).or_insert(found.commit);
        } else {
            let key = (found.tx.as_deref(), &*found.row.0, &*found.row.1);
            removals.entry(key).or_default().push(found.commit);
        }
    }
    for removal in removals.values_mut() {
        removal.reverse();
    }
    // An undo does not hold the lock of the trace. It can take a row away just
    // before a command does, which then writes nothing.
    let taken = |row: &Row| {
        let removes = |found: &&Found| {
            let same = found.row.0 == row.0 && found.row.1 == row.1;
            same && found.n.is_none() && found.tx.as_deref().is_some_and(|tx| undoes(events, tx))
        };
        disk.iter().find(removes).map(|found| found.commit)
    };
    for event in events {
        if let Event::Write {
            n,
            by,
            row,
            removes: true,
            ..
        } = event
        {
            let key = (by.as_deref(), row.0, row.1.as_str());
            let own = removals.get_mut(&key).and_then(Vec::pop);
            commits.extend(own.or_else(|| taken(row)).map(|commit| (*n, commit)));
        }
    }
    let mut later: HashMap<&Row, usize> = HashMap::new();
    for event in events.iter().rev() {
        if let Event::Write { n, by, row, .. } = event {
            if by.is_some() {
                later.remove(row);
            } else if let Some(commit) = commits.get(n).or_else(|| later.get(row)).copied() {
                let first = later.get(row).map_or(commit, |later| commit.min(*later));
                later.insert(row, first);
                commits.insert(*n, commit);
            }
        }
    }
    commits
}

fn undoes(events: &[Event], tx: &str) -> bool {
    let is = |event: &Event| matches!(event, Event::Undid { by, .. } if by == tx);
    events.iter().any(is)
}

/// Rule 1 for all histories of a server. A write comes before another one when
/// it was made before the other one began.
fn check_order(all: &[(&[Event], HashMap<u64, usize>)], what: &str) {
    // When a write began and was made, its commit and its number. A step holds
    // the lock of its history, so it was over when the next step wrote.
    let mut writes = Vec::new();
    for (events, commits) in all {
        let mut next = (u64::MAX, u64::MAX);
        let mut over = u64::MAX;
        for event in events.iter().rev() {
            if let Event::Write { n, step, at, .. } = event {
                if next.0 != *step {
                    over = next.1;
                }
                next = (*step, *at);
                writes.push((*at, over, commits.get(n).copied(), *n));
            }
        }
    }
    let mut made: Vec<_> = writes
        .iter()
        .map(|(_, over, commit, n)| (*over, *commit, *n))
        .collect();
    made.sort_unstable();
    let mut made = made.into_iter().peekable();
    writes.sort_unstable();
    // The latest commit of all that was made before.
    let mut before = (0, 0);
    for (at, _, commit, n) in writes {
        while let Some((_, commit, n)) = made.next_if(|(over, ..)| *over < at) {
            before = before.max((commit.unwrap_or(usize::MAX), n));
        }
        if let Some(commit) = commit {
            assert!(
                before.0 <= commit,
                "{what}: write {n} is on the disk with commit {commit} and {} before it came \
                 with {}",
                before.1,
                before.0
            );
        }
    }
}

#[allow(clippy::too_many_lines)]
fn check_all(events: &[Event], disk: &[Found], parts: &Parts, what: &str) {
    let commits = commits_of(events, disk);
    let there = |n: u64| commits.get(&n).copied();
    let mut undone: HashMap<&str, Vec<usize>> = HashMap::new();
    for found in disk {
        if let Some(tx) = &found.tx {
            undone.entry(tx).or_default().push(found.commit);
        }
    }
    for event in events {
        match event {
            Event::Undid { by, writes } => {
                let there = undone.get(by.as_str()).map_or(&[][..], Vec::as_slice);
                assert_eq!(there.len(), *writes, "{what}: the undo {by}");
                assert!(there.windows(2).all(|two| two[0] == two[1]), "{what}: {by}");
            }
            // 2.
            Event::Answered { by, commits } => {
                let at = |n: &u64| there(*n).is_some_and(|commit| commit <= *commits);
                let missing: Vec<_> = events
                    .iter()
                    .filter_map(|event| match event {
                        Event::Write {
                            n, by: Some(it), ..
                        }
                        | Event::Saw { by: it, n, .. } => (it == by && !at(n)).then_some(n),
                        _ => None,
                    })
                    .collect();
                assert!(
                    missing.is_empty(),
                    "{what}: {by} was answered before {missing:?} was on the disk"
                );
                if let Some((_, end)) = parts.listed.get(by) {
                    assert!(
                        end.is_some_and(|end| end <= *commits),
                        "{what}: {by} was answered and counts as interrupted"
                    );
                }
            }
            Event::Write { .. } | Event::Saw { .. } => {}
        }
    }
    // 3. Between its first and its last commit it is listed.
    for (tx, commits) in &undone {
        let (first, last) = (commits.iter().min().unwrap(), commits.iter().max().unwrap());
        match parts.listed.get(*tx) {
            None => assert_eq!(first, last, "{what}: nobody says that {tx} is in parts"),
            Some((began, end)) => {
                assert!(began == first, "{what}: {tx} is listed from {began} on");
                assert!(
                    end.is_none_or(|end| end >= *last),
                    "{what}: {tx} has an end in {end:?} and a write in {last}"
                );
                // One commit has all of it when the one that went through the
                // command failed. What it was to store then waits, and goes to
                // the disk with the rest.
                assert!(
                    *end != Some(*first) || parts.retried.contains(first),
                    "{what}: {tx} is whole in {first} and counts as in parts"
                );
            }
        }
    }
    for tx in parts.listed.keys() {
        // An undo has a receipt, also when the rows are as they were.
        let wrote = undone.contains_key(tx.as_str()) || undoes(events, tx);
        assert!(wrote, "{what}: {tx} wrote nothing");
    }
}

fn count(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |set| set.parse().unwrap())
}

fn start(store: Arc<NodeStore>) -> MykoServer {
    let server = MykoServer::builder().with_store(store).build();
    server.load_store().unwrap();
    server
}

fn serve(store: Arc<NodeStore>) -> Arc<MykoServerContext> {
    Arc::new(start(store).ctx())
}

fn scene(server: &Arc<MykoServerContext>, number: u64, control: Option<Arc<Control>>) -> Scene {
    Scene {
        server: Arc::clone(server),
        world: Arc::new(Mutex::new(Trace {
            events: Vec::new(),
            last: HashMap::new(),
            next: number * 1000 + 1,
            step: 0,
            says: control.is_none(),
        })),
        failed: Arc::default(),
        name: format!("h{number}"),
        draws: Arc::new(Draws::new(number.wrapping_mul(7919))),
        control,
    }
}

/// What the histories had in them, so that they are known to try something.
#[derive(Default)]
struct Tried {
    /// Reads of what another command wrote that had no answer yet.
    unsaved: AtomicU64,
    undone: AtomicU64,
    /// Commands that a commit went through.
    in_parts: AtomicU64,
    failed: AtomicU64,
    /// Servers that were started on a disk that was cut.
    starts: AtomicU64,
    interrupted: AtomicU64,
}

impl Tried {
    fn add(&self, events: &[Event]) {
        let mut wrote: HashMap<u64, &str> = HashMap::new();
        let mut answered = Vec::new();
        for event in events {
            match event {
                Event::Write { n, by, .. } => {
                    wrote.extend(by.as_deref().map(|by| (*n, by)));
                }
                Event::Saw { by, n, .. } => {
                    let of = wrote
                        .get(n)
                        .filter(|of| *of != by && !answered.contains(*of));
                    self.unsaved
                        .fetch_add(u64::from(of.is_some()), Ordering::SeqCst);
                }
                Event::Undid { .. } => drop(self.undone.fetch_add(1, Ordering::SeqCst)),
                Event::Answered { by, .. } => answered.push(by.as_str()),
            }
        }
    }
}

/// Histories of one server.
const EACH: u64 = 50;

/// The flush time.
const FLUSH: Duration = Duration::from_millis(1_500);

/// Makes the disk slow, hang, fail and come back until `ended`.
fn trouble(control: &Control, draws: &Draws, ended: &flume::Receiver<()>) {
    let mut hung = false;
    loop {
        let wait = Duration::from_millis(5 + draws.below(60));
        if ended.recv_timeout(wait) != Err(flume::RecvTimeoutError::Timeout) {
            break;
        }
        let mut lasts = Duration::from_millis(draws.below(40));
        match draws.below(6) {
            0 => control.set(|disk| disk.delay = Duration::from_millis(draws.below(25))),
            1 => control.set(|disk| disk.fail = true),
            2 => control.set(|disk| disk.lands_and_fails = true),
            3 => control.set(|disk| disk.reads_left = Some(3)),
            4 => {
                control.set(|disk| disk.hold = true);
                // Once for each server it is longer than the flush time.
                if !std::mem::replace(&mut hung, true) && draws.below(4) == 0 {
                    lasts = FLUSH + Duration::from_millis(200);
                }
            }
            _ => {}
        }
        std::thread::sleep(lasts);
        control.set(|disk| {
            disk.hold = false;
            disk.fail = false;
        });
    }
    control.set(|disk| {
        disk.hold = false;
        disk.fail = false;
        disk.reads_left = None;
        disk.delay = Duration::ZERO;
    });
}

/// Starts a server on the disk as one of its commits left it, and compares what
/// it lists as interrupted with what the disk says.
fn start_on_a_part(
    whole: &Control,
    (commits, end): (usize, usize),
    (disk, parts): (&[Found], &Parts),
    tried: &Tried,
    path: &Path,
) {
    let what = path.file_name().unwrap().to_string_lossy();
    let (control, folder) = held::cut(whole, path, end, &format!("any-cut-{what}"));
    let store = held::open_again(&control, &folder, StoreOptions::default());
    let server = serve(Arc::clone(&store));
    let mut listed: Vec<_> = server
        .interrupted_commands()
        .into_iter()
        .map(|command| {
            let mut rows: Vec<_> = command
                .rows
                .iter()
                .map(|row| (row.entity_type.to_string(), row.id.to_string()))
                .collect();
            rows.sort();
            (command.transaction_id.to_string(), rows)
        })
        .collect();
    listed.sort();
    let mut expected: Vec<_> = parts
        .listed
        .iter()
        .filter(|(_, (began, end))| *began <= commits && end.is_none_or(|end| end > commits))
        .map(|(tx, _)| {
            let mut rows: Vec<_> = disk
                .iter()
                .filter(|found| found.commit <= commits && found.tx.as_ref() == Some(tx))
                .map(|found| found.row.clone())
                .collect();
            rows.sort();
            rows.dedup();
            (tx.clone(), rows)
        })
        .collect();
    expected.sort();
    assert_eq!(listed, expected, "{what}: after {commits} commits");
    let trouble = myko_server::DurableStore::persister(&*store)
        .health()
        .trouble();
    assert_eq!(trouble.is_some(), !listed.is_empty(), "{what}: {trouble:?}");
    tried.starts.fetch_add(1, Ordering::SeqCst);
    let count = u64::try_from(listed.len()).unwrap();
    tried.interrupted.fetch_add(count, Ordering::SeqCst);
    drop(server);
    held::close(store, &folder);
}

/// Runs `EACH` histories and checks the disk after each server.
fn run(first: u64, tried: &Tried) {
    let round = first / EACH;
    let options = StoreOptions {
        // Some keep only the last value of a row that nobody asks for.
        max_pending: NonZeroU64::new(round % 4),
        retry_delay: Duration::from_millis(5),
        flush_limit: Some(FLUSH),
        gap: Duration::from_millis([20, 0, 2][usize::try_from(round % 3).unwrap()]),
        ..StoreOptions::default()
    };
    let what = format!("any-{first}");
    let (store, control, path) = held::open(&what, options);
    let server = serve(Arc::clone(&store));
    let scenes: Vec<_> = (first..first + EACH)
        .map(|number| scene(&server, number, Some(Arc::clone(&control))))
        .collect();
    let (ends, ended) = flume::bounded(0);
    let troubled = {
        let control = Arc::clone(&control);
        spawn(move || trouble(&control, &Draws::new(first + 1), &ended))
    };
    // Two at the same time, so that one is open while another one ends.
    let next = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                loop {
                    let next = next.fetch_add(1, Ordering::SeqCst);
                    let Some(scene) = scenes.get(usize::try_from(next).unwrap()) else {
                        return;
                    };
                    scene.play();
                }
            });
        }
    });
    drop(ends);
    troubled.recv().unwrap();
    let mut all = Vec::new();
    for scene in &scenes {
        let events = std::mem::take(&mut scene.world.lock().unwrap().events);
        all.push((scene.name.clone(), events));
        let failed = scene.failed.load(Ordering::SeqCst);
        tried.failed.fetch_add(failed, Ordering::SeqCst);
    }
    drop((scenes, server));
    store.close().unwrap();
    drop(store);
    let (records, ends) = (control.records(), control.ends());
    let (disk, mut parts) = found(&records, &ends);
    parts.retried = control.retried();
    assert!(
        parts.listed.values().all(|(_, end)| end.is_some()),
        "a command has no end after a close: {parts:?}"
    );
    tried
        .in_parts
        .fetch_add(u64::try_from(parts.listed.len()).unwrap(), Ordering::SeqCst);
    let draws = Draws::new(first + 2);
    for _ in 0..3 {
        // Not before the founding of the store.
        let commit = 1 + draws.below(u64::try_from(ends.len()).unwrap());
        let commit = usize::try_from(commit).unwrap();
        let cut = (commit, ends[commit - 1]);
        start_on_a_part(&control, cut, (&disk, &parts), tried, &path);
    }
    let retried = parts.retried;
    let mut of: HashMap<String, (Vec<Found>, Parts)> = HashMap::new();
    let name = |id: &str| id.split('.').next().unwrap().to_owned();
    for change in disk {
        of.entry(name(&change.row.1)).or_default().0.push(change);
    }
    for (tx, listed) in parts.listed {
        let parts = &mut of.entry(name(&tx)).or_default().1;
        parts.listed.insert(tx, listed);
        parts.retried.clone_from(&retried);
    }
    let mut commits = Vec::new();
    for (name, events) in &all {
        let (disk, parts) = of.remove(name.as_str()).unwrap_or_default();
        check(events, &disk, &parts, name);
        tried.add(events);
        commits.push((&events[..], commits_of(events, &disk)));
    }
    check_order(&commits, &what);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn whatever_commands_do_the_disk_never_holds_what_the_model_forbids() {
    let histories = count("MYKO_NODE_STORE_ANY_HISTORIES", 2_000);
    let seed = count("MYKO_NODE_STORE_ANY_SEED", 0);
    let next = Arc::new(AtomicU64::new(0));
    let tried = Arc::new(Tried::default());
    let began = Instant::now();
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let (next, tried) = (Arc::clone(&next), Arc::clone(&tried));
            spawn(move || {
                loop {
                    let first = next.fetch_add(EACH, Ordering::SeqCst);
                    if first >= histories {
                        return;
                    }
                    run(seed + first, &tried);
                }
            })
        })
        .collect();
    for thread in threads {
        thread.recv().expect("a history failed");
    }
    let count = |count: &AtomicU64| count.load(Ordering::SeqCst);
    let (unsaved, undone, in_parts) = (
        count(&tried.unsaved),
        count(&tried.undone),
        count(&tried.in_parts),
    );
    println!(
        "{histories} histories in {:?}: {unsaved} reads of what was not answered yet, {undone} \
         undone, {in_parts} commands in parts, {} errors, {} starts on a part of the disk with \
         {} interrupted commands",
        began.elapsed(),
        count(&tried.failed),
        count(&tried.starts),
        count(&tried.interrupted),
    );
    assert!(histories < 1_000 || unsaved > 0 && undone > 0 && in_parts > 0);
}

/// The commit that goes through a command fails, and the command ends before
/// the disk is back. One commit then has its start, all it wrote and its end,
/// in this order, and no start lists it.
#[test]
fn a_command_that_ends_while_the_disk_refuses_its_first_part_is_one_commit() {
    let options = StoreOptions {
        retry_delay: Duration::from_millis(5),
        flush_limit: Some(held::LIMIT),
        gap: Duration::ZERO,
        ..StoreOptions::default()
    };
    let (store, control, path) = held::open("any-refused", options);
    let server = serve(Arc::clone(&store));
    store.flush().unwrap();
    control.set(|disk| disk.fail = true);
    let ctx = command(&server, "ann", "h0.0");
    let mut events = Vec::new();
    let mut write = |n: u64| {
        let id = format!("h0.{n}");
        events.push(Event::Write {
            n,
            by: Some("h0.0".to_owned()),
            step: n,
            at: CLOCK.fetch_add(1, Ordering::SeqCst),
            row: ("Whole", id.clone()),
            removes: false,
        });
        let id = id.as_str().into();
        ctx.emit_set(&Whole { id, n }).unwrap();
    };
    let ((), unstored) = server.operate(|| {
        write(1);
        control.until_failures(1);
        write(2);
    });
    drop(unstored);
    let closing = {
        let store = Arc::clone(&store);
        spawn(move || store.close())
    };
    let persister = myko_server::DurableStore::persister(&*store);
    let deadline = Instant::now() + held::LIMIT;
    while !persister.closed() {
        assert!(Instant::now() < deadline, "the close did not begin");
        std::thread::sleep(Duration::from_millis(1));
    }
    // The first can have begun before the close, and the second has it all.
    control.until_failures(control.failures() + 2);
    control.set(|disk| disk.fail = false);
    assert_eq!(closing.recv_timeout(held::LIMIT).unwrap(), Ok(()));
    drop((ctx, persister, server, store));

    let (disk, mut parts) = found(&control.records(), &control.ends());
    let (began, end) = parts.listed["h0.0"];
    assert_eq!(end, Some(began), "{parts:?}");
    let commits: Vec<_> = disk.iter().map(|found| (found.commit, found.n)).collect();
    assert_eq!(commits, [(began, Some(1)), (began, Some(2))]);
    parts.retried = control.retried();
    check(&events, &disk, &parts, "refused");
    // With no failure nothing would have gone through it.
    parts.retried.clear();
    std::panic::catch_unwind(|| check(&events, &disk, &parts, "not refused")).unwrap_err();
    let store = held::open_again(&control, &path, options);
    assert_eq!(serve(Arc::clone(&store)).interrupted_commands(), []);
    held::close(store, &path);
}

const FOLDER_ENV: &str = "MYKO_NODE_STORE_ANY_FOLDER";
const FIRST_ENV: &str = "MYKO_NODE_STORE_ANY_FIRST";

/// The process that is killed. It says what it does until then.
#[test]
#[ignore = "runs as the process that the other test kills"]
fn child() {
    let Some(folder) = std::env::var_os(FOLDER_ENV) else {
        return;
    };
    let first: u64 = std::env::var(FIRST_ENV).unwrap().parse().unwrap();
    let store = Arc::new(NodeStore::open(PathBuf::from(folder)).unwrap());
    let server = serve(Arc::clone(&store));
    println!("\nready");
    // More than one at a time, so that a kill is in the middle of many.
    std::thread::scope(|scope| {
        for lane in 0..4 {
            let server = &server;
            scope.spawn(move || {
                for number in 0..200 {
                    scene(server, first * 1000 + number * 4 + lane, None).play();
                }
            });
        }
    });
    drop(server);
    store.close().unwrap();
}

/// Starts the process, kills it after `lines` lines, and returns what it said.
fn kill(folder: &Path, first: u64, lines: u64) -> Vec<Event> {
    let mut child = Command::new("sh")
        .args(["-c", r#"ulimit -c 0; ulimit -f 4194304; exec "$0" "$@""#])
        .arg(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--ignored", "--nocapture"])
        .env(FOLDER_ENV, folder)
        .env(FIRST_ENV, first.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut events = Vec::new();
    let mut ready = false;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        // The last one can end in the middle.
        let Ok(line) = line else { break };
        ready |= line == "ready";
        events.extend(ready.then(|| Event::parse(&line)).flatten());
        if u64::try_from(events.len()).unwrap() == lines {
            // What it says after this is read as well.
            child.kill().unwrap();
        }
    }
    child.kill().ok();
    child.wait().unwrap();
    assert!(ready, "the process did not start");
    events
}

/// Checks each history of a process that was killed, and their order.
fn check_kill(events: &[Event], disk: &[Found], parts: &Parts, round: u64) {
    let of = |id: &str| id.split('.').next().unwrap().to_owned();
    let mut all: BTreeMap<String, (Vec<Event>, Vec<Found>, Parts)> = BTreeMap::new();
    for event in events {
        let name = match event {
            Event::Write { row, .. } => of(&row.1),
            Event::Saw { by, .. } | Event::Undid { by, .. } | Event::Answered { by, .. } => of(by),
        };
        all.entry(name).or_default().0.push(event.clone());
    }
    for found in disk {
        all.entry(of(&found.row.1))
            .or_default()
            .1
            .push(found.clone());
    }
    for (tx, listed) in &parts.listed {
        let parts = &mut all.entry(of(tx)).or_default().2;
        parts.listed.insert(tx.clone(), *listed);
    }
    let what = format!("kill {round}");
    for (events, disk, parts) in all.values() {
        check(events, disk, parts, &what);
    }
    let commits: Vec<_> = all
        .values()
        .map(|(events, disk, _)| (&events[..], commits_of(events, disk)))
        .collect();
    check_order(&commits, &what);
}

/// Starts a server on what a kill left, and deals with what was interrupted as
/// a person and an operator do. Returns how many commands that were.
fn start_after_a_kill(
    folder: &Path,
    events: &[Event],
    disk: &[Found],
    parts: &Parts,
    round: u64,
) -> usize {
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let started = start(Arc::clone(&store));
    let server = Arc::new(started.ctx());
    let mut last = HashMap::new();
    for change in disk {
        last.insert(&change.row, change.n);
    }
    let shown = |row: &(String, String)| {
        let rows = server.registry.get(&row.0);
        let shown = rows.and_then(|rows| rows.get_value(&Arc::from(row.1.as_str())));
        shown.map(|row| number(row.as_ref()))
    };
    for (row, n) in last {
        assert_eq!(shown(row), n, "kill {round}: {row:?}");
    }
    assert_eq!(store.status().entries, 0, "kill {round}: a load wrote");
    let unseen = |server: &MykoServerContext| {
        let mut all = server.interrupted_commands();
        all.retain(|command| !command.seen);
        all
    };
    let found = unseen(&server);
    let mut listed: Vec<_> = found
        .iter()
        .map(|command| command.transaction_id.to_string())
        .collect();
    listed.sort();
    let open = parts.listed.iter().filter(|(_, (_, end))| end.is_none());
    let mut expected: Vec<_> = open.map(|(tx, _)| tx.clone()).collect();
    expected.sort();
    assert_eq!(listed, expected, "kill {round}");
    // One that said it wrote something that is not there is among them.
    let there: std::collections::HashSet<_> = disk.iter().filter_map(|found| found.n).collect();
    for event in events {
        if let Event::Write {
            n,
            by: Some(by),
            removes: false,
            ..
        } = event
            && !there.contains(n)
            && disk.iter().any(|found| found.tx.as_ref() == Some(by))
        {
            assert!(listed.contains(by), "kill {round}: {by} is not listed");
        }
    }
    // A start ends what a removal began.
    started.establish_relations();
    let rows = |ty: &str| server.registry.get(ty).map(|rows| rows.snapshot());
    for (_, part) in rows("Part").into_iter().flatten() {
        let part = part.as_any().downcast_ref::<Part>().unwrap();
        let whole = ("Whole".to_owned(), part.whole_id.0.to_string());
        assert!(
            shown(&whole).is_some(),
            "kill {round}: {part:?} has no whole"
        );
    }
    store.flush().unwrap();
    let health = myko_server::DurableStore::persister(&*store).health();
    assert_eq!(health.trouble().is_some(), !found.is_empty());
    // The person undoes it, unless somebody else is in the way.
    for command_of in &found {
        let user = command_of.user_id.as_deref().unwrap();
        let undo = UndoTransaction {
            transaction_id: command_of.transaction_id.to_string(),
        };
        let by = format!("undo-{round}-{}", command_of.id);
        if let Err(error) = undo.execute(command(&server, user, &by)) {
            assert!(
                error.message.contains("conflicts") || error.message.contains("not opted"),
                "kill {round}: {}",
                error.message
            );
        }
    }
    let ids: Vec<_> = found.iter().map(|command| command.id.clone()).collect();
    if !ids.is_empty() {
        let ctx = command(&server, "ann", &format!("see-{round}"));
        let see = myko::entities::framework_reports::SeeInterruptedCommands { ids };
        let (seen, unstored) = server.operate(|| see.execute(ctx));
        seen.unwrap();
        unstored.wait().unwrap();
    }
    assert_eq!(unseen(&server), [], "kill {round}");
    assert_eq!(health.trouble(), None, "kill {round}");
    drop((server, started));
    store.close().unwrap();
    found.len()
}

#[test]
fn a_kill_at_any_time_leaves_what_the_model_allows() {
    let kills = count("MYKO_NODE_STORE_ANY_KILLS", 20);
    let folder = common::folder("any-kills");
    if kills == 0 {
        return;
    }
    let (mut answers, mut writes, mut interrupted) = (0, 0, 0);
    let seed = count("MYKO_NODE_STORE_ANY_SEED", 0);
    for round in seed..seed + kills {
        if round % 10 == 0 && folder.exists() {
            std::fs::remove_dir_all(&folder).unwrap();
        }
        let draws = Draws::new(round);
        let events = kill(&folder, round + 1, 1 + draws.below(600));
        answers += events
            .iter()
            .filter(|event| matches!(event, Event::Answered { .. }))
            .count();
        let journal = RedbJournal::open(
            folder.join("journal.redb"),
            myko_journal_redb::Options::default(),
        )
        .unwrap();
        let (mut disk, mut parts) = found(&journal, &[]);
        // The rows of this round. An earlier one that was interrupted stays.
        let of = |id: &str| {
            let name = id.split('.').next().unwrap();
            let number: u64 = name.trim_start_matches('h').parse().unwrap();
            number / 1000 == round + 1
        };
        disk.retain(|change| of(&change.row.1));
        parts.listed.retain(|tx, _| of(tx));
        writes += disk.len();
        // The disk says nothing of its commits after a kill.
        for (began, end) in parts.listed.values_mut() {
            (*began, *end) = (1, end.map(|_| 2));
        }
        check_kill(&events, &disk, &parts, round);
        drop(journal);
        interrupted += start_after_a_kill(&folder, &events, &disk, &parts, round);
    }
    std::fs::remove_dir_all(&folder).unwrap();
    println!(
        "{kills} kills, {answers} answers, {writes} writes on the disk, {interrupted} interrupted"
    );
    assert!(kills < 20 || answers > 0 && writes > 0);
    assert!(kills < 100 || interrupted > 0);
}
