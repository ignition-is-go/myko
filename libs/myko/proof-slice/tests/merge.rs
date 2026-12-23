//! State by field. One test for each merge rule, and a test that the same
//! set of entries gives the same state in every order of arrival. The README
//! lists the rules with the test that holds each.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::Entry;
use myko_journal::Shelf;
use myko_node::Verdict;
use myko_proof_slice::{Outcome, Shown, Who, World, named, removal};

fn sorted(shown: Shown) -> Shown {
    match shown {
        Shown::Collision(mut values) => {
            values.sort();
            Shown::Collision(values)
        }
        Shown::CollisionWithAbsent(mut values) => {
            values.sort();
            Shown::CollisionWithAbsent(values)
        }
        other => other,
    }
}

fn value(bytes: &[u8]) -> Shown {
    Shown::Value(bytes.to_vec())
}

fn write(
    w: &mut World,
    by: Who,
    entity: &str,
    field: &str,
    to: Option<&[u8]>,
    seen: &[&Entry],
) -> Outcome<Entry> {
    let root = w.project;
    Ok(w.mesh
        .node_mut(by)?
        .write(root, named(entity, field, to, seen)?)?)
}

fn deliver_all(w: &mut World, to: Who, entries: &[&Entry]) -> Outcome {
    for entry in entries {
        let verdict = w.mesh.deliver(to, entry)?;
        assert!(
            matches!(verdict, Verdict::Accepted | Verdict::Duplicate),
            "{verdict:?}"
        );
    }
    Ok(())
}

#[test]
fn a_change_that_names_an_entry_replaces_it() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let first = write(&mut w, a, "n", "title", Some(b"first"), &[])?;
    deliver_all(&mut w, b, &[&first])?;
    let second = write(&mut w, b, "n", "title", Some(b"second"), &[&first])?;
    deliver_all(&mut w, a, &[&second])?;
    for node in [a, b] {
        assert_eq!(
            w.mesh.shown(node, w.project, "n", "title")?,
            value(b"second")
        );
    }
    Ok(())
}

#[test]
fn changes_that_do_not_name_each_other_collide() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let left = write(&mut w, a, "n", "title", Some(b"left"), &[])?;
    let right = write(&mut w, b, "n", "title", Some(b"right"), &[])?;
    deliver_all(&mut w, a, &[&right])?;
    deliver_all(&mut w, b, &[&left])?;
    for node in [a, b] {
        assert_eq!(
            sorted(w.mesh.shown(node, w.project, "n", "title")?),
            Shown::Collision(vec![b"left".to_vec(), b"right".to_vec()])
        );
    }
    Ok(())
}

#[test]
fn a_collision_puts_the_greatest_height_first_then_the_lower_entry_id() -> Outcome {
    let (mut w, [high, low]) = World::pair()?;
    let base = write(&mut w, high, "n", "title", Some(b"base"), &[])?;
    let top = write(&mut w, high, "n", "title", Some(b"top"), &[&base])?;
    // NOTE(ts): concurrent writes of height 1 until two of them sort below
    // the higher entry by id, so an order by id alone would put them first.
    let mut lows = Vec::new();
    let mut below = 0_usize;
    while below < 2 {
        let value = format!("low {}", lows.len()).into_bytes();
        let entry = write(&mut w, low, "n", "title", Some(&value), &[])?;
        if entry.header().id() < top.header().id() {
            below = below.saturating_add(1);
        }
        lows.push((entry.header().id(), value, entry));
    }
    for (_, _, entry) in &lows {
        deliver_all(&mut w, high, &[entry])?;
    }
    lows.sort_by_key(|(id, _, _)| *id);
    let mut expected = vec![b"top".to_vec()];
    expected.extend(lows.into_iter().map(|(_, value, _)| value));
    assert_eq!(
        w.mesh.shown(high, w.project, "n", "title")?,
        Shown::Collision(expected)
    );
    Ok(())
}

#[test]
fn equal_concurrent_values_show_as_one_value() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let left = write(&mut w, a, "n", "title", Some(b"same"), &[])?;
    let right = write(&mut w, b, "n", "title", Some(b"same"), &[])?;
    deliver_all(&mut w, a, &[&right])?;
    deliver_all(&mut w, b, &[&left])?;
    assert_eq!(w.mesh.shown(a, w.project, "n", "title")?, value(b"same"));
    Ok(())
}

#[test]
fn a_name_replaces_only_in_its_own_field() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let root = w.project;
    let both = {
        let mut draft = named("n", "title", Some(b"t"), &[])?;
        let body = named("n", "body", Some(b"b"), &[])?;
        if let (myko_entry::Edit::Fields(title), myko_entry::Edit::Fields(body)) =
            (&draft.edit, &body.edit)
        {
            let mut edits = title.edits().to_vec();
            edits.extend(body.edits().iter().cloned());
            draft.edit =
                myko_entry::Edit::Fields(myko_entry::FieldEdits::new(edits).ok_or("two fields")?);
        }
        w.mesh.node_mut(a)?.write(root, draft)?
    };
    write(&mut w, a, "n", "title", Some(b"t2"), &[&both])?;
    assert_eq!(w.mesh.shown(a, root, "n", "title")?, value(b"t2"));
    assert_eq!(w.mesh.shown(a, root, "n", "body")?, value(b"b"));
    Ok(())
}

