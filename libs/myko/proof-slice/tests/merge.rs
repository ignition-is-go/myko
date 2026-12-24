//! State by field. One test for each merge rule, and a test that the same
//! set of entries gives the same state in every order of arrival. The README
//! lists the rules with the test that holds each.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    ActsBy, ChainId, Change, Content, Edit, Entry, EntryId, FieldEdits, Height, Link, Opened,
    Opens, Place, Root, Signer as _, Subject, TypeName,
};
use myko_journal::Shelf;
use myko_node::{Awaiting, Draft, HeadReading, Verdict};
use myko_proof_slice::{Outcome, Shown, Who, World, named, note, removal};

/// A collision's members in the order they are shown. `None` is an absence.
fn members(shown: &Shown) -> Outcome<Vec<Option<&[u8]>>> {
    let Shown::Collision(alternates) = shown else {
        return Err(format!("not a collision: {shown:?}").into());
    };
    Ok(alternates
        .iter()
        .map(|alternate| alternate.value.as_deref())
        .collect())
}

/// A collision's members as a set.
fn member_set(shown: &Shown) -> Outcome<Vec<Option<&[u8]>>> {
    let mut members = members(shown)?;
    members.sort_unstable();
    Ok(members)
}

fn change_of(entry: &Entry) -> Outcome<Change> {
    let Opened::Content(Content::Change(change)) = entry.open()? else {
        return Err("the entry is not a change".into());
    };
    Ok(*change)
}

/// The height an entry states for its first field, or for its removal.
fn stated(entry: &Entry) -> Outcome<u64> {
    Ok(match change_of(entry)?.edit {
        Edit::Fields(edits) => edits.edits().first().ok_or("no field")?.seen.height(),
        Edit::Remove(seen) => seen.height(),
    }
    .get())
}

/// `draft` with the height a writer that ignores the rule states.
fn claiming(mut draft: Draft, height: u64) -> Outcome<Draft> {
    let height = Height::new(height).ok_or("heights start at 1")?;
    draft.edit = draft.edit.map_seen(|_, seen| seen.clone().at(height));
    Ok(draft)
}

/// A concurrent write of `title` by `by`, not yet delivered to anyone, whose
/// entry id `wanted` takes. An id is a hash, so a few values are tried.
fn title_with_id(w: &World, by: Who, wanted: impl Fn(EntryId) -> bool) -> Outcome<Entry> {
    // Each try takes the same place, and the caller hands on only one.
    let key = w.mesh.key(by)?.public();
    let place = match w.mesh.node(by)?.head(&ChainId::of(&key, &w.project))? {
        HeadReading::Current(head) => Place::Next(Link::after(&head).ok_or("the chain is full")?),
        _ => Place::First {
            key,
            opens: Opens::Under(w.project),
        },
    };
    for attempt in 0..1000_u32 {
        let value = format!("try {attempt}").into_bytes();
        let change = w
            .mesh
            .change(by, w.owner, named("n", "title", Some(&value), &[])?)?;
        let entry = w
            .mesh
            .forge_at(by, place, &Content::Change(Box::new(change)))?;
        if wanted(entry.header().id()) {
            return Ok(entry);
        }
    }
    Err("no value gave a wanted id".into())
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
            member_set(&w.mesh.shown(node, w.project, "n", "title")?)?,
            [Some(b"left".as_slice()), Some(b"right")]
        );
    }
    Ok(())
}

