//! What an undo, an ordinary write and a start do with a row that would lose
//! what it stands on: the ends of an edge, a row that it belongs to or refers
//! to, and the list of its owner.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::needless_pass_by_value
)]

#[path = "common/mod.rs"]
mod support;
#[path = "common/workshop.rs"]
mod workshop;

use std::sync::Arc;

use myko::{item::AnyItem, prelude::EventPublishing as _, server::NotLoaded};
use support::user;
use workshop::*;

type Item = Arc<dyn AnyItem>;
type Done = Result<String, String>;

fn room(id: &str) -> QRoom {
    QRoom {
        id: id.into(),
        n: 0,
    }
}
fn owner(id: &str) -> QOwner {
    QOwner {
        id: id.into(),
        room: "a".into(),
        n: 0,
    }
}
fn boxed(id: &str, room: &str) -> QBox {
    QBox {
        id: id.into(),
        room_id: room.into(),
        n: 0,
    }
}
fn leaf(id: &str, room: &str, of: &str) -> QLeaf {
    QLeaf {
        id: id.into(),
        room_id: room.into(),
        box_id: of.into(),
        n: 0,
    }
}
fn wire(id: &str, room: &str, from: &str, to: &str) -> QWire {
    QWire {
        id: id.into(),
        room_id: room.into(),
        from_id: from.into(),
        to_id: to.into(),
        n: 0,
    }
}
fn tie(id: &str, room: &str, wire: &str, to: &str) -> QTie {
    QTie {
        id: id.into(),
        room_id: room.into(),
        from_id: wire.into(),
        to_id: to.into(),
    }
}
fn part(id: &str, room: &str) -> QPart {
    QPart {
        id: id.into(),
        room_id: room.into(),
        n: 0,
    }
}
fn case(id: &str, room: &str, items: &[&str]) -> QCase {
    QCase {
        id: id.into(),
        room_id: room.into(),
        items: items.iter().map(|id| (*id).into()).collect(),
        n: 0,
    }
}
fn pin(id: &str) -> QPin {
    QPin {
        id: id.into(),
        room_id: "a".into(),
        n: 0,
    }
}
fn bin(owner: &str, items: &[&str]) -> QBin {
    QBin {
        id: "bin".into(),
        room_id: "a".into(),
        owner_id: owner.into(),
        items: items.iter().map(|id| (*id).into()).collect(),
    }
}
fn bead(id: &str) -> QBead {
    QBead {
        id: id.into(),
        n: 0,
    }
}
fn chain(id: &str, items: &[&str]) -> QChain {
    QChain {
        id: id.into(),
        items: items.iter().map(|id| (*id).into()).collect(),
        n: 0,
    }
}
fn rope(from: &str, to: &str, n: u64) -> QRope {
    QRope {
        id: "r".into(),
        from_id: from.into(),
        to_id: to.into(),
        n,
    }
}
fn point(room: &str, target: &str, n: u64) -> QPoint {
    QPoint {
        id: "p".into(),
        room_id: room.into(),
        target: target.into(),
        n,
    }
}

/// A node with the rooms `a` and `b`.
fn world(name: &str) -> World {
    let world = World::new(name);
    for id in ["a", "b"] {
        world.set("carol", id, "", room(id)).unwrap();
    }
    world
}

/// The rows, without the rooms `a` and `b`.
fn rows(world: &World) -> Vec<String> {
    let mut rows = world.names();
    rows.retain(|row| !["QRoom:a@root", "QRoom:b@root"].contains(&row.as_str()));
    rows
}

/// The node starts again and has these rows, before and after.
fn holds(world: &mut World, expected: &[&str]) {
    assert_eq!(rows(world), expected, "before the start");
    world.restart().unwrap();
    assert_eq!(rows(world), expected, "after the start");
}

fn refused<T: std::fmt::Debug>(done: Result<T, String>, names: &[&str]) {
    let why = done.unwrap_err();
    for name in names {
        assert!(why.contains(name), "it does not name {name}: {why}");
    }
}

