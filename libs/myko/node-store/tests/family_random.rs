//! Random histories of parents and children in two packages, checked against a
//! model of what a start and a write may remove.
//!
//! A history is a chain of starts of this build. Between them, other builds of
//! the same application write to the store: they add, change and remove rows
//! with no regard for relations, write rows this build cannot decode, leave
//! rows of a type under another package's name, and raise a package's level to
//! this build's or beyond. The model knows only the rule: a row that exists is
//! not absent, loaded or not.
//!
//! `MYKO_NODE_STORE_FAMILY_HISTORIES` sets how many run, and
//! `MYKO_NODE_STORE_FAMILY_SEED` the first seed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::cast_possible_truncation,
    clippy::as_conversions
)]

mod common;
mod family;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use common::{
    faults::Draws,
    held::{Control, open_again},
    raise,
};
use family::{FamBadge, FamLeaf, FamOwner, FamStatus, FamTwig};
use myko::{
    entities::{client::Client, server::Server},
    item::{AnyItem, item_origin},
    relationship::ensure_for_id,
};
use myko_entry::{
    Authority, CONTROL, Edit, FieldEdit, FieldEdits, FoundPrincipal, Keypair, Member, Millis,
    NodeList, Payload, Roles, Root, Seen, Sequence, Signs, Subject, TypeName, WallTime,
};
use myko_journal::{Journal as _, MemoryJournal};
use myko_node::{Build, Clock, Draft, Entropy, Env, Identity, LevelReading, Node, Shown};
use myko_node_store::{StoreOptions, Upgrade};
use myko_server::MykoServer;
use serde_json::{Value, json};

/// A debug build takes a second for each, and a release build a hundredth.
const HISTORIES: u64 = if cfg!(debug_assertions) { 40 } else { 300 };

const SEED: [u8; 32] = [5; 32];
/// A package that has rows named like a type of this build.
const MOVED: &str = "moved-package";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ty {
    Server,
    Client,
    Leaf,
    Twig,
    Badge,
    Owner,
    Status,
}

const TYPES: [Ty; 7] = [
    Ty::Server,
    Ty::Client,
    Ty::Leaf,
    Ty::Twig,
    Ty::Badge,
    Ty::Owner,
    Ty::Status,
];

impl Ty {
    const fn name(self) -> &'static str {
        match self {
            Self::Server => "Server",
            Self::Client => "Client",
            Self::Leaf => "FamLeaf",
            Self::Twig => "FamTwig",
            Self::Badge => "FamBadge",
            Self::Owner => "FamOwner",
            Self::Status => "FamStatus",
        }
    }

    fn package(self) -> &'static str {
        item_origin(self.name()).unwrap().package
    }

    /// The type it belongs to, and the field that names the parent.
    const fn parent(self) -> Option<(Self, &'static str)> {
        match self {
            Self::Client | Self::Leaf | Self::Owner => Some((Self::Server, "serverId")),
            Self::Twig => Some((Self::Leaf, "leafId")),
            Self::Badge => Some((Self::Client, "clientId")),
            Self::Server | Self::Status => None,
        }
    }
}

type Key = (Ty, String);

/// One row, as the store must hold it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    /// The parent, or what a status is ensured for.
    up: String,
    owned: Vec<String>,
    /// Owned rows deleted since the start. A server takes them out of the list
    /// it shows, and does not write that.
    trimmed: BTreeSet<String>,
    label: String,
    /// This build cannot decode it.
    broken: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// The major before this build's. No reader is given, so it is held.
    Before,
    Here,
    After,
}

#[derive(Clone)]
struct Model {
    rows: BTreeMap<Key, Row>,
    /// Rows of another package under the same type names.
    moved: BTreeSet<Key>,
    levels: BTreeMap<&'static str, Level>,
}

