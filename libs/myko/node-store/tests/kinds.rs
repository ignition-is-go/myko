//! Where the rows of a type go on a node store: under the root of a securable
//! row, under the private root, or nowhere.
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
    time::Duration,
};

use beat::{Beat, BeatId};
use board::Board;
use bridge::Bridge;
use common::{
    held,
    other::{self, Other},
    user::command,
};
// Linked for its types.
use draft::{Draft, DraftId};
use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::undo::{UndoLastTransaction, UndoTransaction},
    item::{Eventable, SharedAt, TypeKind, item_origin, type_kind, validate_type_kinds},
    prelude::{AnyItem, EventPublishing as _},
    server::MykoServerContext,
    store::StoreRegistry,
};
use myko_entry::{Access, Keypair, Root, Signer as _, Subject, TypeName};
use myko_journal::{Journal as _, MemoryJournal};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Verdict};
use myko_node_store::{
    NodeStore, StoreOptions,
    net::{AccessChange, To},
};
use myko_permissions as _;
use myko_server::{DurableStore as _, MykoServer};
use plan::{Plan, PlanId};
use sheet::Sheet;
use source::{Tick, TickId};
use step::{Step, StepId};

mod plan {
    use myko::prelude::*;

    #[myko_item(securable, undoable)]
    pub struct Plan {
        pub name: String,
    }
}

mod step {
    use super::plan::{Plan, PlanId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct Step {
        #[belongs_to(Plan)]
        pub plan_id: PlanId,
        pub name: String,
    }
}

/// Names a plan and is not removed with it. It can name none.
mod sheet {
    use super::plan::{Plan, PlanId};
    use myko::prelude::*;

    #[myko_item]
    pub struct Sheet {
        #[securable_via(Plan)]
        pub plan_id: Option<PlanId>,
        pub name: String,
    }
}

/// A row between two plans, as one that sends a value from one to the other.
mod bridge {
    use super::plan::{Plan, PlanId};
    use myko::prelude::*;

    #[myko_item]
    pub struct Bridge {
        #[securable_via(Plan)]
        pub from: PlanId,
        #[securable_via(Plan)]
        pub to: PlanId,
    }
}

mod draft {
    use myko::prelude::*;

    #[myko_item(undoable)]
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