fn replace(world: &World, room: &str, set: Vec<Item>, del: Vec<Item>) -> Result<(), String> {
    let command = user::command(&world.at(room).unwrap(), "alice", "replace");
    let done = command.emit_replace_any_batch(set, del);
    drop(command);
    world.settle();
    done.map_err(|error| error.message)
}

/// Alice made the box x in room a and moved it to room b.
fn moved_box(name: &str) -> World {
    let world = world(name);
    world.set("alice", "make", "a", boxed("x", "a")).unwrap();
    world.set("alice", "move", "b", boxed("x", "b")).unwrap();
    assert_eq!(rows(&world), ["QBox:x@b"], "it left room a");
    world
}

#[test]
fn the_undo_of_a_move_is_refused_while_an_edge_needs_the_row_there() {
    let mut world = moved_box("move-wire");
    world
        .set("bob", "w", "b", wire("w", "b", "x", "x"))
        .unwrap();
    refused(world.undo("alice", "u", &["move"]), &["QWire:w", "QBox:x"]);
    holds(&mut world, &["QBox:x@b", "QWire:w@b"]);
}

#[test]
fn the_undo_of_a_move_takes_the_edge_along_that_it_removes() {
    let mut world = moved_box("move-own-wire");
    world
        .set("alice", "w", "b", wire("w", "b", "x", "x"))
        .unwrap();
    world.undo("alice", "u", &["w", "move"]).unwrap();
    holds(&mut world, &["QBox:x@a"]);
}

/// What belongs to a row finds it in every room.
#[test]
fn the_undo_of_a_move_leaves_what_belongs_to_the_row() {
    let mut world = moved_box("move-leaf");
    world.set("bob", "l", "b", leaf("l", "b", "x")).unwrap();
    world.undo("alice", "u", &["move"]).unwrap();
    holds(&mut world, &["QBox:x@a", "QLeaf:l@b"]);
}

#[test]
fn a_move_by_a_command_is_refused_while_an_edge_needs_the_row_there() {
    let mut world = moved_box("plain-move");
    world
        .set("bob", "w", "b", wire("w", "b", "x", "x"))
        .unwrap();
    let back = world.set("alice", "back", "a", boxed("x", "a"));
    refused(back, &["QWire:w", "QBox:x"]);
    holds(&mut world, &["QBox:x@b", "QWire:w@b"]);
}

/// The room gets the wire behind the shared row, when nothing can refuse it.
#[test]
fn a_batch_that_begins_with_a_shared_row_is_refused_for_its_edge() {
    let mut world = world("behind-shared");
    let rows: Vec<Item> = vec![
        Arc::new(owner("o")),
        Arc::new(boxed("y", "b")),
        Arc::new(wire("w", "a", "x", "x")),
    ];
    let command = user::command(world.ctx(), "alice", "batch");
    let done = command.emit_set_any_batch(rows).map_err(|e| e.message);
    drop(command);
    world.settle();
    refused(done, &["QWire:w", "QBox:x"]);
    holds(&mut world, &[]);
}

#[test]
fn an_edge_moves_with_its_ends_in_one_write() {
    let mut world = moved_box("move-both");
    world
        .set("bob", "w", "b", wire("w", "b", "x", "x"))
        .unwrap();
    let command = user::command(world.ctx(), "alice", "both");
    let both: Vec<Item> = vec![
        Arc::new(wire("w", "a", "x", "x")),
        Arc::new(boxed("x", "a")),
    ];
    command.emit_set_any_batch(both).unwrap();
    drop(command);
    world.settle();
    holds(&mut world, &["QBox:x@a", "QWire:w@a"]);
}

#[test]
fn a_command_does_not_set_an_edge_at_a_row_that_it_deletes() {
    let mut world = world("edge-at-deleted");
    world.set("carol", "x", "a", boxed("x", "a")).unwrap();
    let done = replace(
        &world,
        "a",
        vec![Arc::new(wire("w", "a", "x", "x"))],
        vec![Arc::new(boxed("x", "a"))],
    );
    refused(done, &["QWire:w", "QBox:x"]);
    holds(&mut world, &["QBox:x@a"]);
}

