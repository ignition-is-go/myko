//! Undo, history and replay at the edges of a store: a kill, a new major, a
//! disk that holds its commits, another node's chain, and a close.
//!
//! `MYKO_NODE_STORE_UNDO_KILL_ROUNDS` sets how many times a server that
//! edits and undoes is killed.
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
    collections::BTreeSet,
    io::{BufRead as _, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use common::held;
use item::{UndoNote, UndoNoteId};
use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::undo::{UndoLastTransaction, UndoTransaction},
    identity::UserId,
    item::item_origin,
    prelude::*,
    request::RequestContext,
    server::{
        EventRecord, HistoryEntityKey, HistoryFilter, HistoryReplayProvider, HistoryResetReason,
        HistorySubscription, HistoryUpdate, OperationProvenance,
    },
    wire::{MEventType, QueryWindow},
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use myko_entry::{
    Authority, Began, Edit, FieldEdit, FieldEdits, Finish, FoundPrincipal, Group, Keypair, Member,
    Millis, NodeList, Operation, Origin, Payload, Roles, Seen, Sequence, Signer as _, Signs,
    Subject, TypeName, Undoes,
};
use myko_journal::Journal as _;
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Draft, Identity, Node};
use myko_node_store::{
    NodeStore, Readers, StoreOptions,
    reversal::{Histories, Whose},
};
use myko_server::{DurableStore as _, MykoServer};

mod item {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct UndoNote {
        pub title: String,
        pub rank: i64,
    }
}

const PACKAGE: &str = env!("CARGO_PKG_NAME");
const CHILD_ENV: &str = "MYKO_NODE_STORE_UNDO_KILL_CHILD";
const ROUNDS_ENV: &str = "MYKO_NODE_STORE_UNDO_KILL_ROUNDS";
const LIMIT: Duration = Duration::from_secs(120);
const USERS: [&str; 2] = ["ann", "ben"];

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

fn note(id: &str, title: &str, rank: i64) -> UndoNote {
    UndoNote {
        id: id.into(),
        title: title.into(),
        rank,
    }
}

fn serve(store: NodeStore) -> (Arc<NodeStore>, MykoServer) {
    let store = Arc::new(store);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    (store, server)
}

fn read(server: &MykoServer, id: &str) -> Option<UndoNote> {
    let id = UndoNoteId::from(Arc::<str>::from(id));
    let row = server.ctx().entity_snapshot::<UndoNote>(&id)?;
    Some((*row).clone())
}

fn pages(history: &dyn HistoryReplayProvider, user: &str) -> Vec<String> {
    let mut before = None;
    let mut found = Vec::new();
    loop {
        let page = history
            .user_transaction_page(&UserId::from(user), before, 200)
            .unwrap();
        let Some(last) = page.last() else {
            return found;
        };
        before = Some(last.first_id);
        found.extend(page.iter().map(|page| page.transaction_id.to_string()));
    }
}

fn undo(server: &MykoServer, user: &str, tx: &str, by: &str) -> Result<(), String> {
    UndoTransaction {
        transaction_id: tx.into(),
    }
    .execute(command(server, user, by))
    .map(drop)
    .map_err(|error| error.message)
}

// ---- a kill ----

