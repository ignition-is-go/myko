//! The rules of undo on the journal that a list of what happened decides: an
//! undo is one commit, somebody who relies on a row is in the way of its undo,
//! and an id that is used again changes nothing about its first transaction.
//!
//! `MYKO_NODE_STORE_UNDO_SPLIT_ROUNDS` sets how many times a server is killed
//! inside an undo.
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
    io::{BufRead as _, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime},
};

use common::held;
use item::{RuleRow, RuleRowId};
use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::undo::{UndoTransaction, UndoTransactions},
    hyphae::Gettable as _,
    identity::UserId,
    item::item_origin,
    prelude::*,
    request::RequestContext,
    server::{
        HandlerRegistry, HistoryEntityKey, HistoryFilter, HistoryReplayProvider, HistoryUpdate,
    },
    wire::QueryWindow,
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use myko_entry::TypeName;
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::{DurableStore as _, MykoServer};
use pair_item::{RulePair, RulePairId};

mod item {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct RuleRow {
        pub value: i64,
    }
}

mod pair_item {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct RulePair {
        pub voted: i64,
        pub free: i64,
    }
}

const CHILD_ENV: &str = "MYKO_NODE_STORE_UNDO_SPLIT_CHILD";
const SIZE_ENV: &str = "MYKO_NODE_STORE_UNDO_SPLIT_SIZE";
const ROUNDS_ENV: &str = "MYKO_NODE_STORE_UNDO_SPLIT_ROUNDS";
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