#[test]
fn a_command_does_not_set_a_shared_edge_at_a_row_that_it_deletes() {
    let mut world = world("shared-edge-at-deleted");
    world.set("carol", "q", "", bead("q")).unwrap();
    world.set("carol", "p", "", bead("p")).unwrap();
    world
        .set("carol", "keep", "", chain("c", &["p", "q"]))
        .unwrap();
    let done = replace(
        &world,
        "",
        vec![Arc::new(rope("p", "q", 0))],
        vec![Arc::new(bead("q"))],
    );
    refused(done, &["QRope:r", "QBead:q"]);
    holds(
        &mut world,
        &["QBead:p@root", "QBead:q@root", "QChain:c@root"],
    );
}

/// The order in which a store hands rows over says nothing of the order in
/// which they were written, so an edge can come before the edge that it ends
/// at.
#[test]
fn an_edge_at_an_edge_is_there_after_a_start() {
    let mut world = world("edge-at-edge");
    world.set("bob", "x", "a", boxed("x", "a")).unwrap();
    world
        .set("bob", "w", "a", wire("w", "a", "x", "x"))
        .unwrap();
    for id in ["t1", "t2", "t3", "t4"] {
        world.set("bob", id, "a", tie(id, "a", "w", "x")).unwrap();
    }
    let all = [
        "QBox:x@a",
        "QTie:t1@a",
        "QTie:t2@a",
        "QTie:t3@a",
        "QTie:t4@a",
        "QWire:w@a",
    ];
    holds(&mut world, &all);
}

/// Bob's edge moves away from the row that the undo removes.
#[test]
fn a_replacement_leaves_the_edge_that_it_moves_away() {
    let mut world = world("edge-back");
    world.set("bob", "x", "a", boxed("x", "a")).unwrap();
    world
        .set("bob", "w", "a", wire("w", "a", "x", "x"))
        .unwrap();
    world.set("alice", "y", "a", boxed("y", "a")).unwrap();
    world
        .set("alice", "edit", "a", wire("w", "a", "x", "y"))
        .unwrap();
    world.undo("alice", "u", &["edit", "y"]).unwrap();
    holds(&mut world, &["QBox:x@a", "QWire:w@a"]);

    world.set("alice", "y2", "a", boxed("y", "a")).unwrap();
    world
        .set("alice", "edit2", "a", wire("w", "a", "x", "y"))
        .unwrap();
    let (set, del) = (wire("w", "a", "x", "x"), boxed("y", "a"));
    replace(&world, "a", vec![Arc::new(set)], vec![Arc::new(del)]).unwrap();
    holds(&mut world, &["QBox:x@a", "QWire:w@a"]);
}

#[test]
fn a_shared_replacement_leaves_the_edge_that_it_moves_away() {
    let mut world = world("shared-edge-back");
    world
        .set("carol", "keep", "", chain("c", &["p", "q"]))
        .unwrap();
    world.set("bob", "p", "", bead("p")).unwrap();
    world.set("bob", "q", "", bead("q")).unwrap();
    world.set("bob", "r", "", rope("p", "q", 0)).unwrap();
    let (set, del) = (rope("p", "p", 0), bead("q"));
    replace(&world, "", vec![Arc::new(set)], vec![Arc::new(del)]).unwrap();
    holds(
        &mut world,
        &["QBead:p@root", "QChain:c@root", "QRope:r@root"],
    );
}

fn list_edit(name: &str, bob_moves_it: bool) -> World {
    let world = world(name);
    world.set("alice", "c", "a", case("c", "a", &[])).unwrap();
    world.set("bob", "p", "a", part("p", "a")).unwrap();
    if bob_moves_it {
        world.set("bob", "d", "a", case("d", "a", &["p"])).unwrap();
    }
    world
        .set("alice", "add", "a", case("c", "a", &["p"]))
        .unwrap();
    if bob_moves_it {
        world.set("bob", "d2", "a", case("d", "a", &[])).unwrap();
    }
    world
}

