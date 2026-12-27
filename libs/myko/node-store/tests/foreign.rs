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
    Began, Commands, Content, Finish, FinishedTransactions, Group, Motion, NodeId, Root,
    Signer as _, TypeName,
};
use myko_node::{Build, Verdict};
use myko_permissions as _;
use myko_server::DurableStore as _;
use outside::{
    Peer, Site, Stranger, accepted, build, draft, here, part, plan, plan_of_another,
    shared_with_a_peer, step,
};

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
    let raises = [(ours.package.clone(), ours.major + 2)]
        .into_iter()
        .collect();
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
    });
    let last = UndoLastTransaction {}.execute(common::user::command(&site.ctx(), "ann", "u2"));
    assert!(last.unwrap().is_some());
    assert_eq!(site.name("Plan", "p").as_deref(), Some("one"));
}

// ---- places ----

#[test]
fn a_write_below_a_removed_parent_is_refused() {
    let mut site = Site::new("fo-removed");
    let set = MEventType::SET;
    site.persist(&plan("p", "one"), set).unwrap();
    site.persist(&step("s", "p", "one"), set).unwrap();
    site.persist(&step("s", "p", "one"), MEventType::DEL)
        .unwrap();
    site.persist(&plan("p", "one"), MEventType::DEL).unwrap();
    let below = |site: &Site| {
        let told = site.persist(&step("late", "p", "n"), set).unwrap_err();
        assert!(told.contains("removed"), "{told}");
        // One that was there once is written again with its parent, not alone.
        site.persist(&step("s", "p", "n"), set).unwrap_err();
        site.persist(&part("late", "s", "n"), set).unwrap_err();
    };
    below(&site);
    site.flush();
    site.restart();
    below(&site);
    let root = site.root_of("Plan", "p");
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
    let site = Site::new("fo-refused");
    let ctx = site.ctx();
    let run = common::user::command(&ctx, "ann", "t");
    let (said, unstored) = ctx.operate(|| run.emit_set(&step("s", "nobody", "x")));
    let said = said.unwrap_err().message;
    let end = format!("{:?}", unstored.wait().unwrap_err());
    assert!(said.contains("nobody"), "{said}");
    assert!(end.contains("nobody"), "{end}");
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

#[test]
fn a_new_root_has_the_level_of_each_package_that_is_written_in_it() {
    let mut site = Site::new("fo-levels");
    site.run("ann", "t", |run| {
        run.emit_set(&plan("p", "n")).unwrap();
    });
    let root = site.root_of("Plan", "p");
    let ours = here("Plan");
    let level = site.as_node(|node| node.level(&root, &ours.package));
    assert!(
        !matches!(level, myko_node::LevelReading::Unrecorded),
        "{level:?}"
    );
    let private = Root::Principal(site.owner());
    let of_private = site.as_node(|node| node.level(&private, &ours.package));
    assert_eq!(level, of_private);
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