/// What the histories met, so a run that shows nothing is seen.
#[derive(Default, Debug)]
struct Met {
    starts: u64,
    held_starts: u64,
    /// Children a start kept because of a parent that was not loaded, by why.
    kept_for_held: u64,
    kept_for_broken: u64,
    kept_for_moved: u64,
    kept_unlisted: u64,
    orphans_removed: u64,
    deletes_cascaded: u64,
    refused: u64,
    ensured: u64,
    ensured_kept_back: u64,
}

impl Model {
    fn takes(&self, ty: Ty) -> bool {
        self.levels.get(ty.package()) == Some(&Level::Here)
    }

    fn loaded(&self, key: &Key) -> bool {
        self.takes(key.0) && self.rows.get(key).is_some_and(|row| !row.broken)
    }

    fn all_loaded(&self, ty: Ty) -> Vec<(Key, Row)> {
        self.rows
            .iter()
            .filter(|(key, _)| key.0 == ty && self.loaded(key))
            .map(|(key, row)| (key.clone(), row.clone()))
            .collect()
    }

    fn exists(&self, key: &Key) -> bool {
        self.rows.contains_key(key) || self.moved.contains(key)
    }

    /// Removes a row, and every loaded row that goes with it.
    fn delete(&mut self, key: &Key) -> u64 {
        let Some(row) = self.rows.remove(key) else {
            return 0;
        };
        let mut gone = 1;
        for ty in TYPES {
            let follows = ty.parent().is_some_and(|(parent, _)| parent == key.0)
                || (ty == Ty::Status && key.0 == Ty::Server);
            if follows {
                for (child, held) in self.all_loaded(ty) {
                    if held.up == key.1 {
                        gone += self.delete(&child);
                    }
                }
            }
        }
        if key.0 == Ty::Owner {
            for id in row.owned {
                if row.trimmed.contains(&id) {
                    continue;
                }
                let client = (Ty::Client, id);
                if self.loaded(&client) {
                    gone += self.delete(&client);
                }
            }
        }
        if key.0 == Ty::Client {
            for (owner, _) in self.all_loaded(Ty::Owner) {
                self.rows
                    .get_mut(&owner)
                    .unwrap()
                    .trimmed
                    .insert(key.1.clone());
            }
        }
        gone
    }

    /// Ensures a status for each server, or for the one just written.
    fn ensure(&mut self, only: Option<&str>, met: &mut Met) {
        if !self.takes(Ty::Status) {
            return;
        }
        for ((_, server), _) in self.all_loaded(Ty::Server) {
            if only.is_some_and(|only| only != server) {
                continue;
            }
            let id = ensure_for_id(Ty::Status.name(), &[server.as_str().into()]).to_string();
            let key = (Ty::Status, id);
            if self.exists(&key) {
                met.ensured_kept_back += u64::from(!self.loaded(&key));
                continue;
            }
            met.ensured += 1;
            self.rows.insert(
                key,
                Row {
                    up: server,
                    owned: Vec::new(),
                    trimmed: BTreeSet::new(),
                    label: String::new(),
                    broken: false,
                },
            );
        }
    }

    /// What a start may do: remove the true orphans, and ensure.
    fn start(&mut self, met: &mut Met) {
        met.starts += 1;
        for row in self.rows.values_mut() {
            row.trimmed.clear();
        }
        // A package at an older major with no row to bring over is raised.
        for (package, level) in &mut self.levels {
            let empty = !self.rows.keys().any(|key| key.0.package() == *package);
            if *level == Level::Before && empty {
                *level = Level::Here;
            }
        }
        met.held_starts += u64::from(self.levels.values().any(|level| *level != Level::Here));
        for ty in TYPES {
            let Some((parent, _)) = ty.parent() else {
                continue;
            };
            for (child, row) in self.all_loaded(ty) {
                let up = (parent, row.up);
                if !self.exists(&up) {
                    met.orphans_removed += self.delete(&child);
                } else if !self.takes(parent) {
                    met.kept_for_held += 1;
                } else if self.rows.get(&up).is_some_and(|row| row.broken) {
                    met.kept_for_broken += 1;
                } else if !self.rows.contains_key(&up) {
                    met.kept_for_moved += 1;
                }
            }
        }
        let owners: Vec<_> = self
            .rows
            .iter()
            .filter(|(key, _)| key.0 == Ty::Owner)
            .collect();
        let listed: BTreeSet<_> = owners
            .iter()
            .flat_map(|(_, row)| row.owned.iter().cloned())
            .collect();
        let every_owner_loaded = owners.iter().all(|(key, _)| self.loaded(key))
            && !self.moved.iter().any(|(ty, _)| *ty == Ty::Owner);
        for (client, _) in self.all_loaded(Ty::Client) {
            if listed.contains(&client.1) {
                continue;
            }
            if every_owner_loaded {
                met.orphans_removed += self.delete(&client);
            } else {
                met.kept_unlisted += 1;
            }
        }
        self.ensure(None, met);
    }
}

