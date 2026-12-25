//! Each commit and each note of a walk fails once, stored and not stored.
//! The node then answers nothing until it is opened again. Opened again and
//! asked for the same, it ends as a node does whose journal never failed.

#![allow(clippy::panic_in_result_fn)]

use std::collections::BTreeSet;

use myko_entry::{EntityRef, Part, Scope, Subject, TypeName};
use myko_journal::MemoryJournal;
use myko_node::Gap;
use myko_proof_slice::{Outcome, Who, World, note, relaxed};

const ROOM: usize = 700;

/// Something that changes what a node keeps about a root.
enum Step {
    Want(Vec<Part>),
    /// A walk from this node.
    Walk(Who),
    Stop,
}

/// What a node says of the root it copies.
type Answers = (
    Vec<Part>,
    Vec<(Part, Vec<Gap>)>,
    Vec<Vec<(TypeName, Subject)>>,
    [u8; 32],
);

fn at(id: &str) -> EntityRef {
    EntityRef {
        ty: note().plain(),
        id: id.into(),
    }
}

fn one(id: &str) -> Part {
    Part::subject(&note(), &Subject::Entity(id.into()))
}

fn answers(w: &World, who: Who) -> Outcome<Answers> {
    let node = w.mesh.node(who)?;
    let lists = [Part::Under(at("x")), one("z"), one("m")];
    Ok((
        node.wants(&w.project)?.cloned().collect(),
        node.missing(&w.project)?,
        lists
            .iter()
            .map(|part| Ok(node.list(w.project, part)?.value))
            .collect::<Outcome<_>>()?,
        node.newest_digest(&w.project)?,
    ))
}

fn take(w: &mut World, who: Who, step: &Step) -> Outcome {
    let root = w.project;
    match step {
        Step::Want(parts) => w.mesh.node_mut(who)?.want(root, parts.clone())?,
        Step::Walk(from) => drop(w.mesh.walk_in(*from, who, root, ROOM)?),
        Step::Stop => w.mesh.node_mut(who)?.stop_copying(root)?,
    }
    Ok(())
}

/// Fails each commit of `step` in turn. Answers how many there were.
fn each_commit(w: &mut World, who: Who, before: &MemoryJournal, step: &Step) -> Outcome<u32> {
    take(w, who, step)?;
    let wanted = answers(w, who)?;
    let after = w.mesh.snapshot(who)?;
    for works in 0.. {
        for stored in [false, true] {
            w.mesh.roll_back(who, before.clone())?;
            w.mesh.fail_after(who, Some(works), stored)?;
            let taken = take(w, who, step);
            let node = w.mesh.node(who)?;
            if node.failure().is_none() {
                taken?;
                assert_eq!(answers(w, who)?, wanted);
                w.mesh.fail_after(who, None, false)?;
                w.mesh.roll_back(who, after)?;
                return Ok(works);
            }
            assert!(taken.is_err(), "commit {works} failed unseen");
            assert!(node.serves(&w.project).is_err());
            // It forgets what it copied, since the disk can say otherwise, and
            // it says so.
            assert!(node.list(w.project, &one("z")).is_err());
            assert!(node.wants(&w.project).is_err());
            w.mesh.restart(who)?;
            assert_eq!(w.mesh.node_mut(who)?.audit()?, []);
            take(w, who, step)?;
            assert_eq!(
                answers(w, who)?,
                wanted,
                "after commit {works}, stored: {stored}"
            );
        }
    }
    Err("no end".into())
}

#[test]
fn each_commit_of_a_walk_can_fail_and_the_next_walk_ends_the_same() -> Outcome {
    let (mut w, [a, b, asker]) = World::trio()?;
    let root = w.project;
    for server in [a, b] {
        w.mesh.node_mut(server)?.want(root, [Part::All])?;
    }
    for (id, inside) in [("x", "top"), ("m", "y"), ("n", "x"), ("z", "x")] {
        w.mesh
            .write_seen(a, root, &relaxed(id, "in", inside.as_bytes())?)?;
        w.mesh.write_seen(a, root, &relaxed(id, "title", b"one")?)?;
    }
    w.mesh.walk(a, b, root)?;
    w.mesh.write_seen(b, root, &relaxed("m", "in", b"x")?)?;
    w.mesh.write_seen(b, root, &relaxed("z", "in", b"y")?)?;
    w.mesh.walk(b, a, root)?;
    w.mesh.write_seen(a, root, &relaxed("n", "in", b"y")?)?;
    w.mesh.receipt(a, root)?;

    // The second source is behind the first.
    let steps = [
        (Step::Want(vec![Part::Under(at("x")), one("q")]), 1),
        (Step::Walk(b), 8),
        (Step::Walk(a), 4),
        (Step::Want(vec![one("m")]), 1),
        (
            Step::Want(vec![
                Part::Under(at("x")),
                Part::Of(Scope::Type(note().plain())),
            ]),
            1,
        ),
        (Step::Walk(a), 1),
        (Step::Stop, 1),
    ];
    let mut kept = BTreeSet::new();
    for (number, (step, least)) in steps.iter().enumerate() {
        let before = w.mesh.snapshot(asker)?;
        let commits = each_commit(&mut w, asker, &before, step)?;
        assert!(commits >= *least, "step {number} has {commits} commits");
        let held = w.mesh.node(asker)?.held(&root)?.len();
        assert!(kept.last().is_none_or(|last| *last <= held));
        kept.insert(held);
        if matches!(step, Step::Walk(from) if *from == a) {
            assert_eq!(w.mesh.node(asker)?.missing(&root)?, []);
        }
    }
    Ok(())
}