#[test]
fn a_name_replaces_only_within_its_subject() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let y = write(&mut w, a, "y", "title", Some(b"y"), &[])?;
    write(&mut w, a, "x", "title", Some(b"x"), &[&y])?;
    assert_eq!(w.mesh.shown(a, w.project, "y", "title")?, value(b"y"));
    assert_eq!(w.mesh.shown(a, w.project, "x", "title")?, value(b"x"));
    Ok(())
}

#[test]
fn a_removal_replaces_what_it_names_in_every_field() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let title = write(&mut w, a, "n", "title", Some(b"t"), &[])?;
    let body = write(&mut w, a, "n", "body", Some(b"b"), &[])?;
    let root = w.project;
    w.mesh
        .node_mut(a)?
        .write(root, removal("n", &[&title, &body]))?;
    for field in ["title", "body", "never"] {
        assert_eq!(w.mesh.shown(a, root, "n", field)?, Shown::Absent);
    }
    assert_eq!(w.mesh.shown(a, root, "other", "title")?, Shown::Unknown);
    Ok(())
}

#[test]
fn a_delete_racing_a_value_shows_both() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let base = write(&mut w, a, "n", "title", Some(b"base"), &[])?;
    deliver_all(&mut w, b, &[&base])?;
    let gone = write(&mut w, a, "n", "title", None, &[&base])?;
    let edit = write(&mut w, b, "n", "title", Some(b"edit"), &[&base])?;
    deliver_all(&mut w, a, &[&edit])?;
    deliver_all(&mut w, b, &[&gone])?;
    for node in [a, b] {
        assert_eq!(
            w.mesh.shown(node, w.project, "n", "title")?,
            Shown::CollisionWithAbsent(vec![b"edit".to_vec()])
        );
    }
    Ok(())
}

#[test]
fn a_name_of_an_entry_not_yet_held_replaces_it_when_it_arrives() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let old = write(&mut w, a, "n", "title", Some(b"old"), &[])?;
    deliver_all(&mut w, b, &[&old])?;
    let new = write(&mut w, b, "n", "title", Some(b"new"), &[&old])?;
    deliver_all(&mut w, c, &[&new])?;
    assert_eq!(w.mesh.shown(c, w.project, "n", "title")?, value(b"new"));
    deliver_all(&mut w, c, &[&old])?;
    assert_eq!(w.mesh.shown(c, w.project, "n", "title")?, value(b"new"));
    Ok(())
}

#[test]
fn a_write_that_names_what_it_saw_settles_a_collision() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let left = write(&mut w, a, "n", "title", Some(b"left"), &[])?;
    let right = write(&mut w, b, "n", "title", Some(b"right"), &[])?;
    deliver_all(&mut w, a, &[&right])?;
    let root = w.project;
    let settled = w
        .mesh
        .write_seen(a, root, &named("n", "title", Some(b"settled"), &[])?)?;
    deliver_all(&mut w, b, &[&left, &settled])?;
    for node in [a, b] {
        assert_eq!(w.mesh.shown(node, root, "n", "title")?, value(b"settled"));
    }
    Ok(())
}

#[test]
fn state_is_rebuilt_from_the_journal_at_open() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let left = write(&mut w, a, "n", "title", Some(b"left"), &[])?;
    let right = write(&mut w, b, "n", "title", Some(b"right"), &[&left])?;
    deliver_all(&mut w, a, &[&right])?;
    let before = w.mesh.shown(a, w.project, "n", "title")?;
    w.mesh.restart(a)?;
    assert_eq!(w.mesh.shown(a, w.project, "n", "title")?, before);
    assert_eq!(before, value(b"right"));
    Ok(())
}

#[test]
fn an_entry_that_leaves_the_accepted_shelf_leaves_the_state() -> Outcome {
    let (mut w, [a, r]) = World::pair()?;
    let copy = w.mesh.clone_machine(a)?;
    let mine = write(&mut w, a, "n", "title", Some(b"mine"), &[])?;
    let theirs = write(&mut w, copy, "n", "title", Some(b"theirs"), &[])?;
    assert_eq!(w.mesh.deliver(r, &mine)?, Verdict::Accepted);
    assert_eq!(w.mesh.shown(r, w.project, "n", "title")?, value(b"mine"));
    assert!(matches!(w.mesh.deliver(r, &theirs)?, Verdict::Forked(_)));
    assert_eq!(w.mesh.shelf(r, &mine)?, Some(Shelf::Held));
    assert_eq!(w.mesh.shown(r, w.project, "n", "title")?, Shown::Unknown);
    Ok(())
}