#[test]
fn a_collision_puts_the_greatest_height_first_then_the_greater_entry_id() -> Outcome {
    let (mut w, [high, low]) = World::pair()?;
    let base = write(&mut w, high, "n", "title", Some(b"base"), &[])?;
    let top = write(&mut w, high, "n", "title", Some(b"top"), &[&base])?;
    // NOTE(ts): concurrent writes of height 1 until two of them sort above
    // the higher entry by id, so an order by id alone would put them first.
    let mut lows = Vec::new();
    let mut above = 0_usize;
    while above < 2 {
        let value = format!("low {}", lows.len()).into_bytes();
        let entry = write(&mut w, low, "n", "title", Some(&value), &[])?;
        if entry.header().id() > top.header().id() {
            above = above.saturating_add(1);
        }
        lows.push((entry.header().id(), value, entry));
    }
    for (_, _, entry) in &lows {
        deliver_all(&mut w, high, &[entry])?;
    }
    lows.sort_by_key(|(id, _, _)| std::cmp::Reverse(*id));
    let shown = w.mesh.shown(high, w.project, "n", "title")?;
    let Shown::Collision(alternates) = shown else {
        return Err("concurrent writes collide".into());
    };
    let found: Vec<_> = alternates
        .into_iter()
        .map(|alternate| (alternate.height.get(), alternate.entry, alternate.value))
        .collect();
    let mut expected = vec![(2, top.header().id(), Some(b"top".to_vec()))];
    expected.extend(lows.into_iter().map(|(id, value, _)| (1, id, Some(value))));
    assert_eq!(found, expected);
    Ok(())
}

/// W, then X that names W, and Y that names nothing. X is a value or a
/// removal. A node that holds W as a header alone shows what a full node
/// shows, whichever of X and Y has the greater id.
#[test]
fn a_node_that_lacks_a_named_entry_displays_the_same_value() -> Outcome {
    for (y_is_greater, removes) in [(true, false), (false, false), (true, true), (false, true)] {
        let (mut w, [writer, other, full]) = World::trio()?;
        let partial = w.mesh.start("partial")?;
        w.join(partial)?;
        let root = w.project;
        let base = write(&mut w, writer, "n", "title", Some(b"w"), &[])?;
        let x = if removes {
            w.mesh
                .node_mut(writer)?
                .write(root, removal("n", &[&base]))?
        } else {
            write(&mut w, writer, "n", "title", Some(b"x"), &[&base])?
        };
        let y = title_with_id(&w, other, |id| (id > x.header().id()) == y_is_greater)?;
        deliver_all(&mut w, full, &[&base, &x, &y])?;
        assert_eq!(w.mesh.deliver_header(partial, &base)?, Verdict::Withheld);
        deliver_all(&mut w, partial, &[&x, &y])?;
        let shown = w.mesh.shown(full, root, "n", "title")?;
        assert_eq!(shown, w.mesh.shown(partial, root, "n", "title")?);
        let first = (!removes).then_some(b"x".as_slice());
        assert_eq!(members(&shown)?.first(), Some(&first));
    }
    Ok(())
}

/// Three concurrent writes, two of which agree. The two are one member, in
/// the place and under the entry of the greater of them.
#[test]
fn values_that_agree_take_the_place_of_the_greatest_of_them() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let low = write(&mut w, a, "n", "title", Some(b"same"), &[])?;
    let base = write(&mut w, b, "n", "title", Some(b"base"), &[])?;
    let middle = write(&mut w, b, "n", "title", Some(b"other"), &[&base])?;
    let one = write(&mut w, c, "n", "title", Some(b"1"), &[])?;
    let two = write(&mut w, c, "n", "title", Some(b"2"), &[&one])?;
    let high = write(&mut w, c, "n", "title", Some(b"same"), &[&two])?;
    deliver_all(&mut w, a, &[&base, &middle, &one, &two, &high])?;
    let Shown::Collision(alternates) = w.mesh.shown(a, w.project, "n", "title")? else {
        return Err("two values collide".into());
    };
    let found: Vec<_> = alternates
        .iter()
        .map(|alternate| (alternate.height.get(), alternate.entry))
        .collect();
    assert_eq!(
        found,
        [(3, high.header().id()), (2, middle.header().id())],
        "the low one is {}",
        low.header().id()
    );
    Ok(())
}

