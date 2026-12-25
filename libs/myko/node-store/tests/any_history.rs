//! Random commands that read and write a few rows at the same time, call each
//! other, end in the middle, run for longer than others, say that a part of
//! them stands, and undo what others did.
//!
//! A plain model says what may be on the disk together. It knows nothing of the
//! store: only what each command wrote and saw, in the order it happened.
//!
//! 1. The writes of a command, or of a part that its author let stand, are in
//!    one commit.
//! 2. What a command saw is in the same commit or an earlier one. So is the
//!    earlier write of a row that it wrote again, and its own earlier part.
//! 3. When a command is answered, all it wrote and saw is on the disk.
//!
//! The first test looks at each commit, so it covers a kill at any of them. In
//! the second one the process is killed.
//!
//! `MYKO_NODE_STORE_ANY_HISTORIES` and `MYKO_NODE_STORE_ANY_KILLS` set how many.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::print_stdout
)]

mod common;

use std::{
    collections::{BTreeMap, HashMap},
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

type Work = Box<dyn FnOnce(&CommandContext) + Send>;
static SCRIPTS: AtomicU64 = AtomicU64::new(0);
static CALLED: Mutex<BTreeMap<u64, Work>> = Mutex::new(BTreeMap::new());

type Row = (&'static str, String);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    /// The write with the number `n`. `by` is `None` for one of no command.
    Write {
        n: u64,
        by: Option<String>,
        part: u64,
        row: Row,
        removes: bool,
    },
    /// The command saw the write `n`.
    Saw { by: String, part: u64, n: u64 },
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
                part,
                row,
                removes,
            } => {
                let by = by.as_deref().unwrap_or("-");
                format!("w {n} {by} {part} {} {} {removes}", row.0, row.1)
            }
            Self::Saw { by, part, n } => format!("s {by} {part} {n}"),
            Self::Undid { by, writes } => format!("u {by} {writes}"),
            Self::Answered { by, .. } => format!("a {by}"),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let words: Vec<&str> = line.split(' ').collect();
        Some(match words[..] {
            ["w", n, by, part, ty, id, removes] => Self::Write {
                n: n.parse().ok()?,
                by: (by != "-").then(|| by.to_owned()),
                part: part.parse().ok()?,
                row: (TYPES.into_iter().find(|name| *name == ty)?, id.to_owned()),
                removes: removes.parse().ok()?,
            },
            ["s", by, part, n] => Self::Saw {
                by: by.to_owned(),
                part: part.parse().ok()?,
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
            part: by.map_or(0, |by| by.part.load(Ordering::SeqCst)),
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
            part: by.part.load(Ordering::SeqCst),
            n,
        });
    }
}

type World = Arc<Mutex<Trace>>;

/// One command and all that it calls.
struct Actor {
    tx: String,
    part: AtomicU64,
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
}

