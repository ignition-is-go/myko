//! A level is a function of the entries a node accepted. Nodes of four
//! builds take one set of entries in many orders. After every delivery, and
//! after a restart, each is at the level its accepted decisions give, and two
//! types of one package are at one level.

#![allow(clippy::panic_in_result_fn)]

use std::sync::Arc;

use myko_entry::{
    Authority, Edit, Entry, EntryId, FieldEdit, FieldEdits, Payload, Roles, Seen, Subject, TypeName,
};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Build, Draft, LevelReading, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Shown, Who, World, note};

fn typed(name: &str, major: u32) -> TypeName {
    TypeName::new(&note().package, name, major)
}

fn set(ty: TypeName, id: &str, value: &[u8], seen: &[&Entry]) -> Outcome<Draft> {
    let edits = FieldEdits::new(vec![FieldEdit {
        field: "title".into(),
        value: Some(Payload::new(value)),
        seen: Seen::new(seen.iter().map(|entry| entry.header().id()).collect()),
    }])
    .ok_or("an edit names a field")?;
    Ok(Draft {
        ty,
        subject: Subject::Entity(id.into()),
        edit: Edit::Fields(edits),
        authority: Authority::Relaxed,
    })
}

fn reader(newest: u32) -> Build {
    let package = note().package;
    Build::storing()
        .reading(&package, newest)
        .upgrading(
            &package,
            1,
            Arc::new(|_, _, value| Some(value.to_ascii_uppercase())),
        )
        .upgrading(
            &package,
            2,
            Arc::new(|_, _, value| Some([value, b"!".as_slice()].concat())),
        )
}

/// The four builds a receiver can be.
fn builds() -> [Build; 4] {
    [reader(1), reader(2), reader(3), Build::opaque()]
}

/// Entries, and for each decision among them the level it gives.
struct Set {
    /// What every receiver holds from the start.
    given: Vec<Entry>,
    entries: Vec<Entry>,
    decisions: Vec<(EntryId, u32)>,
}

impl Set {
    /// The level that the entries `who` accepted give, worked out here from
    /// its journal and the list above.
    fn expected(&self, w: &World, who: Who) -> Outcome<u32> {
        let journal = w.mesh.node(who)?.journal();
        let mut level = 1;
        for (id, to) in &self.decisions {
            if let Some(record) = journal.entry(id)?
                && record.shelf == Shelf::Accepted
            {
                level = level.max(*to);
            }
        }
        Ok(level)
    }
}

/// Three designated nodes of which one votes, so each decision carries one
/// signature to check.
fn one_voter() -> Outcome<(World, [Who; 3])> {
    let writer = Roles::default();
    World::with([("a", EVERY_ROLE), ("b", writer), ("c", writer)])
}

/// What must hold of `who` at any moment. `newest` is what its build reads.
fn check(w: &World, who: Who, newest: Option<u32>, set: &Set) -> Outcome {
    let level = set.expected(w, who)?;
    let expected = match newest {
        Some(reads) if reads < level => LevelReading::Held { reads, root: level },
        _ => LevelReading::At(level),
    };
    for ty in [typed("Note", 1), typed("Task", 1), typed("Task", 3)] {
        assert_eq!(w.mesh.level(who, w.project, &ty)?, expected);
        for id in ["one", "two"] {
            let shown =
                w.mesh
                    .node(who)?
                    .shown(w.project, &ty, &Subject::Entity(id.into()), "title");
            if matches!(expected, LevelReading::Held { .. }) {
                assert!(matches!(shown, Shown::NeedsNewer { .. }), "{shown:?}");
                continue;
            }
            // Every value here tells its shape: small letters at 1, capitals
            // at 2, and capitals and a mark at 3.
            let shape = |value: &[u8]| {
                if value.ends_with(b"!") {
                    3
                } else if value.iter().any(u8::is_ascii_lowercase) {
                    1
                } else {
                    2
                }
            };
            match shown {
                Shown::Unknown | Shown::Absent => {}
                Shown::Value(value) => assert_eq!(shape(&value), level),
                Shown::Older { value, major } => {
                    assert_eq!(shape(&value), major);
                    assert!(major < level);
                }
                Shown::Collision(alternates) => {
                    for alternate in alternates {
                        let value = alternate.value.ok_or("nothing is deleted here")?;
                        assert_eq!(shape(&value), alternate.major);
                        assert!(alternate.major <= level);
                    }
                }
                Shown::NeedsNewer { .. } => return Err("this build reads the level".into()),
            }
        }
    }
    Ok(())
}