#[test]
fn an_undo_that_takes_a_persons_row_off_its_only_list_is_refused() {
    let mut world = list_edit("list", false);
    refused(world.undo("alice", "u", &["add"]), &["QPart:p"]);
    holds(&mut world, &["QCase:c@a", "QPart:p@a"]);

    let mut world = list_edit("list-moved", true);
    refused(world.undo("alice", "u", &["add"]), &["QPart:p"]);
    holds(&mut world, &["QCase:c@a", "QCase:d@a", "QPart:p@a"]);
}

/// The range brings bob's wire back and moves its end to the other room.
#[test]
fn an_edge_does_not_come_back_where_the_range_moves_its_end_away() {
    let mut world = world("end-moves");
    world.set("carol", "x", "b", boxed("x", "b")).unwrap();
    world.set("alice", "move", "a", boxed("x", "a")).unwrap();
    world
        .set("bob", "w", "a", wire("w", "a", "x", "x"))
        .unwrap();
    world
        .del("alice", "d", "a", wire("w", "a", "x", "x"))
        .unwrap();
    refused(world.undo("alice", "u", &["d", "move"]), &["QBox:x"]);
    holds(&mut world, &["QBox:x@a"]);
}

fn owned_in(room: &str) -> QOwner {
    QOwner {
        room: room.into(),
        ..owner("o")
    }
}
fn mark() -> QMark {
    QMark {
        id: "m".into(),
        owner_id: "o".into(),
        n: 0,
    }
}
fn seal() -> QSeal {
    QSeal {
        id: "s".into(),
        room_id: "a".into(),
        from_id: "m".into(),
        to_id: "x".into(),
    }
}

/// Nobody can say before the write where a route leads, so nothing refuses it.
#[test]
fn an_edge_waits_while_a_shared_row_moves_its_end_away() {
    let mut world = world("route");
    world.set("carol", "o", "", owned_in("a")).unwrap();
    world.set("bob", "x", "a", boxed("x", "a")).unwrap();
    world.set("bob", "m", "", mark()).unwrap();
    world.set("bob", "s", "a", seal()).unwrap();
    let knot = QKnot {
        id: "k".into(),
        room_id: "a".into(),
        from_id: "s".into(),
        to_id: "x".into(),
    };
    world.set("bob", "k", "a", knot).unwrap();
    let there = [
        "QBox:x@a",
        "QKnot:k@a",
        "QMark:m@a",
        "QOwner:o@root",
        "QSeal:s@a",
    ];
    let away = ["QBox:x@a", "QMark:m@b", "QOwner:o@root"];
    holds(&mut world, &there);
    world.set("carol", "to", "", owned_in("b")).unwrap();
    assert_eq!(rows(&world), away);
    world.set("carol", "back", "", owned_in("a")).unwrap();
    assert_eq!(rows(&world), there);
    world.set("carol", "again", "", owned_in("b")).unwrap();
    holds(&mut world, &away);
    world.undo("carol", "u", &["again"]).unwrap();
    holds(&mut world, &there);
}

/// The undo does not see where the route leads either.
#[test]
fn an_edge_that_an_undo_brings_back_waits_for_its_end() {
    let mut world = world("route-undo");
    world.set("carol", "o", "", owned_in("b")).unwrap();
    world.set("bob", "x", "a", boxed("x", "a")).unwrap();
    world.set("bob", "m", "", mark()).unwrap();
    world.set("alice", "to", "", owned_in("a")).unwrap();
    world.set("bob", "s", "a", seal()).unwrap();
    world.del("alice", "d", "a", seal()).unwrap();
    world.undo("alice", "u", &["d", "to"]).unwrap();
    holds(&mut world, &["QBox:x@a", "QMark:m@b", "QOwner:o@root"]);
    world.set("carol", "back", "", owned_in("a")).unwrap();
    assert!(rows(&world).contains(&"QSeal:s@a".to_owned()));
}

