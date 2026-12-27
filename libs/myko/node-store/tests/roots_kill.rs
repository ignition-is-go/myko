//! Kills of a server whose commands write under several roots.
//!
//! `MYKO_NODE_STORE_ROOT_KILLS` sets how many times the server is killed.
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
    collections::{BTreeMap, BTreeSet},
    io::{BufRead as _, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

use common::user::command;
use myko::{
    command::CommandHandler as _,
    entities::undo::UndoLastTransaction,
    prelude::{AnyItem, EventPublishing as _},
    server::MykoServerContext,
};
use myko_entry::{Content, Delivery, Edit, Opened, Root, Sequence, Subject};
use myko_journal::{Journal as _, is_order_note};
use myko_journal_redb::{Options, RedbJournal};
use myko_node_store::NodeStore;
use myko_permissions as _;
use myko_server::{DurableStore as _, MykoServer};
use sheet::Sheet;
use side::Side;
use tab::Tab;

mod sheet {
    use myko::prelude::*;

    #[myko_item(shared(root), undoable)]
    pub struct Sheet {
        pub name: String,
    }
}

mod tab {
    use super::sheet::{Sheet, SheetId};
    use myko::prelude::*;

    #[myko_item(shared(below = sheet_id), undoable)]
    pub struct Tab {
        #[belongs_to(Sheet)]
        pub sheet_id: SheetId,
        pub name: String,
    }
}

mod side {
    use myko::prelude::*;

    #[myko_item(local, undoable)]
    pub struct Side {
        pub name: String,
    }
}

const CHILD_ENV: &str = "MYKO_NODE_STORE_ROOT_KILL_CHILD";
const ROUNDS_ENV: &str = "MYKO_NODE_STORE_ROOT_KILLS";
const LIMIT: Duration = Duration::from_secs(120);
const TYPES: [&str; 3] = ["Sheet", "Side", "Tab"];
/// Two sheets, so the rows are under three roots with the private one.
const SHEETS: u64 = 2;

fn serve(folder: &Path) -> (Arc<NodeStore>, MykoServer, Arc<MykoServerContext>) {
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    server.establish_relations();
    let ctx = Arc::new(server.ctx());
    (store, server, ctx)
}

/// One row of each type, with one name. A command writes all three, so its
/// entries are in two chains.
fn rows(at: u64, name: &str) -> [Arc<dyn AnyItem>; 3] {
    let id = format!("r{at}");
    [
        Arc::new(Sheet {
            id: id.as_str().into(),
            name: name.into(),
        }),
        Arc::new(Tab {
            id: id.as_str().into(),
            sheet_id: id.as_str().into(),
            name: name.into(),
        }),
        Arc::new(Side {
            id: id.as_str().into(),
            name: name.into(),
        }),
    ]
}

/// The server process. It returns at once in the test run itself.
#[test]
#[ignore = "runs as the server process of the kill test"]
fn child() {
    let Some(folder) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let (store, _server, ctx) = serve(Path::new(&folder));
    let life = store.status().head.unwrap().number.get();
    for step in 0_u64..=u64::MAX {
        let tx = format!("{life}-{step}");
        let run = command(&ctx, "ann", &tx);
        let changed = if step % 4 == 3 {
            UndoLastTransaction {}
                .execute(run)
                .is_ok_and(|undone| undone.is_some())
        } else {
            run.emit_set_any_batch(rows(step % SHEETS, &tx)).unwrap();
            true
        };
        if step % 2 == 0 {
            store.flush().unwrap();
            if changed {
                println!("ACK {tx}");
            }
        }
    }
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

/// Runs a server on `folder` until it has reported some transactions, kills
/// it a while later, and gives every one that it reported.
fn run_and_kill(folder: &Path, wait: Duration) -> Vec<String> {
    let mut child = Command::new("sh")
        .args(["-c", r#"ulimit -c 0; exec "$0" "$@""#])
        .arg(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ENV, folder)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let child = Killed(child);
    let (found, lines) = flume::unbounded();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some((_, tx)) = line.split_once("ACK ")
                && found.send(tx.to_owned()).is_err()
            {
                break;
            }
        }
    });
    let mut reported = vec![lines.recv_timeout(LIMIT).expect("a first report")];
    std::thread::sleep(wait);
    drop(child);
    reported.extend(lines.iter());
    reported
}

/// What the journal file of a closed store holds.
struct OnDisk {
    entries: u64,
    /// How many entries the notes of the order give a position.
    placed: u64,
    chains: usize,
    /// How often each name was written to a row of each type, and how often
    /// a row of each type was removed.
    written: BTreeMap<String, [u64; 3]>,
    /// The root of every row that was written.
    roots: BTreeMap<(usize, String), BTreeSet<Root>>,
}

fn on_disk(folder: &Path) -> OnDisk {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let mut found = OnDisk {
        entries: 0,
        placed: 0,
        chains: 0,
        written: BTreeMap::new(),
        roots: BTreeMap::new(),
    };
    for note in journal.notes().unwrap() {
        if !is_order_note(&note.name) {
            continue;
        }
        for line in String::from_utf8(note.value).unwrap().lines() {
            let parts: Vec<_> = line.split(' ').collect();
            found.placed += match parts.as_slice() {
                ["r", _, _, count] => count.parse::<u64>().unwrap(),
                ["o", _, _, _] => 1,
                _ => panic!("a line of the order that is not read: {line}"),
            };
        }
    }
    for chain in journal.chains().unwrap() {
        let first = journal.at(&chain, Sequence::FIRST).unwrap();
        let (_, root) = first.first().unwrap().header().opening().unwrap();
        found.chains += 1;
        let mut number = Some(Sequence::FIRST);
        while let Some(at) = number {
            let records = journal.at(&chain, at).unwrap();
            if records.is_empty() {
                break;
            }
            for record in records {
                found.entries += 1;
                let Delivery::Full(entry) = record.delivery() else {
                    continue;
                };
                let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
                    continue;
                };
                let Some(ty) = TYPES.iter().position(|ty| *ty == &*change.ty.name) else {
                    continue;
                };
                let Subject::Entity(id) = &change.subject else {
                    continue;
                };
                found
                    .roots
                    .entry((ty, id.to_string()))
                    .or_default()
                    .insert(root);
                let name = match &change.edit {
                    Edit::Remove(_) => Some(format!("removed {id}")),
                    Edit::Fields(fields) => fields
                        .edits()
                        .iter()
                        .find(|edit| &*edit.field == "name")
                        .and_then(|edit| edit.value.as_ref())
                        .map(|value| serde_json::from_slice(value.as_bytes()).unwrap()),
                };
                if let Some(name) = name {
                    found.written.entry(name).or_default()[ty] += 1;
                }
            }
            number = at.next();
        }
    }
    found
}