/// The title was set again after a removal, so the removal is replaced there
/// and stands in every other field. The next removal names both.
#[test]
fn a_removal_by_what_was_seen_names_a_removal_that_still_stands() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let root = w.project;
    let first = w.mesh.node_mut(a)?.write(root, removal("n", &[]))?;
    let again = write(&mut w, a, "n", "title", Some(b"again"), &[&first])?;
    let second = w.mesh.write_seen(a, root, &removal("n", &[]))?;
    let Edit::Remove(seen) = change_of(&second)?.edit else {
        return Err("a removal".into());
    };
    let mut both = [first.header().id(), again.header().id()];
    both.sort();
    assert_eq!(seen.entries(), both);
    // What it named is replaced in every field, so the third names it alone.
    let third = w.mesh.write_seen(a, root, &removal("n", &[]))?;
    let Edit::Remove(seen) = change_of(&third)?.edit else {
        return Err("a removal".into());
    };
    assert_eq!(seen.entries(), [second.header().id()]);
    Ok(())
}

/// Only some nodes could tell that a height is wrong, so none refuses it. It
/// moves a value to the front of a collision and does nothing else.
#[test]
fn a_wrong_height_is_accepted_and_decides_only_what_is_displayed() -> Outcome {
    let (mut w, [honest, liar]) = World::pair()?;
    let one = write(&mut w, honest, "n", "title", Some(b"one"), &[])?;
    let two = write(&mut w, honest, "n", "title", Some(b"two"), &[&one])?;
    let pushed = w.mesh.forge(
        liar,
        w.owner,
        w.project,
        claiming(named("n", "title", Some(b"pushed"), &[])?, u64::MAX)?,
    )?;
    assert_eq!(w.mesh.deliver(honest, &pushed)?, Verdict::Accepted);
    assert_eq!(
        members(&w.mesh.shown(honest, w.project, "n", "title")?)?,
        [Some(b"pushed".as_slice()), Some(b"two")]
    );
    // A height too low for what it names still replaces what it names.
    let settled = w.mesh.forge(
        honest,
        w.owner,
        w.project,
        claiming(named("n", "title", Some(b"settled"), &[&two, &pushed])?, 1)?,
    )?;
    assert_eq!(w.mesh.deliver(honest, &settled)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.shown(honest, w.project, "n", "title")?,
        value(b"settled")
    );
    Ok(())
}

#[test]
fn a_writer_above_the_greatest_height_there_is_states_it_again() -> Outcome {
    let (mut w, [writer, liar]) = World::pair()?;
    let pushed = w.mesh.forge(
        liar,
        w.owner,
        w.project,
        claiming(named("n", "title", Some(b"pushed"), &[])?, u64::MAX)?,
    )?;
    deliver_all(&mut w, writer, &[&pushed])?;
    let root = w.project;
    let settled = w
        .mesh
        .write_seen(writer, root, &named("n", "title", Some(b"settled"), &[])?)?;
    assert_eq!(stated(&settled)?, u64::MAX);
    assert_eq!(w.mesh.shown(writer, root, "n", "title")?, value(b"settled"));
    Ok(())
}

