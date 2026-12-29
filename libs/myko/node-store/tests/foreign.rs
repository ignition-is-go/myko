//! What entries of other nodes may do to a store, and what they may not.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;
mod outside;

use std::sync::Arc;

use myko::{
    command::CommandHandler as _,
    entities::undo::UndoLastTransaction,
    prelude::*,
    server::{HistoryFilter, HistoryUpdate},
    wire::MEventType,
};
use myko_entry::{
    Access, Began, Commands, Content, Delivery, Finish, FinishedTransactions, Grant, Group, Holder,
    Motion, NodeId, Root, Scope, Signer as _, Statement, TypeName,
};
use myko_node::{Build, LevelReading, Verdict};
use myko_permissions as _;
use myko_server::DurableStore as _;
use outside::{
    Peer, Site, Stranger, accepted, build, draft, here, part, plan, plan_of_another, row_draft,
    shared_with_a_peer, step,
};

/// A type of another package, below a root type of this one.
mod remark {
    use super::outside::plan::{Plan, PlanId};
    use myko::prelude::*;

    /// What the macro asks of the package that defines the type.
    macro_rules! env {
        ("CARGO_PKG_NAME") => {
            "a-second-package"
        };
        ("CARGO_PKG_VERSION_MAJOR") => {
            "3"
        };
    }

    #[myko_item(undoable)]
    pub struct Remark {
        #[belongs_to(Plan)]
        pub plan_id: PlanId,
        pub name: String,
    }
}
use remark::Remark;

