//! Random histories of commands, undos, faults, kills and restarts, against a
//! plain list of what happened.
//!
//! The rows are under three roots: the private one, and one for each of the
//! two rows of a shared type. A second node writes under each of them, and
//! its entries come in between the writes of the store. What it writes is
//! nobody's transaction, and is in the way of an undo as a change of anybody
//! else is.
//!
//! The rows, the undo list, every transaction and every row's history have to
//! be what the list says, before a restart and after it. A kill leaves the
//! journal with what its commits stored, and the index file with what it held
//! at an earlier moment, or damaged, or gone. Commands take ids that are taken,
//! their own, those of others and those of undos.
//!
//! `MYKO_NODE_STORE_UNDO_HISTORIES` sets how many histories are played, and
//! `MYKO_NODE_STORE_UNDO_SEED` the first seed. A failure names its seed.
//! `MYKO_NODE_STORE_UNDO_FLUSH_LIMIT_MS` sets how long a flush may take.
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

use common::{
    held::{self, Control},
    other::{self, Other},
};
use item::UndoRow;
use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::undo::{TransactionUndo, UndoLastTransaction, UndoTransaction, UndoTransactions},
    hyphae::Gettable as _,
    identity::UserId,
    prelude::*,
    request::RequestContext,
    server::{HandlerRegistry, HistoryEntityKey, HistoryReplayProvider, MykoServerContext},
    wire::{MEventType, QueryWindow},
};
use myko_auth::{
    AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer, Principal,
    PrincipalKind,
};
use myko_entry::{Content, Delivery, NodeId, Opened, Signer as _, Subject, TypeName};
use myko_journal::Journal as _;
use myko_node::{Build, Verdict};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use plain::PlainRow;
use serde_json::Value;
use shared::SharedRow;

mod item {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct UndoRow {
        pub name: String,
        pub x: Option<i64>,
    }
}

mod plain {
    use myko::prelude::*;

    #[myko_item]
    pub struct PlainRow {
        pub name: String,
    }
}

/// A row that is under a root of its own.
mod shared {
    use myko::prelude::*;

    #[myko_item(shared(root), undoable)]
    pub struct SharedRow {
        pub name: String,
        pub x: Option<i64>,
    }
}

const USERS: [&str; 3] = ["ann", "ben", "cid"];

/// The type of the row with this id that can be undone. Two of the ids are
/// of the shared type.
fn kind(id: &str) -> &'static str {
    if matches!(id, "r4" | "r5") {
        SharedRow::ENTITY_NAME_STATIC
    } else {
        UndoRow::ENTITY_NAME_STATIC
    }
}

/// A row of `ty` as its type has it, and as JSON.
enum Made {
    Plain(UndoRow),
    Shared(SharedRow),
}

impl Made {
    fn new(ty: &str, id: &str, name: String, x: Option<i64>) -> Self {
        if ty == SharedRow::ENTITY_NAME_STATIC {
            let id = id.into();
            Self::Shared(SharedRow { name, x, id })
        } else {
            let id = id.into();
            Self::Plain(UndoRow { name, x, id })
        }
    }

    fn of(ty: &str, held: Value) -> Self {
        if ty == SharedRow::ENTITY_NAME_STATIC {
            Self::Shared(serde_json::from_value(held).unwrap())
        } else {
            Self::Plain(serde_json::from_value(held).unwrap())
        }
    }

    fn value(&self) -> Value {
        match self {
            Self::Plain(row) => value(row),
            Self::Shared(row) => value(row),
        }
    }

    fn set(&self, ctx: &CommandContext) {
        match self {
            Self::Plain(row) => ctx.emit_set(row).unwrap(),
            Self::Shared(row) => ctx.emit_set(row).unwrap(),
        }
    }

    fn del(&self, ctx: &CommandContext) {
        match self {
            Self::Plain(row) => ctx.emit_del(row).unwrap(),
            Self::Shared(row) => ctx.emit_del(row).unwrap(),
        }
    }
}

/// What the nodes that open the journal of the store read.
fn build() -> Build {
    let here = myko::item::item_origin(UndoRow::ENTITY_NAME_STATIC).unwrap();
    Build::opaque().reading(here.package, here.major)
}
const ROWS: u64 = 6;
/// The longest the list may take to show what is on the disk.
const LIMIT: Duration = Duration::from_secs(30);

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
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    const fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    const fn one_in(&mut self, odds: u64) -> bool {
        self.below(odds) == 0
    }

    fn of<'a, T>(&mut self, from: &'a [T]) -> Option<&'a T> {
        (!from.is_empty()).then(|| &from[usize::try_from(self.next()).unwrap() % from.len()])
    }
}