impl Clone for Scene {
    fn clone(&self) -> Self {
        Self {
            server: Arc::clone(&self.server),
            world: Arc::clone(&self.world),
            name: self.name.clone(),
            draws: Arc::clone(&self.draws),
            control: self.control.clone(),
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
                    // It is no whole, and this must not make it one.
                    ctx.what_i_wrote_stands();
                });
                CALLED.lock().unwrap().insert(script, work);
                ctx.execute_command(called::Called { script }).unwrap();
            }
            10 if may_call => {
                ctx.what_i_wrote_stands();
                by.part.fetch_add(1, Ordering::SeqCst);
            }
            11 | 12 => {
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
            part: AtomicU64::new(0),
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
        unstored.wait()?;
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
                        scene.command(number).unwrap();
                    }
                    if scene.draws.below(5) == 0 {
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
#[derive(Debug)]
struct Found {
    /// The commit it is in, from 1.
    commit: usize,
    tx: Option<String>,
    row: (String, String),
    /// `None` for a removal.
    n: Option<u64>,
}

/// All changes in the journal, of which `ends` says where each commit ends.
fn found(journal: &impl Journal, ends: &[usize]) -> Vec<Found> {
    let mut found = Vec::new();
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
    found
}

/// Checks what is on the disk by the rules at the top. A failure comes with all
/// that happened.
fn check(events: &[Event], disk: &[Found], what: &str) {
    let checked = std::panic::catch_unwind(|| check_all(events, disk, what));
    if let Err(failure) = checked {
        for event in events {
            println!("{what}: {}", event.line());
        }
        for found in disk {
            println!("{what}: {found:?}");
        }
        std::panic::resume_unwind(failure);
    }
}

/// The writes of a part, each with its number and the commit it is in.
type Writes = Vec<(u64, Option<usize>)>;

#[allow(clippy::too_many_lines)]
fn check_all(events: &[Event], disk: &[Found], what: &str) {
    // The commit of each write. A removal has no number on the disk, so those
    // of a command are taken in their order.
    let mut commits: HashMap<u64, usize> = HashMap::new();
    let mut removals: HashMap<(Option<&str>, &str, &str), Vec<usize>> = HashMap::new();
    let mut undone: HashMap<&str, Vec<usize>> = HashMap::new();
    for found in disk {
        if let Some(tx) = &found.tx {
            undone.entry(tx).or_default().push(found.commit);
        }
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
    // before a command does, which then writes nothing and rests on the undo.
    let undoes = |tx: &str| {
        let is = |event: &Event| matches!(event, Event::Undid { by, .. } if by == tx);
        events.iter().any(is)
    };
    let taken = |row: &Row| {
        let removes = |found: &&Found| {
            let same = found.row.0 == row.0 && found.row.1 == row.1;
            same && found.n.is_none() && found.tx.as_deref().is_some_and(undoes)
        };
        disk.iter().find(removes).map(|found| found.commit)
    };
    let mut parts: HashMap<(&str, u64), Writes> = HashMap::new();
    let mut rows: HashMap<&Row, Vec<(u64, Option<&str>)>> = HashMap::new();
    for event in events {
        if let Event::Write {
            n,
            by,
            part,
            row,
            removes,
        } = event
        {
            if *removes {
                let key = (by.as_deref(), row.0, row.1.as_str());
                if let Some(commit) = removals.get_mut(&key).and_then(Vec::pop) {
                    commits.insert(*n, commit);
                } else if let Some(commit) = taken(row) {
                    commits.insert(*n, commit);
                    rows.entry(row).or_default().push((*n, by.as_deref()));
                    continue;
                }
            }
            if let Some(by) = by {
                let commit = commits.get(n).copied();
                parts.entry((by, *part)).or_default().push((*n, commit));
            }
            rows.entry(row).or_default().push((*n, by.as_deref()));
        }
    }
    let whole = |by: &str, part: u64| parts.get(&(by, part)).map(|writes| writes[0].1);
    // 1. A part is in one commit or nowhere, and not before the one before it.
    for ((by, part), writes) in &parts {
        let commit = writes[0].1;
        assert!(
            writes.iter().all(|(_, other)| *other == commit),
            "{what}: {by} part {part} is not in one commit: {writes:?}"
        );
        for earlier in (0..*part).filter_map(|earlier| whole(by, earlier)) {
            assert!(
                commit.is_none() || earlier.is_some() && earlier <= commit,
                "{what}: {by} part {part} came before an earlier one"
            );
        }
    }
    // The first commit that has the write, or a later value of its row when no
    // command made it. While the disk is late only the last of those is kept.
    let there = |n: u64| {
        commits.get(&n).copied().or_else(|| {
            let of = rows
                .values()
                .find(|writes| writes.iter().any(|(m, _)| *m == n))?;
            let at = of.iter().position(|(m, _)| *m == n)?;
            of[at].1.is_none().then_some(())?;
            let later = of[at + 1..].iter();
            later.filter_map(|(n, _)| commits.get(n).copied()).min()
        })
    };
    // 2. An earlier write of the same row, and what was seen, came with it or
    // before.
    for writes in rows.values() {
        for pair in writes.windows(2) {
            if let Some(commit) = commits.get(&pair[1].0) {
                let earlier = there(pair[0].0);
                assert!(
                    earlier.is_some_and(|earlier| earlier <= *commit),
                    "{what}: write {} is on the disk and {} before it is not",
                    pair[1].0,
                    pair[0].0
                );
            }
        }
    }
    for event in events {
        match event {
            Event::Saw { by, part, n } => {
                if let Some(Some(commit)) = whole(by, *part) {
                    assert!(
                        there(*n).is_some_and(|seen| seen <= commit),
                        "{what}: {by} part {part} is on the disk and {n}, which it saw, is not"
                    );
                }
            }
            Event::Undid { by, writes } => {
                let there = undone.get(by.as_str()).map_or(&[][..], Vec::as_slice);
                assert_eq!(there.len(), *writes, "{what}: the undo {by}");
                assert!(there.windows(2).all(|two| two[0] == two[1]), "{what}: {by}");
            }
            // 3.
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
            }
            Event::Write { .. } => {}
        }
    }
}

fn count(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |set| set.parse().unwrap())
}

fn serve(store: Arc<NodeStore>) -> Arc<MykoServerContext> {
    let server = MykoServer::builder().with_store(store).build();
    server.load_store().unwrap();
    Arc::new(server.ctx())
}