/// A row between two plans.
mod span {
    use super::outside::plan::{Plan, PlanId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct Span {
        #[securable_via(Plan)]
        pub from: PlanId,
        #[securable_via(Plan)]
        pub to: PlanId,
        pub name: String,
    }
}
use span::Span;

fn span(id: &str, from: &str, to: &str, name: &str) -> Span {
    Span {
        id: id.into(),
        from: from.into(),
        to: to.into(),
        name: name.into(),
    }
}

/// Restarts of both kinds, with what holds before them and after each.
fn over_starts(site: &mut Site, holds: impl Fn(&Site, &str)) {
    holds(site, "live");
    site.restart();
    holds(site, "after a start");
    site.restart_without_the_index();
    holds(site, "after a start without the index");
}

// ---- local rows ----

#[test]
fn a_local_row_stays_under_the_private_root_whatever_a_peer_says_of_it() {
    let (mut site, mut peer, root) = shared_with_a_peer("fo-private");
    accepted(&site.receive(vec![peer.row(root, "Draft", "d", "theirs", &[])]));
    site.run("ann", "t2", |run| {
        run.emit_set(&draft("d", "mine again")).unwrap();
    });
    over_starts(&mut site, |site, when| {
        assert!(
            matches!(site.root_of("Draft", "d"), Root::Principal(_)),
            "{when}"
        );
        let name = site.name("Draft", "d");
        assert_eq!(name.as_deref(), Some("mine again"), "{when}");
        assert_eq!(site.history("Draft", "d"), ["mine again", "mine"], "{when}");
    });
}

#[test]
fn a_peer_does_not_make_a_row_of_a_local_type() {
    let (mut site, mut peer, root) = shared_with_a_peer("fo-local-rows");
    accepted(&site.receive(vec![
        peer.row(root, "Draft", "fresh", "theirs", &[]),
        peer.row(root, "Tick", "t", "theirs", &[]),
    ]));
    over_starts(&mut site, |site, when| {
        assert!(!site.has("Draft", "fresh"), "{when}");
        assert!(!site.has("Tick", "t"), "{when}");
        assert_eq!(
            site.page("Draft", "fresh").unwrap().total_count,
            0,
            "{when}"
        );
    });
}

/// The entries say what the row holds, so a merge would not change its value.
#[test]
fn nothing_from_outside_is_in_the_way_of_an_undo_of_a_local_row() {
    for by_peer in [true, false] {
        let (site, mut peer, root) = shared_with_a_peer("fo-undo-local");
        let entry = if by_peer {
            peer.row(root, "Draft", "d", "mine", &[])
        } else {
            let fields = [("name", "\"mine\"")];
            Stranger::new(1).change(root, site.owner(), here("Draft"), "d", &fields)
        };
        site.receive(vec![entry]);
        assert_eq!(site.undo("t-draft", "u"), Ok(1), "by a peer: {by_peer}");
        assert!(!site.has("Draft", "d"));
    }
}

// ---- shared rows ----

#[test]
fn an_entry_that_is_not_accepted_is_not_in_the_way_of_an_undo() {
    let (site, _, root) = shared_with_a_peer("fo-undo-shared");
    let fields = [("name", "\"one\"")];
    let entry = Stranger::new(1).change(root, site.owner(), here("Plan"), "p", &fields);
    let verdicts = site.receive(vec![entry]);
    assert!(!matches!(verdicts[..], [Verdict::Accepted]));
    assert_eq!(site.history("Plan", "p"), ["one"]);
    assert_eq!(site.undo("t-plan", "u"), Ok(1));
    assert!(!site.has("Plan", "p"));
}

/// A change of a peer that counts: seen by an undo when it is the later one,
/// and what an undo goes back to when it is the earlier one.
#[test]
fn a_change_of_a_peer_that_counts_is_part_of_the_row() {
    for is_later in [true, false] {
        let (mut site, mut peer, root) = shared_with_a_peer("fo-counts");
        let write = |site: &Site, tx: &str, name: &str| {
            site.run("ann", tx, |run| {
                run.emit_set(&step("s", "p", name)).unwrap();
            });
        };
        write(&site, "t0", "zero");
        let theirs = |site: &Site, peer: &mut Peer| {
            let records = site.disk.records();
            peer.hear(&records);
            let order = common::other::in_order(&records);
            let last = common::other::current(&order, "Step", "s", "name").unwrap();
            let fields = [("name", "\"theirs\"")];
            accepted(&site.receive(vec![peer.write_seen(
                root,
                here("Step"),
                "s",
                &fields,
                &[last],
            )]));
        };
        if is_later {
            write(&site, "t1", "one");
            theirs(&site, &mut peer);
            assert!(site.undo("t1", "u").unwrap_err().contains("conflict"));
            assert_eq!(site.history("Step", "s"), ["theirs", "one", "zero"]);
            site.restart();
            assert!(site.undo("t1", "u2").unwrap_err().contains("conflict"));
        } else {
            theirs(&site, &mut peer);
            write(&site, "t1", "one");
            assert_eq!(site.undo("t1", "u"), Ok(1));
            site.restart();
            assert_eq!(site.name("Step", "s").as_deref(), Some("theirs"));
        }
    }
}

/// Every row that is under the thing of a peer's plan and may not be there.
#[test]
fn an_entry_under_a_root_where_its_row_may_not_live_changes_nothing() {
    let (mut site, mut peer, root) = shared_with_a_peer("fo-places");
    let strange = TypeName {
        name: "NoSuchType".into(),
        ..here("Plan")
    };
    accepted(&site.receive(vec![
        peer.row(root, "Board", "b", "n", &[]),
        peer.row(root, "Step", "lost", "n", &[("planId", "\"nobody\"")]),
        peer.row(root, "Step", "none", "n", &[]),
        peer.write(root, strange, "x", &[("name", "\"n\"")]),
    ]));
    over_starts(&mut site, |site, when| {
        // It names no parent, so it is no whole row.
        assert!(!site.has("Step", "none"), "{when}");
        for (ty, id) in [("Board", "b"), ("Step", "lost")] {
            assert!(!site.has(ty, id), "{ty} {id} {when}");
            assert_eq!(
                site.page(ty, id).unwrap().total_count,
                0,
                "{ty} {id} {when}"
            );
        }
        assert_eq!(site.persist(&plan("p", "one"), MEventType::SET), Ok(()));
    });
}

// ---- the home of a row ----

#[test]
fn a_row_is_served_from_the_root_of_its_first_change() {
    let (mut site, _, own) = shared_with_a_peer("fo-home");
    let (mut other, root) = plan_of_another(&mut site, build(), here("Plan"));
    other.row(root, "Plan", "p", "theirs", &[]);
    other.row(root, "Step", "s", "theirs", &[("planId", "\"p\"")]);
    accepted(&site.receive(other.entries()));
    over_starts(&mut site, |site, when| {
        assert_eq!(site.name("Plan", "p").as_deref(), Some("one"), "{when}");
        assert_eq!(site.history("Plan", "p"), ["one"], "{when}");
        // Its parent is `p` of the other root, which is not served.
        assert!(!site.has("Step", "s"), "{when}");
    });
    site.run("ann", "t2", |run| {
        run.emit_set(&plan("p", "two")).unwrap();
    });
    assert_eq!(site.root_of("Plan", "p"), own);
    assert_eq!(site.undo("t2", "u1"), Ok(1));
    assert_eq!(site.undo("t-plan", "u2"), Ok(1));
}

#[test]
fn a_row_whose_home_is_the_root_of_somebody_else_is_theirs() {
    let (mut site, _, _) = shared_with_a_peer("fo-theirs");
    let (mut other, root) = plan_of_another(&mut site, build(), here("Plan"));
    other.row(root, "Plan", "q", "theirs", &[]);
    accepted(&site.receive(other.entries()));
    let refused = |site: &Site| {
        let kinds = [
            site.persist(&plan("q", "local"), MEventType::SET),
            site.persist(&plan("q", "local"), MEventType::DEL),
            site.persist(&step("x", "q", "local"), MEventType::SET),
        ];
        kinds.map(|told| told.unwrap_err())
    };
    let live = refused(&site);
    assert!(live[0].contains("another principal owns"), "{live:?}");
    site.flush();
    site.restart();
    assert_eq!(refused(&site), live);
    assert_eq!(site.name("Plan", "q").as_deref(), Some("theirs"));
}

/// The command is told. The store and every other command go on.
#[test]
fn a_command_that_writes_under_the_root_of_somebody_else_ends_alone() {
    let (mut site, _, _) = shared_with_a_peer("fo-command");
    let (mut other, root) = plan_of_another(&mut site, build(), here("Plan"));
    other.row(root, "Plan", "q", "theirs", &[]);
    accepted(&site.receive(other.entries()));
    let ctx = site.ctx();
    let run = common::user::command(&ctx, "ann", "t-x");
    let told = run.emit_set(&step("mine", "q", "n")).unwrap_err();
    assert!(told.message.contains("another principal owns"), "{told:?}");
    drop((run, ctx));
    site.run("ann", "t-y", |run| {
        run.emit_set(&draft("later", "n")).unwrap();
    });
    assert_eq!(site.store().status().failure, None);
    site.restart();
    assert!(site.has("Draft", "later"));
}

// ---- what comes in cannot stop a start ----

#[test]
fn a_fork_at_the_first_number_of_a_chain_does_not_stop_a_start() {
    for together in [true, false] {
        let (mut site, _, root) = shared_with_a_peer("fo-fork");
        let owner = site.owner();
        let one =
            |value| Stranger::new(5).change(root, owner, here("Step"), "f", &[("name", value)]);
        let (first, second) = (one("\"1\""), one("\"2\""));
        if together {
            site.receive(vec![first, second]);
        } else {
            site.receive(vec![first]);
            site.receive(vec![second]);
        }
        over_starts(&mut site, |site, when| {
            assert_eq!(site.name("Draft", "d").as_deref(), Some("mine"), "{when}");
            assert!(!site.has("Step", "f"), "{when}");
        });
        assert_eq!(site.undo("t-draft", "u"), Ok(1));
    }
}

#[test]
fn values_that_no_row_can_have_do_not_stop_a_start() {
    let (mut site, mut peer, root) = shared_with_a_peer("fo-values");
    accepted(&site.receive(vec![
        peer.write(root, here("Step"), "w1", &[("name", "{not json")]),
        peer.write(
            root,
            here("Step"),
            "w2",
            &[("id", "17"), ("planId", "[]"), ("name", "null")],
        ),
        peer.write(
            root,
            here("Step"),
            "w3",
            &[("planId", "\"p\""), ("name", "{not json")],
        ),
        peer.write(root, here("Plan"), "", &[("id", "\"\"")]),
        peer.write(
            root,
            here("Step"),
            "w4",
            &[("id", "\"else\""), ("planId", "\"p\""), ("name", "\"n\"")],
        ),
        // The id of a row that is here.
        peer.write(
            root,
            here("Plan"),
            "w5",
            &[("id", "\"p\""), ("name", "\"n\"")],
        ),
    ]));
    over_starts(&mut site, |site, when| {
        for id in ["w1", "w2", "w3", "w4", "else"] {
            assert!(!site.has("Step", id), "{id} {when}");
        }
        assert_eq!(site.name("Plan", "p").as_deref(), Some("one"), "{when}");
    });
    site.run("ann", "t9", |run| {
        run.emit_set(&step("t", "p", "ok")).unwrap();
    });
    assert_eq!(site.undo("t9", "u9"), Ok(1));
}

/// Two entries of one chain in the wrong order, and a third time again.
#[test]
fn entries_in_any_order_keep_the_index_and_the_positions() {
    let (mut site, mut peer, root) = shared_with_a_peer("fo-order");
    let mut entries: Vec<_> = (0..30)
        .map(|at| {
            let id = format!("s{at}");
            peer.row(root, "Step", &id, "n", &[("planId", "\"p\"")])
        })
        .collect();
    let first = entries.remove(0);
    accepted(&site.receive(vec![first.clone()]));
    entries.reverse();
    site.receive(entries.clone());
    assert_eq!(site.undo("t-draft", "u"), Ok(1), "the index was given up");
    let order = |site: &Site| {
        let records = common::other::in_order(&site.disk.records());
        let ids = records.iter().map(|record| record.header().id());
        ids.collect::<Vec<_>>()
    };
    let before = order(&site);
    entries.push(first);
    site.receive(entries);
    assert_eq!(order(&site), before);
    over_starts(&mut site, |site, when| {
        for at in 0..30 {
            // What an entry that was accepted later says, this server shows
            // after its next start.
            if when != "live" {
                assert!(site.has("Step", &format!("s{at}")), "s{at} {when}");
            }
            let shown = site.history("Step", &format!("s{at}"));
            assert_eq!(shown, ["n"], "s{at} {when}");
        }
    });
}

// ---- levels ----

/// The root of another person is at a level that this build does not read.
#[test]
fn a_root_at_a_later_level_closes_its_own_rows_only() {
    let (mut site, _, _) = shared_with_a_peer("fo-level");
    let ours = here("Plan");
    let reading = |major| Build::opaque().reading(&ours.package, major);
    let later = TypeName {
        major: ours.major + 1,
        ..ours.clone()
    };
    let (mut other, root) = plan_of_another(&mut site, reading(ours.major + 1), later.clone());
    other.write(root, later, "q", &[("id", "\"q\""), ("name", "\"n\"")]);
    site.receive(other.entries());
    assert_eq!(site.undo("t-draft", "u0"), Ok(1));
    site.run("ann", "t3", |run| {
        run.emit_set(&draft("d", "three")).unwrap();
        run.emit_set(&plan("p", "three")).unwrap();
    });
    // The build of the other person raises the level with a decision.
    let mut other = other.restarted(reading(ours.major + 2));
    let raises = std::iter::once((ours.package.clone(), ours.major + 2)).collect();
    let (levels, version) = other.node.draft_levels(root, &raises).unwrap();
    let decided = other.node.decide(root, Motion::from(&levels), version);
    drop(decided.unwrap());
    site.receive(other.entries());
    assert_eq!(site.undo("t3", "u1"), Ok(2), "live");
    over_starts(&mut site, |site, when| {
        assert_eq!(site.history("Plan", "p").len(), 3, "{when}");
        assert!(!site.has("Plan", "q"), "{when}");
    });
    site.run("ann", "t4", |run| {
        run.emit_set(&plan("p", "four")).unwrap();
        // The root of this one is new.
        run.emit_set(&plan("new", "four")).unwrap();
    });
    let last = UndoLastTransaction {}.execute(common::user::command(&site.ctx(), "ann", "u2"));
    assert!(last.unwrap().is_some());
    assert_eq!(site.name("Plan", "p").as_deref(), Some("one"));
}

// ---- what stands may change later ----

/// The first change of the plan came before the grant that it needs. It counts
/// once that is here, and it is the first, so its root is the home of the plan.
#[test]
fn a_row_moves_when_an_earlier_change_of_it_begins_to_count() {
    let mut site = Site::new("fo-moves");
    let (mut other, root) = plan_of_another(&mut site, build(), here("Plan"));
    let before = other.entries();
    let mut late = Peer::new(33);
    let holder = Holder::Node(NodeId::of_first_key(&late.key.public()));
    let grant = Grant {
        holder,
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    };
    let grant = other.node.state(root, Statement::Grant(grant)).unwrap();
    late.grants.insert(root, grant.header().id());
    late.hear(other.node.journal());
    let first = late.row(root, "Plan", "x", "theirs", &[]);
    accepted(&site.receive(before));
    site.receive(vec![first]);
    site.run("ann", "t", |run| {
        run.emit_set(&plan("x", "mine")).unwrap();
    });
    assert_eq!(site.history("Plan", "x"), ["mine"]);
    let told = site.store().status().outside;
    assert_eq!(told, [("the node did not accept it", 1)].into());
    accepted(&site.receive(vec![Delivery::Full(grant).encode()]));
    over_starts(&mut site, |site, when| {
        assert_eq!(site.history("Plan", "x"), ["theirs"], "{when}");
        let told = site.store().status().outside;
        assert_eq!(
            told,
            [("the row is under another root", 1)].into(),
            "{when}"
        );
    });
    assert_eq!(site.name("Plan", "x").as_deref(), Some("theirs"));
}

/// A write of this server goes by the row that it shows. It says the value
/// also when an entry that does not count said the same before.
#[test]
fn a_write_does_not_rely_on_what_does_not_count() {
    for journal_fails in [false, true] {
        let (mut site, mut peer, root) = shared_with_a_peer("fo-relies");
        site.run("ann", "t1", |run| {
            run.emit_set(&step("s", "p", "one")).unwrap();
        });
        peer.hear(&site.disk.records());
        let shown = peer.shown(root, "Step", "s");
        let fields = [("planId", "\"nobody\""), ("name", "\"theirs\"")];
        accepted(&site.receive(vec![peer.write_seen(
            root,
            here("Step"),
            "s",
            &fields,
            &shown,
        )]));
        if journal_fails {
            let failures = site.disk.failures();
            site.disk.set(|disk| disk.fail = true);
            // The node decides the level of the second package under the new
            // root, and stores that at once. So it is the node that fails.
            let ctx = site.ctx();
            let run = common::user::command(&ctx, "ann", "t-new");
            let rows: Vec<Arc<dyn AnyItem>> =
                vec![Arc::new(plan("new", "n")), Arc::new(remark("r", "new"))];
            run.emit_set_any_batch(rows).unwrap();
            drop((run, ctx));
            site.disk.until_failures(failures + 1);
            site.disk.set(|disk| disk.fail = false);
            site.flush();
        }
        site.run("ann", "t2", |run| {
            run.emit_set(&step("s", "p", "theirs")).unwrap();
        });
        over_starts(&mut site, |site, when| {
            let name = site.name("Step", "s");
            assert_eq!(name.as_deref(), Some("theirs"), "{when}, {journal_fails}");
            assert_eq!(site.history("Step", "s"), ["theirs", "one"], "{when}");
        });
    }
}

// ---- places ----

/// A removed row keeps its root, and what is written below it goes there.
#[test]
fn a_write_below_a_removed_parent_goes_under_the_root_that_it_had() {
    let mut site = Site::new("fo-removed");
    let set = MEventType::SET;
    site.persist(&plan("p", "one"), set).unwrap();
    site.persist(&step("s", "p", "one"), set).unwrap();
    site.persist(&step("s", "p", "one"), MEventType::DEL)
        .unwrap();
    site.persist(&plan("p", "one"), MEventType::DEL).unwrap();
    site.flush();
    let root = site.root_of("Plan", "p");
    site.persist(&step("late", "p", "n"), set).unwrap();
    site.persist(&step("s", "p", "n"), set).unwrap();
    site.persist(&part("late", "s", "n"), set).unwrap();
    site.flush();
    for (ty, id) in [("Step", "late"), ("Step", "s"), ("Part", "late")] {
        assert_eq!(site.roots_of(ty, id), [root].into(), "{ty} {id}");
    }
    assert!(site.store().status().not_copied.is_empty());
    site.restart();
    // It comes back under the root that it had, and so does what is below.
    site.run("ann", "back", |run| {
        run.emit_set(&plan("p", "back")).unwrap();
        run.emit_set(&step("s", "p", "back")).unwrap();
    });
    assert_eq!(site.root_of("Plan", "p"), root);
    assert_eq!(site.root_of("Step", "s"), root);
}

#[test]
fn an_operation_whose_every_write_has_no_place_says_so() {
    let mut site = Site::new("fo-refused");
    let (mut other, root) = plan_of_another(&mut site, build(), here("Plan"));
    other.row(root, "Plan", "q", "theirs", &[]);
    accepted(&site.receive(other.entries()));
    let ctx = site.ctx();
    let run = common::user::command(&ctx, "ann", "t");
    let (said, unstored) = ctx.operate(|| run.emit_set(&step("s", "q", "x")));
    let said = said.unwrap_err().message;
    let end = format!("{:?}", unstored.wait().unwrap_err());
    assert!(said.contains("another principal owns"), "{said}");
    assert!(end.contains("another principal owns"), "{end}");
}

#[test]
fn a_batch_finds_a_parent_that_comes_later_in_it() {
    let mut site = Site::new("fo-batch");
    site.run("ann", "t", |run| {
        let rows: Vec<Arc<dyn AnyItem>> = vec![
            Arc::new(part("c", "b", "n")),
            Arc::new(step("b", "a", "n")),
            Arc::new(plan("a", "n")),
        ];
        run.emit_set_any_batch(rows).unwrap();
    });
    let root = site.root_of("Plan", "a");
    assert_eq!(site.root_of("Step", "b"), root);
    assert_eq!(site.root_of("Part", "c"), root);
    site.restart();
    assert!(site.has("Part", "c"));
}

/// A store writes below a row that it only knows from a peer.
#[test]
fn a_row_that_came_live_is_a_parent_at_once() {
    let (mut site, mut peer, root) = shared_with_a_peer("fo-parent");
    let theirs = peer.row(root, "Step", "s", "theirs", &[("planId", "\"p\"")]);
    accepted(&site.receive(vec![theirs]));
    site.persist(&part("mine", "s", "n"), MEventType::SET)
        .unwrap();
    site.flush();
    assert_eq!(site.root_of("Part", "mine"), root);
    site.restart();
    assert!(site.has("Part", "mine"));
}

/// A root of this store is at a level that this build does not read.
#[test]
fn a_root_of_this_store_at_a_later_level_closes_its_own_rows_only() {
    let (mut site, _, root) = shared_with_a_peer("fo-own-level");
    site.run("ann", "t1", |run| {
        run.emit_set(&plan("q", "one")).unwrap();
    });
    let ours = here("Plan");
    let later = build().reading(&ours.package, ours.major + 1);
    site.as_node_of(later, |node| {
        common::raise(node, root, &ours.package, ours.major + 1);
    });
    let set = MEventType::SET;
    site.persist(&plan("p", "two"), set).unwrap_err();
    for name in ["two", "three"] {
        site.persist(&plan("q", name), set).unwrap();
        // The root of this one is new, the first time.
        site.persist(&plan("new", name), set).unwrap();
        site.flush();
    }
    site.restart();
    for id in ["q", "new"] {
        assert_eq!(site.name("Plan", id).as_deref(), Some("three"), "{id}");
    }
}

fn remark(id: &str, plan: &str) -> Remark {
    Remark {
        id: id.into(),
        plan_id: plan.into(),
        name: "n".into(),
    }
}

#[test]
fn a_new_root_has_the_level_of_each_package_of_the_build_that_founds_it() {
    // A node with a grant cannot give a package its level under the root,
    // so the owner does it for every package when it founds the root, also
    // for one that it writes no row of.
    for both in [false, true] {
        let mut site = Site::new("fo-levels");
        site.run("ann", "t", |run| {
            run.emit_set(&plan("p", "n")).unwrap();
            if both {
                run.emit_set(&remark("r", "p")).unwrap();
            }
        });
        let root = site.root_of("Plan", "p");
        let private = Root::Principal(site.owner());
        // Before a start, which decides the levels that a root lacks.
        site.as_node(|node| {
            for name in ["Plan", "Remark"] {
                let package = here(name).package;
                let level = node.level(&root, &package);
                assert_eq!(level, node.level(&private, &package), "{name}");
                assert!(matches!(level, LevelReading::At(_)), "{name}: {level:?}");
            }
        });
    }
}

// ---- history and the feed ----

#[test]
fn the_feed_gives_what_counts_and_nothing_else() {
    let (site, mut peer, root) = shared_with_a_peer("fo-feed");
    let history = site.store().history().unwrap();
    let filter = HistoryFilter {
        item_types: vec!["Step".into(), "Draft".into()],
        entities: vec![],
    };
    let mut feed = history.subscribe_history(filter).unwrap();
    let fields = [("planId", "\"p\""), ("name", "\"n\"")];
    let owner = site.owner();
    site.receive(vec![
        Stranger::new(2).change(root, owner, here("Step"), "aside", &fields),
        peer.row(root, "Draft", "local", "n", &[]),
        peer.row(root, "Step", "theirs", "n", &[("planId", "\"p\"")]),
    ]);
    site.run("ann", "t", |run| {
        run.emit_set(&draft("mine", "n")).unwrap();
    });
    let mut seen = Vec::new();
    for _ in 0..200 {
        match feed.poll(std::time::Duration::from_millis(50)).unwrap() {
            HistoryUpdate::Rows(rows) => {
                let ids = rows
                    .iter()
                    .map(|row| row.event.as_ref().unwrap().event.item["id"].clone());
                seen.extend(ids.map(|id| id.as_str().unwrap_or_default().to_owned()));
            }
            HistoryUpdate::Idle if !seen.is_empty() => break,
            _ => {}
        }
    }
    // It begins with what is there.
    assert_eq!(seen, ["d", "theirs", "mine"]);
}

/// Another node says that it has a command that did not end, and which of its
/// transactions ended. A person here has neither.
#[test]
fn what_another_node_says_of_its_commands_is_not_of_this_store() {
    let (mut site, _, root) = shared_with_a_peer("fo-commands");
    let mut stranger = Stranger::new(4);
    let node = NodeId::of_first_key(&stranger.key.public());
    let fields = [("planId", "\"p\""), ("name", "\"n\"")];
    let began = Began {
        command: Group([7; 16]),
        name: "Theirs".into(),
        transaction: "t-theirs".into(),
        user: Some("ann".into()),
        entries: vec![(1, 1)],
    };
    let commands = Commands::new(node, vec![began], vec![], vec![]).unwrap();
    let finish = Finish {
        transaction: "t-theirs".into(),
        user: "ann".into(),
    };
    let finished = FinishedTransactions::new(node, vec![finish]).unwrap();
    let entries = vec![
        stranger.change(root, site.owner(), here("Step"), "x", &fields),
        stranger.says(root, &Content::Commands(commands)),
        stranger.says(root, &Content::FinishedTransactions(finished)),
    ];
    site.receive(entries);
    over_starts(&mut site, |site, when| {
        assert!(site.ctx().interrupted_commands().is_empty(), "{when}");
        let history = site.store().history().unwrap();
        assert!(!history.transaction_exists("t-theirs").unwrap(), "{when}");
    });
}

/// A command that a crash cut began at the first of its statements, under
/// whichever root that is.
#[test]
fn a_command_over_two_roots_began_at_its_first_statement() {
    let (mut site, _, root) = shared_with_a_peer("fo-began");
    let private = Root::Principal(site.owner());
    site.as_node(|node| {
        let mut says = |under, ty, tx: &str, group| {
            let group = Group([group; 16]);
            let entry = node
                .write_seen_from(under, row_draft(ty, tx, "n"), None, Some(group))
                .unwrap();
            let number = entry.header().number().unwrap().get();
            let began = Began {
                command: group,
                name: "Cut".into(),
                transaction: tx.into(),
                user: Some("ann".into()),
                entries: vec![(number, number)],
            };
            let said = node.state_commands(under, vec![began], vec![], vec![]);
            said.unwrap();
        };
        says(private, "Draft", "t-first", 1);
        says(private, "Draft", "t-second", 2);
        says(root, "Plan", "t-first", 1);
    });
    over_starts(&mut site, |site, when| {
        let listed = site.ctx().interrupted_commands();
        let listed: Vec<_> = listed
            .iter()
            .map(|command| (&*command.transaction_id, command.rows.len()))
            .collect();
        assert_eq!(listed, [("t-first", 2), ("t-second", 1)], "{when}");
    });
}

/// A peer sends rows of a type and an id that this node has under another
/// root. The rows of this node stay as they are: under the root of its plan,
/// under the private root, and a row of a type that stays with the server.
#[test]
fn a_row_of_this_node_stays_when_a_peer_sends_one_with_its_type_and_id() {
    let (mut site, _, own) = shared_with_a_peer("fo-same-id");
    let private = Root::Principal(site.owner());
    let (mut other, root) = plan_of_another(&mut site, build(), here("Plan"));
    // The plan `x` is not there yet, so the second step stays with the server.
    site.run("ann", "t-steps", |run| {
        run.emit_set(&step("s", "p", "mine")).unwrap();
        run.emit_set(&step("early", "x", "mine")).unwrap();
    });
    assert_eq!(site.root_of("Step", "s"), own);
    assert_eq!(site.root_of("Step", "early"), private);
    other.row(root, "Plan", "x", "theirs", &[]);
    other.row(root, "Step", "s", "theirs", &[("planId", "\"x\"")]);
    other.row(root, "Step", "early", "theirs", &[("planId", "\"x\"")]);
    other.row(root, "Draft", "d", "theirs", &[]);
    accepted(&site.receive(other.entries()));
    over_starts(&mut site, |site, when| {
        for (ty, id) in [("Step", "s"), ("Step", "early"), ("Draft", "d")] {
            assert_eq!(
                site.name(ty, id).as_deref(),
                Some("mine"),
                "{ty} {id} {when}"
            );
            assert_eq!(site.history(ty, id), ["mine"], "{ty} {id} {when}");
        }
    });
    assert_eq!(site.name("Plan", "x").as_deref(), Some("theirs"));
    // The plan of the step is under a root now, and the step is not. The
    // store counts it.
    let stays: Vec<_> = site.store().status().not_copied.into_iter().collect();
    assert_eq!(stays, [("Step".to_owned(), 1)]);
    // What this node writes goes where its row is.
    site.run("ann", "t-again", |run| {
        run.emit_set(&step("early", "x", "again")).unwrap();
        run.emit_set(&step("s", "p", "again")).unwrap();
    });
    assert_eq!(site.root_of("Step", "early"), private);
    assert_eq!(site.root_of("Step", "s"), own);
    assert_eq!(site.name("Step", "early").as_deref(), Some("again"));
}

/// A row keeps the root of its first write. While only this server holds
/// the root, a write that names another parent is taken, and the root can be
/// given to nobody else from then on. Once a node of another principal holds
/// a root, a write that names another parent is refused, and says why.
#[test]
fn a_parent_changes_only_while_nobody_else_holds_the_root() {
    let mut site = Site::new("fo-moves");
    site.run("ann", "t-plans", |run| {
        run.emit_set(&plan("p", "one")).unwrap();
        run.emit_set(&plan("q", "two")).unwrap();
        run.emit_set(&plan("o", "three")).unwrap();
        run.emit_set(&step("s", "p", "n")).unwrap();
        run.emit_set(&step("t", "p", "n")).unwrap();
        run.emit_set(&step("m", "o", "n")).unwrap();
    });
    let (p, q) = (site.root_of("Plan", "p"), site.root_of("Plan", "q"));
    let o = site.root_of("Plan", "o");
    // Nobody else holds `o`. The step leaves it and comes back.
    assert_eq!(
        site.persist(&step("m", "q", "moved"), MEventType::SET),
        Ok(())
    );
    assert_eq!(
        site.persist(&step("m", "o", "back"), MEventType::SET),
        Ok(())
    );
    site.flush();
    assert_eq!(site.root_of("Step", "m"), o);
    let peer = Peer::new(9);
    let told = site.give("Plan", "o", &peer).unwrap_err();
    assert!(told.contains("Plan o is not given"), "{told}");
    assert!(told.contains("(1 Step)"), "{told}");
    assert!(!site.as_node(|node| node.is_held_outside(&o).unwrap()));

    assert_eq!(site.give("Plan", "p", &peer), Ok(()));
    assert!(site.as_node(|node| node.is_held_outside(&p).unwrap()));
    let refused = |site: &Site| {
        for moved in [step("s", "q", "moved"), step("s", "nobody", "moved")] {
            let told = site.persist(&moved, MEventType::SET).unwrap_err();
            assert!(told.contains("keeps the root"), "{told}");
            assert!(told.contains("a row with a new id"), "{told}");
            assert!(told.contains("Step s"), "{told}");
        }
        // Under its root, and under a root that nobody else holds.
        assert_eq!(
            site.persist(&step("s", "p", "stays"), MEventType::SET),
            Ok(())
        );
        assert_eq!(
            site.persist(&step("n", "q", "new"), MEventType::SET),
            Ok(())
        );
        assert_eq!(
            site.persist(&step("n", "p", "moved"), MEventType::SET),
            Ok(())
        );
        assert_eq!(
            site.persist(&step("n", "q", "back"), MEventType::SET),
            Ok(())
        );
    };
    refused(&site);
    site.flush();
    site.restart();
    refused(&site);
    site.flush();
    assert_eq!(site.root_of("Step", "s"), p);
    assert_eq!(site.root_of("Step", "n"), q);
}

/// A row that is written below a row which left its root goes under that
/// root too, and the permission check puts it elsewhere. The root is not
/// given while the row that left is under it.
#[test]
fn a_root_with_a_row_that_left_is_not_given_and_neither_is_what_is_below_it() {
    let mut site = Site::new("fo-below-left");
    site.run("ann", "t1", |run| {
        run.emit_set(&plan("p", "one")).unwrap();
        run.emit_set(&plan("q", "two")).unwrap();
        run.emit_set(&step("s", "p", "in p")).unwrap();
    });
    site.run("ann", "t2", |run| {
        run.emit_set(&step("s", "q", "moved to q")).unwrap();
    });
    let p = site.root_of("Plan", "p");
    let peer = Peer::new(9);
    let refused = |site: &mut Site| {
        let told = site.give("Plan", "p", &peer).unwrap_err();
        assert!(told.contains("(1 Step)"), "{told}");
        assert!(!site.as_node(|node| node.is_held_outside(&p).unwrap()));
    };
    refused(&mut site);
    assert_eq!(
        site.persist(&part("late", "s", "of q"), MEventType::SET),
        Ok(())
    );
    site.flush();
    assert_eq!(site.root_of("Part", "late"), p);
    refused(&mut site);
    site.restart_without_the_index();
    refused(&mut site);
}

/// What the owner of this store wrote under a root of its own counts on its
/// nodes, whatever comes later. A row names an own plan and one that is not
/// there. Then another principal shares a plan with that id, or one with
/// another id.
#[test]
fn what_the_owner_wrote_under_its_own_root_counts_whatever_comes_later() {
    for comes in ["x", "y"] {
        let mut site = Site::new("fo-own-counts");
        site.run("ann", "t1", |run| {
            run.emit_set(&plan("p", "one")).unwrap();
            run.emit_set(&span("a", "p", "x", "mine")).unwrap();
            run.emit_set(&span("b", "p", "p", "first")).unwrap();
        });
        site.run("ann", "t2", |run| {
            run.emit_set(&span("b", "p", "x", "second")).unwrap();
        });
        let (mut other, root) = plan_of_another(&mut site, build(), here("Plan"));
        other.row(root, "Plan", comes, "theirs", &[]);
        accepted(&site.receive(other.entries()));
        over_starts(&mut site, |site, when| {
            let said = format!("the plan {comes} came, {when}");
            // A start serves the plan of the other principal.
            let plan = site.name("Plan", comes);
            assert!(
                when == "live" || plan.as_deref() == Some("theirs"),
                "{said}"
            );
            assert_eq!(site.name("Span", "a").as_deref(), Some("mine"), "{said}");
            assert_eq!(site.name("Span", "b").as_deref(), Some("second"), "{said}");
            assert_eq!(site.history("Span", "a").len(), 1, "{said}");
            assert_eq!(site.history("Span", "b").len(), 2, "{said}");
            assert_eq!(site.store().status().failure, None, "{said}");
        });
        // The row is the owner's to change as before.
        assert_eq!(
            site.persist(&span("a", "p", "p", "again"), MEventType::SET),
            Ok(())
        );
    }
}