struct Seeded {
    next: u64,
}

static DRAWN: AtomicU64 = AtomicU64::new(1);

impl Clock for Seeded {
    fn now(&self) -> WallTime {
        WallTime(1)
    }
}

impl Entropy for Seeded {
    fn fill(&mut self, bytes: &mut [u8]) {
        self.next += 1;
        // No two nodes of a run draw the same bytes.
        let drawn = DRAWN.fetch_add(1, Ordering::SeqCst).to_le_bytes();
        for (byte, drawn) in bytes.iter_mut().zip(drawn.iter().cycle()) {
            *byte = *drawn;
        }
    }
}

type Other = Node<MemoryJournal, Keypair>;

/// The store's node as another build of the application opens it.
fn other(records: MemoryJournal, build: Build) -> Other {
    let env = Env {
        clock: Box::new(Seeded { next: 0 }),
        entropy: Box::new(Seeded { next: 0 }),
    };
    Node::open(
        Identity::first(Keypair::from_seed(&SEED)),
        records,
        build,
        env,
    )
    .unwrap()
}

fn root_of(node: &Other) -> Root {
    let chains = node.journal().chains().unwrap();
    chains
        .iter()
        .find_map(|chain| {
            let first = node.journal().at(chain, Sequence::FIRST).unwrap();
            first.first()?.header().founds()
        })
        .unwrap()
}

fn major(package: &str, level: Level) -> u32 {
    let here = TYPES
        .iter()
        .map(|ty| item_origin(ty.name()).unwrap())
        .find(|origin| origin.package == package)
        .unwrap()
        .major;
    match level {
        Level::Before => here - 1,
        Level::Here => here,
        Level::After => here + 1,
    }
}

fn json_of(key: &Key, row: &Row) -> Value {
    let mut value = json!({ "id": key.1, "label": row.label });
    let object = value.as_object_mut().unwrap();
    match key.0 {
        Ty::Server => {
            object.remove("label");
            object.insert("version".into(), json!("1"));
            object.insert("address".into(), json!(row.label));
            object.insert("port".into(), json!(1));
            object.insert("startedAt".into(), json!("t"));
        }
        Ty::Client => {
            object.remove("label");
            object.insert("address".into(), json!(row.label));
            object.insert("windback".into(), Value::Null);
        }
        _ => {}
    }
    if let Some((_, field)) = key.0.parent() {
        object.insert(field.into(), json!(row.up));
    }
    match key.0 {
        Ty::Status => drop(object.insert("serverId".into(), json!(row.up))),
        Ty::Owner => drop(object.insert("clientIds".into(), json!(row.owned))),
        _ => {}
    }
    if row.broken {
        // No type here has a number in this field.
        let field = if matches!(key.0, Ty::Server | Ty::Client) {
            "address"
        } else {
            "label"
        };
        object.insert(field.into(), json!(7));
    }
    value
}