fn scene(server: &Arc<MykoServerContext>, number: u64, control: Option<Arc<Control>>) -> Scene {
    Scene {
        server: Arc::clone(server),
        world: Arc::new(Mutex::new(Trace {
            events: Vec::new(),
            last: HashMap::new(),
            next: number * 1000 + 1,
            says: control.is_none(),
        })),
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
    parts: AtomicU64,
}

impl Tried {
    fn add(&self, events: &[Event]) {
        let mut wrote: HashMap<u64, &str> = HashMap::new();
        let mut answered = Vec::new();
        for event in events {
            match event {
                Event::Write { n, by, part, .. } => {
                    wrote.extend(by.as_deref().map(|by| (*n, by)));
                    self.parts
                        .fetch_add(u64::from(*part == 1), Ordering::SeqCst);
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

/// Runs `EACH` histories and checks the disk after each server.
fn run(first: u64, tried: &Tried) {
    let options = StoreOptions {
        // Some keep only the last value of a row that nobody asks for.
        max_pending: NonZeroU64::new(first / EACH % 4),
        ..StoreOptions::default()
    };
    let (store, control, path) = held::open(&format!("any-{first}"), options);
    let server = serve(Arc::clone(&store));
    let scenes: Vec<_> = (first..first + EACH)
        .map(|number| scene(&server, number, Some(Arc::clone(&control))))
        .collect();
    let mut all = Vec::new();
    for scene in &scenes {
        scene.play();
        let events = std::mem::take(&mut scene.world.lock().unwrap().events);
        all.push((scene.name.clone(), events));
    }
    drop((scenes, server));
    store.close().unwrap();
    drop(store);
    let disk = found(&control.records(), &control.ends());
    let mut of: HashMap<&str, Vec<Found>> = HashMap::new();
    let names: Vec<String> = all.iter().map(|(name, _)| name.clone()).collect();
    for change in disk {
        let name = change.row.1.split('.').next().unwrap().to_owned();
        if let Some(name) = names.iter().find(|held| **held == name) {
            of.entry(name).or_default().push(change);
        }
    }
    for (name, events) in &all {
        let disk = of.remove(name.as_str()).unwrap_or_default();
        check(events, &disk, name);
        tried.add(events);
    }
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn whatever_commands_do_the_disk_never_holds_what_the_model_forbids() {
    let histories = count("MYKO_NODE_STORE_ANY_HISTORIES", 2_000);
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
                    run(first, &tried);
                }
            })
        })
        .collect();
    for thread in threads {
        thread.recv().expect("a history failed");
    }
    let [unsaved, undone, parts] =
        [&tried.unsaved, &tried.undone, &tried.parts].map(|count| count.load(Ordering::SeqCst));
    println!(
        "{histories} histories in {:?}: {unsaved} reads of what was not answered yet, {undone} \
         undone, {parts} writes in a later part",
        began.elapsed()
    );
    assert!(histories < 1_000 || unsaved > 0 && undone > 0 && parts > 0);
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

#[test]
fn a_kill_at_any_time_leaves_what_the_model_allows() {
    let kills = count("MYKO_NODE_STORE_ANY_KILLS", 20);
    let folder = common::folder("any-kills");
    if kills == 0 {
        return;
    }
    let (mut answers, mut writes) = (0, 0);
    for round in 0..kills {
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
        // The rows of this round.
        let mut disk = found(&journal, &[]);
        let of = |number: u64| number / 1000 == round + 1;
        disk.retain(|change| {
            let name = change.row.1.split('.').next().unwrap();
            of(name.trim_start_matches('h').parse().unwrap())
        });
        writes += disk.len();
        check(&events, &disk, &format!("kill {round}"));
        drop(journal);
        // A start finds what the journal holds, and has nothing to repair.
        let store = Arc::new(NodeStore::open(&folder).unwrap());
        let server = serve(Arc::clone(&store));
        let mut last = HashMap::new();
        for change in &disk {
            last.insert(&change.row, change.n);
        }
        for (row, n) in last {
            let rows = server.registry.get(&row.0);
            let shown = rows.and_then(|rows| rows.get_value(&Arc::from(row.1.as_str())));
            assert_eq!(
                shown.map(|row| number(row.as_ref())),
                n,
                "kill {round}: {row:?}"
            );
        }
        let entries = store.status().entries;
        assert_eq!(entries, 0, "kill {round}: the start had to repair rows");
        drop(server);
        store.close().unwrap();
    }
    std::fs::remove_dir_all(&folder).unwrap();
    println!("{kills} kills, {answers} answers and {writes} writes on the disk");
    assert!(kills < 20 || answers > 0 && writes > 0);
}