/// What a writer states: one more than the greatest height it names in the
/// field, deletes and removals included.
#[test]
fn a_writer_states_one_more_than_the_greatest_height_it_names() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let one = write(&mut w, a, "n", "title", Some(b"1"), &[])?;
    let two = write(&mut w, a, "n", "title", None, &[&one])?;
    let three = write(&mut w, a, "n", "title", Some(b"3"), &[&two])?;
    assert_eq!([stated(&one)?, stated(&two)?, stated(&three)?], [1, 2, 3]);
    // The greatest of several, not the least and not the count.
    let four = write(&mut w, a, "n", "title", Some(b"4"), &[&one, &three])?;
    assert_eq!(stated(&four)?, 4);

    // A removal takes the greatest over every field, and a change that names
    // the removal sits above it in a field the removal never named.
    let body = write(&mut w, a, "n", "body", Some(b"b"), &[])?;
    let root = w.project;
    let removed = w
        .mesh
        .node_mut(a)?
        .write(root, removal("n", &[&body, &four]))?;
    assert_eq!(stated(&removed)?, 5);
    let after = write(&mut w, a, "n", "body", Some(b"b2"), &[&removed])?;
    assert_eq!(stated(&after)?, 6);

    // An entry that did not touch the field has no height there.
    let inert = write(&mut w, a, "n", "body", Some(b"b3"), &[&four])?;
    assert_eq!(stated(&inert)?, 1);

    // A draft's own height is not trusted.
    let claimed = claiming(named("n", "title", Some(b"5"), &[&four])?, 900)?;
    let written = w.mesh.node_mut(a)?.write(root, claimed)?;
    assert_eq!(stated(&written)?, 5);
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
fn two_concurrent_absences_agree() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let base = write(&mut w, a, "n", "title", Some(b"base"), &[])?;
    deliver_all(&mut w, b, &[&base])?;
    write(&mut w, a, "n", "title", None, &[&base])?;
    let root = w.project;
    let removed = w.mesh.node_mut(b)?.write(root, removal("n", &[&base]))?;
    deliver_all(&mut w, a, &[&removed])?;
    assert_eq!(w.mesh.shown(a, root, "n", "title")?, Shown::Absent);
    // With a concurrent value they are one member of the collision.
    write(&mut w, a, "n", "title", Some(b"edit"), &[&base])?;
    assert_eq!(
        member_set(&w.mesh.shown(a, root, "n", "title")?)?,
        [None, Some(b"edit".as_slice())]
    );
    Ok(())
}

#[test]
fn a_name_replaces_only_in_its_own_field() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let root = w.project;
    let both = {
        let mut draft = named("n", "title", Some(b"t"), &[])?;
        let body = named("n", "body", Some(b"b"), &[])?;
        if let (Edit::Fields(title), Edit::Fields(body)) = (&draft.edit, &body.edit) {
            let mut edits = title.edits().to_vec();
            edits.extend(body.edits().iter().cloned());
            draft.edit = Edit::Fields(FieldEdits::new(edits).ok_or("two fields")?);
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
fn a_name_replaces_only_within_its_type() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let root = w.project;
    let other = TypeName::new("proof-slice-notes", "Other", 1);
    let first = write(&mut w, a, "n", "title", Some(b"note"), &[])?;
    let mut draft = named("n", "title", Some(b"other"), &[&first])?;
    draft.ty = other.clone();
    let node = w.mesh.node_mut(a)?;
    node.write(root, draft)?;
    let subject = Subject::Entity("n".into());
    assert_eq!(
        node.shown(root, &note(), &subject, "title").value,
        value(b"note")
    );
    assert_eq!(
        node.shown(root, &other, &subject, "title").value,
        value(b"other")
    );
    Ok(())
}

#[test]
fn a_name_replaces_only_within_its_root() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let (second, _) = w.mesh.found_thing(a, w.owner, &note())?;
    let second = Root::Thing(second);
    let first = write(&mut w, a, "n", "title", Some(b"first"), &[])?;
    w.mesh
        .node_mut(a)?
        .write(second, named("n", "title", Some(b"second"), &[&first])?)?;
    assert_eq!(w.mesh.shown(a, w.project, "n", "title")?, value(b"first"));
    assert_eq!(w.mesh.shown(a, second, "n", "title")?, value(b"second"));
    Ok(())
}