/// The leaf was left without its box, so a start takes it and the twig.
#[test]
fn a_row_does_not_come_back_under_one_that_goes_at_the_next_start() {
    let mut world = world("above");
    world.set("carol", "o", "", owner("o")).unwrap();
    let leaf = leaf("l", "a", "gone");
    world.set("bob", "l", "a", leaf).unwrap();
    let twig = QTwig {
        id: "t".into(),
        room_id: "a".into(),
        leaf_id: "l".into(),
        owner_id: "o".into(),
        n: 0,
    };
    world.set("bob", "t", "a", twig.clone()).unwrap();
    world.del("alice", "d", "a", twig).unwrap();
    refused(world.undo("alice", "u", &["d"]), &["QBox:gone"]);
    world.restart().unwrap();
    assert_eq!(rows(&world), ["QOwner:o@root"]);
}

/// Bob took the part off the list before alice deleted it.
#[test]
fn a_row_does_not_come_back_that_no_list_has() {
    let mut world = list_edit("list-before", false);
    world.set("bob", "off", "a", case("c", "a", &[])).unwrap();
    world.del("alice", "d", "a", part("p", "a")).unwrap();
    refused(world.undo("alice", "u", &["d"]), &["QPart:p"]);
    holds(&mut world, &["QCase:c@a"]);
}

#[test]
fn an_undo_that_takes_a_shared_row_off_its_only_list_is_refused() {
    let mut world = world("shared-list");
    world.set("alice", "c", "", chain("c", &[])).unwrap();
    world.set("bob", "p", "", bead("p")).unwrap();
    world.set("alice", "add", "", chain("c", &["p"])).unwrap();
    refused(world.undo("alice", "u", &["add"]), &["QBead:p"]);
    holds(&mut world, &["QBead:p@root", "QChain:c@root"]);
}

#[test]
fn a_list_edit_is_undone_when_another_list_beside_it_has_the_row() {
    let mut world = list_edit("listed-twice", false);
    world.set("bob", "d", "a", case("d", "a", &["p"])).unwrap();
    world.undo("alice", "u", &["add"]).unwrap();
    holds(&mut world, &["QCase:c@a", "QCase:d@a", "QPart:p@a"]);

    // A list of another room does not keep it.
    let mut world = list_edit("listed-elsewhere", false);
    world.set("bob", "e", "b", case("e", "b", &["p"])).unwrap();
    refused(world.undo("alice", "u", &["add"]), &["QPart:p"]);
    holds(&mut world, &["QCase:c@a", "QCase:e@b", "QPart:p@a"]);
}

/// The range takes the part off the list beside it and puts it into the list
/// of another room.
#[test]
fn a_list_of_another_room_that_the_undo_sets_back_keeps_no_row() {
    let mut world = world("listed-back");
    world.set("bob", "p", "a", part("p", "a")).unwrap();
    world.set("alice", "c", "a", case("c", "a", &[])).unwrap();
    world.set("bob", "e", "b", case("e", "b", &["p"])).unwrap();
    world.set("alice", "off", "b", case("e", "b", &[])).unwrap();
    world
        .set("alice", "on", "a", case("c", "a", &["p"]))
        .unwrap();
    refused(world.undo("alice", "u", &["on", "off"]), &["QPart:p"]);
    holds(&mut world, &["QCase:c@a", "QCase:e@b", "QPart:p@a"]);
}

/// The server's row goes at the next start, so the undo names it.
#[test]
fn an_undo_names_the_servers_row_that_no_list_has_any_more() {
    let world = world("server-list");
    world.set("alice", "c", "a", case("c", "a", &[])).unwrap();
    world.at("a").unwrap().set(&part("p", "a")).unwrap();
    world
        .set("alice", "add", "a", case("c", "a", &["p"]))
        .unwrap();
    let done: Done = world.undo("alice", "u", &["add"]);
    assert!(done.unwrap().contains("QPart:p"));
}