/// One fixed set of entries from three writers over three subjects: edits
/// that saw each other and edits that did not, an edit that saw a collision
/// and settles it, a removal racing an edit, and a delete.
fn fixed_set(w: &mut World, [a, b, c]: [Who; 3]) -> Outcome<Vec<Entry>> {
    let t1 = write(w, a, "n", "title", Some(b"a1"), &[])?;
    deliver_all(w, b, &[&t1])?;
    let t2 = write(w, b, "n", "title", Some(b"b1"), &[&t1])?;
    let t3 = write(w, c, "n", "title", Some(b"c1"), &[])?;
    deliver_all(w, a, &[&t2, &t3])?;
    let root = w.project;
    let t4 = w
        .mesh
        .write_seen(a, root, &named("n", "title", Some(b"settled"), &[])?)?;
    let body = write(w, a, "n", "body", Some(b"x"), &[])?;
    deliver_all(w, b, &[&t4, &body])?;
    deliver_all(w, c, &[&t1, &t2, &t4, &body])?;
    let removed = w.mesh.write_seen(b, root, &removal("n", &[]))?;
    let body2 = write(w, c, "n", "body", Some(b"y"), &[&body])?;
    let m1 = write(w, c, "m", "tag", Some(b"one"), &[])?;
    let m2 = write(w, a, "m", "tag", Some(b"two"), &[])?;
    deliver_all(w, b, &[&t3, &body2, &m1])?;
    let m3 = write(w, b, "m", "tag", None, &[&m1])?;
    let k1 = write(w, b, "k", "tag", Some(b"k"), &[])?;
    Ok(vec![t1, t2, t3, t4, body, removed, body2, m1, m2, m3, k1])
}

const FIELDS: [(&str, &str); 5] = [
    ("n", "title"),
    ("n", "body"),
    ("m", "tag"),
    ("k", "tag"),
    ("absent", "tag"),
];

fn state_after(w: &mut World, entries: &[&Entry]) -> Outcome<Vec<Shown>> {
    let receiver = w.mesh.start("receiver")?;
    w.join(receiver)?;
    // NOTE(ts): an entry whose chain is not yet known is refused and not
    // kept, so a second pass in the same order hands back what the first
    // pass refused, as a later sync would.
    for _ in 0..2 {
        for entry in entries {
            w.mesh.deliver(receiver, entry)?;
        }
    }
    for entry in entries {
        assert_eq!(w.mesh.shelf(receiver, entry)?, Some(Shelf::Accepted));
    }
    let root = w.project;
    let shown = FIELDS
        .iter()
        .map(|(entity, field)| Ok(sorted(w.mesh.shown(receiver, root, entity, field)?)))
        .collect::<Outcome<Vec<_>>>()?;
    Ok(shown)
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

    fn order(&mut self, len: usize) -> Outcome<Vec<usize>> {
        let mut order: Vec<usize> = (0..len).collect();
        for at in (1..len).rev() {
            let pick = usize::try_from(
                self.next()
                    .checked_rem(u64::try_from(at.saturating_add(1))?)
                    .ok_or("no range")?,
            )?;
            order.swap(at, pick);
        }
        Ok(order)
    }
}

#[test]
fn the_same_entries_give_the_same_state_in_every_order() -> Outcome {
    let (mut w, nodes) = World::trio()?;
    let entries = fixed_set(&mut w, nodes)?;
    let all: Vec<&Entry> = entries.iter().collect();
    let expected = state_after(&mut w, &all)?;
    assert_eq!(
        expected,
        [
            Shown::Absent,
            Shown::CollisionWithAbsent(vec![b"y".to_vec()]),
            Shown::CollisionWithAbsent(vec![b"two".to_vec()]),
            value(b"k"),
            Shown::Unknown,
        ]
    );

    // Every order of a set of five: the collision, the entry that settles
    // it, and the first body.
    let small: Vec<&Entry> = entries.iter().take(5).collect();
    let small_expected = state_after(&mut w, &small)?;
    assert_eq!(small_expected.first(), Some(&value(b"settled")));
    let indexes: Vec<usize> = (0..small.len()).collect();
    for order in permutations(&indexes) {
        let ordered: Vec<&Entry> = order
            .iter()
            .filter_map(|at| small.get(*at).copied())
            .collect();
        assert_eq!(state_after(&mut w, &ordered)?, small_expected, "{order:?}");
    }

    // Many seeded orders of the whole set.
    let mut shuffle = Shuffle(0x9e37_79b9_7f4a_7c15);
    for _ in 0..200 {
        let order = shuffle.order(all.len())?;
        let ordered: Vec<&Entry> = order
            .iter()
            .filter_map(|at| all.get(*at).copied())
            .collect();
        assert_eq!(state_after(&mut w, &ordered)?, expected, "{order:?}");
    }
    Ok(())
}