/// The title is written again after the removal. The body of a concurrent
/// writer still collides with the removal.
#[test]
fn a_fields_name_of_a_removal_replaces_it_in_that_field_only() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let title = write(&mut w, a, "n", "title", Some(b"t"), &[])?;
    let body = write(&mut w, b, "n", "body", Some(b"b"), &[])?;
    let root = w.project;
    let removed = w.mesh.node_mut(a)?.write(root, removal("n", &[&title]))?;
    write(&mut w, a, "n", "title", Some(b"again"), &[&removed])?;
    deliver_all(&mut w, a, &[&body])?;
    assert_eq!(w.mesh.shown(a, root, "n", "title")?, value(b"again"));
    assert_eq!(
        member_set(&w.mesh.shown(a, root, "n", "body")?)?,
        [None, Some(b"b".as_slice())]
    );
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
    let root = w.project;
    let edited = write(&mut w, b, "m", "title", Some(b"edit"), &[])?;
    let removed = w.mesh.node_mut(a)?.write(root, removal("m", &[]))?;
    deliver_all(&mut w, a, &[&edited])?;
    deliver_all(&mut w, b, &[&removed])?;
    for node in [a, b] {
        for entity in ["n", "m"] {
            assert_eq!(
                member_set(&w.mesh.shown(node, root, entity, "title")?)?,
                [None, Some(b"edit".as_slice())]
            );
        }
    }
    Ok(())
}

#[test]
fn an_absence_takes_its_place_in_the_order_like_a_value() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let root = w.project;
    // A delete at height 3 against a stale value at height 1.
    let one = write(&mut w, a, "n", "title", Some(b"1"), &[])?;
    let two = write(&mut w, a, "n", "title", Some(b"2"), &[&one])?;
    write(&mut w, a, "n", "title", None, &[&two])?;
    let stale = write(&mut w, b, "n", "title", Some(b"stale"), &[])?;
    // A value at height 2 against a removal at height 1.
    let base = write(&mut w, a, "m", "title", Some(b"base"), &[])?;
    write(&mut w, a, "m", "title", Some(b"kept"), &[&base])?;
    let removed = w.mesh.node_mut(b)?.write(root, removal("m", &[]))?;
    deliver_all(&mut w, a, &[&stale, &removed])?;
    assert_eq!(
        members(&w.mesh.shown(a, root, "n", "title")?)?,
        [None, Some(b"stale".as_slice())]
    );
    assert_eq!(
        members(&w.mesh.shown(a, root, "m", "title")?)?,
        [Some(b"kept".as_slice()), None]
    );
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

