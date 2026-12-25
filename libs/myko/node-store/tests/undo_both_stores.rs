//! The same random commands, undos and restarts on a journal and on
//! `PostgreSQL`, step by step. The rows, the lists, the previews, the results
//! and the errors have to be the same.
//!
//! Three rules differ by decision, and each has histories of its own, which
//! end at the first difference. Every other difference is a failure:
//!
//! - an id that is used again after its transaction was at its end,
//! - a value that the last writer of the row writes again,
//! - a change that lies between two changes of one transaction.
//!
//! `MYKO_NODE_STORE_UNDO_PAIRS` sets how many histories are played, and
//! `MYKO_NODE_STORE_UNDO_SEED` the first seed. A failure names its seed.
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
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use item::PairRow;
use myko::{
    command::{CommandContext, CommandError, CommandHandler as _},
    entities::undo::{
        GetUndoTransactions, UndoLastTransaction, UndoLogSnapshot, UndoTransaction,
        UndoTransactions,
    },
    hyphae::{Cell, CellImmutable, Gettable as _},
    identity::UserId,
    prelude::*,
    request::RequestContext,
    search::SearchIndex,
    server::{
        DurableStore as _, HandlerRegistry, HistoryEntityKey, HistoryReplayProvider,
        MykoServerContext, MykoServerRuntime, Persister, PersisterRouter, RelationshipManager,
    },
    wire::QueryWindow,
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use myko_node_store::NodeStore;
use myko_server::postgres::{
    PostgresConfig, PostgresHistoryReplayProvider, PostgresProducer, PostgresProducerHandle,
};
use serde_json::Value;

mod item {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct PairRow {
        pub name: String,
        pub x: Option<i64>,
    }
}

const USERS: [&str; 3] = ["ann", "ben", "cid"];
const ROWS: u64 = 5;
/// The longest the two live lists may differ.
const LIMIT: Duration = Duration::from_millis(300);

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

fn session(user: &str) -> AuthSession {
    AuthSession::new(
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
            claims: Value::Null,
            expires_at: SystemTime::now() + Duration::from_hours(1),
        },
        Arc::new(Allow),
    )
}

struct Draws(u64);

impl Draws {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((mixed ^ (mixed >> 31)) % u64::try_from(bound).unwrap()).unwrap()
    }
}

enum Store {
    Journal(PathBuf, Option<Arc<NodeStore>>),
    Postgres {
        host: uuid::Uuid,
        backend: Arc<PostgresProducerHandle>,
        provider: Arc<PostgresHistoryReplayProvider>,
        config: PostgresConfig,
    },
}

impl Store {
    fn postgres(config: PostgresConfig, host: uuid::Uuid) -> Self {
        let producer = PostgresProducer::new(&config, host).unwrap();
        let backend = Arc::new(producer.handle());
        backend.flush().unwrap();
        Self::Postgres {
            host,
            backend,
            provider: Arc::new(PostgresHistoryReplayProvider::new(config.clone())),
            config,
        }
    }

    fn restart(self) -> Self {
        match self {
            Self::Journal(folder, store) => {
                let store = store.unwrap();
                store.close().unwrap();
                drop(store);
                let store = NodeStore::open(&folder).unwrap();
                Self::Journal(folder, Some(Arc::new(store)))
            }
            Self::Postgres { host, config, .. } => Self::postgres(config, host),
        }
    }

    fn parts(
        &self,
    ) -> (
        uuid::Uuid,
        Arc<dyn Persister>,
        Arc<dyn HistoryReplayProvider>,
    ) {
        match self {
            Self::Journal(_, store) => {
                let store = store.as_ref().unwrap();
                (store.host_id(), store.persister(), store.history().unwrap())
            }
            Self::Postgres {
                host,
                backend,
                provider,
                ..
            } => (*host, backend.clone(), provider.clone()),
        }
    }
}

type List = Cell<Arc<UndoLogSnapshot>, CellImmutable>;

/// A server on one of the stores, and its commands that run.
struct Side {
    store: Option<Store>,
    server: Arc<MykoServerContext>,
    history: Arc<dyn HistoryReplayProvider>,
    persister: Arc<dyn Persister>,
    running: Vec<CommandContext>,
    lists: Vec<List>,
}