fn items(world: &World) -> Vec<String> {
    let snap = world.snap();
    let (_, row) = snap.iter().find(|((_, id), _)| id == "c").unwrap().1;
    let ids = row["items"].as_array().unwrap().iter();
    ids.map(|id| id.as_str().unwrap().to_owned()).collect()
}

#[test]
fn the_undo_of_a_deletion_puts_the_id_into_the_list_as_it_is_now() {
    for (name, later, expected) in [
        ("back-same", None, vec!["1", "2", "3"]),
        ("back-order", Some(vec!["3", "1"]), vec!["3", "1", "2"]),
        (
            "back-more",
            Some(vec!["1", "4", "3"]),
            vec!["1", "2", "4", "3"],
        ),
        ("back-less", Some(vec!["4", "3"]), vec!["4", "2", "3"]),
        ("back-alone", Some(vec!["4"]), vec!["4", "2"]),
    ] {
        for room in ["", "a"] {
            let mut world = world(&format!("{name}{room}"));
            let list = |tx: &str, ids: &[&str]| {
                if room.is_empty() {
                    world.set("bob", tx, room, chain("c", ids)).unwrap();
                } else {
                    world.set("bob", tx, room, case("c", room, ids)).unwrap();
                }
            };
            let row = |id: &str| {
                if room.is_empty() {
                    world
                        .set("bob", &format!("row{id}"), room, bead(id))
                        .unwrap();
                } else {
                    world
                        .set("bob", &format!("row{id}"), room, part(id, room))
                        .unwrap();
                }
            };
            for id in ["1", "2", "3", "4"] {
                row(id);
            }
            list("list", &["1", "2", "3"]);
            if room.is_empty() {
                world.del("alice", "d", room, bead("2")).unwrap();
            } else {
                world.del("alice", "d", room, part("2", room)).unwrap();
            }
            assert_eq!(items(&world), ["1", "3"]);
            if let Some(later) = &later {
                list("later", later);
            }
            world.undo("alice", "u", &["d"]).unwrap();
            assert_eq!(items(&world), expected, "{name} in {room:?}");
            world.restart().unwrap();
            assert_eq!(items(&world), expected, "{name} in {room:?}");
            assert!(rows(&world).iter().any(|row| row.contains(":2@")));
        }
    }
}

/// The command took one id more off the list by hand, and that is an edit.
#[test]
fn the_undo_of_a_deletion_and_a_list_edit_needs_the_list_unchanged() {
    let world = world("list-and-deletion");
    for id in ["1", "2", "3"] {
        world.set("bob", id, "", bead(id)).unwrap();
    }
    world
        .set("bob", "list", "", chain("c", &["1", "2", "3"]))
        .unwrap();
    let command = user::command(world.ctx(), "alice", "d");
    command.emit_del(&bead("2")).unwrap();
    command.emit_set(&chain("c", &["3"])).unwrap();
    drop(command);
    world.settle();
    let mut later = chain("c", &["3"]);
    later.n = 7;
    world.set("bob", "later", "", later).unwrap();
    refused(world.undo("alice", "u", &["d"]), &["QChain:c"]);
}

/// A person wrote the list, so it is undone as every other row.
#[test]
fn the_undo_of_a_list_edit_still_needs_the_list_unchanged() {
    let world = world("list-edit-conflict");
    for id in ["1", "2"] {
        world.set("bob", id, "", bead(id)).unwrap();
    }
    world
        .set("alice", "c", "", chain("c", &["1", "2"]))
        .unwrap();
    world.set("alice", "cut", "", chain("c", &["1"])).unwrap();
    let mut later = chain("c", &["1"]);
    later.n = 1;
    world.set("bob", "later", "", later).unwrap();
    refused(world.undo("alice", "u", &["cut"]), &["QChain:c"]);
}