/// A quarantined or held entry shows no value and replaces nothing it names,
/// until it is accepted.
#[test]
fn an_entry_off_the_accepted_shelf_is_not_in_the_state() -> Outcome {
    let (mut w, [writer, forker, reader]) = World::trio()?;
    let root = w.project;
    let base = write(&mut w, writer, "n", "title", Some(b"base"), &[])?;
    deliver_all(&mut w, reader, &[&base])?;

    // Quarantined for a missing predecessor, and for want of a statement.
    let first = write(&mut w, writer, "n", "body", Some(b"b"), &[])?;
    let waiting = write(&mut w, writer, "n", "title", Some(b"waiting"), &[&base])?;
    assert!(matches!(
        w.mesh.deliver(reader, &waiting)?,
        Verdict::Pending(Awaiting::Predecessor { .. })
    ));
    let stranger = w.mesh.start("stranger")?;
    let mut change = w.mesh.change(
        stranger,
        w.owner,
        named("n", "title", Some(b"unjudged"), &[&base])?,
    )?;
    // NOTE(ts): it names an entry the reader holds in quarantine, so the
    // statement it rests on is not there to judge it by.
    change.by = ActsBy::Statement(waiting.header().id());
    let unjudged = w
        .mesh
        .forge_content(stranger, root, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(reader, &unjudged)?,
        Verdict::Pending(Awaiting::Statement(waiting.header().id()))
    );

    // Held, because its key forked.
    let disk = w.mesh.snapshot(forker)?;
    let left = write(&mut w, forker, "f", "title", Some(b"left"), &[])?;
    w.mesh.roll_back(forker, disk)?;
    let right = write(&mut w, forker, "f", "title", Some(b"right"), &[])?;
    let held = write(&mut w, forker, "n", "title", Some(b"held"), &[&base])?;
    for entry in [&left, &right, &held] {
        w.mesh.deliver(reader, entry)?;
    }
    assert_eq!(w.mesh.shelf(reader, &held)?, Some(Shelf::Held));

    assert_eq!(w.mesh.shown(reader, root, "n", "title")?, value(b"base"));
    w.mesh.restart(reader)?;
    assert_eq!(w.mesh.shown(reader, root, "n", "title")?, value(b"base"));
    deliver_all(&mut w, reader, &[&first])?;
    assert_eq!(w.mesh.shown(reader, root, "n", "title")?, value(b"waiting"));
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

/// What a fresh node shows after `entries` in this order. It is given those
/// in `withheld` as headers alone.
fn state_after(w: &mut World, entries: &[&Entry], withheld: &[EntryId]) -> Outcome<Vec<Shown>> {
    let receiver = w.mesh.start("receiver")?;
    w.join(receiver)?;
    // NOTE(ts): an entry whose chain is not yet known is refused and not
    // kept, so a second pass in the same order hands back what the first
    // pass refused, as a later sync would.
    for _ in 0..2 {
        for entry in entries {
            if withheld.contains(&entry.header().id()) {
                w.mesh.deliver_header(receiver, entry)?;
            } else {
                w.mesh.deliver(receiver, entry)?;
            }
        }
    }
    for entry in entries {
        assert_eq!(w.mesh.shelf(receiver, entry)?, Some(Shelf::Accepted));
    }
    let root = w.project;
    let shown = FIELDS
        .iter()
        .map(|(entity, field)| w.mesh.shown(receiver, root, entity, field))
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
    let expected = state_after(&mut w, &all, &[])?;
    let [title, body, tag, other, absent] = expected.as_slice() else {
        return Err("one state for each field".into());
    };
    assert_eq!(title, &Shown::Absent);
    // The removal saw the title at height 3, so it stands above the body.
    assert_eq!(members(body)?, [None, Some(b"y".as_slice())]);
    assert_eq!(members(tag)?, [None, Some(b"two".as_slice())]);
    assert_eq!(other, &value(b"k"));
    assert_eq!(absent, &Shown::Unknown);

    // Every order of a set of five: the collision, the entry that settles
    // it, and the first body.
    let small: Vec<&Entry> = entries.iter().take(5).collect();
    let small_expected = state_after(&mut w, &small, &[])?;
    assert_eq!(small_expected.first(), Some(&value(b"settled")));
    let indexes: Vec<usize> = (0..small.len()).collect();
    for order in permutations(&indexes) {
        let ordered: Vec<&Entry> = order
            .iter()
            .filter_map(|at| small.get(*at).copied())
            .collect();
        assert_eq!(
            state_after(&mut w, &ordered, &[])?,
            small_expected,
            "{order:?}"
        );
    }

    // Many seeded orders of the whole set. Half of the nodes get as headers
    // alone the first title, body and tag, which held entries replace. Such a
    // node shows what a full one does, heights and order included.
    let superseded: Vec<EntryId> = [0_usize, 4, 7]
        .iter()
        .filter_map(|at| all.get(*at).map(|entry| entry.header().id()))
        .collect();
    let mut shuffle = Shuffle(0x9e37_79b9_7f4a_7c15);
    for round in 0..200 {
        let order = shuffle.order(all.len())?;
        let ordered: Vec<&Entry> = order
            .iter()
            .filter_map(|at| all.get(*at).copied())
            .collect();
        let withheld: &[EntryId] = if round % 2 == 0 { &superseded } else { &[] };
        assert_eq!(
            state_after(&mut w, &ordered, withheld)?,
            expected,
            "{order:?}, {} withheld",
            withheld.len()
        );
    }
    Ok(())
}