fn item(key: &Key, row: &Row) -> Arc<dyn AnyItem> {
    let value = json_of(key, row);
    match key.0 {
        Ty::Server => Arc::new(serde_json::from_value::<Server>(value).unwrap()),
        Ty::Client => Arc::new(serde_json::from_value::<Client>(value).unwrap()),
        Ty::Leaf => Arc::new(serde_json::from_value::<FamLeaf>(value).unwrap()),
        Ty::Twig => Arc::new(serde_json::from_value::<FamTwig>(value).unwrap()),
        Ty::Badge => Arc::new(serde_json::from_value::<FamBadge>(value).unwrap()),
        Ty::Owner => Arc::new(serde_json::from_value::<FamOwner>(value).unwrap()),
        Ty::Status => Arc::new(serde_json::from_value::<FamStatus>(value).unwrap()),
    }
}

/// Writes or removes one row as another build does.
fn write_other(node: &mut Other, root: Root, ty: &TypeName, id: &str, row: Option<&Value>) {
    let edit = row.map_or_else(
        || Edit::Remove(Seen::default()),
        |row| {
            let edits = row
                .as_object()
                .unwrap()
                .iter()
                .map(|(field, value)| FieldEdit {
                    field: field.as_str().into(),
                    value: Some(Payload::new(serde_json::to_vec(value).unwrap())),
                    seen: Seen::default(),
                })
                .collect();
            Edit::Fields(FieldEdits::new(edits).unwrap())
        },
    );
    node.write_seen(
        root,
        Draft {
            ty: ty.clone(),
            subject: Subject::Entity(id.into()),
            edit,
            authority: Authority::Relaxed,
        },
    )
    .unwrap();
}

/// Every row the journal shows, by package, type and id.
fn stored(records: MemoryJournal) -> BTreeMap<(String, String, String), Value> {
    let node = other(records, Build::opaque());
    let root = root_of(&node);
    let mut rows = BTreeMap::new();
    for (ty, subject) in node.subjects(root).unwrap() {
        let Subject::Entity(id) = subject else {
            continue;
        };
        if &*ty.package == CONTROL {
            continue;
        }
        let fields: serde_json::Map<String, Value> = node
            .fields(root, ty, subject)
            .unwrap()
            .filter_map(|(field, shown)| match shown {
                Shown::Value(value) => {
                    Some((field.to_owned(), serde_json::from_slice(&value).unwrap()))
                }
                Shown::Absent => None,
                other => panic!("{ty} {id}.{field}: {other:?}"),
            })
            .collect();
        if !fields.is_empty() {
            rows.insert(
                (ty.package.to_string(), ty.name.to_string(), id.to_string()),
                Value::Object(fields),
            );
        }
    }
    rows
}

fn expected(model: &Model) -> BTreeMap<(String, String, String), Value> {
    let own = model.rows.iter().map(|(key, row)| {
        (
            (
                key.0.package().to_owned(),
                key.0.name().to_owned(),
                key.1.clone(),
            ),
            json_of(key, row),
        )
    });
    let moved = model.moved.iter().map(|key| {
        (
            (MOVED.to_owned(), key.0.name().to_owned(), key.1.clone()),
            json!({ "id": key.1 }),
        )
    });
    own.chain(moved).collect()
}