    #[myko_item(securable)]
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

fn sheet(id: &str, plan: Option<&str>) -> Sheet {
    Sheet {
        id: id.into(),
        plan_id: plan.map(Into::into),
        name: "sheet".into(),
    }
}

fn bridge(id: &str, from: &str, to: &str) -> Bridge {
    Bridge {
        id: id.into(),
        from: from.into(),
        to: to.into(),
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
fn every_type_of_the_framework_stays_with_the_server() {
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
        assert_eq!(type_kind(name), TypeKind::Local, "{name}");
    }
}

/// The kind of a type follows from the securable tree, and a type says
/// nothing of it.
#[test]
fn the_kind_of_a_type_follows_from_the_securable_tree() {
    validate_type_kinds().unwrap();
    let root = TypeKind::Shared(SharedAt::Root);
    let below = TypeKind::Shared(SharedAt::Below);
    for (name, kind) in [
        ("Plan", root),
        ("Board", root),
        ("Step", below),
        ("Sheet", below),
        ("Bridge", below),
        ("Draft", TypeKind::Local),
        ("StoreNote", TypeKind::Local),
        ("Tick", TypeKind::Transient),
        ("Beat", TypeKind::Transient),
    ] {
        assert_eq!(type_kind(name), kind, "{name}");
    }
    assert_eq!(myko::item::root_types("Bridge"), ["Plan"]);
    assert!(myko::item::root_types("Draft").is_empty());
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

/// The root of each row in the journal of a closed store, by type and id.
/// The private root is 0, and each thing has a number of its own.
fn roots(folder: &Path) -> BTreeMap<(String, String), usize> {
    let build = Build::opaque().reading(env!("CARGO_PKG_NAME"), type_here("Plan").major);
    let (node, private) = common::node_of(folder, build);
    let mut things = vec![private];
    for chain in node.journal().chains().unwrap() {
        let root = node.root_of(&chain).unwrap().unwrap();
        if !things.contains(&root) {
            things.push(root);
        }
    }
    let mut found = BTreeMap::new();
    for (number, root) in things.iter().enumerate() {
        for (ty, subject) in node.subjects(*root).unwrap() {
            if let Subject::Entity(id) = subject
                && &*ty.package != myko_entry::CONTROL
            {
                let was = found.insert((ty.name.to_string(), id.to_string()), number);
                assert_eq!(was, None, "{} {id} is under two roots", ty.name);
            }
        }
    }
    found
}

fn root_of(roots: &BTreeMap<(String, String), usize>, ty: &str, id: &str) -> usize {
    *roots
        .get(&(ty.to_owned(), id.to_owned()))
        .unwrap_or_else(|| panic!("no {ty} {id} in {roots:?}"))
}

/// A row of a root type is under a root of its own, a row below it under the
/// same one, and a local row under the private root. A later start finds each
/// where it is.
#[test]
fn a_shared_row_is_under_the_root_that_it_belongs_to() {
    let folder = common::folder("kinds-roots");
    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    ctx.set(&plan("p", "plan")).unwrap();
    ctx.set(&plan("q", "plan")).unwrap();
    ctx.set(&step("s", "p", "step")).unwrap();
    ctx.set(&step("t", "q", "step")).unwrap();
    ctx.set(&draft("d", "draft")).unwrap();
    drop(ctx);
    close(store, server);
    assert_eq!(chains(&folder), 3);
    let found = roots(&folder);
    let (p, q) = (root_of(&found, "Plan", "p"), root_of(&found, "Plan", "q"));
    assert!(p != 0 && q != 0 && p != q, "{found:?}");
    assert_eq!(root_of(&found, "Step", "s"), p);
    assert_eq!(root_of(&found, "Step", "t"), q);
    assert_eq!(root_of(&found, "Draft", "d"), 0);

    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    assert!(has::<Plan>(&ctx.registry, "p") && has::<Plan>(&ctx.registry, "q"));
    assert!(has::<Step>(&ctx.registry, "s") && has::<Step>(&ctx.registry, "t"));
    assert!(has::<Draft>(&ctx.registry, "d"));
    assert!(store.status().not_copied.is_empty());
    // What is written now goes where the rows from before are.
    ctx.set(&step("u", "q", "step")).unwrap();
    ctx.set(&plan("p", "again")).unwrap();
    ctx.set(&step("s", "p", "again")).unwrap();
    drop(ctx);
    close(store, server);
    assert_eq!(chains(&folder), 3);
    let found = roots(&folder);
    assert_eq!(root_of(&found, "Step", "u"), q);
    assert_eq!(root_of(&found, "Plan", "p"), p);
    assert_eq!(root_of(&found, "Step", "s"), p);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A parent that is named after its child in one batch is found.
#[test]
fn a_batch_can_name_a_child_before_its_parent() {
    let folder = common::folder("kinds-batch");
    let (store, server, _) = start(&folder);
    let ctx = Arc::new(server.ctx());
    let run = command(&ctx, "ann", "tx");
    let items: Vec<Arc<dyn AnyItem>> = vec![
        Arc::new(step("s", "p", "step")),
        Arc::new(draft("d", "draft")),
        Arc::new(plan("p", "plan")),
    ];
    run.emit_set_any_batch(items).unwrap();
    drop((run, ctx));
    close(store, server);
    let found = roots(&folder);
    let p = root_of(&found, "Plan", "p");
    assert!(p != 0);
    assert_eq!(root_of(&found, "Step", "s"), p);
    assert_eq!(root_of(&found, "Draft", "d"), 0);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// How many rows of each type the store says stay with this server.
fn not_copied(store: &NodeStore) -> Vec<(String, u64)> {
    let health = store.network_health();
    for told in &health.not_copied {
        assert!(told.reason.contains("keeps the root"), "{told:?}");
    }
    let told = health.not_copied.into_iter();
    let told: Vec<_> = told.map(|told| (told.item_type, told.rows)).collect();
    let counted: Vec<_> = store.status().not_copied.into_iter().collect();
    assert_eq!(told, counted);
    counted
}

/// The lines that say of a type that its rows stay with this server.
fn stays(lines: &[String], ty: &str) -> usize {
    let of_type = format!("type={ty}");
    let said = |line: &&String| line.contains("stay with this server") && line.contains(&of_type);
    lines.iter().filter(said).count()
}

/// No write is refused for where its row would go. A row that names a parent
/// which the store does not have is under the private root, and stays there
/// when the parent comes. The store counts it once the parent is there, with
/// no start and no other write of the row.
#[test]
fn a_row_that_is_written_before_its_parent_stays_with_the_server() {
    let folder = common::folder("kinds-no-parent");
    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    ctx.set(&step("s", "p", "early")).unwrap();
    ctx.set(&step("r", "p", "early")).unwrap();
    ctx.set(&sheet("h", Some("p"))).unwrap();
    store.flush().unwrap();
    assert!(not_copied(&store).is_empty());
    ctx.set(&plan("p", "plan")).unwrap();
    store.flush().unwrap();
    let early = [("Sheet".to_owned(), 1), ("Step".to_owned(), 2)];
    assert_eq!(not_copied(&store), early);
    ctx.set(&step("t", "p", "late")).unwrap();
    ctx.set(&step("s", "p", "again")).unwrap();
    ctx.set(&step("r", "p", "again")).unwrap();
    store.flush().unwrap();
    assert_eq!(not_copied(&store), early);
    ctx.del(&sheet("h", Some("p"))).unwrap();
    assert_eq!(not_copied(&store), [("Step".to_owned(), 2)]);
    assert_eq!(store.status().failure, None);
    drop(ctx);
    close(store, server);
    let found = roots(&folder);
    let p = root_of(&found, "Plan", "p");
    assert!(p != 0, "{found:?}");
    assert_eq!(root_of(&found, "Step", "s"), 0);
    assert_eq!(root_of(&found, "Step", "r"), 0);
    assert_eq!(root_of(&found, "Step", "t"), p);

    let (store, server, lines) = start(&folder);
    assert_eq!(stays(&lines, "Step"), 1, "{lines:?}");
    assert_eq!(not_copied(&store), [("Step".to_owned(), 2)]);
    let ctx = server.ctx();
    assert!(has::<Step>(&ctx.registry, "s") && has::<Step>(&ctx.registry, "t"));
    // Removed, it is counted no more.
    ctx.del(&step("s", "p", "again")).unwrap();
    assert_eq!(not_copied(&store), [("Step".to_owned(), 1)]);
    drop(ctx);
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A row that names no parent is under the private root, and stays there
/// when it names one later.
#[test]
fn a_loose_row_that_gets_a_parent_later_stays_with_the_server() {
    let folder = common::folder("kinds-loose");
    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    ctx.set(&plan("p", "plan")).unwrap();
    ctx.set(&sheet("loose", None)).unwrap();
    ctx.set(&sheet("placed", Some("p"))).unwrap();
    assert!(not_copied(&store).is_empty());
    let ((), lines) = common::logged(|| ctx.set(&sheet("loose", Some("p"))).unwrap());
    assert_eq!(stays(&lines, "Sheet"), 1, "{lines:?}");
    assert_eq!(not_copied(&store), [("Sheet".to_owned(), 1)]);
    // Loose again, nobody would get it by a root.
    ctx.set(&sheet("loose", None)).unwrap();
    assert!(not_copied(&store).is_empty());
    ctx.set(&sheet("loose", Some("p"))).unwrap();
    // A row under a root that names no parent any more stays under it.
    ctx.set(&sheet("placed", None)).unwrap();
    drop(ctx);
    close(store, server);
    let found = roots(&folder);
    assert_eq!(root_of(&found, "Sheet", "loose"), 0);
    assert_eq!(
        root_of(&found, "Sheet", "placed"),
        root_of(&found, "Plan", "p")
    );

    let (store, server, _) = start(&folder);
    assert_eq!(not_copied(&store), [("Sheet".to_owned(), 1)]);
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A row that names rows under two roots is under the private root. One
/// whose rows are under one root is under that root, and stays there when it
/// names a row under another one.
#[test]
fn a_row_between_two_roots_stays_with_the_server() {
    let folder = common::folder("kinds-two-roots");
    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    ctx.set(&plan("p", "plan")).unwrap();
    ctx.set(&plan("q", "plan")).unwrap();
    ctx.set(&bridge("across", "p", "q")).unwrap();
    ctx.set(&bridge("within", "p", "p")).unwrap();
    ctx.set(&bridge("across", "q", "p")).unwrap();
    ctx.set(&bridge("within", "p", "q")).unwrap();
    // Nobody is given the root of one plan and misses a row by it.
    assert!(not_copied(&store).is_empty());
    assert_eq!(store.status().failure, None);
    drop(ctx);
    close(store, server);
    let found = roots(&folder);
    assert_eq!(root_of(&found, "Bridge", "across"), 0);
    assert_eq!(
        root_of(&found, "Bridge", "within"),
        root_of(&found, "Plan", "p")
    );

    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    assert!(has::<Bridge>(&ctx.registry, "across") && has::<Bridge>(&ctx.registry, "within"));
    drop(ctx);
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A row keeps its root: also when it names another parent, after a restart,
/// and once it is removed. Nobody else holds the root, so no write is
/// refused.
#[test]
fn a_row_whose_parent_changes_keeps_its_root() {
    let folder = common::folder("kinds-keeps-root");
    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    ctx.set(&plan("p", "plan")).unwrap();
    ctx.set(&plan("q", "plan")).unwrap();
    ctx.set(&step("s", "p", "step")).unwrap();
    ctx.set(&step("s", "q", "moved")).unwrap();
    drop(ctx);
    close(store, server);

    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    assert!(has::<Step>(&ctx.registry, "s"));
    ctx.set(&step("s", "nobody", "lost")).unwrap();
    ctx.del(&step("s", "nobody", "lost")).unwrap();
    ctx.set(&step("s", "q", "back")).unwrap();
    ctx.set(&step("n", "q", "new")).unwrap();
    assert!(not_copied(&store).is_empty());
    assert_eq!(store.status().failure, None);
    drop(ctx);
    close(store, server);
    let found = roots(&folder);
    assert_eq!(root_of(&found, "Step", "s"), root_of(&found, "Plan", "p"));
    assert_eq!(root_of(&found, "Step", "n"), root_of(&found, "Plan", "q"));
    std::fs::remove_dir_all(&folder).unwrap();
}

fn other_server(seed: u8) -> To {
    To::Node(Keypair::from_seed(&[seed; 32]).public())
}

/// Asks the store to let a server of somebody else read the plan, as a
/// server of its owner does.
fn give(store: &NodeStore, plan: &str) -> Result<(), String> {
    store.change_access(AccessChange {
        root: ("Plan".into(), plan.into()),
        to: other_server(9),
        access: Some(Access::Read),
        only: None,
    })
}

fn take(store: &NodeStore, plan: &str) -> Result<(), String> {
    store.change_access(AccessChange {
        root: ("Plan".into(), plan.into()),
        to: other_server(9),
        access: None,
        only: None,
    })
}

/// A server that is given a root gets every change under it. So a root is
/// not given to another principal while a row under it has a change from a
/// time when the row named a parent outside the root, or none under it. That
/// holds when the row is back below its first parent, when it is removed,
/// after a start, and when the root was given before and taken again. The
/// refusal says how many rows of which types.
#[test]
fn a_root_is_not_given_while_a_row_under_it_was_outside() {
    let folder = common::folder("kinds-give");
    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    for id in [
        "away", "none", "back", "gone", "three", "clean", "again", "q",
    ] {
        ctx.set(&plan(id, "plan")).unwrap();
    }
    // Names a plan outside its root now.
    ctx.set(&step("a", "away", "in")).unwrap();
    ctx.set(&step("a", "q", "of q")).unwrap();
    // Names no plan any more.
    ctx.set(&sheet("n", Some("none"))).unwrap();
    ctx.set(&sheet("n", None)).unwrap();
    // Was outside and is back.
    ctx.set(&step("b", "back", "in")).unwrap();
    ctx.set(&step("b", "q", "of q")).unwrap();
    ctx.set(&step("b", "back", "in again")).unwrap();
    // Was outside and is removed.
    ctx.set(&step("g", "gone", "in")).unwrap();
    ctx.set(&step("g", "q", "of q")).unwrap();
    ctx.del(&step("g", "q", "of q")).unwrap();
    // Two types.
    for id in ["t1", "t2"] {
        ctx.set(&step(id, "three", "in")).unwrap();
        ctx.set(&step(id, "nobody", "out")).unwrap();
    }
    ctx.set(&sheet("t3", Some("three"))).unwrap();
    ctx.set(&sheet("t3", Some("q"))).unwrap();
    // Rows that never left, one of them between two plans of one root.
    ctx.set(&step("c", "clean", "in")).unwrap();
    ctx.set(&step("c", "clean", "changed")).unwrap();
    ctx.set(&sheet("d", Some("clean"))).unwrap();
    ctx.set(&step("e", "again", "in")).unwrap();
    store.flush().unwrap();

    let refused = |store: &NodeStore| {
        for (plan, rows) in [
            (
                "away",
                "1 rows under its root have a change from a time when the row named a parent outside that root, or none under it (1 Step)",
            ),
            ("none", "(1 Sheet)"),
            ("back", "(1 Step)"),
            ("gone", "(1 Step)"),
            ("three", "3 rows under its root"),
            ("three", "(1 Sheet, 2 Step)"),
        ] {
            let told = give(store, plan).unwrap_err();
            assert!(
                told.contains(&format!("Plan {plan} is not given")),
                "{told}"
            );
            assert!(told.contains(rows), "{told}");
        }
    };
    refused(&store);
    // What was moved to q is under its first root, so q has nothing of it.
    assert_eq!(give(&store, "q"), Ok(()));
    // Nobody was given the roots, so a row under one still changes its parent.
    ctx.set(&step("a", "nobody", "moved on")).unwrap();
    assert_eq!(give(&store, "clean"), Ok(()));
    let told = ctx.set(&step("c", "q", "out")).unwrap_err().to_string();
    assert!(told.contains("keeps the root"), "{told}");
    assert!(told.contains("a new id"), "{told}");

    // Given, taken, and a row leaves while nobody else holds the root.
    assert_eq!(give(&store, "again"), Ok(()));
    assert!(ctx.set(&step("e", "q", "out")).is_err());
    assert_eq!(take(&store, "again"), Ok(()));
    ctx.set(&step("e", "q", "out")).unwrap();
    ctx.set(&step("e", "again", "in again")).unwrap();
    store.flush().unwrap();
    let told = give(&store, "again").unwrap_err();
    assert!(told.contains("(1 Step)"), "{told}");
    drop(ctx);
    close(store, server);

    let (store, server, _) = start(&folder);
    refused(&store);
    assert!(give(&store, "again").is_err());
    // More for one that holds the root already asks nothing again.
    assert_eq!(give(&store, "clean"), Ok(()));
    assert_eq!(store.status().failure, None);
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A write that moves a row out from under a root and the first grant of
/// that root have one order. Either the grant sees the write and is
/// refused, or the write sees the grant and is refused.
#[test]
fn a_give_and_a_write_that_moves_a_row_have_one_order() {
    let folder = common::folder("kinds-give-race");
    let (store, server, _) = start(&folder);
    let ctx = server.ctx();
    ctx.set(&plan("q", "plan")).unwrap();
    let rounds = 40;
    for round in 0..rounds {
        ctx.set(&plan(&format!("p{round}"), "plan")).unwrap();
        ctx.set(&step(&format!("s{round}"), &format!("p{round}"), "in"))
            .unwrap();
        ctx.set(&sheet(&format!("h{round}"), Some(&format!("p{round}"))))
            .unwrap();
    }
    store.flush().unwrap();
    let (mut given, mut moved) = (0, 0);
    for round in 0..rounds {
        let together = std::sync::Barrier::new(3);
        let plan = format!("p{round}");
        // The grant goes through the thread of the store, so a write that
        // starts with it is mostly first. Some rounds let the grant lead.
        let lead = Duration::from_micros(700 * (round % 8));
        let (is_given, step_moved, sheet_moved) = std::thread::scope(|scope| {
            let step_moves = scope.spawn(|| {
                together.wait();
                std::thread::sleep(lead);
                ctx.set(&step(&format!("s{round}"), "q", "out")).is_ok()
            });
            let sheet_moves = scope.spawn(|| {
                together.wait();
                std::thread::sleep(lead);
                ctx.set(&sheet(&format!("h{round}"), None)).is_ok()
            });
            together.wait();
            let is_given = give(&store, &plan).is_ok();
            (
                is_given,
                step_moves.join().unwrap(),
                sheet_moves.join().unwrap(),
            )
        });
        assert_eq!(
            is_given,
            !step_moved && !sheet_moved,
            "round {round}: given {is_given}, the step moved {step_moved}, the sheet {sheet_moved}"
        );
        given += usize::from(is_given);
        moved += usize::from(step_moved || sheet_moved);
    }
    println!("{given} of {rounds} roots were given, and a row moved first under {moved}");
    assert_eq!(store.status().failure, None);
    drop(ctx);
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A journal from before the roots has every row under the private root.
/// They stay there with what is written below them, and the store says so
/// of the securable rows. A new row of a root type gets a root of its own.
#[test]
fn rows_from_before_stay_under_the_private_root_and_are_counted() {
    let folder = common::folder("kinds-not-shared");
    let (store, server, _) = start(&folder);
    let owner = store.owner();
    server.ctx().set(&draft("d", "draft")).unwrap();
    close(store, server);
    // As a build wrote them that had one root.
    common::write_row(
        &folder,
        &type_here("Plan"),
        "p",
        &[("id", "\"p\""), ("name", "\"plan\"")],
    );
    assert_eq!(chains(&folder), 1);

    let (store, server, lines) = start(&folder);
    assert_eq!(store.owner(), owner);
    assert_eq!(stays(&lines, "Plan"), 1, "{lines:?}");
    let ctx = server.ctx();
    assert!(has::<Plan>(&ctx.registry, "p") && has::<Draft>(&ctx.registry, "d"));
    assert_eq!(not_copied(&store), [("Plan".to_owned(), 1)]);
    ctx.set(&step("s", "p", "step")).unwrap();
    ctx.set(&plan("p", "again")).unwrap();
    ctx.set(&plan("q", "new")).unwrap();
    ctx.set(&step("t", "q", "step")).unwrap();
    drop(ctx);
    close(store, server);
    assert_eq!(chains(&folder), 2);
    let found = roots(&folder);
    assert_eq!(root_of(&found, "Plan", "p"), 0);
    assert_eq!(root_of(&found, "Step", "s"), 0);
    let q = root_of(&found, "Plan", "q");
    assert!(q != 0);
    assert_eq!(root_of(&found, "Step", "t"), q);

    let (store, server, _) = start(&folder);
    // The rows below such a row are not counted one by one.
    assert_eq!(not_copied(&store), [("Plan".to_owned(), 1)]);
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A store that holds what another node wrote under roots of another
/// principal. It serves the shared rows. The transactions are of the people
/// of the other node, so nobody here has them to undo, and this store writes
/// nothing under a root of the other principal.
#[test]
fn what_another_node_wrote_is_served_and_nobody_here_undoes_it() {
    let theirs = common::folder("kinds-of-another");
    let (store, server, _) = start(&theirs);
    let ctx = Arc::new(server.ctx());
    let run = command(&ctx, "ann", "t0");
    run.emit_set_any_batch([item("Plan", "p", "one"), item("Draft", "d", "one")])
        .unwrap();
    drop(run);
    store.flush().unwrap();
    assert!(store.history().unwrap().transaction_exists("t0").unwrap());
    drop(ctx);
    close(store, server);

    let folder = common::folder("kinds-holds-another");
    let (store, server, _) = start(&folder);
    close(store, server);
    {
        // As a transport would bring them: the root of the other principal
        // first, which says whose the thing is.
        let from = RedbJournal::open(theirs.join("journal.redb"), Options::default()).unwrap();
        let (mut node, _) = common::node_of(&folder, build());
        let mut chains: Vec<_> = from.chains().unwrap();
        let root_of = |chain: &myko_entry::ChainId| {
            let first = from.at(chain, myko_entry::Sequence::FIRST).unwrap();
            first[0].header().opening().unwrap().1
        };
        chains.sort_by_key(|chain| matches!(root_of(chain), Root::Thing(_)));
        assert_eq!(chains.len(), 2);
        for chain in &chains {
            node.want(root_of(chain), []).unwrap();
            let top = from.top(chain).unwrap().unwrap().get();
            for number in 1..=top {
                let number = myko_entry::Sequence::new(number).unwrap();
                for record in from.at(chain, number).unwrap() {
                    let verdict = node.receive(&record.delivery().encode()).unwrap();
                    assert!(matches!(verdict, Verdict::Accepted), "{verdict:?}");
                }
            }
        }
    }
    let (store, server, _) = start(&folder);
    let ctx = Arc::new(server.ctx());
    assert!(has::<Plan>(&ctx.registry, "p"));
    // The draft is under the private root of the other principal.
    assert!(!has::<Draft>(&ctx.registry, "d"));
    assert!(!store.history().unwrap().transaction_exists("t0").unwrap());
    let last = UndoLastTransaction {}.execute(command(&ctx, "ann", "u0"));
    assert!(last.unwrap().is_none());
    let undo = UndoTransaction {
        transaction_id: "t0".into(),
    };
    assert!(undo.execute(command(&ctx, "ann", "u1")).is_err());
    assert!(has::<Plan>(&ctx.registry, "p"));
    let event = myko::wire::MEvent::from_item(&plan("p", "two"), myko::wire::MEventType::SET, "h");
    let refused = store.persister().persist(event).unwrap_err();
    assert!(
        refused.message.contains("another principal owns"),
        "{refused}"
    );
    drop(ctx);
    close(store, server);
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::remove_dir_all(&theirs).unwrap();
}

/// What the nodes that open the journal of the store read.
fn build() -> Build {
    Build::opaque().reading(env!("CARGO_PKG_NAME"), type_here("Plan").major)
}

fn name_of_draft(ctx: &MykoServerContext, id: &str) -> Option<String> {
    let row = ctx.entity_snapshot::<Draft>(&DraftId::from(id));
    row.map(|row| row.name.clone())
}

fn name_of_step(ctx: &MykoServerContext, id: &str) -> Option<String> {
    let row = ctx.entity_snapshot::<Step>(&StepId::from(id));
    row.map(|row| row.name.clone())
}

fn name_of_plan(ctx: &MykoServerContext, id: &str) -> Option<String> {
    let row = ctx.entity_snapshot::<Plan>(&PlanId::from(id));
    row.map(|row| row.name.clone())
}

/// Runs `work` as one command of the transaction `tx`, and waits until what
/// it wrote is stored.
fn run(ctx: &Arc<MykoServerContext>, tx: &str, work: impl FnOnce(&CommandContext)) {
    let run = command(ctx, "ann", tx);
    let ((), unstored) = ctx.operate(|| work(&run));
    unstored.wait().unwrap();
}

const NO_WAIT: StoreOptions = StoreOptions {
    max_pending: None,
    retry_delay: Duration::from_millis(5),
    flush_limit: Some(Duration::from_secs(60)),
    stall_limit: None,
    raise_logged_every: None,
    gap: Duration::ZERO,
};

/// A command wrote under the private root and under a thing, and a crash cut
/// it. It is one interrupted command with its rows of both roots, and one
/// undo takes all of it back. An entry of another node that came between its
/// parts is not of it, and stays. An index that is made again says the same.
#[test]
#[allow(clippy::too_many_lines)]
fn a_command_over_two_roots_that_a_crash_cuts_is_one_command_and_one_undo() {
    let serve = |store: &Arc<NodeStore>| {
        let server = MykoServer::builder().with_store(store.clone()).build();
        server.load_store().unwrap();
        // A start says that the transaction of an interrupted command is at
        // its end, so that it can be undone.
        server.establish_relations();
        let ctx = Arc::new(server.ctx());
        (server, ctx)
    };
    let (store, disk, path) = held::open("kinds-cut", NO_WAIT);
    let (server, ctx) = serve(&store);
    run(&ctx, "t0", |run| {
        run.emit_set(&plan("p", "one")).unwrap();
        run.emit_set(&draft("d", "one")).unwrap();
        run.emit_set(&step("e", "p", "one")).unwrap();
    });
    drop((ctx, server));
    store.close().unwrap();
    drop(store);
    // From here on the second node may write under both roots.
    let mut second = Other::new(build());
    let records = second.meet(&path, disk.swap_journal(), build());
    disk.put_journal(records);

    let store = held::open_again(&disk, &path, NO_WAIT);
    let (server, ctx) = serve(&store);
    // A transaction of its own, which the other node writes over.
    run(&ctx, "te", |run| {
        run.emit_set(&step("e", "p", "mine")).unwrap();
    });
    let mut cut = None;
    run(&ctx, "t1", |run| {
        // Both are stored before the store says that the command began, so
        // it says under each root which entries are of the command.
        run.emit_set_any_batch([item("Draft", "d", "two"), item("Plan", "p", "two")])
            .unwrap();
        store.flush().unwrap();
        // An entry of the other node comes in between two parts of it.
        let records = disk.records();
        second.hear(&records);
        let ordered = other::in_order(&records);
        let root = other::root_of(&records, &ordered, "Step", "e").unwrap();
        let seen = other::current(&ordered, "Step", "e", "name");
        // The value that the row has, so that only the place of the entry
        // in the order says that it came later.
        let fields = [("name", "\"mine\"", seen)];
        let entry = second.write(root, &type_here("Step"), "e", &fields);
        let verdicts = store.receive(vec![entry]).unwrap();
        assert!(matches!(verdicts[..], [Verdict::Accepted]), "{verdicts:?}");
        store.flush().unwrap();
        let end = other::in_order(&disk.records()).len();
        cut = Some(held::cut(&disk, &path, end, "kinds-cut-after"));
        run.emit_set(&step("s", "p", "never")).unwrap();
    });
    drop((ctx, server));
    held::close(store, &path);

    let (disk, path) = cut.unwrap();
    let store = held::open_again(&disk, &path, NO_WAIT);
    let (server, ctx) = serve(&store);
    let names = |ctx: &MykoServerContext| {
        [
            name_of_draft(ctx, "d"),
            name_of_plan(ctx, "p"),
            name_of_step(ctx, "e"),
        ]
    };
    let some = |names: [&str; 3]| names.map(|name| Some(name.to_owned()));
    assert_eq!(names(&ctx), some(["two", "two", "mine"]));
    assert!(!has::<Step>(&ctx.registry, "s"));
    let listed = ctx.interrupted_commands();
    let [one] = listed.as_slice() else {
        panic!("{listed:?}");
    };
    assert_eq!(&*one.transaction_id, "t1");
    let mut rows: Vec<_> = one.rows.iter().map(|row| &*row.id).collect();
    rows.sort_unstable();
    assert_eq!(rows, ["d", "p"]);
    let undo = |ctx: &Arc<MykoServerContext>, tx: &str| {
        let undo = UndoTransaction {
            transaction_id: "t1".into(),
        };
        undo.execute(command(ctx, "ann", tx))
            .map(|undone| undone.events_applied)
    };
    assert_eq!(undo(&ctx, "u1").unwrap(), 2);
    assert_eq!(names(&ctx), some(["one", "one", "mine"]));
    // What the other node wrote later on the row is a later edit.
    let undo_own = |ctx: &Arc<MykoServerContext>, by: &str| {
        let undo = UndoTransaction {
            transaction_id: "te".into(),
        };
        undo.execute(command(ctx, "ann", by))
    };
    let refused = undo_own(&ctx, "u4").unwrap_err();
    assert!(refused.message.contains("conflicts"), "{refused:?}");
    assert_eq!(names(&ctx), some(["one", "one", "mine"]));
    drop((ctx, server));
    store.close().unwrap();
    drop(store);

    // The index is made again from the journal, and gives the same.
    std::fs::remove_file(path.join("history.redb")).unwrap();
    let store = held::open_again(&disk, &path, NO_WAIT);
    let (server, ctx) = serve(&store);
    assert_eq!(names(&ctx), some(["one", "one", "mine"]));
    assert!(undo(&ctx, "u2").is_err());
    let refused = undo_own(&ctx, "u5").unwrap_err();
    assert!(refused.message.contains("conflicts"), "{refused:?}");
    // What the other node wrote is nobody's transaction, and no undo of the
    // first command takes it back either.
    let undo_first = UndoTransaction {
        transaction_id: "t0".into(),
    };
    let refused = undo_first.execute(command(&ctx, "ann", "u3")).unwrap_err();
    assert!(refused.message.contains("conflicts"), "{refused:?}");
    assert_eq!(names(&ctx), some(["one", "one", "mine"]));
    drop((ctx, server));
    held::close(store, &path);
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

const TYPES: [&str; 4] = ["Plan", "Draft", "Tick", "Step"];
const IDS: u64 = 3;

fn item(ty: &str, id: &str, name: &str) -> Arc<dyn AnyItem> {
    match ty {
        "Plan" => Arc::new(plan(id, name)),
        "Draft" => Arc::new(draft(id, name)),
        // A step is below the plan with its id.
        "Step" => Arc::new(step(id, id, name)),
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
        let step = ctx.entity_snapshot::<Step>(&StepId::from(id.as_str()));
        let names = [
            plan.map(|row| row.name.clone()),
            draft.map(|row| row.name.clone()),
            tick.map(|row| row.name.clone()),
            step.map(|row| row.name.clone()),
        ];
        for (ty, name) in TYPES.into_iter().zip(names) {
            if let Some(name) = name {
                found.insert((ty, id.clone()), name);
            }
        }
    }
    found
}

/// Commands that write rows of all kinds, undos of the last, and restarts
/// with and without the index, against a plain list of what each did. The
/// rows are under the private root and under one root for each plan. A step
/// is written only while its plan is there, so no removal takes one along.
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
                if draws.below(2) == 0 {
                    // The index is made again from the journal.
                    std::fs::remove_file(path.join("history.redb")).unwrap();
                }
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
                    let ty = TYPES[usize::try_from(draws.below(4)).unwrap()];
                    let id = format!("r{}", draws.below(IDS));
                    let plan = ("Plan", id.clone());
                    let has_plan = model.contains_key(&plan) || batch.contains_key(&plan);
                    let ty = if ty == "Step" && !has_plan {
                        "Draft"
                    } else {
                        ty
                    };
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
    // Each plan is under a root of its own, every step under the root of its
    // plan, and every draft under the private one.
    let ordered = other::in_order(journal);
    let root_of = |ty: &str, id: &str| other::root_of(journal, &ordered, ty, id).unwrap();
    for (ty, id) in &stored {
        let root = root_of(ty, id);
        match *ty {
            "Step" => assert_eq!(root, root_of("Plan", id), "seed {seed}"),
            "Plan" => assert!(matches!(root, Root::Thing(_)), "seed {seed}"),
            _ => assert!(matches!(root, Root::Principal(_)), "seed {seed}"),
        }
    }
    let plans = stored.iter().filter(|(ty, _)| *ty == "Plan").count();
    let written: BTreeSet<_> = stored.into_iter().map(|(_, id)| id).collect();
    assert_eq!(on_disk, written, "seed {seed}");
    assert_eq!(journal.chains().unwrap().len(), 1 + plans, "seed {seed}");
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
