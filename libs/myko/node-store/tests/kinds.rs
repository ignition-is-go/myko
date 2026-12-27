//! Shared, local and transient types on a node store.
//!
//! `MYKO_NODE_STORE_KIND_HISTORIES` sets how many random histories are played,
//! and `MYKO_NODE_STORE_KIND_SEED` the first seed. A failure names its seed.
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
    path::Path,
    sync::Arc,
};

use beat::{Beat, BeatId};
use board::Board;
use common::{held, user::command};
// Linked for its types.
use draft::{Draft, DraftId};
use myko::{
    command::CommandHandler as _,
    entities::undo::UndoLastTransaction,
    item::{
        Eventable, TypeKind, item_origin, stated_type_kind, validate_kinds_stated,
        validate_type_kinds,
    },
    prelude::{AnyItem, EventPublishing as _},
    server::MykoServerContext,
    store::StoreRegistry,
};
use myko_entry::TypeName;
use myko_journal::{Journal as _, MemoryJournal};
use myko_journal_redb::{Options, RedbJournal};
use myko_node_store::{NodeStore, StoreOptions};
use myko_permissions as _;
use myko_server::{DurableStore as _, MykoServer};
use plan::{Plan, PlanId};
use source::{Tick, TickId};
use step::Step;

mod plan {
    use myko::prelude::*;

    #[myko_item(shared(root), undoable)]
    pub struct Plan {
        pub name: String,
    }
}

mod step {
    use super::plan::{Plan, PlanId};
    use myko::prelude::*;

    #[myko_item(shared(below = plan_id), undoable)]
    pub struct Step {
        #[belongs_to(Plan)]
        pub plan_id: PlanId,
        pub name: String,
    }
}

mod draft {
    use myko::prelude::*;

    #[myko_item(local, undoable)]
    pub struct Draft {
        pub name: String,
    }
}

/// What a source says many times a second.
mod source {
    use myko::prelude::*;

    #[myko_item(transient)]
    pub struct Tick {
        pub name: String,
    }
}

mod board {
    use myko::prelude::*;

    #[myko_item(shared(root))]
    pub struct Board {
        pub name: String,
    }
}

/// A transient row that the server makes for each board.
mod beat {
    use super::board::{Board, BoardId};
    use myko::prelude::*;

    #[myko_item(transient)]
    pub struct Beat {
        #[belongs_to(Board)]
        #[ensure_for(Board)]
        pub board_id: BoardId,
        pub count: u64,
    }
}

fn plan(id: &str, name: &str) -> Plan {
    Plan {
        id: id.into(),
        name: name.into(),
    }
}

fn step(id: &str, plan: &str, name: &str) -> Step {
    Step {
        id: id.into(),
        plan_id: plan.into(),
        name: name.into(),
    }
}

fn draft(id: &str, name: &str) -> Draft {
    Draft {
        id: id.into(),
        name: name.into(),
    }
}

fn tick(id: &str, name: &str) -> Tick {
    Tick {
        id: id.into(),
        name: name.into(),
    }
}

fn start(folder: &Path) -> (Arc<NodeStore>, MykoServer, Vec<String>) {
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    let ((), lines) = common::logged(|| server.load_store().unwrap());
    (store, server, lines)
}

/// Closes the store and lets go of its folder.
fn close(store: Arc<NodeStore>, server: MykoServer) {
    drop(server);
    store.close().unwrap();
    assert!(Arc::into_inner(store).is_some(), "the store is still used");
}

fn type_here(name: &str) -> TypeName {
    let here = item_origin(name).unwrap();
    TypeName::new(here.package, name, here.major)
}

fn has<T: Eventable>(registry: &StoreRegistry, id: &str) -> bool {
    registry
        .get(T::ENTITY_NAME_STATIC)
        .is_some_and(|rows| rows.get_value(&Arc::from(id)).is_some())
}

/// How many chains the journal of a closed store has.
fn chains(folder: &Path) -> usize {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    journal.chains().unwrap().len()
}

#[test]
fn every_type_of_the_framework_says_that_it_is_local() {
    let framework: Vec<_> = myko::item::registered_entity_types()
        .filter(|name| {
            item_origin(name)
                .is_some_and(|here| ["myko", "myko-permissions"].contains(&here.package))
        })
        .collect();
    for name in ["Server", "Client", "PermissionGrant", "TransactionUndo"] {
        assert!(framework.contains(&name), "{name}: {framework:?}");
    }
    for name in framework {
        assert_eq!(stated_type_kind(name), Some(TypeKind::Local), "{name}");
    }
}

/// What a service calls in its own tests before it joins a network. The notes
/// of the shared test code say nothing, so this binary does not pass.
#[test]
fn a_service_that_joins_is_told_each_type_that_says_nothing() {
    validate_type_kinds().unwrap();
    let refused = validate_kinds_stated().unwrap_err().to_string();
    assert_eq!(refused.lines().count(), 3, "{refused}");
    for name in ["`EditedRow`", "`StoreNote`", "`StoreTag`"] {
        assert!(refused.contains(name), "{refused}");
    }
}