impl Side {
    fn new(store: Store) -> Self {
        let (host, persister, history) = store.parts();
        let registry = history
            .replay_to_store(&chrono::Utc::now().to_rfc3339(), &HandlerRegistry::new())
            .unwrap();
        let mut router = PersisterRouter::default();
        router.set_default(Some(persister.clone()));
        let server = MykoServerContext::new(
            host,
            registry,
            Arc::new(HandlerRegistry::new()),
            Arc::new(RelationshipManager::new()),
            Arc::new(router),
            Arc::new(SearchIndex::new()),
            MykoServerRuntime {
                peer_clients: Arc::new(dashmap::DashMap::new()),
                event_sink: None,
                history_replay: Some(history.clone()),
            },
        );
        let lists = USERS
            .map(|user| history.undo_list_source(&UserId::from(user)).unwrap())
            .into();
        Self {
            store: Some(store),
            server: Arc::new(server),
            history,
            persister,
            running: Vec::new(),
            lists,
        }
    }

    fn command(&self, user: &str, tx: &str) -> CommandContext {
        let request = RequestContext::from_client(tx.into(), "socket".into(), self.server.host_id)
            .with_auth(Some(session(user)));
        CommandContext::new("Edit".into(), Arc::new(request), self.server.clone())
    }

    fn restart(self) -> Self {
        self.persister.flush().unwrap();
        let Self { mut store, .. } = self;
        let store = store.take().unwrap();
        Self::new(store.restart())
    }

    fn row(&self, id: &str) -> Option<Value> {
        let row = self.server.registry.get("PairRow")?.get_value(&id.into())?;
        Some(row.to_value())
    }

    /// What `user` sees of the past, without what is a store's own, as times
    /// and row numbers.
    fn seen(&self, user: &str) -> Value {
        let id = UserId::from(user);
        let page = self.history.user_transaction_page(&id, None, 200);
        let listed = page.map(|page| {
            page.iter()
                .map(|found| found.transaction_id.to_string())
                .collect::<Vec<_>>()
        });
        let preview = GetUndoTransactions { limit: 100 }.execute(self.command(user, "preview"));
        let mut preview = serde_json::to_value(preview.map_err(message)).unwrap();
        own(&mut preview);
        serde_json::json!({ "listed": listed, "preview": preview })
    }

    fn live(&self, user: usize) -> Value {
        let mut live = serde_json::to_value(self.lists[user].get()).unwrap();
        own(&mut live);
        live
    }

    /// Has the live list of `user` read again, as for somebody who opens it.
    fn read_again(&mut self, user: usize) -> Value {
        drop(self.lists.remove(user));
        let list = self.history.undo_list_source(&UserId::from(USERS[user]));
        self.lists.insert(user, list.unwrap());
        while self.lists[user].get().page.is_none() {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.live(user)
    }

    fn past(&self, id: &str) -> Value {
        let window = QueryWindow {
            offset: 0,
            limit: 200,
        };
        let key = HistoryEntityKey::new("PairRow", id);
        let page = self.history.entity_history_page(&key, &window).unwrap();
        let events = page.events.iter().map(|found| {
            let event = &found.event;
            serde_json::json!([event.change_type, event.item])
        });
        // An undo can write a value that its user wrote last, which leaves an
        // entry on one of the two.
        let mut events: Vec<Value> = events.collect();
        events.dedup();
        Value::from(events)
    }
}

/// A live list without the conflicts with `user`'s own commands.
fn others(live: &Value, user: &str) -> Value {
    let mut live = live.clone();
    for entry in live["page"]["entries"].as_array_mut().unwrap() {
        let conflicts = entry["conflicts"].as_array_mut().unwrap();
        conflicts.retain(|conflict| conflict["userId"] != user);
        if conflicts.is_empty() {
            entry["blockedReason"] = Value::Null;
        }
    }
    live
}

fn message(error: CommandError) -> String {
    error.message
}

/// Takes out what is a store's own, and puts lists of rows in one order.
fn own(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(own),
        Value::Object(fields) => {
            for name in [
                "firstId",
                "createdAt",
                "affectedEntities",
                "id",
                "sourceId",
                "nextBefore",
            ] {
                fields.remove(name);
            }
            for (name, field) in fields.iter_mut() {
                own(field);
                if name != "entries"
                    && let Value::Array(items) = field
                {
                    items.sort_by_cached_key(Value::to_string);
                }
            }
        }
        // A write by nobody has an id that each server makes for itself.
        Value::String(text) if uuid::Uuid::parse_str(text).is_ok() => {
            *value = Value::from("an id of its own");
        }
        _ => {}
    }
}