#[test]
fn a_reference_that_was_gone_before_the_undo_does_not_refuse_it() {
    for goes_first in [true, false] {
        let mut world = world(&format!("reference-{goes_first}"));
        world.set("bob", "x", "a", boxed("x", "a")).unwrap();
        world.set("alice", "p", "a", point("a", "x", 1)).unwrap();
        if goes_first {
            world.del("bob", "d", "a", boxed("x", "a")).unwrap();
        }
        world
            .set("alice", "rename", "a", point("a", "x", 2))
            .unwrap();
        if !goes_first {
            world.del("bob", "d", "a", boxed("x", "a")).unwrap();
        }
        world.undo("alice", "u", &["rename"]).unwrap();
        holds(&mut world, &["QPoint:p@a"]);
    }
}

#[test]
fn an_edge_that_outlived_its_end_can_be_edited_and_that_undone() {
    let mut world = world("rope");
    world
        .set("carol", "keep", "", chain("c", &["p", "q"]))
        .unwrap();
    world.set("alice", "p", "", bead("p")).unwrap();
    world.set("alice", "q", "", bead("q")).unwrap();
    world.set("alice", "r", "", rope("p", "q", 1)).unwrap();
    world.set("alice", "rename", "", rope("p", "q", 2)).unwrap();
    world.del("alice", "d", "", bead("p")).unwrap();
    world.undo("alice", "u", &["rename"]).unwrap();
    world.set("alice", "again", "", rope("p", "q", 3)).unwrap();
    holds(
        &mut world,
        &["QBead:q@root", "QChain:c@root", "QRope:r@root"],
    );
}

/// The range brings bob's rope back to a bead that goes with alice's chain.
#[test]
fn a_row_is_not_set_back_to_name_a_row_that_goes() {
    let mut world = world("named-goes");
    let server = Arc::clone(world.ctx());
    for id in ["p", "q", "s"] {
        server.set(&bead(id)).unwrap();
    }
    server.set(&chain("k", &["q", "s"])).unwrap();
    world.set("alice", "c", "", chain("c", &["p"])).unwrap();
    server.set(&rope("p", "q", 1)).unwrap();
    world.settle();
    world.set("alice", "edit", "", rope("s", "q", 2)).unwrap();
    drop(server);
    refused(world.undo("alice", "u", &["edit", "c"]), &["QBead:p"]);
    let all = ["QBead:p@root", "QBead:q@root", "QBead:s@root"];
    holds(
        &mut world,
        &[
            &all[..],
            &["QChain:c@root", "QChain:k@root", "QRope:r@root"],
        ]
        .concat(),
    );
}

/// The box is gone before the range and after it, and the leaf would belong
/// to it again.
#[test]
fn a_row_is_not_set_back_to_belong_to_a_row_that_the_range_removes() {
    let mut world = world("belongs-to-removed");
    world.set("bob", "y", "a", boxed("y", "a")).unwrap();
    world.set("alice", "x", "a", boxed("x", "a")).unwrap();
    world.at("a").unwrap().set(&leaf("l", "a", "x")).unwrap();
    world.settle();
    world
        .set("alice", "edit", "a", leaf("l", "a", "y"))
        .unwrap();
    world.del("alice", "d", "a", boxed("x", "a")).unwrap();
    refused(world.undo("alice", "u", &["d", "edit", "x"]), &["QBox:x"]);
    holds(&mut world, &["QBox:y@a", "QLeaf:l@a"]);
}

/// Alice's range brings the box back and closes its room again. Bob's point
/// has named nothing since the box went.
#[test]
fn a_row_that_was_gone_already_takes_nothing_with_it() {
    let mut world = world("gone-already");
    world.set("alice", "room", "", room("c")).unwrap();
    let server = Arc::clone(world.ctx());
    server
        .partition(&myko::server::PartitionKey::new("c"))
        .unwrap()
        .set(&boxed("x", "c"))
        .unwrap();
    world.settle();
    drop(server);
    world.del("alice", "d", "c", boxed("x", "c")).unwrap();
    world.set("bob", "p", "a", point("a", "x", 1)).unwrap();
    world.undo("alice", "u", &["d", "room"]).unwrap();
    holds(&mut world, &["QPoint:p@a"]);
}