fn state(w: &World, who: Who) -> Outcome<Vec<Shown>> {
    let mut all = Vec::new();
    for name in ["Note", "Task"] {
        for id in ["one", "two"] {
            all.push(w.mesh.node(who)?.shown(
                w.project,
                &typed(name, 1),
                &Subject::Entity(id.into()),
                "title",
            ));
        }
    }
    Ok(all)
}

/// Hands the set to one fresh node of each build in this order, and to one
/// more that joins when it is over and takes everything from the last.
/// Answers what each shows. Each restarts after the delivery `stops` gives.
fn run(w: &mut World, set: &Set, order: &[usize], stops: usize) -> Outcome<Vec<Vec<Shown>>> {
    let mut states = Vec::new();
    let mut last = None;
    for (build, newest) in builds().into_iter().zip([Some(1), Some(2), Some(3), None]) {
        let who = w.mesh.start_built("receiver", build)?;
        w.join(who)?;
        for entry in &set.given {
            w.mesh.deliver(who, entry)?;
        }
        check(w, who, newest, set)?;
        // NOTE(ts): an entry whose chain is not yet known is refused, so a
        // second pass hands back what the first refused.
        let mut refused = false;
        for (step, at) in order.iter().chain(order).enumerate() {
            if step >= order.len() && !refused {
                break;
            }
            let verdict = w
                .mesh
                .deliver(who, set.entries.get(*at).ok_or("no such entry")?)?;
            refused |= matches!(verdict, Verdict::Refused(_));
            check(w, who, newest, set)?;
            if step == stops {
                let before = state(w, who)?;
                w.mesh.restart(who)?;
                check(w, who, newest, set)?;
                assert_eq!(state(w, who)?, before);
            }
        }
        for entry in &set.entries {
            assert_eq!(w.mesh.shelf(who, entry)?, Some(Shelf::Accepted));
        }
        states.push(state(w, who)?);
        last = Some(who);
    }
    let late = w.mesh.start("late")?;
    w.join(late)?;
    let from = last.ok_or("four builds")?;
    for chain in w.mesh.snapshot(from)?.chains()? {
        w.mesh.relay(from, late, &chain, None)?;
        check(w, late, None, set)?;
    }
    states.push(state(w, late)?);
    Ok(states)
}

fn permutations(items: &[usize]) -> Vec<Vec<usize>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut out = Vec::new();
    for (index, first) in items.iter().enumerate() {
        let mut rest = items.to_vec();
        rest.remove(index);
        for mut tail in permutations(&rest) {
            tail.insert(0, *first);
            out.push(tail);
        }
    }
    out
}

/// A small random source whose seed the test names.
struct Shuffle(u64);

impl Shuffle {
    const fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: usize) -> Outcome<usize> {
        Ok(usize::try_from(
            self.next()
                .checked_rem(u64::try_from(limit)?)
                .ok_or("no range")?,
        )?)
    }

    fn order(&mut self, len: usize) -> Outcome<Vec<usize>> {
        let mut order: Vec<usize> = (0..len).collect();
        for at in (1..len).rev() {
            let pick = self.below(at.saturating_add(1))?;
            order.swap(at, pick);
        }
        Ok(order)
    }
}

fn write(w: &mut World, by: Who, draft: Draft) -> Outcome<Entry> {
    let root = w.project;
    Ok(w.mesh.node_mut(by)?.write(root, draft)?)
}

/// A note and a task migrated from 1 to 2 and the decision that publishes
/// them. A decision by another node that goes to 3. A late write at 1.
fn small(w: &mut World, [a, b, c]: [Who; 3]) -> Outcome<Set> {
    let root = w.project;
    let package = note().package;
    w.mesh.install(a, reader(3))?;
    let first = write(w, b, set(typed("Note", 1), "one", b"note", &[])?)?;
    w.mesh.deliver(a, &first)?;
    let task = write(w, a, set(typed("Task", 1), "one", b"task", &[])?)?;
    let two = w.mesh.node_mut(a)?.migrate(root, &package, 2)?;
    let to_two = w.mesh.publish_level(a, &two)?;
    let to_three = w.mesh.raise(c, root, &[(&package, 3)])?;
    let late = write(w, b, set(typed("Note", 1), "one", b"late", &[&first])?)?;
    let decisions = vec![(to_two.header().id(), 2), (to_three.header().id(), 3)];
    let mut entries = two.values;
    entries.extend([to_two, to_three, late]);
    Ok(Set {
        given: vec![first, task],
        entries,
        decisions,
    })
}