/// A row: its type, and its id.
type Key = (&'static str, String);

/// One change, as somebody who wrote it down has it.
#[derive(Clone, Debug)]
struct Written {
    key: Key,
    /// The row after it, whole. `None` for a removal.
    after: Option<Value>,
    tx: Option<String>,
    user: Option<&'static str>,
    undo: bool,
}

/// A transaction: its id and its user.
type Own = (String, &'static str);

/// What happened, in order. Everything it answers it reads off the list.
#[derive(Clone, Default)]
struct Diary {
    log: Vec<Written>,
    /// How long the log was when each transaction was first at its end.
    ended: BTreeMap<Own, usize>,
}

impl Diary {
    fn row(&self, key: &Key, before: usize) -> Option<Value> {
        let written = self.log[..before].iter().rev().find(|w| w.key == *key)?;
        written.after.clone()
    }

    fn now(&self, key: &Key) -> Option<Value> {
        self.row(key, self.log.len())
    }

    /// Writes down a change. One that changes nothing is one only when somebody
    /// else than the last writer of the row made it.
    fn write(&mut self, written: Written) {
        let last = self.log.iter().rev().find(|w| w.key == written.key);
        let same = last.map_or_else(
            || written.after.is_none(),
            |last| {
                last.after == written.after
                    && (written.after.is_none() || last.user == written.user)
            },
        );
        if !same {
            self.log.push(written);
        }
    }

    fn rows(&self) -> BTreeMap<Key, Value> {
        let keys: BTreeSet<_> = self.log.iter().map(|w| w.key.clone()).collect();
        keys.into_iter()
            .filter_map(|key| Some((key.clone(), self.now(&key)?)))
            .collect()
    }

    fn own_at(&self, at: usize) -> Option<Own> {
        Some((self.log[at].tx.clone()?, self.log[at].user?))
    }

    /// Whether the change `at` is a part of the transaction whose id it has.
    fn is_part(&self, at: usize) -> bool {
        self.own_at(at)
            .is_some_and(|own| self.ended.get(&own).is_none_or(|end| at < *end))
    }

    fn parts(&self, own: &Own) -> Vec<usize> {
        (0..self.log.len())
            .filter(|at| self.own_at(*at).as_ref() == Some(own) && self.is_part(*at))
            .collect()
    }

    fn known(&self) -> BTreeSet<Own> {
        (0..self.log.len())
            .filter_map(|at| self.own_at(at))
            .collect()
    }

    fn end(&mut self, own: Own) {
        if !self.parts(&own).is_empty() {
            self.ended.entry(own).or_insert(self.log.len());
        }
    }

    /// Each finished undo: what it undid, its id and its user.
    fn receipts(&self) -> impl Iterator<Item = (&str, Own)> {
        (0..self.log.len())
            .filter(|at| {
                self.log[*at].key.0 == TransactionUndo::ENTITY_NAME_STATIC
                    && self.log[*at].undo
                    && self.is_part(*at)
            })
            .map(|at| (self.log[at].key.1.as_str(), self.own_at(at).unwrap()))
            .filter(|(_, by)| self.ended.contains_key(by))
    }

    fn undone(&self, own: &Own) -> bool {
        self.receipts()
            .any(|(undone, by)| undone == own.0 && by.1 == own.1)
    }

    fn cancels(&self, at: usize) -> bool {
        let Some(own) = self.own_at(at) else {
            return false;
        };
        (self.is_part(at) && self.undone(&own))
            || ((self.is_part(at) || self.log[at].undo) && self.receipts().any(|(_, by)| by == own))
    }

    /// What `user` can undo, the newest first.
    fn list(&self, user: &str) -> Vec<String> {
        let mut found: Vec<(usize, String)> = self
            .ended
            .keys()
            .filter(|own| {
                own.1 == user
                    && !self.undone(own)
                    && !self.parts(own).iter().any(|at| self.log[*at].undo)
            })
            .map(|own| (self.parts(own)[0], own.0.clone()))
            .collect();
        found.sort_unstable();
        found.into_iter().rev().map(|(_, tx)| tx).collect()
    }

    fn plain(&self, own: &Own, any: bool) -> bool {
        let is_plain = |at: &usize| self.log[*at].key.0 == PlainRow::ENTITY_NAME_STATIC;
        let parts = self.parts(own);
        if any {
            parts.iter().any(is_plain)
        } else {
            parts.iter().all(is_plain)
        }
    }

    fn ends(&self, own: &Own) -> BTreeMap<Key, (usize, usize)> {
        let mut rows = BTreeMap::new();
        for at in self.parts(own) {
            rows.entry(self.log[at].key.clone()).or_insert((at, at)).1 = at;
        }
        rows
    }

    /// The rows of `own` that somebody is in the way of. The transactions
    /// `with` of the same user are undone before it.
    fn blocked(&self, own: &Own, with: &[String]) -> BTreeSet<Key> {
        self.ends(own)
            .into_iter()
            .filter(|(key, (first, last))| {
                (*first + 1..self.log.len()).any(|at| {
                    let part = self.is_part(at);
                    let by = self.own_at(at);
                    let is_own = self.log[at].user == Some(own.1);
                    let passed = is_own
                        && (at < *last
                            || (part && with.iter().any(|tx| *tx == by.as_ref().unwrap().0)));
                    let is_own_part = part && by.as_ref() == Some(own);
                    let is_other = self.log[at].key == *key && !is_own_part;
                    is_other && !passed && !self.cancels(at)
                })
            })
            .map(|(key, _)| key)
            .collect()
    }

    /// The rows an undo of `txs`, the newest first, changes, and each of them
    /// after it. `None` when it is refused.
    fn undo(&self, user: &'static str, txs: &[String]) -> Option<BTreeMap<Key, Option<Value>>> {
        let mut rows: BTreeMap<Key, Option<Value>> = BTreeMap::new();
        for (index, tx) in txs.iter().enumerate() {
            let own = (tx.clone(), user);
            let listed = self.list(user).contains(tx);
            if !listed || self.plain(&own, true) || !self.blocked(&own, &txs[..index]).is_empty() {
                return None;
            }
            for (key, (first, last)) in self.ends(&own) {
                let now = rows.get(&key).cloned().unwrap_or_else(|| self.now(&key));
                if now != self.log[last].after {
                    return None;
                }
                rows.insert(key.clone(), self.row(&key, first));
            }
        }
        Some(rows)
    }
}

/// What the server knows of the commands that run with one id.
struct Busy {
    commands: usize,
    /// The first user. When another one joins, the transaction has no end.
    actor: &'static str,
    joined: bool,
    wrote: bool,
}

/// A command that still runs.
struct Running {
    ctx: CommandContext,
    user: &'static str,
    tx: String,
}

struct Life {
    draws: Draws,
    diary: Diary,
    control: Arc<Control>,
    folder: PathBuf,
    store: Option<Arc<NodeStore>>,
    server: Option<MykoServer>,
    running: Vec<Running>,
    busy: BTreeMap<String, Busy>,
    /// The index file at an earlier moment.
    image: Option<Vec<u8>>,
    names: u64,
    /// How much of the diary is on the disk for certain.
    stored: usize,
    /// The transactions whose end is.
    stored_ends: BTreeSet<Own>,
    undos: u64,
    refused: u64,
    kills: u64,
    /// The second node, and how many of its entries the store took.
    other: Other,
    others: u64,
    /// How many of its entries change nothing here.
    left_out: usize,
}

fn options() -> StoreOptions {
    // A kill waits this long for a store that cannot close, which is most of
    // the time of a history. A long run on a fast disk sets less.
    let limit = std::env::var("MYKO_NODE_STORE_UNDO_FLUSH_LIMIT_MS");
    let limit = limit.map_or(2000, |limit| limit.parse().expect("milliseconds"));
    StoreOptions {
        max_pending: None,
        retry_delay: Duration::from_millis(1),
        // The index is on a real disk, and one flush of it can take long.
        flush_limit: Some(Duration::from_millis(limit)),
        stall_limit: None,
        raise_logged_every: None,
        gap: Duration::from_millis(20),
    }
}

/// Puts the arrays in `value` in one order. The list gives the rows of a
/// transaction in no order of its own.
fn sort(value: &mut Value) {
    match value {
        Value::Array(items) => {
            items.iter_mut().for_each(sort);
            items.sort_by_cached_key(Value::to_string);
        }
        Value::Object(fields) => {
            // Any few of the rows, and not the same few each time.
            fields.remove("affectedEntities");
            fields.iter_mut().for_each(|(_, field)| sort(field));
        }
        _ => {}
    }
}

impl Life {
    fn new(seed: u64) -> Self {
        let mut life = Self {
            draws: Draws(seed),
            diary: Diary::default(),
            control: Arc::default(),
            folder: common::folder(&format!("undo-random-{seed}")),
            store: None,
            server: None,
            running: Vec::new(),
            busy: BTreeMap::new(),
            image: None,
            names: 0,
            stored: 0,
            stored_ends: BTreeSet::new(),
            undos: 0,
            refused: 0,
            kills: 0,
            other: Other::new(build()),
            others: 0,
            left_out: 0,
        };
        life.open();
        life
    }

    fn open(&mut self) {
        // Between two runs the node of the store lets the second node write
        // under each root that it has by now.
        let records = self.control.swap_journal();
        let records = if records.chains().unwrap().is_empty() {
            records
        } else {
            self.other.meet(&self.folder, records, build())
        };
        self.control.put_journal(records);
        let store = held::open_again(&self.control, &self.folder, options());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        self.store = Some(store);
        self.server = Some(server);
        self.check();
    }

    fn ctx(&self) -> Arc<MykoServerContext> {
        Arc::new(self.server.as_ref().unwrap().ctx())
    }

    fn store(&self) -> &NodeStore {
        self.store.as_ref().unwrap()
    }

    fn history(&self) -> Arc<dyn HistoryReplayProvider> {
        Arc::clone(self.ctx().history_replay().unwrap())
    }

    fn command(&mut self, user: &'static str) -> (CommandContext, String) {
        self.names += 1;
        let tx = format!("tx-{}", self.names);
        (self.command_in(user, &tx), tx)
    }

    fn command_in(&self, user: &str, tx: &str) -> CommandContext {
        let server = self.ctx();
        let request = RequestContext::from_client(tx.into(), "socket".into(), server.host_id)
            .with_auth(Some(session(user)));
        CommandContext::new("Edit".into(), Arc::new(request), server)
    }

    fn flush(&mut self) {
        // The limit counts from the last commit, so after a fault it is over
        // before the disk is tried again.
        let deadline = Instant::now() + LIMIT;
        while let Err(error) = self.store().flush() {
            assert!(Instant::now() < deadline, "{error}");
            std::thread::sleep(Duration::from_millis(1));
        }
        self.stored = self.diary.log.len();
        self.stored_ends = self.diary.ended.keys().cloned().collect();
    }

    /// One to three changes by a command that runs on.
    fn edit(&mut self, index: usize) {
        for _ in 0..=self.draws.below(3) {
            let id = format!("r{}", self.draws.below(ROWS));
            let running = &self.running[index];
            let (key, after) = if self.draws.one_in(20) {
                let row = PlainRow {
                    id: id.as_str().into(),
                    name: format!("p{}", self.draws.below(3)),
                };
                running.ctx.emit_set(&row).unwrap();
                ((PlainRow::ENTITY_NAME_STATIC, id), Some(value(&row)))
            } else {
                let key = (kind(&id), id.clone());
                let held = self.diary.now(&key);
                if let Some(held) = held.filter(|_| self.draws.one_in(4)) {
                    Made::of(key.0, held).del(&running.ctx);
                    (key, None)
                } else {
                    let name = format!("n{}", self.draws.below(3));
                    let x = Some(self.draws.below(3).cast_signed()).filter(|x| *x != 0);
                    let row = Made::new(key.0, &id, name, x);
                    row.set(&running.ctx);
                    (key, Some(row.value()))
                }
            };
            self.busy.get_mut(&running.tx).unwrap().wrote = true;
            self.diary.write(Written {
                key,
                after,
                tx: Some(running.tx.clone()),
                user: Some(running.user),
                undo: false,
            });
        }
    }

    /// A write by no command. It has no user, and nobody can undo it.
    fn unattended(&mut self) {
        let id = format!("r{}", self.draws.below(ROWS));
        let key = (kind(&id), id.clone());
        let row = Made::new(key.0, &id, format!("n{}", self.draws.below(3)), None);
        match &row {
            Made::Plain(row) => self.ctx().set(row).unwrap(),
            Made::Shared(row) => self.ctx().set(row).unwrap(),
        }
        self.diary.write(Written {
            key,
            after: Some(row.value()),
            tx: None,
            user: None,
            undo: false,
        });
    }

    /// The second node gives a row another name, and the store takes the
    /// entry. It is a change of nobody here, as one by no command is.
    ///
    /// The server has loaded its rows and does not see the change, so the
    /// store starts again after it.
    fn foreign(&mut self) {
        while !self.running.is_empty() {
            self.end(0);
        }
        self.flush();
        let id = format!("r{}", self.draws.below(ROWS));
        let key = (kind(&id), id.clone());
        let Some(mut after) = self.diary.now(&key) else {
            return;
        };
        let records = self.control.records();
        let ordered = other::in_order(&records);
        // A root that is younger than the last start has no grant yet.
        let root = other::root_of(&records, &ordered, key.0, &id).unwrap();
        if !self.other.writes(&root) {
            return;
        }
        self.other.hear(&records);
        let seen = other::current(&ordered, key.0, &id, "name");
        assert!(seen.is_some(), "{key:?} has a name");
        self.names += 1;
        let name = format!("f{}", self.names);
        let here = myko::item::item_origin(key.0).unwrap();
        let ty = TypeName::new(here.package, key.0, here.major);
        let quoted = format!("\"{name}\"");
        let entry = self.other.write(root, &ty, &id, &[("name", &quoted, seen)]);
        let verdicts = self.store().receive(vec![entry]).unwrap();
        assert!(matches!(verdicts[..], [Verdict::Accepted]), "{verdicts:?}");
        if key.0 == SharedRow::ENTITY_NAME_STATIC {
            after["name"] = Value::String(name);
            self.diary.write(Written {
                key,
                after: Some(after),
                tx: None,
                user: None,
                undo: false,
            });
            self.others += 1;
        } else {
            // A local row has nothing from outside.
            self.left_out += 1;
        }
        self.flush();
        self.let_go(true);
        self.stored = self.diary.log.len();
        self.open();
    }

    fn end(&mut self, index: usize) {
        let done = self.running.swap_remove(index);
        drop(done.ctx);
        let busy = self.busy.get_mut(&done.tx).unwrap();
        busy.commands -= 1;
        if busy.commands == 0 {
            let busy = self.busy.remove(&done.tx).unwrap();
            if busy.wrote && !busy.joined {
                self.diary.end((done.tx, busy.actor));
            }
        }
    }

    fn undo(&mut self) {
        let user = *self.draws.of(&USERS).unwrap();
        let busy = self.busy.values().any(|busy| busy.actor == user);
        let list = self.diary.list(user);
        let runs = |tx: &String| self.busy.contains_key(tx);
        let kind = self.draws.below(6);
        let known: Vec<String> = self.diary.known().into_iter().map(|(tx, _)| tx).collect();
        let plain = |tx: &String| self.diary.plain(&(tx.clone(), user), false);
        let chosen: Vec<String> = match kind {
            // The newest one that has a row which can be undone.
            0 => {
                let newest = list.iter().find(|tx| !plain(tx));
                newest.into_iter().cloned().collect()
            }
            // The newest ones together.
            1 => {
                let count = 1 + usize::try_from(self.draws.below(3)).unwrap();
                list.iter()
                    .filter(|tx| !plain(tx))
                    .take(count)
                    .cloned()
                    .collect()
            }
            // Any one, also of somebody else, and also one that was undone.
            2 => self.draws.of(&known).cloned().into_iter().collect(),
            // One that nothing is in the way of, when there is one.
            _ => {
                let free: Vec<_> = list
                    .iter()
                    .filter(|tx| self.diary.undo(user, std::slice::from_ref(tx)).is_some())
                    .cloned()
                    .collect();
                self.draws.of(&free).cloned().into_iter().collect()
            }
        };
        if chosen.is_empty() {
            return;
        }
        let expected = (!chosen.iter().any(runs) && (kind > 1 || !busy))
            .then(|| self.diary.undo(user, &chosen))
            .flatten();
        let (ctx, tx) = self.command(user);
        let done = match kind {
            0 => UndoLastTransaction {}.execute(ctx).map(|done| {
                assert_eq!(*done.unwrap().transaction_id, *chosen[0]);
            }),
            1 => UndoTransactions {
                transaction_ids: chosen.iter().map(|tx| Arc::from(&**tx)).collect(),
            }
            .execute(ctx)
            .map(drop),
            _ => UndoTransaction {
                transaction_id: chosen[0].clone(),
            }
            .execute(ctx)
            .map(drop),
        };
        assert_eq!(
            done.is_ok(),
            expected.is_some(),
            "{user} undoes {chosen:?} in {tx}: {done:?}"
        );
        // An undo flushes before it decides.
        self.flush();
        let Some(rows) = expected else {
            self.refused += 1;
            return;
        };
        self.undos += 1;
        self.write_undo(user, tx, &chosen, rows);
    }

    /// Writes down an undo that the disk has.
    fn write_undo(
        &mut self,
        user: &'static str,
        tx: String,
        chosen: &[String],
        rows: BTreeMap<Key, Option<Value>>,
    ) {
        let written = |key, after| Written {
            key,
            after,
            tx: Some(tx.clone()),
            user: Some(user),
            undo: true,
        };
        for (key, after) in rows {
            self.diary.write(written(key, after));
        }
        for undone in chosen {
            let receipt = self
                .ctx()
                .entity_snapshot::<TransactionUndo>(&(&**undone).into());
            let key = (TransactionUndo::ENTITY_NAME_STATIC, undone.clone());
            self.diary
                .write(written(key, Some(value(&*receipt.unwrap()))));
        }
        self.diary.end((tx.clone(), user));
        // The answer comes after the commit that holds all of it.
        self.stored = self.diary.log.len();
        self.stored_ends.insert((tx, user));
    }

    /// The disk takes nothing in for a while. Undo refuses, and what was
    /// accepted is stored later.
    fn fault(&mut self) {
        self.flush();
        self.control.set(|disk| disk.fail = true);
        if self.running.is_empty() {
            self.begin();
        }
        self.edit(0);
        let user = USERS[0];
        let newest = self.diary.list(user).first().cloned();
        let undone = newest.and_then(|tx| {
            // An undo flushes before it decides, so it refuses when something
            // waits. When nothing does, it is made, and only its own commit
            // fails. It then says so and is stored later, as any write is.
            let waits = self.diary.log.len() > self.stored;
            let free = !waits && !self.busy.contains_key(&tx);
            let rows = free
                .then(|| self.diary.undo(user, std::slice::from_ref(&tx)))
                .flatten();
            let (ctx, by) = self.command(user);
            let transaction_id = tx.clone();
            let done = UndoTransaction { transaction_id }.execute(ctx);
            assert!(done.is_err(), "an undo did not wait for the disk");
            Some((by, tx, rows?))
        });
        self.control.set(|disk| disk.fail = false);
        self.flush();
        if let Some((by, tx, rows)) = undone {
            self.write_undo(user, by, &[tx], rows);
        }
    }

    fn begin(&mut self) {
        let user = *self.draws.of(&USERS).unwrap();
        // Some take an id that is taken. The command may still run, and the
        // id may be somebody else's, or that of an undo.
        let old: Vec<String> = self.diary.known().into_iter().map(|(tx, _)| tx).collect();
        let (ctx, tx) = match self
            .draws
            .of(&old)
            .cloned()
            .filter(|_| self.draws.one_in(4))
        {
            Some(tx) => (self.command_in(user, &tx), tx),
            None => self.command(user),
        };
        let busy = self.busy.entry(tx.clone()).or_insert(Busy {
            commands: 0,
            actor: user,
            joined: false,
            wrote: false,
        });
        busy.commands += 1;
        busy.joined |= busy.actor != user;
        self.running.push(Running { ctx, user, tx });
    }

    fn index_file(&self) -> PathBuf {
        self.folder.join("history.redb")
    }

    fn let_go(&mut self, close: bool) {
        self.running.clear();
        self.busy.clear();
        self.server = None;
        let store = self.store.take().unwrap();
        // The last write may have changed nothing, and the store may have
        // stored those before it by itself. Then there was nothing left for
        // the disk to refuse.
        let closed = store.close();
        assert!(closed.is_ok() || !close, "{closed:?}");
        if closed.is_ok() {
            let stored = self.diary.log.len() + self.left_out;
            assert_eq!(self.control.ids().len(), stored);
        }
        drop(store);
    }

    fn restart(&mut self) {
        while !self.running.is_empty() {
            self.end(0);
        }
        self.check();
        let before = self.settled_lists();
        self.let_go(true);
        self.stored = self.diary.log.len();
        if self.draws.one_in(3) {
            self.damage();
        }
        self.open();
        let after = self.settled_lists();
        for ((user, before), after) in USERS.iter().zip(before).zip(after) {
            assert_eq!(after, before, "the list of {user} after a restart");
        }
    }

    /// The live list of each user, whole: also who is in the way of what.
    /// Somebody has to watch a list, or it is dropped and read again.
    fn settled_lists(&self) -> Vec<Value> {
        let history = self.history();
        let list = |user: &&str| {
            let cell = history.undo_list_source(&UserId::from(*user)).unwrap();
            let deadline = Instant::now() + LIMIT;
            while cell.get().page.is_none() {
                assert!(Instant::now() < deadline, "no list for {user} came");
                std::thread::sleep(Duration::from_micros(200));
            }
            let mut page = value(&cell.get().page);
            let entries = page.get_mut("entries").and_then(Value::as_array_mut);
            entries.into_iter().flatten().for_each(sort);
            page
        };
        USERS.iter().map(list).collect()
    }

    /// Damages the index file somewhere, or cuts it off.
    fn damage(&mut self) {
        let mut bytes = std::fs::read(self.index_file()).unwrap();
        let mut at = || usize::try_from(self.draws.next()).unwrap() % bytes.len();
        let (first, second, cuts) = (at(), at(), at() % 3 == 0);
        if cuts {
            bytes.truncate(first);
        } else {
            bytes[first] ^= 1 << (second % 8);
            bytes[second] ^= 0x55;
        }
        std::fs::write(self.index_file(), bytes).unwrap();
    }

    fn kill(&mut self) {
        self.kills += 1;
        if self.draws.one_in(2) {
            self.flush();
            self.image = Some(std::fs::read(self.index_file()).unwrap());
        }
        if self.draws.one_in(2) {
            if self.running.is_empty() {
                self.begin();
            }
            self.edit(0);
            if self.draws.one_in(2) {
                self.end(0);
            }
        }
        self.control.set(|disk| disk.fail = true);
        // One write that the disk never takes, so the store cannot close.
        self.begin();
        let last = self.running.len() - 1;
        self.edit(last);
        self.let_go(false);
        self.control.set(|disk| disk.fail = false);

        let file = self.index_file();
        match (self.draws.below(8), &self.image) {
            (0, _) | (_, None) => std::fs::remove_file(&file).unwrap(),
            (1, _) => std::fs::write(&file, b"not an index").unwrap(),
            (2 | 3, _) => self.damage(),
            (_, Some(image)) => std::fs::write(&file, image).unwrap(),
        }
        self.forget();
        self.open();
    }

    /// Takes out of the diary what never reached the disk.
    fn forget(&mut self) {
        // In the order in which the store has them, whatever chain they
        // are in.
        let journal = self.control.records();
        let mut changes: Vec<(String, String, String)> = Vec::new();
        let mut ends: BTreeMap<(String, String), usize> = BTreeMap::new();
        let own = NodeId::of_first_key(&common::key_of(&self.folder).public());
        let shared: Arc<str> = SharedRow::ENTITY_NAME_STATIC.into();
        for (at, record) in other::in_order(&journal).iter().enumerate() {
            let Delivery::Full(entry) = record.delivery() else {
                panic!("a whole entry");
            };
            match entry.open().unwrap() {
                Opened::Content(Content::Change(change)) => {
                    if let Subject::Entity(id) = &change.subject
                        && &*change.ty.package != myko_entry::CONTROL
                        && (change.writer == own || change.ty.name == shared)
                    {
                        let user = change
                            .origin
                            .as_ref()
                            .and_then(|o| Some(o.operation.as_ref()?.user.as_ref()?.to_string()));
                        let tx = change.origin.map(|o| o.transaction.to_string());
                        changes.push((
                            id.to_string(),
                            tx.unwrap_or_default(),
                            user.unwrap_or_default(),
                        ));
                    }
                }
                Opened::Content(Content::FinishedTransactions(finished)) => {
                    for finish in finished.transactions() {
                        let (tx, user) = (finish.transaction.to_string(), finish.user.to_string());
                        assert!(changes.iter().any(|(_, t, u)| *t == tx && *u == user));
                        // The server says it once.
                        let was = ends.insert((tx.clone(), user.clone()), changes.len());
                        assert!(
                            was.is_none(),
                            "{tx} {user} {was:?} {} at {at}",
                            changes.len(),
                        );
                    }
                }
                _ => {}
            }
        }
        assert!(changes.len() >= self.stored, "a flushed write is gone");
        assert!(changes.len() <= self.diary.log.len());
        self.diary.log.truncate(changes.len());
        for (written, (id, tx, user)) in self.diary.log.iter().zip(&changes) {
            assert!(written.undo || written.key.1 == *id);
            assert!(written.tx.as_ref().is_none_or(|held| held == tx));
            assert_eq!(written.user.unwrap_or_default(), user);
        }
        let stored = |own: &Own| ends.get(&(own.0.clone(), own.1.to_owned())).copied();
        for own in &self.stored_ends {
            assert!(
                stored(own).is_some(),
                "the end of {own:?} was flushed and is gone"
            );
        }
        self.diary.ended.retain(|own, end| {
            stored(own).is_some_and(|stored| {
                *end = stored;
                true
            })
        });
        self.stored = self.diary.log.len();
    }

    /// Everything the store answers is what the diary says.
    fn check(&mut self) {
        self.flush();
        let ctx = self.ctx();
        let history = self.history();
        let rows = self.diary.rows();
        for (key, row) in &rows {
            assert_eq!(live(&ctx, key).as_ref(), Some(row), "{key:?}");
        }
        for id in 0..ROWS {
            let id = format!("r{id}");
            let key = (kind(&id), id);
            assert_eq!(live(&ctx, &key), rows.get(&key).cloned());
        }
        for user in USERS {
            self.check_list(user, &history);
        }
        let known = self.diary.known();
        for own in &known {
            self.check_transaction(own, &history);
            // The id alone names it only when one user has it.
            let users = known.iter().filter(|(tx, _)| *tx == own.0).count();
            assert_eq!(history.transaction_history(&own.0).is_ok(), users == 1);
        }
        assert!(!history.transaction_exists("nobody").unwrap());
        assert!(history.transaction_history("nobody").is_err());
        let keys: BTreeSet<Key> = self.diary.log.iter().map(|w| w.key.clone()).collect();
        for key in &keys {
            self.check_row(key, &history);
        }
    }

    fn check_list(&self, user: &str, history: &Arc<dyn HistoryReplayProvider>) {
        let expected = self.diary.list(user);
        let id = UserId::from(user);
        let mut paged = Vec::new();
        let mut before = None;
        loop {
            let page = history.user_transaction_page(&id, before, 2).unwrap();
            let Some(last) = page.last() else {
                break;
            };
            before = Some(last.first_id);
            paged.extend(
                page.into_iter()
                    .map(|found| found.transaction_id.to_string()),
            );
        }
        assert_eq!(paged, expected, "the pages of {user}");
        let newest = history.latest_user_transaction(&id).unwrap();
        assert_eq!(newest.as_deref(), expected.first().map(String::as_str));

        let expected: Vec<_> = expected
            .into_iter()
            .filter(|tx| {
                let own = USERS.iter().find(|held| **held == user).unwrap();
                !self.diary.plain(&(tx.clone(), own), false)
            })
            .collect();
        let cell = history.undo_list_source(&id).unwrap();
        let deadline = Instant::now() + LIMIT;
        loop {
            let shown = cell.get();
            let ids: Option<Vec<String>> = shown.page.as_ref().map(|page| {
                page.entries
                    .iter()
                    .map(|entry| entry.transaction_id.to_string())
                    .collect()
            });
            if ids.as_ref() == Some(&expected) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the list of {user} is {ids:?} {:?}, not {expected:?}",
                shown.error
            );
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    fn check_transaction(&self, own: &Own, history: &Arc<dyn HistoryReplayProvider>) {
        let tx = &own.0;
        assert!(history.transaction_exists(tx).unwrap());
        let found = history
            .user_transaction_history(&UserId::from(own.1), tx, &[])
            .unwrap();
        assert_eq!(found.complete, self.diary.ended.contains_key(own), "{tx}");
        assert_eq!(found.already_undone, self.diary.undone(own), "{tx}");
        assert!(!found.predates_undo_boundary);
        let parts = self.diary.parts(own);
        assert_eq!(found.records.len(), parts.len(), "{tx}");
        for (record, at) in found.records.iter().zip(&parts) {
            let made = record.provenance.as_ref().unwrap();
            assert_eq!(made.actor_user_id.as_ref().map(AsRef::as_ref), Some(own.1));
            assert_eq!(made.undo_of_tx.is_some(), self.diary.log[*at].undo);
        }
        let blocked = self.diary.blocked(own, &[]);
        let ends = self.diary.ends(own);
        assert_eq!(found.changes.len(), ends.len());
        for change in found.changes {
            let (key, (first, last)) = ends
                .iter()
                .find(|((ty, id), _)| **ty == *change.key.item_type && **id == *change.key.item_id)
                .unwrap();
            let before = change
                .before
                .filter(|event| event.change_type == MEventType::SET)
                .map(|event| event.item);
            assert_eq!(before, self.diary.row(key, *first), "{tx} {key:?} before");
            let after = (change.last.change_type == MEventType::SET).then_some(change.last.item);
            assert_eq!(after, self.diary.log[*last].after, "{tx} {key:?} last");
            assert_eq!(change.has_conflict, blocked.contains(key), "{tx} {key:?}");
        }
    }

    fn check_row(&self, key: &Key, history: &Arc<dyn HistoryReplayProvider>) {
        let changes: Vec<usize> = (0..self.diary.log.len())
            .rev()
            .filter(|at| self.diary.log[*at].key == *key)
            .collect();
        let id = HistoryEntityKey::new(key.0, &*key.1);
        let window = |offset, limit| QueryWindow { offset, limit };
        let page = history.entity_history_page(&id, &window(0, 100)).unwrap();
        assert_eq!(page.total_count, changes.len(), "{key:?}");
        let part = history.entity_history_page(&id, &window(1, 2)).unwrap();
        assert_eq!(part.total_count, changes.len());
        assert_eq!(
            part.events.iter().map(|event| event.id).collect::<Vec<_>>(),
            page.events
                .iter()
                .skip(1)
                .take(2)
                .map(|event| event.id)
                .collect::<Vec<_>>()
        );
        for (event, at) in page.events.iter().zip(&changes) {
            let written = &self.diary.log[*at];
            let removed = event.event.change_type == MEventType::DEL;
            assert_eq!(removed, written.after.is_none(), "{key:?}");
            // A removal carries the row that it removed.
            let row = written.after.clone().or_else(|| self.diary.row(key, *at));
            assert_eq!(Some(&event.event.item), row.as_ref(), "{key:?}");
            let same = history.entity_event_at(&id, event.id).unwrap().unwrap();
            assert_eq!(same.item, event.event.item);
        }
        if let Some(oldest) = page.events.last() {
            assert!(
                history
                    .entity_event_at(&id, oldest.id - 1)
                    .unwrap()
                    .is_none()
            );
        }
    }

    /// The rows as they were at a time are the rows of then, also later.
    fn past(&mut self) -> (String, BTreeMap<Key, Value>) {
        self.flush();
        std::thread::sleep(Duration::from_millis(2));
        let now = chrono::Utc::now().to_rfc3339();
        std::thread::sleep(Duration::from_millis(2));
        (now, self.diary.rows())
    }

    fn check_past(&self, (at, rows): &(String, BTreeMap<Key, Value>)) {
        let registry = self
            .history()
            .replay_to_store(at, &HandlerRegistry::new())
            .unwrap();
        let types = [
            UndoRow::ENTITY_NAME_STATIC,
            PlainRow::ENTITY_NAME_STATIC,
            SharedRow::ENTITY_NAME_STATIC,
        ];
        for ty in types {
            let found: BTreeMap<Key, Value> = (0..ROWS)
                .filter_map(|id| {
                    let id = format!("r{id}");
                    let row = registry.get(ty)?.get_value(&Arc::from(&*id))?;
                    Some(((ty, id), row.to_value()))
                })
                .collect();
            let wanted: BTreeMap<Key, Value> = rows
                .iter()
                .filter(|(key, _)| key.0 == ty)
                .map(|(key, row)| (key.clone(), row.clone()))
                .collect();
            assert_eq!(found, wanted, "the rows at {at}");
        }
    }

    fn play(&mut self) {
        let mut past = None;
        for _ in 0..20 + self.draws.below(30) {
            match self.draws.below(47) {
                44..=46 => self.foreign(),
                0 => self.fault(),
                1 => self.restart(),
                2 => self.kill(),
                3..=4 => self.unattended(),
                5 => self.check(),
                6 if past.is_none() => past = Some(self.past()),
                7..=17 => self.undo(),
                18..=24 => self.begin(),
                25..=36 if !self.running.is_empty() => {
                    let index = usize::try_from(self.draws.next()).unwrap() % self.running.len();
                    self.edit(index);
                    self.end(index);
                }
                _ if !self.running.is_empty() => {
                    let index = usize::try_from(self.draws.next()).unwrap() % self.running.len();
                    self.edit(index);
                }
                _ => self.begin(),
            }
        }
        self.check();
        self.restart();
        if let Some(past) = past {
            self.check_past(&past);
        }
        self.let_go(true);
        std::fs::remove_dir_all(&self.folder).unwrap();
    }
}

fn value(row: &impl serde::Serialize) -> Value {
    serde_json::to_value(row).unwrap()
}

fn live(ctx: &MykoServerContext, (ty, id): &Key) -> Option<Value> {
    let row = ctx.registry.get(ty)?.get_value(&Arc::from(&**id))?;
    Some(row.to_value())
}

#[test]
fn random_histories_are_what_a_plain_list_says() {
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |text| text.parse().expect("a number"))
    };
    let count = number("MYKO_NODE_STORE_UNDO_HISTORIES", 60);
    let first = number("MYKO_NODE_STORE_UNDO_SEED", 1);
    let (mut undos, mut refused, mut kills, mut others) = (0, 0, 0, 0);
    for seed in first..first + count {
        let mut life = Life::new(seed);
        let played = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| life.play()));
        if let Err(failure) = played {
            println!("seed {seed} failed");
            std::panic::resume_unwind(failure);
        }
        undos += life.undos;
        refused += life.refused;
        kills += life.kills;
        others += life.others;
    }
    println!(
        "{count} histories: {undos} undone, {refused} refused, {kills} kills, {others} entries \
         of another node"
    );
    assert!(count < 60 || (undos > 0 && refused > 0 && kills > 0 && others > 0));
}