/// Which decided difference a history may meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum May {
    Nothing,
    UseAnIdAgain,
    RepeatAValue,
    LieBetween,
}

struct Running {
    user: usize,
    tx: String,
    /// The rows it wrote. Nobody else writes them when nothing may lie between.
    rows: BTreeSet<String>,
}

struct Pair {
    may: May,
    draws: Draws,
    sides: [Side; 2],
    running: Vec<Running>,
    names: Vec<String>,
    /// The last writer and the value of each row.
    last: BTreeMap<String, (Option<usize>, Option<Value>)>,
    /// The rows each transaction wrote.
    wrote: BTreeMap<String, BTreeSet<String>>,
    counter: i64,
    undone: u32,
    refused: u32,
    /// Live lists of either side that missed a change until they were read
    /// again.
    behind: [u32; 2],
}

impl Pair {
    /// Both sides do the same, and answer the same.
    fn both<T: PartialEq + std::fmt::Debug>(
        &mut self,
        what: &str,
        act: impl Fn(&mut Side) -> T,
    ) -> Result<T, String> {
        let [journal, postgres] = &mut self.sides;
        let (left, right) = (act(journal), act(postgres));
        if left == right {
            return Ok(left);
        }
        Err(format!("{what}:\n journal  {left:?}\n postgres {right:?}"))
    }