/// The whole life of a package: values at 1 from three writers, two of them
/// concurrent, a migration to 2 that two nodes each did a part of, writes at
/// 2, a late write at 1, and a migration to 3 with its decision.
fn large(w: &mut World, [a, b, c]: [Who; 3]) -> Outcome<Set> {
    let root = w.project;
    let package = note().package;
    for who in [a, b, c] {
        w.mesh.install(who, reader(3))?;
    }
    let mut entries = vec![
        write(w, a, set(typed("Note", 1), "one", b"left", &[])?)?,
        write(w, b, set(typed("Note", 1), "one", b"right", &[])?)?,
        write(w, c, set(typed("Task", 1), "one", b"task", &[])?)?,
        write(w, c, set(typed("Task", 1), "two", b"other", &[])?)?,
    ];
    for entry in entries.clone() {
        for to in [a, b] {
            w.mesh.deliver(to, &entry)?;
        }
    }
    // Each of the two holds nothing of what the other migrated.
    entries.extend(w.mesh.node_mut(b)?.migrate(root, &package, 2)?.values);
    let two = w.mesh.node_mut(a)?.migrate(root, &package, 2)?;
    let to_two = w.mesh.publish_level(a, &two)?;
    entries.extend(two.values);
    entries.push(to_two.clone());
    let late = write(w, c, set(typed("Task", 1), "one", b"late", &[])?)?;
    let at_two = write(w, a, set(typed("Note", 2), "two", b"AT TWO", &[])?)?;
    entries.extend([late.clone(), at_two]);
    w.mesh.deliver(a, &late)?;
    let three = w.mesh.node_mut(a)?.migrate(root, &package, 3)?;
    let to_three = w.mesh.publish_level(a, &three)?;
    entries.extend(three.values);
    entries.push(to_three.clone());
    Ok(Set {
        given: Vec::new(),
        entries,
        decisions: vec![(to_two.header().id(), 2), (to_three.header().id(), 3)],
    })
}

#[test]
fn every_order_of_a_small_set_gives_one_level_at_every_step() -> Outcome {
    let (mut w, nodes) = one_voter()?;
    let set = small(&mut w, nodes)?;
    assert_eq!(set.entries.len(), 5);
    let indexes: Vec<usize> = (0..set.entries.len()).collect();
    let mut expected = None;
    for (round, order) in permutations(&indexes).into_iter().enumerate() {
        let stops = round.checked_rem(order.len()).ok_or("an empty order")?;
        let states = run(&mut w, &set, &order, stops)?;
        assert_eq!(
            expected.get_or_insert_with(|| states.clone()),
            &states,
            "{order:?}"
        );
    }
    held_alike(&expected.ok_or("120 orders")?)
}

#[test]
fn seeded_orders_of_a_large_set_give_one_level_at_every_step() -> Outcome {
    let (mut w, nodes) = one_voter()?;
    let set = large(&mut w, nodes)?;
    assert_eq!(set.entries.len(), 22);
    let mut shuffle = Shuffle(0x9e37_79b9_7f4a_7c15);
    let mut expected = None;
    for _ in 0..60 {
        let order = shuffle.order(set.entries.len())?;
        let stops = shuffle.below(order.len())?;
        let states = run(&mut w, &set, &order, stops)?;
        assert_eq!(
            expected.get_or_insert_with(|| states.clone()),
            &states,
            "{order:?}"
        );
    }
    held_alike(&expected.ok_or("60 orders")?)
}

/// The builds below 3 hold, and every other node shows one state, the one
/// that joined late included.
fn held_alike(states: &[Vec<Shown>]) -> Outcome {
    let [one, two, three, opaque, late] = states else {
        return Err("five receivers".into());
    };
    for held in [one, two] {
        assert!(
            held.iter()
                .all(|shown| matches!(shown, Shown::NeedsNewer { level: 3, .. }))
        );
    }
    assert_eq!(three, opaque);
    assert_eq!(three, late);
    assert!(three.iter().any(|shown| *shown != Shown::Unknown));
    Ok(())
}
