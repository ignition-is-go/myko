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
    wire::QueryWindow,
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use myko_entry::{
    Authority, Edit, FieldEdit, FieldEdits, Finish, FoundPrincipal, Keypair, Member, Millis,
    NodeList, Operation, Origin, Payload, Roles, Seen, Sequence, Signer as _, Signs, Subject,
    TypeName,
};
use myko_journal::Journal as _;
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Draft, Identity, Node};
use myko_node_store::{NodeStore, Readers, StoreOptions, reversal::Histories};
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
            let rank = i64::try_from(step).unwrap();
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
    node.write_seen_from(root, draft, Some(origin)).unwrap();
    let finish = Finish {
        transaction: tx.into(),
        user: "ann".into(),
    };
    node.finish(root, vec![finish]).unwrap();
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

// ---- a disk that holds its commits ----

#[test]
fn a_write_that_waits_for_the_disk_is_in_no_history() {
    let options = StoreOptions {
        flush_limit: Some(Duration::from_millis(200)),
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
    let edit = |id: &str, tx: &str| {
        let context = command(&server, "ann", tx);
        context.emit_set(&note(id, "one", 1)).unwrap();
    };
    edit("a", "first");
    edit("b", "second");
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
    edit("a", "third");
    edit("b", "fourth");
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
    for refused in [
        store
            .history()
            .unwrap()
            .transaction_history("made")
            .unwrap_err(),
        undo(&server, "ann", "made", "u").unwrap_err(),
    ] {
        assert!(refused.contains("chain(s) of other nodes"), "{refused}");
    }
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

/// Two changes that do not name each other collide. The history shows the one
/// that the server shows.
#[test]
fn the_history_of_a_row_that_collides_is_what_the_node_shows() {
    let folder = common::folder("undo-collision");
    NodeStore::open(&folder).unwrap().close().unwrap();
    let ty = TypeName::new(PACKAGE, "UndoNote", here());
    let id = ("id", "\"a\"");
    let titles = ["\"one\"", "\"two\"", "\"three\"", "\"four\""];
    for title in titles {
        common::write_row(&folder, &ty, "a", &[id, ("title", title), ("rank", "1")]);
    }
    let (store, server) = serve(NodeStore::open(&folder).unwrap());
    let shown = read(&server, "a").unwrap();
    let key = HistoryEntityKey::new("UndoNote", "a");
    let window = QueryWindow {
        offset: 0,
        limit: 10,
    };
    let history = store.history().unwrap();
    let page = history.entity_history_page(&key, &window).unwrap();
    assert_eq!(page.events.len(), titles.len());
    let last: UndoNote =
        serde_json::from_value(page.events.first().unwrap().event.item.clone()).unwrap();
    assert_eq!(last, shown);
    // The command writes the row that it saw, and nothing that was in it.
    let context = command(&server, "ann", "settled");
    context.emit_set(&note("a", "five", 1)).unwrap();
    drop(context);
    store.flush().unwrap();
    undo(&server, "ann", "settled", "u").unwrap();
    assert_eq!(read(&server, "a"), Some(shown));
    drop(server);
    store.close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_record_that_names_two_transactions_is_refused() {
    let folder = common::folder("undo-two-names");
    let store = NodeStore::open(&folder).unwrap();
    let mut event = held::note("a");
    event.tx = "one".into();
    let provenance = OperationProvenance {
        request_tx: "two".into(),
        actor_user_id: Some("ann".into()),
        undo_of_tx: None,
        unverified_client_id: None,
        command_id: "Edit".into(),
        lineage: Vec::new(),
    };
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
