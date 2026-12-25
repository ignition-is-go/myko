//! What undo costs on a long history: opening, memory, and one undo.
//!
//! Each step is a process of its own, so its memory is its own. Run them in a
//! release build, on one folder:
//!
//! ```sh
//! export MYKO_NODE_STORE_COST_DIR=/a/folder MYKO_NODE_STORE_COST_ENTRIES=100000
//! for step in write open rebuild undo; do
//!   MYKO_NODE_STORE_COST_STEP=$step cargo test --release -p myko-node-store \
//!     --test undo_cost -- --ignored --nocapture
//! done
//! ```
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use item::CostNote;
use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::undo::UndoLastTransaction,
    hyphae::Gettable as _,
    identity::UserId,
    prelude::*,
    request::RequestContext,
    server::{HistoryEntityKey, MykoServerContext},
    wire::QueryWindow,
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use myko_node_store::NodeStore;
use myko_server::{DurableStore as _, MykoServer};

mod item {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct CostNote {
        pub title: String,
        pub body: String,
        pub rank: u64,
    }
}

/// Changes of each row, and the rows one transaction changes.
const VERSIONS: u64 = 100;
const BATCH: u64 = 4;
const USERS: u64 = 10;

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

fn command(server: &Arc<MykoServerContext>, user: &str, tx: &str) -> CommandContext {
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
    CommandContext::new("Edit".into(), Arc::new(request), Arc::clone(server))
}

/// Resident memory now, and the most there was, in MiB.
fn memory() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let read = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap_or_default()
            / 1024
    };
    format!(
        "{} MiB resident, {} at most",
        read("VmRSS:"),
        read("VmHWM:")
    )
}

fn open(folder: &Path) -> (Arc<NodeStore>, Arc<MykoServerContext>) {
    let started = Instant::now();
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let opened = started.elapsed();
    println!("opened in {opened:?}, {}", memory());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    println!("rows loaded after {:?}, {}", started.elapsed(), memory());
    (store, Arc::new(server.ctx()))
}

fn write(folder: &Path, entries: u64) {
    let (store, server) = open(folder);
    let rows = entries / VERSIONS;
    let started = Instant::now();
    for tx in 0..entries / BATCH {
        let batch: Vec<_> = (0..BATCH)
            .map(|at| CostNote {
                id: format!("row-{}", (tx * BATCH + at) % rows).as_str().into(),
                title: format!("title {tx}"),
                body: "x".repeat(200),
                rank: tx,
            })
            .collect();
        command(
            &server,
            &format!("user-{}", tx % USERS),
            &format!("tx-{tx}"),
        )
        .emit_set_batch(&batch)
        .unwrap();
        if tx % 1024 == 0 {
            store.flush().unwrap();
        }
    }
    store.flush().unwrap();
    println!(
        "{entries} changes written in {:?}, {}",
        started.elapsed(),
        memory()
    );
    let started = Instant::now();
    store.close().unwrap();
    println!("closed in {:?}", started.elapsed());
}

fn timed<T>(what: &str, count: u32, mut call: impl FnMut(u32) -> T) {
    let mut times: Vec<Duration> = (0..count)
        .map(|at| {
            let started = Instant::now();
            drop(call(at));
            started.elapsed()
        })
        .collect();
    times.sort_unstable();
    let middle = times.get(times.len() / 2).unwrap();
    println!(
        "{what}: {middle:?} in the middle of {count}, {:?} at least, {:?} at most",
        times.first().unwrap(),
        times.last().unwrap()
    );
}

fn undo(folder: &Path, entries: u64) {
    let (store, server) = open(folder);
    let history = store.history().unwrap();
    let user = |at: u32| format!("user-{}", u64::from(at) % USERS);
    let started = Instant::now();
    let cell = history.undo_list_source(&UserId::from("user-0")).unwrap();
    while cell.get().page.is_none() {
        assert_eq!(cell.get().error, None);
        std::thread::sleep(Duration::from_micros(50));
    }
    println!(
        "the list of one user, {} transactions, in {:?}",
        cell.get().page.as_ref().unwrap().entries.len(),
        started.elapsed()
    );
    let last = entries / BATCH - 1;
    timed("read one transaction", 50, |at| {
        let tx = format!("tx-{}", last - u64::from(at) * 7);
        history.transaction_history(&tx).unwrap()
    });
    let key = |at: u32| HistoryEntityKey::new("CostNote", format!("row-{at}"));
    timed("a page of 50 of a row's history", 50, |at| {
        let window = QueryWindow {
            offset: 0,
            limit: 50,
        };
        history.entity_history_page(&key(at), &window).unwrap()
    });
    let runs = std::process::id();
    timed("undo the last transaction, with its commits", 50, |at| {
        UndoLastTransaction {}
            .execute(command(&server, &user(at), &format!("undo-{runs}-{at}")))
            .unwrap()
            .unwrap()
    });
    println!("after all of it, {}", memory());
    let folder = store.folder().path().to_owned();
    store.close().unwrap();
    for file in ["journal.redb", "history.redb"] {
        let bytes = std::fs::metadata(folder.join(file)).map_or(0, |file| file.len());
        println!("{file}: {} MiB", bytes >> 20);
    }
}

#[test]
#[ignore = "a measurement, run by name"]
fn cost() {
    let folder = std::env::var_os("MYKO_NODE_STORE_COST_DIR").expect("a folder to measure in");
    let folder = Path::new(&folder);
    let entries = std::env::var("MYKO_NODE_STORE_COST_ENTRIES")
        .map_or(100_000, |entries| entries.parse().expect("a count"));
    match std::env::var("MYKO_NODE_STORE_COST_STEP").as_deref() {
        Ok("write") => write(folder, entries),
        Ok("open") => open(folder).0.close().unwrap(),
        Ok("rebuild") => {
            std::fs::remove_file(folder.join("history.redb")).unwrap();
            open(folder).0.close().unwrap();
        }
        Ok("undo") => undo(folder, entries),
        _ => panic!("MYKO_NODE_STORE_COST_STEP is write, open, rebuild or undo"),
    }
}