/// The server process. It returns at once in the test run itself.
#[test]
#[ignore = "runs as the server process of the kill test"]
fn child() {
    let Some(folder) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    let life = store.status().head.unwrap().number.get();
    for step in 0_u64..=u64::MAX {
        let user = if step % 3 == 1 { "ben" } else { "ann" };
        let tx = format!("{life}-{step}");
        let context = command(&server, user, &tx);
        let changed = if step % 4 == 3 {
            UndoLastTransaction {}
                .execute(context)
                .is_ok_and(|undone| undone.is_some())
        } else {
            // A value that its writer repeats would leave no transaction.
            let rank = i64::try_from(life * 1_000_000 + step).unwrap();
            let rows: Vec<_> = (0..=step % 3)
                .map(|row| note(&format!("r{}", (step + row) % 7), "t", rank))
                .collect();
            context.emit_set_batch(&rows).unwrap();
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

/// Every entry on the disk, read by the rules for several nodes. They share no
/// code with the index, so the two check each other.
fn on_disk(folder: &Path) -> Histories {
    let (node, root) = common::node_of(folder, Build::opaque());
    let mut records = Vec::new();
    for chain in node.journal().chains().unwrap() {
        let mut number = Some(Sequence::FIRST);
        while let Some(at) = number {
            let found = node.journal().at(&chain, at).unwrap();
            if found.is_empty() {
                break;
            }
            records.extend(found);
            number = at.next();
        }
    }
    Histories::of(root, records)
}

#[test]
fn after_a_kill_the_list_is_that_of_the_entries_on_the_disk() {
    let rounds: u64 =
        std::env::var(ROUNDS_ENV).map_or(3, |rounds| rounds.parse().expect("a number of rounds"));
    let folder = common::folder("undo-kill");
    let (mut reported, mut offered) = (BTreeSet::new(), 0);
    for round in 0..rounds {
        let wait = Duration::from_micros(200_000 + (round * 7919) % 400_000);
        reported.extend(run_and_kill(&folder, wait));
        let expected = on_disk(&folder);
        let (store, server) = serve(NodeStore::open(&folder).unwrap());
        let history = store.history().unwrap();
        for user in USERS {
            let listed = pages(&*history, user);
            let wanted: Vec<_> = expected
                .undoable(user)
                .iter()
                .map(ToString::to_string)
                .collect();
            assert_eq!(listed, wanted, "round {round}, {user}");
            offered += listed.len();
        }
        for tx in &reported {
            assert!(history.transaction_exists(tx).unwrap(), "{tx} is gone");
        }
        drop(server);
        store.close().unwrap();
    }
    println!(
        "{rounds} kills, {} transactions reported and all there, {offered} offered for undo",
        reported.len()
    );
    assert!(offered > 0);
    std::fs::remove_dir_all(&folder).unwrap();
}

// ---- a new major ----

fn here() -> u32 {
    item_origin("UndoNote").unwrap().major
}

/// Writes one finished transaction as the build of the major before does.
fn write_older(folder: &Path, tx: &str, fields: &[(&str, &str)]) {
    let build = Build::opaque().reading(PACKAGE, here() - 1);
    let (mut node, root) = common::node_of(folder, build);
    let edits = fields
        .iter()
        .map(|(field, value)| FieldEdit {
            field: (*field).into(),
            value: Some(Payload::new(value.as_bytes().to_vec())),
            seen: Seen::default(),
        })
        .collect();
    let origin = Origin {
        transaction: tx.into(),
        operation: Some(Operation {
            command: "Edit".into(),
            user: Some("ann".into()),
            undoes: None,
            client: None,
            lineage: Vec::new(),
        }),
    };
    let draft = Draft {
        ty: TypeName::new(PACKAGE, "UndoNote", here() - 1),
        subject: Subject::Entity("a".into()),
        edit: Edit::Fields(FieldEdits::new(edits).unwrap()),
        authority: Authority::Relaxed,
    };
    node.write_seen_from(root, draft, Some(origin), None)
        .unwrap();
    let finish = Finish {
        transaction: tx.into(),
        user: "ann".into(),
    };
    node.finish_transactions(root, vec![finish]).unwrap();
}

/// The rank was a text such as `"r7"` before, and is a number now.
fn readers() -> Readers {
    Readers::default().reading(
        PACKAGE,
        here() - 1,
        Arc::new(|_, field, value| {
            if field != "rank" {
                return Some(value.to_vec());
            }
            let text: String = serde_json::from_slice(value).ok()?;
            Some(text.strip_prefix('r')?.as_bytes().to_vec())
        }),
    )
}

fn open_reading(folder: &Path, readers: Readers) -> (Arc<NodeStore>, MykoServer) {
    serve(NodeStore::open_reading(folder, StoreOptions::default(), readers).unwrap())
}

/// Another package has types of the same names, and wrote rows with the same
/// ids. They are other rows, its receipt is no receipt and its boundary none.
#[test]
fn a_row_of_another_package_with_the_same_name_is_another_row() {
    const OTHER: &str = "another-package";
    let folder = common::founded_at("undo-packages", here());
    let build = Build::opaque().reading(PACKAGE, here()).reading(OTHER, 1);
    let (mut node, root) = common::node_of(&folder, build);
    common::raise(&mut node, root, OTHER, 1);
    let mut write = |tx: &str, user: &str, ty: TypeName, id: &str, undoes: Option<&str>| {
        // The first part of this one leaves it open.
        let is_open = tx == "cover" && undoes.is_some();
        let fields = [
            ("id", format!("\"{id}\"")),
            ("title", format!("\"{tx}\"")),
            ("rank", "1".into()),
        ];
        let edits = fields.into_iter().map(|(field, value)| FieldEdit {
            field: field.into(),
            value: Some(Payload::new(value.into_bytes())),
            seen: Seen::default(),
        });
        let draft = Draft {
            ty,
            subject: Subject::Entity(id.into()),
            edit: Edit::Fields(FieldEdits::new(edits.collect()).unwrap()),
            authority: Authority::Relaxed,
        };
        let command = match user {
            "" => "myko:undo-history-boundary",
            _ => "Edit",
        };
        let origin = Origin {
            transaction: tx.into(),
            operation: Some(Operation {
                command: command.into(),
                user: (!user.is_empty()).then(|| user.into()),
                undoes: undoes.map(|tx| Undoes::Transaction(tx.into())),
                client: None,
                lineage: Vec::new(),
            }),
        };
        node.write_seen_from(root, draft, Some(origin), None)
            .unwrap();
        if user.is_empty() || is_open {
            return;
        }
        let finish = Finish {
            transaction: tx.into(),
            user: user.into(),
        };
        node.finish_transactions(root, vec![finish]).unwrap();
    };
    let ours = TypeName::new(PACKAGE, "UndoNote", here());
    let theirs = |name: &str| TypeName::new(OTHER, name, 1);
    write("made", "ann", ours.clone(), "a", None);
    write("beside", "ben", theirs("UndoNote"), "a", None);
    write(
        "claim",
        "ann",
        theirs("TransactionUndo"),
        "made",
        Some("made"),
    );
    write("line", "", theirs("UndoHistoryBoundary"), "b", None);
    // A write beside such a receipt is in the way of an undo like any other.
    write("first", "cat", ours.clone(), "c", None);
    write("cover", "cat", theirs("TransactionUndo"), "x", Some("x"));
    write("cover", "cat", ours, "c", None);
    let histories = Histories::of(root, node.records(&root).unwrap());
    assert!(histories.undoable("ann").contains(&"made".into()));
    let first = Whose {
        transaction: "first",
        user: "cat",
    };
    let level = |_: &TypeName| (here(), [here()].into());
    let rows = histories.plan(first, &[], level).unwrap();
    assert!(rows.iter().all(|row| row.blocking.is_some()));
    drop(node);

    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    let history = store.history().unwrap();
    let made = history.transaction_history("made").unwrap();
    assert!(!made.already_undone);
    assert!(made.changes.iter().all(|change| !change.has_conflict));
    let key = HistoryEntityKey::new("UndoNote", "a");
    let window = QueryWindow {
        offset: 0,
        limit: 10,
    };
    let page = history.entity_history_page(&key, &window).unwrap();
    assert_eq!(page.total_count, 1);
    assert_eq!(read(&server, "a"), Some(note("a", "made", 1)));
    assert_eq!(pages(&*history, "ann"), ["made"]);
    assert_eq!(pages(&*history, "ben"), Vec::<String>::new());
    undo(&server, "ann", "made", "u").unwrap();
    assert_eq!(read(&server, "a"), None);
    drop(history);
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A crash can leave half of a command that removed a row, and the build that
/// starts next can have the type from another package. Nothing it knows
/// belongs to that row. The start goes on, and the history can be read.
#[test]
fn a_start_goes_on_when_a_command_removed_a_row_of_another_package() {
    const OTHER: &str = "another-package";
    let folder = common::founded_at("interrupted-packages", here());
    let build = Build::opaque().reading(PACKAGE, here()).reading(OTHER, 1);
    let (mut node, root) = common::node_of(&folder, build);
    common::raise(&mut node, root, OTHER, 1);
    let command = Group([7; 16]);
    let began = Began {
        command,
        name: "Remove".into(),
        transaction: "gone".into(),
        user: Some("ann".into()),
        entries: Vec::new(),
    };
    node.state_commands(root, vec![began], Vec::new(), Vec::new())
        .unwrap();
    let origin = Origin {
        transaction: "gone".into(),
        operation: None,
    };
    let draft = Draft {
        ty: TypeName::new(OTHER, "UndoNote", 1),
        subject: Subject::Entity("a".into()),
        edit: Edit::Remove(Seen::default()),
        authority: Authority::Relaxed,
    };
    node.write_seen_from(root, draft, Some(origin), Some(command))
        .unwrap();
    drop(node);

    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    let persister = store.persister();
    assert_eq!(persister.interrupted().len(), 1);
    assert!(persister.interrupted_deletes().unwrap().is_empty());
    assert_eq!(read(&server, "a"), None);
    // A feed says so of the row, and the index is whole.
    let history = store.history().unwrap();
    let mut feed = history.subscribe_history(HistoryFilter::default()).unwrap();
    let told = loop {
        if let HistoryUpdate::Rows(rows) = feed.poll(LIMIT).unwrap() {
            break rows.into_iter().next().unwrap().event;
        }
    };
    let told = told.unwrap_err();
    assert!(told.contains(OTHER), "{told}");
    assert!(history.transaction_exists("gone").unwrap());
    drop(feed);
    drop(history);
    drop(persister);
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_undo_across_a_new_major_gives_rows_of_it_or_is_not_offered() {
    let folder = common::founded_at("undo-major", here() - 1);
    let (id, title) = (("id", "\"a\""), ("title", "\"one\""));
    write_older(&folder, "made", &[id, title, ("rank", "\"r7\"")]);
    write_older(&folder, "moved", &[("rank", "\"r9\"")]);

    let (store, server) = open_reading(&folder, readers());
    let history = store.history().unwrap();
    assert_eq!(read(&server, "a"), Some(note("a", "one", 9)));
    assert_eq!(pages(&*history, "ann"), ["moved", "made"]);
    let key = HistoryEntityKey::new("UndoNote", "a");
    let window = QueryWindow {
        offset: 0,
        limit: 10,
    };
    let page = history.entity_history_page(&key, &window).unwrap();
    let ranks: Vec<_> = page
        .events
        .iter()
        .map(|event| event.event.item.get("rank").unwrap().as_i64().unwrap())
        .collect();
    assert_eq!(ranks, [9, 7], "the rewrite is nobody's change");
    assert_eq!(page.total_count, 2);
    drop(history);
    drop(server);
    store.close().unwrap();
    drop(store);

    // The same store, by a build that no longer has the reader.
    let (store, server) = open_reading(&folder, Readers::default());
    let history = store.history().unwrap();
    assert_eq!(read(&server, "a"), Some(note("a", "one", 9)));
    assert_eq!(pages(&*history, "ann"), Vec::<String>::new());
    assert!(history.transaction_exists("moved").unwrap());
    let refused = history.transaction_history("moved").unwrap_err();
    assert!(refused.contains("cannot be brought to major"), "{refused}");
    assert!(undo(&server, "ann", "moved", "u0").is_err());
    // What came after the rewrite goes back to what the rewrite wrote.
    let context = command(&server, "ann", "later");
    context.emit_set(&note("a", "one", 11)).unwrap();
    drop(context);
    store.flush().unwrap();
    assert_eq!(pages(&*history, "ann"), ["later"]);
    undo(&server, "ann", "later", "u1").unwrap();
    assert_eq!(read(&server, "a"), Some(note("a", "one", 9)));
    drop(history);
    drop(server);
    store.close().unwrap();
    drop(store);

    // The reader is back, and so are the older transactions.
    let (store, server) = open_reading(&folder, readers());
    let history = store.history().unwrap();
    assert_eq!(pages(&*history, "ann"), ["moved", "made"]);
    undo(&server, "ann", "moved", "u2").unwrap();
    assert_eq!(read(&server, "a"), Some(note("a", "one", 7)));
    undo(&server, "ann", "made", "u3").unwrap();
    assert_eq!(read(&server, "a"), None);
    drop(history);
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A newer build that stopped before it raised the level leaves rows of its
/// own. They count for nobody until the level is raised.
#[test]
fn a_rewrite_that_stopped_halfway_is_in_no_history() {
    let folder = common::folder("undo-halfway");
    let edit = |server: &MykoServer, tx: &str, rank| {
        let context = command(server, "ann", tx);
        context.emit_set(&note("a", "one", rank)).unwrap();
    };
    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    edit(&server, "made", 7);
    edit(&server, "moved", 9);
    store.flush().unwrap();
    drop(server);
    store.close().unwrap();
    drop(store);
    {
        let newer = here() + 1;
        let build = Build::opaque().reading(PACKAGE, newer).upgrading(
            PACKAGE,
            here(),
            Arc::new(|_, _, _| Some(b"\"of the newer major\"".to_vec())),
        );
        let (mut node, root) = common::node_of(&folder, build);
        node.migrate(root, PACKAGE, newer).unwrap();
    }

    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    let history = store.history().unwrap();
    assert_eq!(read(&server, "a"), Some(note("a", "one", 9)));
    assert_eq!(pages(&*history, "ann"), ["moved", "made"]);
    let now = chrono::Utc::now().to_rfc3339();
    let rows = history
        .replay_to_store(&now, &server.ctx().handler_registry)
        .unwrap();
    let row = rows
        .get_or_create("UndoNote")
        .get_value(&"a".into())
        .unwrap();
    let row = row.as_any().downcast_ref::<UndoNote>().unwrap();
    assert_eq!(*row, note("a", "one", 9));
    edit(&server, "later", 11);
    store.flush().unwrap();
    undo(&server, "ann", "later", "u0").unwrap();
    assert_eq!(read(&server, "a"), Some(note("a", "one", 9)));
    undo(&server, "ann", "moved", "u1").unwrap();
    assert_eq!(read(&server, "a"), Some(note("a", "one", 7)));
    undo(&server, "ann", "made", "u2").unwrap();
    assert_eq!(read(&server, "a"), None);
    drop(history);
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

// ---- a disk that holds its commits ----

#[test]
fn a_write_that_waits_for_the_disk_is_in_no_history() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(5)),
        ..StoreOptions::default()
    };
    let (store, control, folder) = held::open("undo-held", options);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let history = store.history().unwrap();
    let edit = |tx: &str, rank| {
        let context = command(&server, "ann", tx);
        context.emit_set(&note("a", "one", rank)).unwrap();
    };
    edit("stored", 1);
    store.flush().unwrap();
    let release = held::Release(control.clone());
    control.set(|disk| disk.hold = true);
    edit("waiting", 2);
    assert!(!history.transaction_exists("waiting").unwrap());
    assert_eq!(pages(&*history, "ann"), ["stored"]);
    // An undo of the older one would miss the newer one, so it waits.
    let refused = undo(&server, "ann", "stored", "u1").unwrap_err();
    assert!(refused.contains("nothing reached the disk"), "{refused}");
    assert_eq!(read(&server, "a"), Some(note("a", "one", 2)));
    drop(release);
    while store.flush().is_err() {}
    assert_eq!(pages(&*history, "ann"), ["waiting", "stored"]);
    let refused = undo(&server, "ann", "stored", "u2").unwrap_err();
    assert!(refused.contains("conflicts"), "{refused}");
    drop(history);
    drop(server);
    held::close(store, &folder);
}

// ---- the feed ----

fn next_rows(feed: &mut dyn HistorySubscription) -> Vec<(String, String)> {
    let deadline = Instant::now() + LIMIT;
    while Instant::now() < deadline {
        if let HistoryUpdate::Rows(rows) = feed.poll(Duration::from_secs(1)).unwrap() {
            return rows
                .into_iter()
                .map(|row| {
                    let event = row.event.unwrap().event;
                    (event.item_type.to_string(), event.tx.to_string())
                })
                .collect();
        }
    }
    panic!("no rows came");
}

#[test]
fn a_feed_gives_what_was_and_what_comes_and_ends_with_the_store() {
    let folder = common::folder("undo-feed");
    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    let history = store.history().unwrap();
    let edit = |id: &str, tx: &str, rank| {
        let context = command(&server, "ann", tx);
        context.emit_set(&note(id, "one", rank)).unwrap();
    };
    edit("a", "first", 1);
    edit("b", "second", 1);
    store.flush().unwrap();
    let mut all = history.subscribe_history(HistoryFilter::default()).unwrap();
    let mut one = history
        .subscribe_history(HistoryFilter {
            entities: vec![HistoryEntityKey::new("UndoNote", "b")],
            ..HistoryFilter::default()
        })
        .unwrap();
    let now = Duration::ZERO;
    assert!(matches!(
        all.poll(now).unwrap(),
        HistoryUpdate::Reset(HistoryResetReason::Initial)
    ));
    let row = |tx: &str| ("UndoNote".to_owned(), tx.to_owned());
    assert_eq!(next_rows(&mut *all), [row("first"), row("second")]);
    assert!(matches!(
        all.poll(now).unwrap(),
        HistoryUpdate::CaughtUp { .. }
    ));
    assert!(matches!(all.poll(now).unwrap(), HistoryUpdate::Idle));
    assert_eq!(next_rows(&mut *one), [row("second")]);

    let waiting = held::spawn(move || next_rows(&mut *all));
    edit("a", "third", 2);
    edit("b", "fourth", 2);
    store.flush().unwrap();
    let mut came = waiting.recv_timeout(LIMIT).unwrap();
    came.truncate(1);
    assert_eq!(came, [row("third")]);
    assert_eq!(next_rows(&mut *one), [row("fourth")]);

    drop(server);
    store.close().unwrap();
    assert!(one.poll(LIMIT).unwrap_err().contains("closed"));
    let refused = history.transaction_exists("first").unwrap_err();
    assert!(refused.contains("closed"), "{refused}");
    // Whoever still holds the history does not hold the files.
    drop(store);
    let again = NodeStore::open(&folder).unwrap();
    assert!(
        again
            .history()
            .unwrap()
            .transaction_exists("fourth")
            .unwrap()
    );
    again.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

// ---- another node's chain ----

#[test]
fn a_journal_with_the_chain_of_another_node_refuses_undo_and_serves_its_rows() {
    let folder = common::folder("undo-two-chains");
    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    let context = command(&server, "ann", "made");
    context.emit_set(&note("a", "one", 1)).unwrap();
    drop(context);
    drop(server);
    store.close().unwrap();
    drop(store);
    {
        let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
        let key = Keypair::from_seed(&[77; 32]);
        let public = key.public();
        let build = Build::opaque();
        let mut other =
            Node::open(Identity::first(key), journal, build, common::fixed_env()).unwrap();
        other
            .found_principal(FoundPrincipal {
                nodes: NodeList::new(vec![Member {
                    node: other.id(),
                    key: public,
                    roles: Roles {
                        signs: Signs::Votes,
                        hosts_proof_page: false,
                    },
                }])
                .unwrap(),
                recovery: Vec::new(),
                undo_window: Millis(0),
            })
            .unwrap();
    }
    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    assert_eq!(read(&server, "a"), Some(note("a", "one", 1)));
    let refuses = || {
        let history = store.history().unwrap();
        for refused in [
            history.transaction_history("made").unwrap_err(),
            undo(&server, "ann", "made", "u").unwrap_err(),
        ] {
            assert!(refused.contains("chain(s) of other nodes"), "{refused}");
        }
    };
    refuses();
    // A write does not change what the journal holds of the other node.
    for step in 0..3 {
        command(&server, "ann", &format!("later-{step}"))
            .emit_set(&note("b", "later", step))
            .unwrap();
        store.flush().unwrap();
        refuses();
    }
    assert_eq!(read(&server, "b"), Some(note("b", "later", 2)));
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

// ---- the index file ----

#[test]
fn an_index_of_another_journal_is_made_again() {
    let open = |name: &str, tx: &str| {
        let folder = common::folder(name);
        let (store, server) = serve(NodeStore::open(&folder).unwrap());
        let context = command(&server, "ann", tx);
        context.emit_set(&note("a", tx, 1)).unwrap();
        drop(context);
        drop(server);
        store.close().unwrap();
        folder
    };
    let (one, other) = (open("undo-one", "mine"), open("undo-other", "theirs"));
    std::fs::copy(other.join("history.redb"), one.join("history.redb")).unwrap();
    let store = NodeStore::open(&one).unwrap();
    assert_eq!(pages(&*store.history().unwrap(), "ann"), ["mine"]);
    store.close().unwrap();
    drop(store);
    for folder in [one, other] {
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

/// The journal was put back to an earlier copy and went on from there. The
/// index is of the same chain and no longer than it, and still not of it.
#[test]
fn an_index_of_a_journal_that_was_put_back_is_made_again() {
    let folder = common::folder("undo-put-back");
    let (journal, index) = (folder.join("journal.redb"), folder.join("history.redb"));
    let write = |txs: &[&str]| {
        let (store, server) = serve(NodeStore::open(&folder).unwrap());
        for tx in txs {
            let context = command(&server, "ann", tx);
            context.emit_set(&note("a", tx, 1)).unwrap();
        }
        drop(server);
        store.close().unwrap();
    };
    write(&["both"]);
    let (early, later) = (folder.join("early"), folder.join("later"));
    std::fs::copy(&journal, &early).unwrap();
    write(&["lost"]);
    std::fs::rename(&index, &later).unwrap();
    std::fs::rename(&early, &journal).unwrap();
    write(&["kept", "last"]);
    std::fs::rename(&later, &index).unwrap();
    let store = NodeStore::open(&folder).unwrap();
    let history = store.history().unwrap();
    assert_eq!(pages(&*history, "ann"), ["last", "kept", "both"]);
    assert!(!history.transaction_exists("lost").unwrap());
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The time an event carries is a time at which it had happened.
#[test]
fn a_replay_up_to_the_time_of_a_change_has_the_change() {
    let folder = common::folder("undo-replay");
    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    let history = store.history().unwrap();
    let mut times = Vec::new();
    for (tx, rank) in [("one", 1), ("two", 2)] {
        let context = command(&server, "ann", tx);
        context.emit_set(&note("a", "t", rank)).unwrap();
        drop(context);
        store.flush().unwrap();
        let found = history.transaction_history(tx).unwrap();
        times.push(found.records.first().unwrap().event.created_at.clone());
        std::thread::sleep(Duration::from_millis(3));
    }
    for (time, rank) in times.iter().zip([1, 2]) {
        let rows = history
            .replay_to_store(time, &server.ctx().handler_registry)
            .unwrap();
        let row = rows
            .get_or_create("UndoNote")
            .get_value(&"a".into())
            .unwrap();
        let row = row.as_any().downcast_ref::<UndoNote>().unwrap();
        assert_eq!(row.rank, rank);
    }
    drop(history);
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Two changes that do not name each other collide. The history shows the one
/// that the server shows.
#[test]
fn the_history_of_a_row_that_collides_is_what_the_node_shows() {
    let folder = common::folder("undo-collision");
    NodeStore::open(&folder).unwrap().close().unwrap();
    let ty = TypeName::new(PACKAGE, "UndoNote", here());
    let ids: Vec<String> = (0..12).map(|at| format!("a{at}")).collect();
    let titles = ["one", "two", "three", "four"];
    for (id, title) in ids.iter().flat_map(|id| titles.map(|title| (id, title))) {
        let (quoted, title) = (format!("\"{id}\""), format!("\"{title}\""));
        let fields = [("id", &*quoted), ("title", &*title), ("rank", "1")];
        common::write_row(&folder, &ty, id, &fields);
    }
    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    let history = store.history().unwrap();
    let window = QueryWindow {
        offset: 0,
        limit: 10,
    };
    let mut earlier = 0;
    for id in &ids {
        let shown = read(&server, id).unwrap();
        earlier += usize::from(shown.title != "four");
        let key = HistoryEntityKey::new("UndoNote", &**id);
        let page = history.entity_history_page(&key, &window).unwrap();
        assert_eq!(page.events.len(), titles.len());
        let last: UndoNote =
            serde_json::from_value(page.events.first().unwrap().event.item.clone()).unwrap();
        assert_eq!(last, shown);
        // The command writes the row that it saw, and nothing that was in it.
        let tx = format!("settled-{id}");
        let context = command(&server, "ann", &tx);
        context.emit_set(&note(id, "five", 1)).unwrap();
        drop(context);
        store.flush().unwrap();
        undo(&server, "ann", &tx, &format!("u-{id}")).unwrap();
        assert_eq!(read(&server, id), Some(shown));
    }
    assert!(earlier > 0, "every row shows what was written last");
    drop(history);
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

fn provenance(tx: &str, user: &str, command: &str) -> OperationProvenance {
    OperationProvenance {
        request_tx: tx.into(),
        actor_user_id: Some(user.into()),
        undo_of_tx: None,
        unverified_client_id: None,
        command_id: command.into(),
        lineage: Vec::new(),
    }
}

/// Only the server itself draws the line that undo does not cross. A command
/// of a user cannot, whatever it calls itself.
#[test]
fn a_user_draws_no_undo_boundary() {
    let folder = common::folder("undo-line");
    let store = NodeStore::open(&folder).unwrap();
    let persister = store.persister();
    let mut row = held::note("line");
    row.item_type = "UndoHistoryBoundary".into();
    row.item = serde_json::json!({ "id": "line" });
    for (tx, event) in [("made", held::note("a")), ("drawn", row)] {
        let mut event = event;
        event.tx = tx.into();
        let provenance = Some(provenance(tx, "ann", "myko:undo-history-boundary"));
        persister
            .persist_record(EventRecord { event, provenance })
            .unwrap();
        persister.complete_transaction(tx, &"ann".into()).unwrap();
    }
    store.flush().unwrap();
    let history = store.history().unwrap();
    assert!(!history.undo_boundary_exists("line").unwrap());
    assert_eq!(pages(&*history, "ann"), ["drawn", "made"]);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A transaction is its user's, whoever it is said to be finished for.
#[test]
fn a_transaction_is_offered_only_to_the_user_who_made_it() {
    let folder = common::folder("undo-two-users");
    let store = NodeStore::open(&folder).unwrap();
    let persister = store.persister();
    let mut event = held::note("a");
    event.tx = "made".into();
    let provenance = Some(provenance("made", "ann", "Edit"));
    persister
        .persist_record(EventRecord { event, provenance })
        .unwrap();
    for (user, offered) in [
        ("ben", vec![]),
        ("ann", vec!["made"]),
        ("ben", vec!["made"]),
    ] {
        persister
            .complete_transaction("made", &user.into())
            .unwrap();
        store.flush().unwrap();
        let history = store.history().unwrap();
        assert_eq!(pages(&*history, "ann"), offered);
        assert_eq!(pages(&*history, "ben"), Vec::<String>::new());
    }
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A receipt counts when the undo that wrote it was finished for the user who
/// wrote it.
#[test]
fn a_receipt_counts_only_for_the_user_who_undid() {
    let folder = common::folder("undo-receipt");
    let store = NodeStore::open(&folder).unwrap();
    let persister = store.persister();
    let mut made = held::note("a");
    made.tx = "made".into();
    let mut receipt = held::note("made");
    receipt.item_type = "TransactionUndo".into();
    receipt.item = serde_json::json!({ "id": "made" });
    receipt.tx = "undo".into();
    let mut undoes = provenance("undo", "ann", "Undo");
    undoes.undo_of_tx = Some("made".into());
    for (event, provenance) in [(made, provenance("made", "ann", "Edit")), (receipt, undoes)] {
        let provenance = Some(provenance);
        persister
            .persist_record(EventRecord { event, provenance })
            .unwrap();
    }
    persister
        .complete_transaction("made", &"ann".into())
        .unwrap();
    let history = store.history().unwrap();
    for (user, undone) in [("ben", false), ("ann", true)] {
        persister
            .complete_transaction("undo", &user.into())
            .unwrap();
        store.flush().unwrap();
        let made = history.transaction_history("made").unwrap();
        assert_eq!(made.already_undone, undone, "finished for {user}");
        assert_eq!(pages(&*history, "ann").is_empty(), undone);
    }
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Only the undo of a transaction can make its receipt, and only by writing
/// the row that has its id. A user without a name has no transactions.
#[test]
fn a_receipt_is_the_row_of_the_transaction_that_the_command_undoes() {
    let folder = common::folder("undo-receipt-rows");
    let store = NodeStore::open(&folder).unwrap();
    let persister = store.persister();
    let write = |tx: &str, user: &str, undoes: Option<&str>, mut event: MEvent| {
        event.tx = tx.into();
        let mut provenance = provenance(tx, user, "Edit");
        provenance.undo_of_tx = undoes.map(Arc::from);
        let provenance = Some(provenance);
        persister
            .persist_record(EventRecord { event, provenance })
            .unwrap();
    };
    let receipt = |of: &str| {
        let mut row = held::note(of);
        row.item_type = "TransactionUndo".into();
        row
    };
    for tx in ["one", "two", "three"] {
        write(tx, "ann", None, held::note(tx));
        persister.complete_transaction(tx, &"ann".into()).unwrap();
    }
    write("nameless", "", None, held::note("nameless"));
    persister
        .complete_transaction("nameless", &"".into())
        .unwrap();
    // It says that it undoes `one`, and writes the row of `two`. Then it takes
    // away the row of `three`, which it says it undoes.
    write("writer", "ann", Some("one"), receipt("two"));
    persister
        .complete_transaction("writer", &"ann".into())
        .unwrap();
    write("maker", "ann", None, receipt("three"));
    let mut removal = receipt("three");
    removal.change_type = MEventType::DEL;
    write("remover", "ann", Some("three"), removal);
    persister
        .complete_transaction("remover", &"ann".into())
        .unwrap();
    store.flush().unwrap();
    let history = store.history().unwrap();
    assert_eq!(pages(&*history, "ann"), ["three", "two", "one"]);
    assert_eq!(pages(&*history, ""), Vec::<String>::new());
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A row that is made again has nothing of the row that was removed.
#[test]
fn a_field_from_before_a_removal_is_not_in_the_row_made_after_it() {
    let folder = common::folder("undo-remade");
    let store = NodeStore::open(&folder).unwrap();
    let persister = store.persister();
    let mut older = held::note("a");
    let fields = older.item.as_object_mut().unwrap();
    fields.insert("left".into(), "over".into());
    let mut removed = older.clone();
    removed.change_type = MEventType::DEL;
    for event in [older, removed, held::note("a")] {
        persister.persist(event).unwrap();
    }
    store.flush().unwrap();
    let key = HistoryEntityKey::new(held::note("a").item_type, "a");
    let history = store.history().unwrap();
    let window = QueryWindow {
        offset: 0,
        limit: 10,
    };
    let page = history.entity_history_page(&key, &window).unwrap();
    let left: Vec<_> = page
        .events
        .iter()
        .map(|event| event.event.item.get("left").is_some())
        .collect();
    assert_eq!(left, [false, true, true]);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A disk that fails is not an empty one. What was stored is still told, and
/// an undo is refused rather than told that there is nothing.
#[test]
fn a_failed_commit_is_never_read_as_no_history() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_secs(5)),
        ..StoreOptions::default()
    };
    let (store, control, folder) = held::open("undo-failed", options);
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let history = store.history().unwrap();
    let edit = |tx: &str, rank| {
        let context = command(&server, "ann", tx);
        context.emit_set(&note("a", "one", rank)).unwrap();
    };
    edit("stored", 1);
    store.flush().unwrap();
    control.set(|disk| disk.fail = true);
    edit("waiting", 2);
    assert!(store.flush().is_err());
    let listed = history.user_transaction_page(&UserId::from("ann"), None, 10);
    assert!(listed.is_err() || listed.is_ok_and(|page| page.len() == 1));
    assert_ne!(history.transaction_exists("stored"), Ok(false));
    assert!(undo(&server, "ann", "stored", "u1").is_err());
    let last = UndoLastTransaction {}.execute(command(&server, "ann", "u2"));
    assert!(last.is_err(), "an undo said that there is nothing");
    control.set(|disk| disk.fail = false);
    while store.flush().is_err() {}
    assert_eq!(pages(&*history, "ann"), ["waiting", "stored"]);
    drop(history);
    drop(server);
    held::close(store, &folder);
}

#[test]
fn a_record_that_names_two_transactions_is_refused() {
    let folder = common::folder("undo-two-names");
    let store = NodeStore::open(&folder).unwrap();
    let mut event = held::note("a");
    event.tx = "one".into();
    let provenance = provenance("two", "ann", "Edit");
    let refused = store
        .persister()
        .persist_record(EventRecord {
            event,
            provenance: Some(provenance),
        })
        .unwrap_err();
    assert!(
        refused.message.contains("names the transaction"),
        "{refused}"
    );
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}