    fn check(&mut self) -> Result<(), String> {
        for id in (0..ROWS).map(|id| format!("r{id}")) {
            self.both(&id, |side| side.row(&id))?;
            self.both(&format!("the past of {id}"), |side| {
                side.persister.flush().unwrap();
                side.past(&id).to_string()
            })?;
        }
        for (index, user) in USERS.iter().enumerate() {
            self.both(&format!("what {user} sees"), |side| {
                side.seen(user).to_string()
            })?;
            let until = Instant::now() + LIMIT;
            while let Err(error) = self.both(&format!("the live list of {user}"), |side| {
                side.live(index).to_string()
            }) {
                if Instant::now() > until {
                    // A list can miss a change until it is read again.
                    let was = self.sides.each_ref().map(|side| side.live(index));
                    let is = self.sides.each_mut().map(|side| side.read_again(index));
                    if is[0] != is[1] {
                        let [journal, postgres] = is;
                        return Err(format!(
                            "{error}\n read again:\n journal  {journal}\n postgres {postgres}"
                        ));
                    }
                    // The journal's list misses none of another user.
                    if others(&was[0], user) != others(&is[0], user) {
                        return Err(format!("{error}\n the journal's list was behind"));
                    }
                    self.behind[0] += u32::from(was[0] != is[0]);
                    self.behind[1] += u32::from(was[1] != is[1]);
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }

    fn begin(&mut self) {
        let again = self.may == May::UseAnIdAgain && self.draws.below(3) == 0;
        let user = self.draws.below(USERS.len());
        let tx = if again && !self.names.is_empty() {
            let name = self.draws.below(self.names.len());
            self.names[name].clone()
        } else {
            self.fresh()
        };
        for side in &mut self.sides {
            let command = side.command(USERS[user], &tx);
            side.running.push(command);
        }
        self.running.push(Running {
            user,
            tx,
            rows: BTreeSet::new(),
        });
    }

    fn fresh(&mut self) -> String {
        self.names.push(format!("t{}", self.names.len()));
        self.names[self.names.len() - 1].clone()
    }

    /// Whether a write of `value` by `user`, in the command `by`, may be made
    /// in this kind of history.
    fn allowed(&self, by: Option<usize>, user: Option<usize>, id: &str, value: &Value) -> bool {
        let taken = self
            .running
            .iter()
            .enumerate()
            .any(|(index, running)| Some(index) != by && running.rows.contains(id));
        let repeats = self
            .last
            .get(id)
            .is_some_and(|(last, held)| *last == user && held.as_ref() == Some(value));
        (self.may == May::LieBetween || !taken) && (self.may == May::RepeatAValue || !repeats)
    }

    fn drawn(&mut self) -> PairRow {
        // Some values come again, by somebody else as a rule.
        let small = i64::try_from(self.draws.below(3)).unwrap();
        self.counter += 1;
        PairRow {
            id: format!("r{}", self.draws.below(5)).as_str().into(),
            name: format!("n{}", self.draws.below(2)),
            x: [None, Some(small), Some(100 + self.counter)][self.draws.below(3)],
        }
    }

    fn edit(&mut self, index: usize) {
        let row = self.drawn();
        let user = Some(self.running[index].user);
        let id = row.id.to_string();
        let value = serde_json::to_value(&row).unwrap();
        if !self.allowed(Some(index), user, &id, &value) {
            return;
        }
        let held = self.sides[0].row(&id);
        let removes = held.is_some() && self.draws.below(5) == 0;
        for side in &mut self.sides {
            if removes {
                let held: PairRow = serde_json::from_value(held.clone().unwrap()).unwrap();
                side.running[index].emit_del(&held).unwrap();
            } else {
                side.running[index].emit_set(&row).unwrap();
            }
        }
        self.last
            .insert(id.clone(), (user, (!removes).then_some(value)));
        let running = &mut self.running[index];
        let wrote = self.wrote.entry(running.tx.clone()).or_default();
        wrote.insert(id.clone());
        running.rows.insert(id);
    }

    fn unattended(&mut self) {
        let row = self.drawn();
        let id = row.id.to_string();
        let value = serde_json::to_value(&row).unwrap();
        if self.allowed(None, None, &id, &value) {
            for side in &self.sides {
                side.server.set(&row).unwrap();
            }
            self.last.insert(id, (None, Some(value)));
        }
    }

    fn end(&mut self, index: usize) {
        self.running.swap_remove(index);
        for side in &mut self.sides {
            side.running.swap_remove(index);
        }
    }

    fn undo(&mut self) -> Result<(), String> {
        let user = self.draws.below(USERS.len());
        // As a rule nothing of the user runs, or most undos would be refused.
        if self.draws.below(4) > 0 {
            while let Some(index) = self.running.iter().position(|held| held.user == user) {
                self.end(index);
            }
        }
        let by = format!("u{}", self.counter);
        self.counter += 1;
        let kind = self.draws.below(5);
        let count = 1 + self.draws.below(3);
        let newest = self.sides[0]
            .history
            .user_transaction_page(&USERS[user].into(), None, 50)
            .unwrap();
        let any = if self.names.is_empty() {
            "none".to_owned()
        } else {
            self.names[self.draws.below(self.names.len())].clone()
        };
        let picked = if newest.is_empty() {
            any.clone()
        } else {
            newest[self.draws.below(newest.len())]
                .transaction_id
                .to_string()
        };
        let range: Vec<Arc<str>> = newest
            .iter()
            .take(count)
            .map(|found| found.transaction_id.clone())
            .collect();
        let ran: Vec<String> = self.running.iter().map(|held| held.tx.clone()).collect();
        let done = self.both(
            &format!("{} undoes in {by} by way {kind}", USERS[user]),
            |side| {
                let ctx = side.command(USERS[user], &by);
                let result = match kind {
                    0 => UndoLastTransaction {}
                        .execute(ctx)
                        .map(|done| serde_json::to_value(done).unwrap()),
                    1 => UndoTransactions {
                        transaction_ids: range.clone(),
                    }
                    .execute(ctx)
                    .map(|done| serde_json::to_value(done).unwrap()),
                    2 => UndoTransaction {
                        transaction_id: any.clone(),
                    }
                    .execute(ctx)
                    .map(|done| serde_json::to_value(done).unwrap()),
                    _ => UndoTransaction {
                        transaction_id: picked.clone(),
                    }
                    .execute(ctx)
                    .map(|done| serde_json::to_value(done).unwrap()),
                };
                result.map(|done| done.to_string()).map_err(message)
            },
        );
        let done = done.map_err(|error| {
            format!("{error}\n range {range:?} any {any} picked {picked} running {ran:?}")
        })?;
        if done.as_ref().is_ok_and(|done| done != "null") {
            self.undone += 1;
            self.names.push(by);
            // The undo is the last writer of the rows it wrote.
            let done: Value = serde_json::from_str(done.as_ref().unwrap()).unwrap();
            let undone = done["transactionId"].as_str().map(Arc::from);
            for tx in undone.map_or(range, |tx| vec![tx]) {
                for id in self.wrote.get(&*tx).into_iter().flatten() {
                    let now = self.sides[0].row(id);
                    self.last.insert(id.clone(), (Some(user), now));
                }
            }
        } else {
            self.refused += 1;
        }
        Ok(())
    }

    fn restart(mut self) -> Self {
        while !self.running.is_empty() {
            self.end(0);
        }
        self.sides = self.sides.map(Side::restart);
        self
    }

    fn play(mut self) -> (Result<(), String>, Self) {
        for _ in 0..12 + self.draws.below(20) {
            let step = match self.draws.below(26) {
                0 => {
                    self = self.restart();
                    self.check()
                }
                1 | 2 => {
                    self.unattended();
                    Ok(())
                }
                3 => self.check(),
                4..=9 => self.undo(),
                10..=14 => {
                    self.begin();
                    Ok(())
                }
                kind if !self.running.is_empty() => {
                    let index = self.draws.below(self.running.len());
                    self.edit(index);
                    if kind < 21 {
                        self.end(index);
                    }
                    Ok(())
                }
                _ => {
                    self.begin();
                    Ok(())
                }
            };
            if step.is_err() {
                return (step, self);
            }
        }
        while !self.running.is_empty() {
            self.end(0);
        }
        (self.check(), self)
    }
}

#[test]
#[ignore = "requires an isolated MYKO_HISTORY_TEST_URL database"]
fn both_stores_do_and_say_the_same() {
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |text| text.parse().expect("a number"))
    };
    let url = std::env::var("MYKO_HISTORY_TEST_URL").unwrap();
    let count = number("MYKO_NODE_STORE_UNDO_PAIRS", 60);
    let first = number("MYKO_NODE_STORE_UNDO_SEED", 1);
    let mut met: BTreeMap<May, (u32, Option<String>)> = BTreeMap::new();
    let (mut undone, mut refused, mut behind) = (0, 0, [0; 2]);
    for seed in first..first + count {
        let may = [
            May::Nothing,
            May::UseAnIdAgain,
            May::Nothing,
            May::RepeatAValue,
            May::Nothing,
            May::LieBetween,
        ][usize::try_from(seed % 6).unwrap()];
        let folder = common::folder(&format!("undo-pair-{seed}"));
        let journal = NodeStore::open(&folder).unwrap();
        let table = format!("pair_{}", uuid::Uuid::new_v4().simple());
        let config = PostgresConfig {
            url: url.clone(),
            channel: table.clone(),
            table,
        };
        let pair = Pair {
            may,
            draws: Draws(seed),
            sides: [
                Store::Journal(folder.clone(), Some(Arc::new(journal))),
                Store::postgres(config, uuid::Uuid::new_v4()),
            ]
            .map(Side::new),
            running: Vec::new(),
            names: Vec::new(),
            last: BTreeMap::new(),
            wrote: BTreeMap::new(),
            counter: 0,
            undone: 0,
            refused: 0,
            behind: [0; 2],
        };
        let (outcome, pair) = pair.play();
        undone += pair.undone;
        refused += pair.refused;
        behind[0] += pair.behind[0];
        behind[1] += pair.behind[1];
        if let Err(difference) = outcome {
            assert!(may != May::Nothing, "seed {seed}: {difference}");
            let held = met.entry(may).or_default();
            held.0 += 1;
            held.1
                .get_or_insert_with(|| format!("seed {seed}: {difference}"));
        }
        let [journal, _] = pair.sides;
        let Some(Store::Journal(_, Some(store))) = journal.store else {
            panic!("the first side is the journal");
        };
        drop(journal.running);
        drop(journal.server);
        store.close().unwrap();
        drop(store);
        std::fs::remove_dir_all(&folder).unwrap();
    }
    println!(
        "{count} histories on both: {undone} undone, {refused} refused, {behind:?} lists behind"
    );
    for (may, (times, example)) in met {
        println!("{may:?} made {times} differ, first {}", example.unwrap());
    }
    assert!(count < 60 || (undone > 0 && refused > 0));
}