fn command(server: &MykoServer, user: &str, tx: &str) -> CommandContext {
    let session = AuthSession::new(
        AuthenticatedIdentity {
            user_id: Some(user.into()),
            principal: Principal {
                issuer: "test".into(),
                subject: user.into(),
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

fn row(id: &str, value: i64) -> RuleRow {
    RuleRow {
        id: id.into(),
        value,
    }
}

/// One server, and the store below it.
struct Life {
    store: Arc<NodeStore>,
    server: MykoServer,
}

impl Life {
    fn of(store: Arc<NodeStore>) -> Self {
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        Self { store, server }
    }

    fn open(folder: &Path) -> Self {
        Self::of(Arc::new(NodeStore::open(folder).unwrap()))
    }

    fn close(self) {
        drop(self.server);
        self.store.close().unwrap();
    }

    fn history(&self) -> Arc<dyn HistoryReplayProvider> {
        self.store.history().unwrap()
    }

    fn edit(&self, user: &str, tx: &str, rows: &[(&str, i64)]) {
        let context = command(&self.server, user, tx);
        for (id, value) in rows {
            context.emit_set(&row(id, *value)).unwrap();
        }
        drop(context);
        self.store.flush().unwrap();
    }

    fn undo(&self, user: &str, tx: &str, by: &str) -> Result<(), String> {
        UndoTransaction {
            transaction_id: tx.into(),
        }
        .execute(command(&self.server, user, by))
        .map(drop)
        .map_err(|error| error.message)
    }

    fn value(&self, id: &str) -> Option<i64> {
        let id = RuleRowId::from(Arc::<str>::from(id));
        let row = self.server.ctx().entity_snapshot::<RuleRow>(&id)?;
        Some(row.value)
    }

    fn list(&self, user: &str) -> Vec<String> {
        self.history()
            .user_transaction_page(&UserId::from(user), None, 200)
            .unwrap()
            .iter()
            .map(|page| page.transaction_id.to_string())
            .collect()
    }

    /// The live list of `user`: each transaction, and whether a later change
    /// is in its way.
    fn live(&self, user: &str) -> Vec<(String, bool)> {
        let cell = self
            .history()
            .undo_list_source(&UserId::from(user))
            .unwrap();
        let listed = self.list(user);
        let deadline = Instant::now() + LIMIT;
        loop {
            let shown = cell.get();
            if let Some(page) = &shown.page {
                let found: Vec<_> = page
                    .entries
                    .iter()
                    .map(|entry| {
                        (
                            entry.transaction_id.to_string(),
                            !entry.conflicts.is_empty(),
                        )
                    })
                    .collect();
                if found.iter().map(|(tx, _)| tx).eq(&listed) {
                    return found;
                }
            }
            assert!(Instant::now() < deadline, "{shown:?} is not {listed:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Checks `check` on the running server and again after a restart.
fn and_after_a_restart(folder: &Path, life: Life, check: impl Fn(&Life)) -> Life {
    check(&life);
    life.close();
    let life = Life::open(folder);
    check(&life);
    life
}

fn done(folder: &Path, life: Life) {
    life.close();
    std::fs::remove_dir_all(folder).unwrap();
}

// ---- an undo is one commit ----

fn ids(size: usize) -> Vec<String> {
    (0..size).map(|at| format!("r{at}")).collect()
}

/// The server process. It edits every row in one transaction and undoes it,
/// again and again, and says when each undo begins and when it is done. It
/// returns at once in the test run itself.
#[test]
#[ignore = "runs as the server process of the kill test"]
fn child() {
    let Some(folder) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let size = std::env::var(SIZE_ENV).unwrap().parse().unwrap();
    let life = Life::open(Path::new(&folder));
    let start = life.store.status().head.unwrap().number.get();
    let ids = ids(size);
    // Longer than any round, and an end for a child whose parent is gone.
    for step in 0..1000_u64 {
        let tx = format!("t{start}-{step}");
        let value = i64::try_from(start * 10_000 + step).unwrap();
        let context = command(&life.server, "ann", &tx);
        let rows: Vec<_> = ids.iter().map(|id| row(id, value)).collect();
        context.emit_set_batch(&rows).unwrap();
        drop(context);
        life.store.flush().unwrap();
        println!("BEGIN {tx} {value}");
        life.undo("ann", &tx, &format!("u{start}-{step}")).unwrap();
        println!("DONE {tx} {value}");
    }
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

/// Lets a server undo `skipped` transactions, kills it `wait` after the next
/// undo began, and gives what it said, and how long its last whole undo took.
fn killed_in_an_undo(folder: &Path, size: usize, wait: Duration) -> (Vec<String>, Duration) {
    let mut child = Command::new("sh")
        .args(["-c", r#"ulimit -c 0; exec "$0" "$@""#])
        .arg(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ENV, folder)
        .env(SIZE_ENV, size.to_string())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let child = Killed(child);
    let (found, lines) = flume::unbounded();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            // The test harness writes on the line of the first one.
            let line = ["BEGIN ", "DONE "]
                .iter()
                .find_map(|word| line.find(word).map(|at| line.split_at(at).1.to_owned()));
            if let Some(line) = line
                && found.send((line, Instant::now())).is_err()
            {
                break;
            }
        }
    });
    let mut said = Vec::new();
    let next = || lines.recv_timeout(LIMIT).expect("the server went on");
    let ((begin, before), (end, after)) = (next(), next());
    said.extend([begin, end]);
    said.push(next().0);
    std::thread::sleep(wait);
    drop(child);
    said.extend(lines.iter().map(|(line, _)| line));
    (said, after - before)
}

#[test]
fn a_kill_never_splits_an_undo() {
    let rounds: u64 =
        std::env::var(ROUNDS_ENV).map_or(9, |rounds| rounds.parse().expect("a number of rounds"));
    let mut draw = 7_u64;
    let (mut whole, mut none, mut split) = (0, 0, Vec::new());
    for size in [1, 20, 1000] {
        let folder = common::folder(&format!("undo-split-{size}"));
        let mut took = Duration::from_millis(20);
        for round in 0..rounds.div_ceil(3) {
            if round % 10 == 9 {
                // A short journal opens fast.
                std::fs::remove_dir_all(&folder).unwrap();
            }
            draw = draw.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let wait = took.mul_f64(f64::from(u32::try_from(draw >> 33).unwrap()) / 2e9 * 1.2);
            let (said, last) = killed_in_an_undo(&folder, size, wait);
            took = last;
            let life = Life::open(&folder);
            let listed = life.list("ann");
            let values: Vec<_> = ids(size).iter().map(|id| life.value(id)).collect();
            for line in &said {
                let [word, tx, value] = line.split(' ').collect::<Vec<_>>()[..] else {
                    panic!("{line}");
                };
                let value = Some(value.parse::<i64>().unwrap());
                let marked = !listed.iter().any(|listed| listed == tx);
                let left = values.iter().filter(|held| **held == value).count();
                // The last one to begin is the one that the kill came in.
                let state = format!("{size} rows, round {round}, {tx}: {left} left, {marked}");
                match (left, marked) {
                    (0, true) => whole += u32::from(word == "BEGIN"),
                    (left, false) if left == size && word == "BEGIN" => {
                        none += 1;
                        life.undo("ann", tx, &format!("again-{tx}")).unwrap();
                        assert!(ids(size).iter().all(|id| life.value(id) != value));
                    }
                    _ => split.push(state),
                }
            }
            life.close();
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }
    println!("{rounds} kills: {whole} undos were there whole, {none} not at all");
    assert!(split.is_empty(), "{} split: {split:#?}", split.len());
}

const fn patient() -> StoreOptions {
    StoreOptions {
        max_pending: None,
        retry_delay: Duration::from_millis(1),
        flush_limit: Some(Duration::from_secs(5)),
        stall_limit: None,
        raise_logged_every: None,
        gap: Duration::from_millis(20),
    }
}

/// The rows of the change entries on the disk, and the finished transactions.
fn state(life: &Life, ids: &[String]) -> (usize, bool) {
    let left = ids.iter().filter(|id| life.value(id) == Some(2)).count();
    (left, life.list("ann").iter().any(|tx| tx == "edit"))
}

/// Edits `size` rows on a new disk, and gives the server.
fn edited(name: &str, size: usize) -> (Life, Arc<held::Control>, std::path::PathBuf) {
    edited_with(patient(), name, size)
}

/// [`edited`] for a test that holds the disk, on a slow machine for long.
fn edited_to_hold(name: &str, size: usize) -> (Life, Arc<held::Control>, std::path::PathBuf) {
    let options = StoreOptions {
        flush_limit: Some(LIMIT),
        ..patient()
    };
    edited_with(options, name, size)
}

fn edited_with(
    options: StoreOptions,
    name: &str,
    size: usize,
) -> (Life, Arc<held::Control>, std::path::PathBuf) {
    let (store, control, folder) = held::open(name, options);
    let life = Life::of(store);
    let ids = ids(size);
    let rows = |value| {
        ids.iter()
            .map(|id| (id.as_str(), value))
            .collect::<Vec<_>>()
    };
    life.edit("ben", "made", &rows(1));
    life.edit("ann", "edit", &rows(2));
    life.store.flush().unwrap();
    (life, control, folder)
}

/// Opens another server on what the disk of `life` holds now, as a kill of
/// `life` leaves it, and checks that the undo is there whole or not at all.
fn whole_or_not(life: &Life, control: &Arc<held::Control>, size: usize, wanted: Option<bool>) {
    // Two tests may run in one process.
    static COPIES: AtomicU64 = AtomicU64::new(0);
    let copy = Arc::new(held::Control::default());
    copy.put_journal(control.records());
    let copies = COPIES.fetch_add(1, Ordering::Relaxed);
    let folder = common::folder(&format!("undo-copy-{copies}"));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::copy(
        life.store.folder().path().join("node.key"),
        folder.join("node.key"),
    )
    .unwrap();
    let after = Life::of(held::open_again(&copy, &folder, patient()));
    let found = state(&after, &ids(size));
    assert!(
        found == (0, false) || found == (size, true),
        "{found:?} of {size}"
    );
    if let Some(undone) = wanted {
        assert_eq!(found == (0, false), undone);
    }
    after.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_undo_is_one_commit_and_answers_after_it() {
    for size in [1, 20, 3000] {
        let (life, control, folder) = edited_to_hold(&format!("undo-one-commit-{size}"), size);
        let release = held::Release(control.clone());
        control.set(|disk| disk.hold = true);
        let server = life.server.ctx();
        drop(server);
        let life = Arc::new(life);
        let undoing = Arc::clone(&life);
        let answer = held::spawn(move || undoing.undo("ann", "edit", "undo"));
        control.until_holds(1);
        assert!(answer.recv_timeout(Duration::from_millis(50)).is_err());
        whole_or_not(&life, &control, size, Some(false));
        // One commit passes, and it is all of the undo.
        control.set(|disk| disk.passes = 1);
        answer.recv_timeout(LIMIT).unwrap().unwrap();
        whole_or_not(&life, &control, size, Some(true));
        drop(release);
        done(&folder, Arc::into_inner(life).unwrap());
    }
}

#[test]
fn an_undo_whose_commit_fails_is_stored_whole_or_not_at_all() {
    for (name, stored) in [("lost", false), ("found", true)] {
        for size in [1, 20, 1000] {
            let (life, control, folder) = edited(&format!("undo-{name}-{size}"), size);
            control.set(|disk| {
                disk.fail = !stored;
                disk.lands_and_fails = stored;
            });
            let failures = control.failures();
            let refused = life.undo("ann", "edit", "undo");
            assert!(
                control.failures() > failures,
                "{name} {size}: the disk did not fail, and the answer is {refused:?}"
            );
            assert!(stored || refused.is_err(), "{refused:?}");
            whole_or_not(&life, &control, size, Some(stored));
            control.set(|disk| disk.fail = false);
            life.store.flush().unwrap();
            // The store goes on by itself, so the undo is there in the end.
            assert_eq!(state(&life, &ids(size)), (0, false));
            whole_or_not(&life, &control, size, Some(true));
            done(&folder, life);
        }
    }
}

#[test]
fn an_undo_while_reads_fail_is_there_whole_or_not_at_all() {
    for reads in (0..60).chain((60..400).step_by(17)) {
        let (life, control, folder) = edited("undo-read-fails", 20);
        control.forget_largest();
        control.set(|disk| disk.reads_left = Some(reads));
        let answer = life.undo("ann", "edit", "undo");
        whole_or_not(&life, &control, 20, answer.is_ok().then_some(true));
        control.set(|disk| disk.reads_left = None);
        while life.store.flush().is_err() {}
        let found = state(&life, &ids(20));
        if answer.is_err() && found == (20, true) {
            // It was refused before it wrote anything.
            // The journal opens again though nobody writes.
            let until = Instant::now() + LIMIT;
            while let Err(refused) = life.undo("ann", "edit", "again") {
                assert!(Instant::now() < until, "{reads}: {refused}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        assert_eq!(state(&life, &ids(20)), (0, false), "after {reads} reads");
        // Twenty rows, the receipt and the end.
        assert_eq!(control.largest(), 22, "after {reads} reads");
        whole_or_not(&life, &control, 20, Some(true));
        done(&folder, life);
    }
}

#[test]
fn an_undo_of_several_transactions_is_one_commit() {
    let (life, control, folder) = edited_to_hold("undo-range-one-commit", 20);
    let more: Vec<_> = ids(20);
    let more: Vec<_> = more.iter().map(|id| (id.as_str(), 3)).collect();
    life.edit("ann", "more", &more);
    let release = held::Release(control.clone());
    control.set(|disk| disk.hold = true);
    let life = Arc::new(life);
    let undoing = Arc::clone(&life);
    let answer = held::spawn(move || {
        UndoTransactions {
            transaction_ids: vec!["more".into(), "edit".into()],
        }
        .execute(command(&undoing.server, "ann", "undo"))
        .map(drop)
        .map_err(|error| error.message)
    });
    control.until_holds(1);
    control.set(|disk| disk.passes = 1);
    answer.recv_timeout(LIMIT).unwrap().unwrap();
    whole_or_not(&life, &control, 20, Some(true));
    drop(release);
    assert_eq!(life.list("ann"), Vec::<String>::new());
    done(&folder, Arc::into_inner(life).unwrap());
}

// ---- who relies on a row ----

#[test]
fn a_write_that_changes_nothing_is_in_the_way_when_somebody_else_made_it() {
    for other in [None, Some("ben")] {
        let folder = common::folder("undo-relies");
        let life = Life::open(&folder);
        life.edit("ann", "made", &[("a", 1)]);
        match other {
            None => {
                life.server.ctx().set(&row("a", 1)).unwrap();
                life.store.flush().unwrap();
            }
            Some(user) => life.edit(user, "same", &[("a", 1)]),
        }
        let life = and_after_a_restart(&folder, life, |life| {
            let refused = life.undo("ann", "made", "u").unwrap_err();
            assert!(refused.contains("conflicts"), "{refused}");
            assert_eq!(life.live("ann"), [("made".to_owned(), true)]);
            assert_eq!(life.value("a"), Some(1));
        });
        done(&folder, life);
    }
}

#[test]
fn a_value_that_its_writer_repeats_leaves_no_entry() {
    let folder = common::folder("undo-repeats");
    let life = Life::open(&folder);
    let entries = |life: &Life| {
        life.store.flush().unwrap();
        life.history()
            .entity_history_page(
                &myko::server::HistoryEntityKey::new("RuleRow", "a"),
                &myko::wire::QueryWindow {
                    offset: 0,
                    limit: 0,
                },
            )
            .unwrap()
            .total_count
    };
    life.edit("ann", "made", &[("a", 1), ("a", 1)]);
    life.store.flush().unwrap();
    let all = life.store.status().entries;
    life.edit("ann", "same", &[("a", 1)]);
    assert_eq!(entries(&life), 1);
    // Not even the end of the transaction, which has no part.
    assert_eq!(life.store.status().entries, all);
    assert_eq!(life.list("ann"), ["made"]);
    // The server is a writer too, and it is not the row's last one.
    for _ in 0..3 {
        life.server.ctx().set(&row("a", 1)).unwrap();
    }
    assert_eq!(entries(&life), 2);
    life.close();
    let life = Life::open(&folder);
    life.server.ctx().set(&row("a", 1)).unwrap();
    assert_eq!(entries(&life), 2);
    // All of it waits for one commit here.
    life.server.ctx().set(&row("a", 2)).unwrap();
    life.server.ctx().set(&row("a", 2)).unwrap();
    assert_eq!(entries(&life), 3);
    done(&folder, life);
}

// ---- a change between two of one transaction ----

/// `ann` writes the row in the transaction `long`, `other` in `quick`, and
/// `ann` in `long` again.
fn between(folder: &Path, other: &str) -> Life {
    let life = Life::open(folder);
    between_on(&life, other);
    life
}

fn between_on(life: &Life, other: &str) {
    let long = command(&life.server, "ann", "long");
    long.emit_set(&row("a", 1)).unwrap();
    life.edit(other, "quick", &[("a", 2)]);
    long.emit_set(&row("a", 3)).unwrap();
    drop(long);
    life.store.flush().unwrap();
}

#[test]
fn a_change_of_the_same_user_between_two_of_a_transaction_is_not_in_its_way() {
    let folder = common::folder("undo-between-own");
    let life = and_after_a_restart(&folder, between(&folder, "ann"), |life| {
        let refused = life.undo("ann", "quick", "u").unwrap_err();
        assert!(refused.contains("conflicts"), "{refused}");
        assert!(life.live("ann").contains(&("long".to_owned(), false)));
    });
    life.undo("ann", "long", "undo").unwrap();
    assert_eq!(life.value("a"), None);
    done(&folder, life);
}

#[test]
fn a_change_of_another_user_between_two_of_a_transaction_is_in_its_way() {
    let folder = common::folder("undo-between-other");
    let life = and_after_a_restart(&folder, between(&folder, "ben"), |life| {
        let refused = life.undo("ann", "long", "u").unwrap_err();
        assert!(refused.contains("conflicts"), "{refused}");
        assert_eq!(life.live("ann"), [("long".to_owned(), true)]);
    });
    assert_eq!(life.value("a"), Some(3));
    done(&folder, life);
}

/// The list that is watched while it happens says the same.
#[test]
fn a_watched_list_says_who_was_between_two_changes_of_a_transaction() {
    for (other, blocked) in [("ann", false), ("ben", true)] {
        let folder = common::folder("undo-between-watched");
        let life = Life::open(&folder);
        let watched = life
            .history()
            .undo_list_source(&UserId::from("ann"))
            .unwrap();
        assert_eq!(life.live("ann"), []);
        between_on(&life, other);
        assert!(life.live("ann").contains(&("long".to_owned(), blocked)));
        drop(watched);
        done(&folder, life);
    }
}

// ---- an id that is used again ----

#[test]
fn another_user_who_takes_an_id_changes_nothing_about_its_first_transaction() {
    let folder = common::folder("undo-id-of-another");
    let life = Life::open(&folder);
    life.edit("ann", "same", &[("a", 1)]);
    life.edit("ben", "same", &[("b", 1)]);
    let life = and_after_a_restart(&folder, life, |life| {
        assert_eq!(life.live("ann"), [("same".to_owned(), false)]);
        assert_eq!(life.live("ben"), [("same".to_owned(), false)]);
    });
    life.undo("ann", "same", "u1").unwrap();
    assert_eq!((life.value("a"), life.value("b")), (None, Some(1)));
    let life = and_after_a_restart(&folder, life, |life| {
        assert_eq!(life.live("ann"), []);
        assert_eq!(life.live("ben"), [("same".to_owned(), false)]);
        assert!(life.undo("ann", "same", "u2").is_err());
    });
    life.undo("ben", "same", "u3").unwrap();
    assert_eq!(life.value("b"), None);
    done(&folder, life);
}

#[test]
fn an_id_that_its_user_takes_again_makes_no_second_transaction() {
    let folder = common::folder("undo-id-again");
    let life = Life::open(&folder);
    life.edit("ann", "same", &[("a", 1)]);
    life.edit("ann", "same", &[("b", 1)]);
    let life = and_after_a_restart(&folder, life, |life| {
        assert_eq!(life.live("ann"), [("same".to_owned(), false)]);
    });
    // The later row is not in the transaction, so an undo leaves it.
    life.undo("ann", "same", "u1").unwrap();
    assert_eq!((life.value("a"), life.value("b")), (None, Some(1)));
    let life = and_after_a_restart(&folder, life, |life| {
        assert_eq!(life.live("ann"), []);
    });
    // Nor does one that comes after the undo.
    life.edit("ann", "same", &[("a", 5)]);
    let life = and_after_a_restart(&folder, life, |life| {
        assert_eq!(life.live("ann"), []);
        assert!(life.undo("ann", "same", "u2").is_err());
        assert_eq!(life.value("a"), Some(5));
    });
    done(&folder, life);
}

#[test]
fn a_later_change_with_the_id_of_a_transaction_is_in_its_way() {
    let folder = common::folder("undo-id-in-the-way");
    let life = Life::open(&folder);
    life.edit("ann", "same", &[("a", 1)]);
    life.edit("ann", "same", &[("a", 2)]);
    let life = and_after_a_restart(&folder, life, |life| {
        assert_eq!(life.live("ann"), [("same".to_owned(), true)]);
        assert!(life.undo("ann", "same", "u").is_err());
    });
    done(&folder, life);
}

/// An undo under an id that is taken would be a part of nothing, and nobody
/// could tell what it undid.
#[test]
fn an_undo_under_an_id_that_is_taken_is_refused() {
    let folder = common::folder("undo-taken");
    let life = Life::open(&folder);
    life.edit("ann", "made", &[("a", 1)]);
    life.edit("ben", "bens", &[("b", 1)]);
    life.edit("ann", "gone", &[("c", 1)]);
    life.undo("ann", "gone", "undone").unwrap();
    let life = and_after_a_restart(&folder, life, |life| {
        for taken in ["made", "bens", "gone", "undone"] {
            let refused = life.undo("ann", "made", taken).unwrap_err();
            assert!(refused.contains("fresh transaction ID"), "{refused}");
        }
        assert_eq!(life.value("a"), Some(1));
        assert_eq!(life.list("ann"), ["made"]);
    });
    life.undo("ann", "made", "free").unwrap();
    assert_eq!(life.value("a"), None);
    done(&folder, life);
}

/// A range passes over the changes of the transactions that it undoes, and
/// over no other change that only has the id of one. The row has the value that
/// `ann` left, so nothing else refuses.
#[test]
fn a_range_passes_over_no_change_that_only_has_the_id_of_a_part_of_it() {
    for again in ["ben", "ann"] {
        let folder = common::folder("undo-range-ids");
        let life = Life::open(&folder);
        life.edit("ben", "made", &[("a", 1)]);
        life.edit("ann", "old", &[("a", 2)]);
        life.edit("ann", "new", &[("b", 1)]);
        life.edit(again, "new", &[("a", 3), ("a", 2)]);
        let life = and_after_a_restart(&folder, life, |life| {
            let refused = UndoTransactions {
                transaction_ids: vec!["new".into(), "old".into()],
            }
            .execute(command(&life.server, "ann", "undo"))
            .map(drop)
            .unwrap_err();
            assert!(refused.message.contains("conflicts"), "{refused:?}");
            assert_eq!((life.value("a"), life.value("b")), (Some(2), Some(1)));
        });
        done(&folder, life);
    }
}

#[test]
fn the_id_of_an_undo_that_is_used_again_lists_nothing_again() {
    let folder = common::folder("undo-id-of-undo");
    let life = Life::open(&folder);
    life.edit("ann", "edit", &[("a", 1)]);
    life.undo("ann", "edit", "undo").unwrap();
    life.edit("ann", "undo", &[("b", 1)]);
    life.edit("ben", "undo", &[("c", 1)]);
    let life = and_after_a_restart(&folder, life, |life| {
        assert_eq!(life.live("ann"), []);
        assert_eq!(life.live("ben"), [("undo".to_owned(), false)]);
    });
    done(&folder, life);
}

// ---- what the voters decided ----

fn pair(life: &Life) -> (i64, i64) {
    let id = RulePairId::from(Arc::<str>::from("p"));
    let row = life.server.ctx().entity_snapshot::<RulePair>(&id).unwrap();
    (row.voted, row.free)
}

fn edit_pair(life: &Life, tx: &str, voted: i64, free: i64) {
    let context = command(&life.server, "ann", tx);
    let id = "p".into();
    context.emit_set(&RulePair { voted, free, id }).unwrap();
    drop(context);
    life.store.flush().unwrap();
}

/// A decided version is no transaction, and no undo takes it back or writes
/// one. Before a transaction it stays as it is, and after one it is in the way.
#[test]
fn an_undo_leaves_what_the_voters_decided() {
    let folder = common::folder("undo-decided");
    let origin = item_origin("RulePair").unwrap();
    let ty = TypeName::new(origin.package, "RulePair", origin.major);
    let life = Life::open(&folder);
    edit_pair(&life, "made", 1, 1);
    edit_pair(&life, "before", 2, 2);
    life.close();
    common::decide_row(&folder, &ty, "p", &[("voted", "7")], 1);

    let life = Life::open(&folder);
    let life = and_after_a_restart(&folder, life, |life| {
        assert_eq!(pair(life), (7, 2));
        // Only the user's own changes are listed, each with the decision in
        // its way.
        assert_eq!(
            life.live("ann"),
            [("before".to_owned(), true), ("made".to_owned(), true)]
        );
        let refused = life.undo("ann", "before", "u").unwrap_err();
        assert!(refused.contains("conflicts"), "{refused}");
        assert_eq!(pair(life), (7, 2));
    });

    // A change after it moves only the field that nobody voted on, and its
    // undo takes back that one.
    edit_pair(&life, "after", 7, 3);
    let life = and_after_a_restart(&folder, life, |life| assert_eq!(pair(life), (7, 3)));
    life.undo("ann", "after", "u-after").unwrap();
    let life = and_after_a_restart(&folder, life, |life| assert_eq!(pair(life), (7, 2)));

    // A change of the decided field takes no part, so its undo changes nothing
    // of it.
    edit_pair(&life, "against", 9, 4);
    life.close();
    let life = Life::open(&folder);
    assert_eq!(pair(&life), (7, 4));
    life.undo("ann", "against", "u-against").unwrap();
    let life = and_after_a_restart(&folder, life, |life| assert_eq!(pair(life), (7, 2)));
    life.close();
    assert_eq!(common::decisions(&folder), 1, "an undo decided something");

    // The next version is in the way of what came between the two.
    let life = Life::open(&folder);
    edit_pair(&life, "between", 7, 5);
    life.close();
    common::decide_row(&folder, &ty, "p", &[("voted", "8")], 2);
    let life = Life::open(&folder);
    assert_eq!(pair(&life), (8, 5));
    assert!(life.undo("ann", "between", "u-between").is_err());
    assert_eq!(pair(&life), (8, 5));
    done(&folder, life);
}

/// A store that stopped has a history and cannot read it, which is not the
/// same as one with no history.
#[test]
fn a_stopped_store_never_answers_as_if_there_were_no_history() {
    let folder = common::folder("undo-stopped");
    let life = Life::open(&folder);
    life.edit("ann", "one", &[("a", 1)]);
    let history = life.history();
    let ann = UserId::from("ann");
    let key = HistoryEntityKey::new("RuleRow", "a");
    assert!(history.transaction_exists("one").unwrap());
    let mut feed = history.subscribe_history(HistoryFilter::default()).unwrap();
    let store = Arc::clone(&life.store);
    life.close();

    let update_after = match feed.poll(LIMIT) {
        Ok(HistoryUpdate::Reset(_)) => feed.poll(LIMIT),
        update => update,
    };
    let answers = [
        ("exists", history.transaction_exists("one").err()),
        ("boundary", history.undo_boundary_exists("b").err()),
        ("transaction", history.transaction_history("one").err()),
        (
            "of the user",
            history.user_transaction_history(&ann, "one", &[]).err(),
        ),
        ("latest", history.latest_user_transaction(&ann).err()),
        ("page", history.user_transaction_page(&ann, None, 9).err()),
        ("event", history.entity_event_at(&key, 9).err()),
        (
            "row",
            history
                .entity_history_page(
                    &key,
                    &QueryWindow {
                        offset: 0,
                        limit: 9,
                    },
                )
                .err(),
        ),
        (
            "replay",
            history
                .replay_to_store("2100-01-01T00:00:00Z", &HandlerRegistry::new())
                .err(),
        ),
        ("feed", update_after.err()),
        ("flush", store.flush().err()),
    ];
    for (what, answer) in answers {
        let error = answer.unwrap_or_else(|| panic!("{what} was answered"));
        assert!(error.contains("closed"), "{what}: {error}");
    }
    // The live list has no page to show, which is not an empty one.
    if let Ok(list) = history.undo_list_source(&UserId::from("eve")) {
        std::thread::sleep(Duration::from_millis(200));
        assert!(list.get().page.is_none(), "{:?}", list.get());
    }
    std::fs::remove_dir_all(&folder).unwrap();
}