/// A bin goes with its owner, and what either value of it lists goes with it.
#[test]
fn a_row_that_is_set_and_goes_takes_what_it_would_own() {
    let mut world = world("would-own");
    world.set("bob", "o2", "", owner("o2")).unwrap();
    world.set("bob", "p", "a", pin("p")).unwrap();
    let other = QBin {
        id: "other".into(),
        ..bin("o2", &["p"])
    };
    world.set("bob", "other", "a", other).unwrap();
    world.set("alice", "o", "", owner("o")).unwrap();
    world.at("a").unwrap().set(&bin("o", &["p"])).unwrap();
    world.settle();
    world.set("alice", "edit", "a", bin("o2", &[])).unwrap();
    refused(world.undo("alice", "u", &["edit", "o"]), &["QPin:p"]);
    let all = [
        "QBin:bin@a",
        "QBin:other@a",
        "QOwner:o@root",
        "QOwner:o2@root",
        "QPin:p@a",
    ];
    holds(&mut world, &all);
}

/// The pin comes back with the undo and is owned by a bin that goes.
#[test]
fn a_list_finds_its_row_as_the_undo_leaves_it() {
    let mut world = world("owned-again");
    world.set("bob", "p", "a", pin("p")).unwrap();
    world.set("alice", "o", "", owner("o")).unwrap();
    world.at("a").unwrap().set(&bin("o", &["p"])).unwrap();
    world.settle();
    world.del("alice", "d", "a", pin("p")).unwrap();
    refused(world.undo("alice", "u", &["d", "o"]), &["QPin:p"]);
    holds(&mut world, &["QBin:bin@a", "QOwner:o@root"]);
}

/// A leaf goes with the box that alice takes back, and an edge keeps the leaf.
#[test]
fn an_edge_keeps_a_row_from_going_with_an_undo() {
    let mut world = world("restrict");
    world.set("bob", "y", "a", boxed("y", "a")).unwrap();
    world.set("alice", "x", "a", boxed("x", "a")).unwrap();
    let hook = QHook {
        id: "h".into(),
        room_id: "a".into(),
        from_id: "l".into(),
        to_id: "y".into(),
    };
    let room = world.at("a").unwrap();
    room.set(&leaf("l", "a", "x")).unwrap();
    room.set(&hook).unwrap();
    drop(room);
    world.settle();
    refused(world.undo("alice", "u", &["x"]), &["QLeaf:l", "QHook"]);
    holds(
        &mut world,
        &["QBox:x@a", "QBox:y@a", "QHook:h@a", "QLeaf:l@a"],
    );
}

/// Nobody can have edited it, and a start does not bring it back.
#[test]
fn a_row_that_nothing_stores_keeps_no_undo_from_what_it_names() {
    let mut world = world("echo");
    world.set("alice", "x", "a", boxed("x", "a")).unwrap();
    let echo = QEcho {
        id: "e".into(),
        room_id: "a".into(),
        target: "x".into(),
    };
    world.at("a").unwrap().set(&echo).unwrap();
    world.settle();
    world.undo("alice", "u", &["x"]).unwrap();
    assert_eq!(rows(&world), ["QEcho:e@a"]);
    world.restart().unwrap();
    assert!(rows(&world).is_empty());
}

/// A row that this server could not read is there all the same.
#[test]
fn a_row_can_be_set_back_to_name_a_row_that_was_not_loaded() {
    let world = world("unloaded");
    world.set("carol", "o2", "", owner("o2")).unwrap();
    let tag = |owner: &str| QTag {
        id: "t".into(),
        owner_id: owner.into(),
        n: 0,
    };
    world.set("alice", "make", "", tag("o1")).unwrap();
    world.set("alice", "edit", "", tag("o2")).unwrap();
    refused(world.undo("alice", "u", &["edit"]), &["QOwner:o1"]);
    world
        .ctx()
        .load_log()
        .leave("QOwner", "o1", &NotLoaded::Unregistered);
    world.undo("alice", "u2", &["edit"]).unwrap();
}