/// A store with an owner and no level, as a first start leaves it before it
/// records any.
fn founded() -> MemoryJournal {
    let mut node = other(MemoryJournal::default(), Build::opaque());
    node.found_principal(FoundPrincipal {
        nodes: NodeList::new(vec![Member {
            node: node.id(),
            key: node.key(),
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
    node.journal().clone()
}

struct History<'a> {
    draws: Draws,
    model: Model,
    control: Arc<Control>,
    folder: &'a Path,
    done: Vec<String>,
}

impl History<'_> {
    fn id(&self) -> String {
        format!("i{}", self.draws.below(3))
    }

    fn row(&self, ty: Ty) -> Row {
        let owned = if ty == Ty::Owner {
            (0..3)
                .filter(|_| self.draws.below(2) == 0)
                .map(|id| format!("i{id}"))
                .collect()
        } else {
            Vec::new()
        };
        Row {
            up: if ty == Ty::Server {
                String::new()
            } else {
                self.id()
            },
            owned,
            trimmed: BTreeSet::new(),
            label: format!("l{}", self.draws.below(1000)),
            broken: false,
        }
    }

    /// A random row to write. A status keeps the id its server gives it.
    fn pick(&self) -> (Key, Row) {
        let ty = TYPES[self.draws.below(7) as usize];
        let row = self.row(ty);
        let id = if ty == Ty::Status {
            ensure_for_id(ty.name(), &[row.up.as_str().into()]).to_string()
        } else {
            self.id()
        };
        ((ty, id), row)
    }

    /// Other builds of the application write while this one is away.
    fn others(&mut self) {
        let build = TYPES
            .iter()
            .fold(Build::opaque(), |build, ty| {
                let package = ty.package();
                let same = || -> Upgrade { Arc::new(|_, _, value| Some(value.to_vec())) };
                build
                    .reading(package, major(package, Level::After))
                    .upgrading(package, major(package, Level::Before), same())
                    .upgrading(package, major(package, Level::Here), same())
            })
            .reading(MOVED, 1);
        let mut node = other(self.control.records(), build);
        let root = root_of(&node);
        if self.model.levels.is_empty() {
            for package in [Ty::Server.package(), Ty::Leaf.package()] {
                let level = if self.draws.below(3) == 0 {
                    Level::Before
                } else {
                    Level::Here
                };
                raise(&mut node, root, package, major(package, level));
                self.model.levels.insert(package, level);
            }
        }
        for _ in 0..self.draws.below(9) {
            let (key, mut row) = self.pick();
            let package = key.0.package();
            let level = self.model.levels[package];
            let ty = TypeName::new(package, key.0.name(), major(package, level));
            match self.draws.below(12) {
                0..7 => {
                    row.broken = self.draws.below(5) == 0;
                    self.done.push(format!("other set {key:?} {row:?}"));
                    write_other(&mut node, root, &ty, &key.1, Some(&json_of(&key, &row)));
                    self.model.rows.insert(key, row);
                }
                7 | 8 => {
                    if self.model.rows.remove(&key).is_some() {
                        self.done.push(format!("other del {key:?}"));
                        write_other(&mut node, root, &ty, &key.1, None);
                    }
                }
                9 => {
                    if node.level(&root, MOVED) == LevelReading::Unrecorded {
                        raise(&mut node, root, MOVED, 1);
                    }
                    let ty = TypeName::new(MOVED, key.0.name(), 1);
                    let gone = self.model.moved.remove(&key);
                    self.done.push(format!(
                        "moved {key:?} {}",
                        if gone { "del" } else { "set" }
                    ));
                    let row = json!({ "id": key.1 });
                    write_other(&mut node, root, &ty, &key.1, (!gone).then_some(&row));
                    if !gone {
                        self.model.moved.insert(key);
                    }
                }
                _ => {
                    let to = match level {
                        Level::Before => Level::Here,
                        Level::Here if self.draws.below(3) == 0 => Level::After,
                        _ => continue,
                    };
                    self.done.push(format!("raise {package} to {to:?}"));
                    node.migrate(root, package, major(package, to)).unwrap();
                    raise(&mut node, root, package, major(package, to));
                    self.model.levels.insert(package, to);
                }
            }
        }
        self.control.put_journal(node.journal().clone());
    }

    /// One run of this build: a start, some writes, a stop.
    fn session(&mut self, met: &mut Met) {
        let store = open_again(&self.control, self.folder, StoreOptions::default());
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        server.establish_relations();
        self.model.start(met);
        self.done.push("start".into());
        store.flush().unwrap();
        self.check("after the start");
        let ctx = server.ctx();
        for _ in 0..self.draws.below(6) {
            let (key, row) = self.pick();
            if self.draws.below(3) > 0 {
                // A write of a held type is refused, and shown until the next
                // start all the same. The model does not follow that.
                if self.model.takes(key.0) {
                    self.done.push(format!("set {key:?} {row:?}"));
                    ctx.set_dyn(item(&key, &row)).unwrap();
                    let written = key.clone();
                    self.model.rows.insert(key, row);
                    if written.0 == Ty::Server {
                        self.model.ensure(Some(&written.1), met);
                    }
                }
            } else if let Some(row) = self.model.rows.get(&key).cloned() {
                let mut row = Row {
                    broken: false,
                    ..row
                };
                row.owned.retain(|id| !row.trimmed.contains(id));
                self.done.push(format!("del {key:?}"));
                let deleted = ctx.del_dyn(item(&key, &row));
                if self.model.takes(key.0) {
                    deleted.unwrap();
                    met.deletes_cascaded += self.model.delete(&key) - 1;
                } else {
                    // Refused, so nothing that belongs to it may go.
                    deleted.unwrap_err();
                    met.refused += 1;
                }
            }
        }
        drop(ctx);
        drop(server);
        // A refused write is an error of the store's, not of the disk.
        store.close().unwrap();
        drop(store);
        self.check("after the stop");
    }

    fn check(&self, when: &str) {
        let (stored, expected) = (stored(self.control.records()), expected(&self.model));
        if stored == expected {
            return;
        }
        let lost: Vec<_> = expected
            .iter()
            .filter(|(key, _)| !stored.contains_key(*key))
            .collect();
        let extra: Vec<_> = stored
            .iter()
            .filter(|(key, _)| !expected.contains_key(*key))
            .collect();
        let changed: Vec<_> = expected
            .iter()
            .filter_map(|(key, row)| Some((key, row, stored.get(key)?)))
            .filter(|(_, row, stored)| row != stored)
            .collect();
        panic!(
            "{when}\nlost: {lost:#?}\nkept or made: {extra:#?}\nchanged: {changed:#?}\n\
             levels: {:?}\nmoved: {:?}\n{}",
            self.model.levels,
            self.model.moved,
            self.done.join("\n")
        );
    }
}

fn number(env: &str, or: u64) -> u64 {
    std::env::var(env).map_or(or, |set| set.parse().unwrap())
}

#[test]
fn no_row_is_lost_that_nobody_deleted_and_no_true_orphan_is_kept() {
    let histories = number("MYKO_NODE_STORE_FAMILY_HISTORIES", HISTORIES);
    let first = number("MYKO_NODE_STORE_FAMILY_SEED", 0);
    let folder: PathBuf = common::folder(&format!("family-{first}"));
    // One key and one owner for every history. Only the journal is new.
    common::write_key(&folder);
    let founded = founded();
    let mut met = Met::default();
    for seed in first..first + histories {
        let control = Arc::new(Control::default());
        control.put_journal(founded.clone());
        let mut history = History {
            draws: Draws::new(seed.wrapping_mul(0x5851_f42d_4c95_7f2d)),
            model: Model {
                rows: BTreeMap::new(),
                moved: BTreeSet::new(),
                levels: BTreeMap::new(),
            },
            control,
            folder: &folder,
            done: vec![format!("seed {seed}")],
        };
        for _ in 0..2 + history.draws.below(4) {
            history.others();
            history.session(&mut met);
        }
    }
    println!("{histories} histories from seed {first}: {met:?}");
    if histories >= 300 {
        for (what, count) in [
            ("held", met.kept_for_held),
            ("broken", met.kept_for_broken),
            ("moved", met.kept_for_moved),
            ("unlisted", met.kept_unlisted),
            ("orphans", met.orphans_removed),
            ("cascades", met.deletes_cascaded),
            ("refused", met.refused),
            ("ensured", met.ensured_kept_back),
        ] {
            assert!(count > 0, "no history met: {what}");
        }
    }
    std::fs::remove_dir_all(&folder).unwrap();
}
