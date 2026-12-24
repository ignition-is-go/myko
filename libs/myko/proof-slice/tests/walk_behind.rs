//! An asker that is far behind. `MYKO_BEHIND` sets by how many entries, and
//! with a great number this measures rounds, bytes, time and memory.

#![allow(clippy::panic_in_result_fn)]

use std::time::{Duration, Instant};

use myko_entry::{EntityRef, Part, Scope, Subject};
use myko_node::End;
use myko_proof_slice::{Outcome, World, note, relaxed};

const DEFAULT_BEHIND: u64 = 3_000;
const ROOM: usize = 1_048_576;
/// How many notes the entries are spread over.
const NOTES: u64 = 1_000;

/// The memory of this process in MiB, where the system says it.
fn resident() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or_default()
        >> 10
}

fn name(number: u64) -> String {
    format!("n{}", number % NOTES)
}

#[test]
fn an_asker_far_behind_catches_up_in_replies_of_the_room_given() -> Outcome {
    let behind = std::env::var("MYKO_BEHIND")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_BEHIND);
    let at_start = resident();
    let (mut w, [a, all, some, under]) = {
        let (w, [a, b, c]) = World::trio()?;
        let mut w = w;
        let extra = w.mesh.blank_twin(c)?;
        (w, [a, b, c, extra])
    };
    let root = w.project;
    let started = Instant::now();
    for number in 0..behind {
        let id = name(number);
        let draft = match number / NOTES {
            // Each tenth note is contained in the first one.
            0 if number % 10 == 1 => relaxed(&id, "in", b"n0")?,
            _ => relaxed(&id, "title", &number.to_be_bytes())?,
        };
        w.mesh.node_mut(a)?.write(root, draft)?;
    }
    println!(
        "source: {behind} entries written in {:?}, {} MiB",
        started.elapsed(),
        resident().saturating_sub(at_start)
    );
    let first = EntityRef {
        ty: note().plain(),
        id: "n0".into(),
    };
    let wants = [
        ("everything", all, Part::All),
        (
            "one note",
            some,
            Part::Of(Scope::Subject {
                ty: note().plain(),
                subject: Subject::Entity("n0".into()),
            }),
        ),
        ("what a note contains", under, Part::Under(first)),
    ];
    let source = w.mesh.node(a)?.key();
    for (what, asker, part) in wants {
        let before = resident();
        let key = w.mesh.node(asker)?.key();
        w.mesh.node_mut(asker)?.want(root, [part.clone()])?;
        let mut walk = w.mesh.node(asker)?.walk(root, source)?;
        let (mut rounds, mut entries) = (0_u64, 0_usize);
        let (mut asked, mut given, mut most) = (0_usize, 0_usize, 0_usize);
        let mut serving = Duration::ZERO;
        let started = Instant::now();
        while let Some(ask) = w.mesh.node(asker)?.ask(&mut walk, ROOM)? {
            let from = Instant::now();
            let reply = w.mesh.node_mut(a)?.serve(&key, &ask, ROOM)?;
            serving = serving.saturating_add(from.elapsed());
            rounds = rounds.saturating_add(1);
            asked = asked.saturating_add(ask.len());
            given = given.saturating_add(reply.len());
            most = most.max(reply.len());
            entries = entries
                .saturating_add(w.mesh.node_mut(asker)?.take_reply(&mut walk, &reply)?.len());
        }
        println!(
            "{what}: {rounds} rounds, {entries} deliveries, {asked} bytes asked, \
             {given} bytes given, {most} in the longest reply, {:?} of which {serving:?} \
             at the source, {} MiB more",
            started.elapsed(),
            resident().saturating_sub(before)
        );
        assert_eq!(walk.end(), Some(End::Through));
        let node = w.mesh.node(asker)?;
        assert_eq!(node.missing(&root)?, []);
        assert_eq!(
            node.list(root, &part)?.value,
            w.mesh.node(a)?.list(root, &part)?.value
        );
        assert!(most < ROOM.saturating_mul(2));
    }
    Ok(())
}