/// What the history says of every transaction of the user, the newest first.
fn listed(store: &NodeStore) -> Vec<String> {
    let history = store.history().unwrap();
    let mut before = None;
    let mut found = Vec::new();
    loop {
        let page = history
            .user_transaction_page(&"ann".into(), before, 200)
            .unwrap();
        let Some(last) = page.last() else {
            return found;
        };
        before = Some(last.first_id);
        found.extend(page.iter().map(|entry| format!("{entry:?}")));
    }
}

/// A kill at any moment leaves each command with all its entries of every
/// root or with none, every entry with its place in the order, and a history
/// that an index made again repeats.
#[test]
fn after_a_kill_a_command_over_several_roots_is_whole_or_absent() {
    let rounds: u64 =
        std::env::var(ROUNDS_ENV).map_or(3, |rounds| rounds.parse().expect("a number of rounds"));
    let folder = common::folder("roots-kill");
    let (mut reported, mut commands, mut offered) = (BTreeSet::new(), 0, 0);
    for round in 0..rounds {
        let wait = Duration::from_micros(150_000 + (round * 7919) % 400_000);
        reported.extend(run_and_kill(&folder, wait));
        let found = on_disk(&folder);
        // Each entry got its position in the commit that stored it.
        assert_eq!(found.placed, found.entries, "round {round}");
        assert_eq!(found.chains, 3, "round {round}");
        for ((ty, id), roots) in &found.roots {
            let [root] = roots.iter().collect::<Vec<_>>()[..] else {
                panic!("round {round}: {} {id} is under {roots:?}", TYPES[*ty]);
            };
            let sheet = &found.roots[&(0, id.clone())];
            match TYPES[*ty] {
                "Side" => assert!(matches!(root, Root::Principal(_)), "round {round}"),
                _ => assert!(matches!(root, Root::Thing(_)) && sheet.contains(root)),
            }
        }
        let (store, server, ctx) = serve(&folder);
        let interrupted = ctx.interrupted_commands();
        for (name, [sheets, sides, tabs]) in &found.written {
            if sheets == sides && sides == tabs {
                continue;
            }
            // A command that is stored in parts is told as interrupted.
            let cut = interrupted.iter().any(|command| {
                name.ends_with(&*command.transaction_id) || name.starts_with("removed")
            });
            assert!(
                cut,
                "round {round}: {name} is written {sheets} {sides} {tabs} times"
            );
        }
        commands = found.written.len();
        let history = store.history().unwrap();
        for tx in &reported {
            assert!(history.transaction_exists(tx).unwrap(), "{tx} is gone");
        }
        drop(history);
        let before = listed(&store);
        offered = before.len();
        drop((ctx, server));
        store.close().unwrap();
        assert!(Arc::into_inner(store).is_some());
        // The index is made again from the journal, and says the same.
        std::fs::remove_file(folder.join("history.redb")).unwrap();
        let (store, server, ctx) = serve(&folder);
        assert_eq!(listed(&store), before, "round {round}");
        drop((ctx, server));
        store.close().unwrap();
    }
    println!(
        "{rounds} kills, {} transactions reported and all there, {commands} names written, \
         {offered} listed",
        reported.len()
    );
    assert!(offered > 0);
    std::fs::remove_dir_all(&folder).unwrap();
}