#[test]
fn a_transient_row_is_served_and_never_reaches_the_store() {
    let folder = common::folder("kinds-transient");
    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    store.flush().unwrap();
    let before = store.status();
    ctx.set(&tick("t", "one")).unwrap();
    ctx.set(&tick("t", "two")).unwrap();
    ctx.set(&tick("u", "one")).unwrap();
    ctx.del(&tick("u", "one")).unwrap();
    let after = store.status();
    assert_eq!(
        (before.entries, before.commits),
        (after.entries, after.commits)
    );
    assert_eq!(after.pending, 0, "a write of a transient row was queued");
    assert_eq!(
        ctx.entity_snapshot::<Tick>(&TickId::from("t"))
            .unwrap()
            .name,
        "two"
    );
    drop(ctx);
    close(store, server);
    assert_eq!(common::ids_on_disk(&folder), Vec::<String>::new());

    let (store, server, lines) = start(&folder);
    assert!(!has::<Tick>(&server.ctx().registry, "t"));
    assert_eq!(lines, Vec::<String>::new());
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// An override brings a transient type to the store in spite of its kind.
#[test]
fn a_store_that_is_given_a_transient_type_refuses_the_start_and_the_write() {
    let folder = common::folder("kinds-override");
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let server = MykoServer::builder()
        .with_store(store.clone())
        .with_persister_override("Tick", store.persister())
        .build();
    let refused = server.load_store().unwrap_err();
    assert!(refused.contains("Tick: the type is transient"), "{refused}");
    let event = myko::wire::MEvent::from_item(&tick("t", "one"), myko::wire::MEventType::SET, "h");
    let refused = store.persister().persist(event).unwrap_err();
    assert!(refused.message.contains("transient"), "{refused}");
    assert_eq!(store.status().pending, 0);
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A build before this one stored the type, as local.
#[test]
fn rows_of_a_type_that_became_transient_stay_and_are_counted_and_told() {
    let folder = common::folder("kinds-became-transient");
    let (store, server, _) = start(&folder);
    let board = Board {
        id: "b".into(),
        name: "board".into(),
    };
    server.ctx().set(&board).unwrap();
    close(store, server);
    let ty = type_here("Tick");
    for id in ["t", "u"] {
        let quoted = format!("\"{id}\"");
        common::write_row(&folder, &ty, id, &[("id", &quoted), ("name", "\"old\"")]);
    }
    // One that no build of this type reads.
    common::write_row(&folder, &ty, "bad", &[("id", "\"bad\""), ("name", "{")]);
    // The row that is ensured for the board, as an earlier build stored it.
    let beat = myko::relationship::ensure_for_id("Beat", &["b".into()]);
    let quoted = format!("\"{beat}\"");
    common::write_row(
        &folder,
        &type_here("Beat"),
        &beat,
        &[("id", &quoted), ("boardId", "\"b\""), ("count", "7")],
    );
    let on_disk = common::ids_on_disk(&folder);

    let (store, server, lines) = start(&folder);
    let ctx = server.ctx();
    assert!(!has::<Tick>(&ctx.registry, "t"));
    let status = store.status();
    let counted: Vec<_> = status.transient.into_iter().collect();
    assert_eq!(
        counted,
        [(type_here("Beat").to_string(), 1), (ty.to_string(), 3)]
    );
    assert_eq!(status.undecodable, BTreeMap::new());
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert!(
        lines.iter().all(|line| line.contains("is transient")),
        "{lines:#?}"
    );
    let told = store.persister().health().not_known().unwrap();
    assert!(told.contains(&format!("3 of {ty}")), "{told}");
    assert_eq!(store.persister().health().trouble(), None);

    // The stored row is no reason not to make the ensured one again.
    server.establish_relations();
    let made = ctx.entity_snapshot::<Beat>(&BeatId::from(beat)).unwrap();
    assert_eq!(made.count, 0);
    ctx.set(&tick("t", "new")).unwrap();
    drop(ctx);
    close(store, server);
    assert_eq!(common::ids_on_disk(&folder), on_disk);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// This store has one root. A type that says it is shared must not look as if
/// its rows were.
#[test]
fn rows_of_shared_types_are_under_the_private_root_and_the_start_says_so() {
    let folder = common::folder("kinds-not-shared");
    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    ctx.set(&plan("p", "plan")).unwrap();
    ctx.set(&step("s", "p", "step")).unwrap();
    ctx.set(&draft("d", "draft")).unwrap();
    let owner = store.owner();
    drop(ctx);
    close(store, server);
    assert_eq!(chains(&folder), 1);

    let (store, server, _) = start(&folder);
    assert_eq!(store.owner(), owner);
    let ctx = server.ctx();
    assert!(has::<Plan>(&ctx.registry, "p") && has::<Step>(&ctx.registry, "s"));
    assert!(has::<Draft>(&ctx.registry, "d"));
    let counted: Vec<_> = store.status().not_shared.into_iter().collect();
    assert_eq!(
        counted,
        [
            (type_here("Plan").to_string(), 1),
            (type_here("Step").to_string(), 1)
        ]
    );
    drop(ctx);
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

struct Draws(u64);

impl Draws {
    const fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (mixed ^ (mixed >> 31)) % bound
    }
}

/// The name of every row, by type and id.
type Rows = BTreeMap<(&'static str, String), String>;

/// What each row that a command wrote was before it.
type Before = Vec<((&'static str, String), Option<String>)>;

const TYPES: [&str; 3] = ["Plan", "Draft", "Tick"];
const IDS: u64 = 3;

fn item(ty: &str, id: &str, name: &str) -> Arc<dyn AnyItem> {
    match ty {
        "Plan" => Arc::new(plan(id, name)),
        "Draft" => Arc::new(draft(id, name)),
        _ => Arc::new(tick(id, name)),
    }
}

fn rows(ctx: &MykoServerContext) -> Rows {
    let mut found = Rows::new();
    for at in 0..IDS {
        let id = format!("r{at}");
        let plan = ctx.entity_snapshot::<Plan>(&PlanId::from(id.as_str()));
        let draft = ctx.entity_snapshot::<Draft>(&DraftId::from(id.as_str()));
        let tick = ctx.entity_snapshot::<Tick>(&TickId::from(id.as_str()));
        let names = [
            plan.map(|row| row.name.clone()),
            draft.map(|row| row.name.clone()),
            tick.map(|row| row.name.clone()),
        ];
        for (ty, name) in TYPES.into_iter().zip(names) {
            if let Some(name) = name {
                found.insert((ty, id.clone()), name);
            }
        }
    }
    found
}

/// Commands that write rows of all kinds, undos of the last, and restarts,
/// against a plain list of what each did.
fn play(seed: u64) {
    let mut draws = Draws(seed);
    let (mut store, disk, path) = held::open("kinds-random", StoreOptions::default());
    let serve = |store: &Arc<NodeStore>| {
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        Arc::new(server.ctx())
    };
    let mut ctx = serve(&store);
    let mut model = Rows::new();
    // The stored rows before each command that can still be undone.
    let mut undoable: Vec<Before> = Vec::new();
    let mut stored = BTreeSet::new();
    for at in 0..14 {
        match draws.below(8) {
            0 => {
                drop(ctx);
                store.close().unwrap();
                drop(store);
                store = held::open_again(&disk, &path, StoreOptions::default());
                ctx = serve(&store);
                model.retain(|(ty, _), _| *ty != "Tick");
            }
            1 | 2 => {
                let undone = UndoLastTransaction {}
                    .execute(command(&ctx, "ann", &format!("undo-{at}")))
                    .unwrap();
                let expected = undoable.pop();
                assert_eq!(undone.is_some(), expected.is_some(), "seed {seed} at {at}");
                for (key, before) in expected.into_iter().flatten() {
                    match before {
                        Some(name) => model.insert(key, name),
                        None => model.remove(&key),
                    };
                }
            }
            _ => {
                let mut batch = BTreeMap::new();
                for _ in 0..=draws.below(4) {
                    let ty = TYPES[usize::try_from(draws.below(3)).unwrap()];
                    let id = format!("r{}", draws.below(IDS));
                    batch.insert((ty, id), format!("n{at}"));
                }
                let before: Vec<_> = batch
                    .keys()
                    .filter(|(ty, _)| *ty != "Tick")
                    .map(|key| (key.clone(), model.get(key).cloned()))
                    .collect();
                let run = command(&ctx, "ann", &format!("tx-{at}"));
                let items = batch.iter().map(|((ty, id), name)| item(ty, id, name));
                run.emit_set_any_batch(items).unwrap();
                drop(run);
                if !before.is_empty() {
                    undoable.push(before);
                }
                stored.extend(batch.keys().filter(|(ty, _)| *ty != "Tick").cloned());
                model.extend(batch);
            }
        }
        assert_eq!(rows(&ctx), model, "seed {seed} after step {at}");
    }
    store.close().unwrap();
    let journal: &MemoryJournal = &disk.records();
    let ids = common::changed_ids(journal);
    let on_disk: BTreeSet<_> = ids.into_iter().filter(|id| id.starts_with('r')).collect();
    let written: BTreeSet<_> = stored.into_iter().map(|(_, id)| id).collect();
    assert_eq!(on_disk, written, "seed {seed}");
    assert_eq!(journal.chains().unwrap().len(), 1, "seed {seed}");
    drop(ctx);
    held::close(store, &path);
}

#[test]
fn random_histories_over_all_kinds() {
    let read = |name: &str, or: u64| {
        std::env::var(name).map_or(or, |text| text.parse().expect("a number"))
    };
    let first = read("MYKO_NODE_STORE_KIND_SEED", 1);
    let histories = read("MYKO_NODE_STORE_KIND_HISTORIES", 40);
    for seed in first..first + histories {
        play(seed);
    }
    println!("{histories} histories from seed {first}");
}
