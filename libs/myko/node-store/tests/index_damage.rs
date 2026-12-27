//! The history index can always be made again. Whatever happens to its file,
//! the answers after a start are those of the journal, and a store with a
//! damaged index goes on writing.
//!
//! `MYKO_NODE_STORE_INDEX_DAMAGES` sets how many times the file is damaged.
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
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use item::DamagedRow;
use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::undo::UndoTransaction,
    hyphae::Gettable as _,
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
use myko_node_store::NodeStore;
use myko_server::{DurableStore as _, MykoServer};
use redb::{TableDefinition, WriteTransaction};
use tracing_subscriber::fmt::MakeWriter;

mod item {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct DamagedRow {
        pub x: i64,
    }
}

const DAMAGES_ENV: &str = "MYKO_NODE_STORE_INDEX_DAMAGES";
const CHILD_ENV: &str = "MYKO_NODE_STORE_INDEX_DAMAGE_CHILD";
const USERS: [&str; 2] = ["ann", "ben"];
const ROWS: u64 = 7;
const LIMIT: Duration = Duration::from_secs(60);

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

/// What the store said since it was last asked.
#[derive(Clone, Default)]
struct Said(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Said {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Said {
    type Writer = Self;
    fn make_writer(&self) -> Self {
        self.clone()
    }
}

impl Said {
    /// Hears every thread of this process.
    fn listen() -> Self {
        let said = Self::default();
        let log = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(said.clone())
            .finish();
        tracing::subscriber::set_global_default(log).unwrap();
        said
    }

    fn rebuilds(&self) -> bool {
        let said = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        String::from_utf8_lossy(&said).contains("making the history index again")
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

fn serve(folder: &Path) -> (Arc<NodeStore>, MykoServer) {
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    (store, server)
}

/// Edits and undoes, from transaction `from` on.
fn work(server: &MykoServer, from: u64, count: u64) {
    for step in from..from + count {
        let user = USERS[usize::from(step % 3 == 0)];
        let context = command(server, user, &format!("t{step}"));
        for at in 0..=step % 3 {
            let row = DamagedRow {
                id: format!("r{}", (step * 5 + at) % ROWS).as_str().into(),
                x: i64::try_from(step / 2).unwrap(),
            };
            context.emit_set(&row).unwrap();
        }
        drop(context);
        if step % 5 == 0 {
            let undo = UndoTransaction {
                transaction_id: format!("t{step}"),
            };
            undo.execute(command(server, user, &format!("u{step}")))
                .unwrap();
        }
    }
}

/// Everything the history answers.
fn answers(store: &NodeStore, now: &str) -> Vec<String> {
    let history = store.history().unwrap();
    let mut said = Vec::new();
    for user in USERS.map(UserId::from) {
        let page = history.user_transaction_page(&user, None, 200).unwrap();
        said.push(format!("{page:?}"));
        for tx in page {
            let found = history
                .user_transaction_history(&user, &tx.transaction_id, &[])
                .unwrap();
            said.push(format!("{found:?}"));
        }
        let list = history.undo_list_source(&user).unwrap();
        let until = Instant::now() + LIMIT;
        while list.get().page.is_none() {
            assert!(Instant::now() < until, "{:?}", list.get().error);
            std::thread::sleep(Duration::from_micros(200));
        }
        for entry in &list.get().page.as_ref().unwrap().entries {
            let conflicts = entry.conflicts.len();
            said.push(format!(
                "{} {:?} {conflicts}",
                entry.transaction_id, entry.blocked_reason
            ));
        }
    }
    for id in 0..ROWS {
        let key = HistoryEntityKey::new(DamagedRow::ENTITY_NAME_STATIC, format!("r{id}"));
        let window = QueryWindow {
            offset: 0,
            limit: 1000,
        };
        let page = history.entity_history_page(&key, &window).unwrap();
        said.push(format!("{page:?}"));
        let first = page.events.last().unwrap().id;
        said.push(format!("{:?}", history.entity_event_at(&key, first)));
    }
    let past = history
        .replay_to_store(now, &HandlerRegistry::new())
        .unwrap();
    for id in 0..ROWS {
        let rows = past.get(DamagedRow::ENTITY_NAME_STATIC).unwrap();
        let row = rows.get_value(&Arc::from(format!("r{id}")));
        said.push(format!("{:?}", row.map(|row| row.to_value())));
    }
    said
}

fn draw(state: &mut u64) -> usize {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1);
    usize::try_from(*state >> 33).unwrap()
}

/// The page size of the file.
const PAGE: usize = 4096;

/// The file `whole` as another form has it, which `change` makes of it.
fn of_form(file: &Path, whole: &[u8], form: u64, change: fn(&WriteTransaction)) -> Vec<u8> {
    std::fs::write(file, whole).unwrap();
    let database = redb::Database::create(file).unwrap();
    let write = database.begin_write().unwrap();
    write
        .open_table(TableDefinition::<&str, u64>::new("meta"))
        .unwrap()
        .insert("form", form)
        .unwrap()
        .unwrap();
    change(&write);
    write.commit().unwrap();
    drop(database);
    std::fs::read(file).unwrap()
}

fn without_removals(write: &WriteTransaction) {
    let table = TableDefinition::<(&str, u64), &str>::new("removed_at");
    assert!(write.delete_table(table).unwrap());
}

fn with_other_names(write: &WriteTransaction) {
    let rows = TableDefinition::<(&str, &str), (u64, bool)>::new("rows");
    let mut rows = write.open_table(rows).unwrap();
    let found: Vec<_> = redb::ReadableTable::iter(&rows)
        .unwrap()
        .map(|row| {
            let (key, value) = row.unwrap();
            let (ty, id) = key.value();
            (ty.to_owned(), id.to_owned(), value.value())
        })
        .collect();
    assert!(!found.is_empty());
    for (ty, id, value) in found {
        let (_, plain) = ty.split_once('/').unwrap();
        rows.remove((&*ty, &*id)).unwrap();
        rows.insert((plain, &*id), value).unwrap();
    }
}

#[test]
fn whatever_happens_to_the_index_file_a_start_gives_the_answers_of_the_journal() {
    let said = Said::listen();

    let folder = common::folder("index-damage");
    let file: PathBuf = folder.join("history.redb");
    let (store, server) = serve(&folder);
    let mut older = Vec::new();
    for part in 0..4 {
        work(&server, part * 25, 25);
        store.flush().unwrap();
        older.push(std::fs::read(&file).unwrap());
    }
    let now = chrono::Utc::now().to_rfc3339();
    let expected = answers(&store, &now);
    drop(server);
    store.close().unwrap();
    drop(store);
    let whole = std::fs::read(&file).unwrap();
    assert!(!said.rebuilds());

    let damages = std::env::var(DAMAGES_ENV).map_or(120, |text| text.parse().unwrap());
    let (mut state, mut flips, mut noticed) = (11, 0, 0);
    let check = |bytes: &[u8], what: &str| {
        std::fs::write(&file, bytes).unwrap();
        let store = NodeStore::open(&folder).unwrap();
        let rebuilt = said.rebuilds();
        assert_eq!(answers(&store, &now), expected, "wrong after {what}");
        assert!(!said.rebuilds(), "the start did not notice {what}");
        store.close().unwrap();
        drop(store);
        // What a start leaves is whole again.
        let store = NodeStore::open(&folder).unwrap();
        assert!(!said.rebuilds(), "made twice after {what}");
        store.close().unwrap();
        rebuilt
    };
    assert!(!check(&whole, "nothing"));
    for (at, older) in older.iter().enumerate() {
        check(older, &format!("the copy {at}"));
    }
    assert!(check(&[], "an empty file"));
    // A whole file that another version of the program wrote. Two of them have
    // the form 4, and two the form 5, and each means something else by it. The
    // tables have the types under other names in one of the latter, and one
    // table is not in the other.
    let of_form = |form, change| of_form(&file, &whole, form, change);
    assert!(check(&of_form(4, |_| {}), "a file of the form 4"));
    assert!(check(&of_form(5, without_removals), "one form 5"));
    assert!(check(&of_form(5, with_other_names), "the other form 5"));
    // Every byte of the header, which says where everything is.
    for at in (0..320).step_by(320_usize.div_ceil(damages / 4)) {
        let mut bytes = whole.clone();
        bytes[at] ^= 0x41;
        check(&bytes, &format!("a change of byte {at}"));
    }
    for round in 0..damages {
        let mut bytes = whole.clone();
        let at = draw(&mut state) % bytes.len();
        let what = match round % 4 {
            0 => {
                bytes[at] ^= 1 << (draw(&mut state) % 8);
                format!("a flip in byte {at}")
            }
            1 => {
                bytes.truncate(at);
                format!("a cut at {at}")
            }
            2 => {
                let page = at / PAGE * PAGE;
                bytes[page..page + PAGE].fill(0);
                format!("page {} without data", page / PAGE)
            }
            _ => {
                // A page of an earlier moment, whole in itself.
                let old = &older[draw(&mut state) % older.len()];
                let page = at % old.len() / PAGE * PAGE;
                bytes[page..page + PAGE].copy_from_slice(&old[page..page + PAGE]);
                format!("page {} of before", page / PAGE)
            }
        };
        flips += 1;
        noticed += u32::from(check(&bytes, &what));
    }
    println!(
        "{flips} damages of {} bytes, {noticed} made again",
        whole.len()
    );
    assert!(noticed > 0);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The server of the test below. Its index keeps no page in memory, and the
/// file is damaged under it.
#[test]
#[ignore = "runs as the server process of the test below"]
fn child() {
    let Some(folder) = std::env::var_os(CHILD_ENV) else {
        return;
    };
    let folder = PathBuf::from(folder);
    let (store, server) = serve(&folder);
    work(&server, 0, 40);
    let said = Said::listen();
    let damage = |bytes: u8| {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(folder.join("history.redb"))
            .unwrap();
        let size = file.metadata().unwrap().len();
        let mut file = std::io::BufWriter::new(file);
        file.write_all(&vec![bytes; usize::try_from(size).unwrap()])
            .unwrap();
    };
    for (round, bytes) in [(0_u64, 0x00_u8), (1, 0xff), (2, 0x5a)] {
        damage(bytes);
        for step in 0..20 {
            let row = DamagedRow {
                id: format!("r{}", step % ROWS).as_str().into(),
                x: i64::try_from(1000 * round + step).unwrap(),
            };
            command(&server, "ann", &format!("after-{round}-{step}"))
                .emit_set(&row)
                .unwrap();
            store.flush().unwrap();
        }
        // It is made again while the store runs, and then answers.
        let history = store.history().unwrap();
        let last = format!("after-{round}-19");
        let until = Instant::now() + LIMIT;
        while history.latest_user_transaction(&"ann".into()).as_ref().ok()
            != Some(&Some(Arc::from(&*last)))
        {
            assert!(Instant::now() < until, "it was not made again");
            std::thread::sleep(Duration::from_millis(5));
        }
        let now = chrono::Utc::now().to_rfc3339();
        assert!(!answers(&store, &now).is_empty());
        assert!(said.rebuilds(), "no damage was noticed");
    }
    let now = chrono::Utc::now().to_rfc3339();
    let before = answers(&store, &now);
    // Nobody writes, and the read of a list is what finds the damage.
    damage(0xff);
    let history = store.history().unwrap();
    // Somebody who watches a list gets it once the index is there again.
    let watched = history.undo_list_source(&"ann".into()).unwrap();
    let until = Instant::now() + LIMIT;
    while watched.get().page.is_none() {
        assert!(Instant::now() < until, "a read did not have it made again");
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(watched);
    assert_eq!(answers(&store, &now), before);
    assert!(said.rebuilds(), "nobody said so");
    drop(history);
    drop(server);
    store.close().unwrap();
    drop(store);
    let store = NodeStore::open(&folder).unwrap();
    assert_eq!(answers(&store, &now), before);
    store.close().unwrap();
    println!("IT WENT ON");
}

#[test]
fn a_store_goes_on_writing_when_its_index_is_damaged_under_it() {
    let folder = common::folder("index-damage-live");
    let output = Command::new("timeout")
        .arg("120")
        .arg(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ENV, &folder)
        .env("MYKO_NODE_STORE_HISTORY_CACHE_BYTES", "0")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    let last: Vec<_> = errors.lines().rev().take(30).collect();
    assert!(said.contains("IT WENT ON"), "{said}\n{last:#?}");
    std::fs::remove_dir_all(&folder).unwrap();
}
