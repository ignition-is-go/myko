//! Levels. One test for each rule of type versions, and tests that a level is
//! the same in every order of arrival and at every step. The README lists the
//! rules with the test that holds each.

#![allow(clippy::panic_in_result_fn)]

use std::{collections::BTreeMap, sync::Arc};

use myko_entry::{
    Authority, CONTROL, Change, Content, Control, Edit, EntityRef, Entry, FieldEdit, FieldEdits,
    Majors, MigrationId, Opened, Payload, RecordVersion, Seen, Subject, TypeName,
};
use myko_journal::{Journal as _, MemoryJournal, Shelf};
use myko_node::{
    Build, Draft, LevelReading, LevelRefused, Migration, Refusal, Verdict, WriteError,
};
use myko_proof_slice::{Outcome, Shown, Who, World, head_of, note, removal};

const LAMPS: &str = "proof-slice-lamps";

fn notes() -> Arc<str> {
    note().package
}

fn task() -> TypeName {
    TypeName::new(&notes(), "Task", 1)
}

fn lamp() -> TypeName {
    TypeName::new(LAMPS, "Lamp", 1)
}

fn at(ty: &TypeName, major: u32) -> TypeName {
    TypeName {
        major,
        ..ty.clone()
    }
}

fn entity(id: &str) -> Subject {
    Subject::Entity(id.into())
}

/// A relaxed change of one field, or its delete, in the shape of `ty`.
fn set(
    ty: &TypeName,
    subject: &Subject,
    field: &str,
    value: Option<&[u8]>,
    seen: &[&Entry],
) -> Outcome<Draft> {
    let edits = FieldEdits::new(vec![FieldEdit {
        field: field.into(),
        value: value.map(Payload::new),
        seen: Seen::new(seen.iter().map(|entry| entry.header().id()).collect()),
    }])
    .ok_or("an edit names a field")?;
    Ok(Draft {
        ty: ty.clone(),
        subject: subject.clone(),
        edit: Edit::Fields(edits),
        authority: Authority::Relaxed,
    })
}

fn write(w: &mut World, by: Who, draft: Draft) -> Outcome<Entry> {
    let root = w.project;
    Ok(w.mesh.node_mut(by)?.write(root, draft)?)
}

/// Why `by` did not write `draft` because of a level.
fn refused(w: &mut World, by: Who, draft: Draft) -> Outcome<LevelRefused> {
    let root = w.project;
    match w.mesh.node_mut(by)?.write(root, draft) {
        Err(WriteError::Level(refused)) => Ok(refused),
        other => Err(format!("not refused for a level: {other:?}").into()),
    }
}

/// `draft` signed by `by` without its own checks.
fn forge(w: &World, by: Who, draft: Draft) -> Outcome<Entry> {
    w.mesh.forge(by, w.owner, w.project, draft)
}

fn take(w: &mut World, to: Who, entries: &[&Entry]) -> Outcome {
    for entry in entries {
        let verdict = w.mesh.deliver(to, entry)?;
        assert!(
            matches!(verdict, Verdict::Accepted | Verdict::Duplicate),
            "{verdict:?}"
        );
    }
    Ok(())
}

fn shows(w: &World, who: Who, ty: &TypeName, id: &str, field: &str) -> Outcome<Shown> {
    Ok(w.mesh.node(who)?.shown(w.project, ty, &entity(id), field))
}

fn title(w: &World, who: Who, id: &str) -> Outcome<Shown> {
    shows(w, who, &note(), id, "title")
}

fn value(bytes: &[u8]) -> Shown {
    Shown::Value(bytes.to_vec())
}

/// A value, or `None` for an absence, and the major it was written at.
type Member<'a> = (Option<&'a [u8]>, u32);

/// A collision's values and majors, in a set's order. `None` is an absence.
fn members(shown: &Shown) -> Outcome<Vec<Member<'_>>> {
    let Shown::Collision(alternates) = shown else {
        return Err(format!("not a collision: {shown:?}").into());
    };
    let mut members: Vec<_> = alternates
        .iter()
        .map(|alternate| (alternate.value.as_deref(), alternate.major))
        .collect();
    members.sort_unstable();
    Ok(members)
}

fn level(w: &World, who: Who, package: &str) -> Outcome<LevelReading> {
    Ok(w.mesh.node(who)?.level(&w.project, package))
}

fn change_of(entry: &Entry) -> Outcome<Change> {
    let Opened::Content(Content::Change(change)) = entry.open()? else {
        return Err("the entry is not a change".into());
    };
    Ok(*change)
}

/// From 1 to 2 a value is in capitals. From 2 to 3 it ends in a mark.
fn reader_of(package: &str, newest: u32) -> Build {
    Build::storing()
        .reading(package, newest)
        .upgrading(
            package,
            1,
            Arc::new(|_, _, value| (value != b"unreadable").then(|| value.to_ascii_uppercase())),
        )
        .upgrading(
            package,
            2,
            Arc::new(|_, _, value| Some([value, b"!".as_slice()].concat())),
        )
}

/// Three designated nodes. The first can migrate notes to 3.
fn upgrading_world() -> Outcome<(World, [Who; 3])> {
    let (mut w, nodes) = World::trio()?;
    let [first, ..] = nodes;
    w.mesh.install(first, reader_of(&notes(), 3))?;
    Ok((w, nodes))
}

fn migrate(w: &mut World, by: Who, to: u32) -> Outcome<Migration> {
    let root = w.project;
    Ok(w.mesh.node_mut(by)?.migrate(root, &notes(), to)?)
}

/// What `from` holds of every chain under any root, handed to `to` in order.
fn sync(w: &mut World, from: Who, to: Who) -> Outcome {
    for chain in w.mesh.snapshot(from)?.chains()? {
        w.mesh.relay(from, to, &chain, None)?;
    }
    Ok(())
}

#[test]
fn a_founding_gives_its_package_the_first_level_and_no_other_has_one() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    assert_eq!(level(&w, a, &notes())?, LevelReading::At(1));
    assert_eq!(level(&w, a, LAMPS)?, LevelReading::Unrecorded);
    let on = set(&lamp(), &entity("l"), "on", Some(b"yes"), &[])?;
    assert_eq!(
        refused(&mut w, a, on.clone())?,
        LevelRefused::Unrecorded(LAMPS.into())
    );
    let forged = forge(&w, a, on)?;
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    take(&mut w, reader, &[&forged])?;
    assert_eq!(shows(&w, reader, &lamp(), "l", "on")?, Shown::Unknown);

    let (thing, _) = w.mesh.found_thing(a, w.owner, &at(&note(), 4))?;
    assert_eq!(
        w.mesh
            .node(a)?
            .level(&myko_entry::Root::Thing(thing), &notes()),
        LevelReading::At(4)
    );
    Ok(())
}

/// Two decisions of the same package, by two writers. The lower one changes
/// nothing, whichever arrives first.
#[test]
fn a_level_is_the_greatest_decided_and_never_goes_down() -> Outcome {
    let (mut w, [a, b, late]) = World::trio()?;
    let project = w.project;
    let two = w.mesh.raise(a, project, &[(&notes(), 2)])?;
    let three = w.mesh.raise(b, project, &[(&notes(), 3)])?;
    take(&mut w, a, &[&three])?;
    take(&mut w, b, &[&two])?;
    take(&mut w, late, &[&three])?;
    assert_eq!(level(&w, late, &notes())?, LevelReading::At(3));
    take(&mut w, late, &[&two])?;
    for node in [a, b, late] {
        assert_eq!(level(&w, node, &notes())?, LevelReading::At(3));
        w.mesh.restart(node)?;
        assert_eq!(level(&w, node, &notes())?, LevelReading::At(3));
    }
    // A decision above the last takes the next version of the record.
    let four = w.mesh.raise(late, project, &[(&notes(), 4)])?;
    let Authority::Strict(decision) = change_of(&four)?.authority else {
        return Err("a level is strict".into());
    };
    assert_eq!(decision.record, RecordVersion(2));
    Ok(())
}

/// The voters decided the level. The key that carried the decision forks
/// afterward, and its entries are held. The level stays.
#[test]
fn a_level_stands_when_the_key_that_carried_it_forks() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let disk = w.mesh.snapshot(a)?;
    let project = w.project;
    let raised = w.mesh.raise(a, project, &[(&notes(), 2)])?;
    w.mesh.roll_back(a, disk)?;
    let other = w.mesh.write(a, project, "n", "title", b"other branch")?;
    for (node, order) in [(b, [&raised, &other]), (c, [&other, &raised])] {
        for entry in order {
            w.mesh.deliver(node, entry)?;
        }
        assert_eq!(w.mesh.shelf(node, &raised)?, Some(Shelf::Held));
        assert_eq!(level(&w, node, &notes())?, LevelReading::At(2));
        w.mesh.restart(node)?;
        assert_eq!(level(&w, node, &notes())?, LevelReading::At(2));
    }
    // A held entry that no majority decided gives no level.
    let (mut draft, record) = w
        .mesh
        .node(b)?
        .draft_levels(project, &BTreeMap::from([(notes(), 9)]))?;
    draft.authority = w.mesh.decide(w.owner, project, &draft, record, &[a])?;
    let alone = forge(&w, a, draft)?;
    w.mesh.deliver(b, &other)?;
    w.mesh.deliver(b, &alone)?;
    assert_eq!(w.mesh.shelf(b, &alone)?, Some(Shelf::Held));
    assert_eq!(level(&w, b, &notes())?, LevelReading::At(2));
    Ok(())
}

/// An entry waits in quarantine for the one before it. A decision that waits
/// decides nothing yet.
#[test]
fn a_decision_in_quarantine_gives_no_level() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    let opened = w.mesh.write(a, project, "n", "title", b"first")?;
    let before = w.mesh.write(a, project, "n", "body", b"before")?;
    let raised = w.mesh.raise(a, project, &[(&notes(), 2)])?;
    take(&mut w, b, &[&opened])?;
    assert!(matches!(w.mesh.deliver(b, &raised)?, Verdict::Pending(_)));
    assert_eq!(level(&w, b, &notes())?, LevelReading::At(1));
    w.mesh.restart(b)?;
    assert_eq!(level(&w, b, &notes())?, LevelReading::At(1));
    take(&mut w, b, &[&before])?;
    assert_eq!(level(&w, b, &notes())?, LevelReading::At(2));
    Ok(())
}

#[test]
fn a_level_that_no_majority_decided_is_refused() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    let (draft, record) = w
        .mesh
        .node(a)?
        .draft_levels(project, &BTreeMap::from([(notes(), 2)]))?;
    let relaxed = forge(&w, a, draft.clone())?;
    let mut minority = draft.clone();
    minority.authority = w.mesh.decide(w.owner, project, &draft, record, &[a])?;
    let minority = forge(&w, a, minority)?;
    assert!(matches!(
        w.mesh.deliver(b, &relaxed)?,
        Verdict::Refused(Refusal::Malformed(_))
    ));
    assert!(matches!(
        w.mesh.deliver(b, &minority)?,
        Verdict::Refused(Refusal::NoMajority(_))
    ));
    assert_eq!(level(&w, b, &notes())?, LevelReading::At(1));
    Ok(())
}

/// Two packages that must move together are raised by one entry, so no node
/// holds one raise without the other.
#[test]
fn one_decision_raises_several_packages_at_once() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    let first = w.mesh.raise(a, project, &[(LAMPS, 1)])?;
    let both = w.mesh.raise(a, project, &[(&notes(), 2), (LAMPS, 2)])?;
    take(&mut w, b, &[&first])?;
    assert_eq!(level(&w, b, LAMPS)?, LevelReading::At(1));
    take(&mut w, b, &[&both])?;
    for package in [&*notes(), LAMPS] {
        assert_eq!(level(&w, b, package)?, LevelReading::At(2));
    }
    Ok(())
}

/// A value above the level is kept, shows nothing and replaces nothing. It
/// becomes current when the level reaches it, with nothing written then.
#[test]
fn a_value_above_the_level_waits_for_it() -> Outcome {
    let (mut w, [a, b, reader]) = World::trio()?;
    let project = w.project;
    let old = w.mesh.write(a, project, "n", "title", b"old")?;
    let ahead = forge(
        &w,
        b,
        set(
            &at(&note(), 2),
            &entity("n"),
            "title",
            Some(b"new"),
            &[&old],
        )?,
    )?;
    let alone = forge(
        &w,
        b,
        set(&at(&note(), 2), &entity("m"), "title", Some(b"only"), &[])?,
    )?;
    take(&mut w, reader, &[&old, &ahead])?;
    assert_eq!(title(&w, reader, "n")?, value(b"old"));
    // It is not what a writer at the level sees either.
    let node = w.mesh.node_mut(reader)?;
    let next = node.write_seen(
        project,
        set(&note(), &entity("n"), "title", Some(b"next"), &[])?,
    )?;
    let Edit::Fields(edits) = change_of(&next)?.edit else {
        return Err("a change of fields".into());
    };
    let named: Vec<_> = edits
        .edits()
        .iter()
        .flat_map(|edit| edit.seen.entries())
        .collect();
    assert_eq!(named, [&old.header().id()]);

    let other = w.mesh.start("other")?;
    w.join(other)?;
    take(&mut w, other, &[&alone])?;
    assert_eq!(title(&w, other, "m")?, Shown::Unknown);
    let raised = w.mesh.raise(a, project, &[(&notes(), 2)])?;
    take(&mut w, other, &[&old, &raised])?;
    assert_eq!(title(&w, other, "m")?, value(b"only"));
    Ok(())
}

/// A removal above the level removes nothing until the level reaches it.
#[test]
fn a_removal_above_the_level_waits_for_it() -> Outcome {
    let (mut w, [a, b, reader]) = World::trio()?;
    let project = w.project;
    let old = w.mesh.write(a, project, "n", "title", b"old")?;
    let mut gone = removal("n", &[&old]);
    gone.ty.major = 2;
    let gone = forge(&w, b, gone)?;
    take(&mut w, reader, &[&old, &gone])?;
    assert_eq!(title(&w, reader, "n")?, value(b"old"));
    let seen = w
        .mesh
        .node_mut(reader)?
        .write_seen(project, removal("n", &[]))?;
    let Edit::Remove(seen) = change_of(&seen)?.edit else {
        return Err("a removal".into());
    };
    assert_eq!(seen.entries(), [old.header().id()]);
    Ok(())
}

/// A writer that ignores the rules names a value of level 2 from a change in
/// the shape of level 1. The newer value stands beside it.
#[test]
fn an_older_shape_never_replaces_a_newer_one() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    let raised = w.mesh.raise(a, project, &[(&notes(), 2)])?;
    let newer = w.mesh.write(a, project, "n", "title", b"NEWER")?;
    let older = forge(
        &w,
        b,
        set(&note(), &entity("n"), "title", Some(b"older"), &[&newer])?,
    )?;
    take(&mut w, a, &[&older])?;
    assert_eq!(
        members(&title(&w, a, "n")?)?,
        [(Some(b"NEWER".as_slice()), 2), (Some(b"older"), 1)]
    );
    // The other way round it is an ordinary replacement.
    let settled = w.mesh.node_mut(a)?.write_seen(
        project,
        set(
            &at(&note(), 2),
            &entity("n"),
            "title",
            Some(b"SETTLED"),
            &[],
        )?,
    )?;
    take(&mut w, b, &[&raised, &newer, &older, &settled])?;
    for node in [a, b] {
        assert_eq!(title(&w, node, "n")?, value(b"SETTLED"));
    }
    Ok(())
}

/// Five may be dollars in one shape and cents in the next.
#[test]
fn equal_bytes_in_two_shapes_do_not_agree() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    w.mesh.raise(a, project, &[(&notes(), 2)])?;
    w.mesh.write(a, project, "n", "price", b"5")?;
    let late = w.mesh.write(b, project, "n", "price", b"5")?;
    take(&mut w, a, &[&late])?;
    assert_eq!(
        members(&shows(&w, a, &note(), "n", "price")?)?,
        [(Some(b"5".as_slice()), 1), (Some(b"5"), 2)]
    );
    // An absence has no shape.
    let gone = write(&mut w, b, set(&note(), &entity("m"), "price", None, &[])?)?;
    write(
        &mut w,
        a,
        set(&at(&note(), 2), &entity("m"), "price", None, &[])?,
    )?;
    take(&mut w, a, &[&gone])?;
    assert_eq!(shows(&w, a, &note(), "m", "price")?, Shown::Absent);
    Ok(())
}

#[test]
fn one_value_below_the_level_says_its_shape() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let project = w.project;
    w.mesh.write(a, project, "n", "title", b"old")?;
    w.mesh.raise(a, project, &[(&notes(), 2)])?;
    assert_eq!(
        title(&w, a, "n")?,
        Shown::Older {
            value: b"old".to_vec(),
            major: 1
        }
    );
    Ok(())
}

/// An edge names its ends with their types. The same pair is the same edge
/// at every level.
#[test]
fn a_subject_is_the_same_at_every_level() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let project = w.project;
    let edge = |major| Subject::Edge {
        from: EntityRef {
            ty: at(&note(), major),
            id: "n".into(),
        },
        to: EntityRef {
            ty: at(&task(), major),
            id: "t".into(),
        },
    };
    let link = TypeName::new(&notes(), "Link", 1);
    let old = write(&mut w, a, set(&link, &edge(1), "why", Some(b"old"), &[])?)?;
    w.mesh.raise(a, project, &[(&notes(), 2)])?;
    write(
        &mut w,
        a,
        set(&at(&link, 2), &edge(2), "why", Some(b"NEW"), &[&old])?,
    )?;
    for major in [1, 2] {
        assert_eq!(
            w.mesh.node(a)?.shown(project, &link, &edge(major), "why"),
            value(b"NEW")
        );
    }
    Ok(())
}

/// A migrated edge names its ends at the new major too.
#[test]
fn a_migrated_edge_is_the_same_edge_in_one_shape() -> Outcome {
    let (mut w, [a, b, _]) = upgrading_world()?;
    let project = w.project;
    let link = TypeName::new(&notes(), "Link", 1);
    let edge = Subject::Edge {
        from: EntityRef {
            ty: note(),
            id: "n".into(),
        },
        to: EntityRef {
            ty: task(),
            id: "t".into(),
        },
    };
    write(&mut w, a, set(&link, &edge, "why", Some(b"old"), &[])?)?;
    let migration = migrate(&mut w, a, 2)?;
    w.mesh.publish_level(a, &migration)?;
    sync(&mut w, a, b)?;
    for node in [a, b] {
        assert_eq!(
            w.mesh.node(node)?.shown(project, &link, &edge, "why"),
            value(b"OLD")
        );
    }
    Ok(())
}

#[test]
fn a_change_names_each_package_at_one_major() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let edge = Subject::Edge {
        from: EntityRef {
            ty: note(),
            id: "n".into(),
        },
        to: EntityRef {
            ty: at(&task(), 2),
            id: "t".into(),
        },
    };
    let other = TypeName::new("proof-slice-links", "Link", 1);
    for ty in [other, TypeName::new(&notes(), "Link", 1)] {
        let mixed = forge(&w, a, set(&ty, &edge, "why", Some(b"x"), &[])?)?;
        assert!(matches!(
            w.mesh.deliver(b, &mixed)?,
            Verdict::Refused(Refusal::Malformed(_))
        ));
    }
    Ok(())
}

/// The node keeps every entry whole, passes it on, says that it holds, shows
/// no value and writes none. It holds for that package alone and serves on.
#[test]
fn a_node_that_cannot_read_the_level_holds() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    w.mesh
        .install(b, Build::storing().reading(&notes(), 1).reading(LAMPS, 1))?;
    let first = w.mesh.write(a, project, "n", "title", b"first")?;
    let lamps = w.mesh.raise(a, project, &[(LAMPS, 1)])?;
    let lit = write(
        &mut w,
        a,
        set(&lamp(), &entity("l"), "on", Some(b"yes"), &[])?,
    )?;
    take(&mut w, b, &[&first, &lamps, &lit])?;
    assert_eq!(title(&w, b, "n")?, value(b"first"));

    let raised = w.mesh.raise(a, project, &[(&notes(), 2)])?;
    let second = w.mesh.write(a, project, "n", "title", b"SECOND")?;
    take(&mut w, b, &[&raised, &second])?;
    for _ in 0..2 {
        assert_eq!(
            level(&w, b, &notes())?,
            LevelReading::Held { reads: 1, root: 2 }
        );
        for ty in [note(), task()] {
            assert_eq!(
                shows(&w, b, &ty, "n", "title")?,
                Shown::NeedsNewer {
                    reads: Some(1),
                    level: 2
                }
            );
            for major in [1, 2] {
                assert_eq!(
                    refused(
                        &mut w,
                        b,
                        set(&at(&ty, major), &entity("n"), "title", Some(b"x"), &[])?
                    )?,
                    LevelRefused::NeedsNewer {
                        package: notes(),
                        reads: Some(1),
                        level: 2
                    }
                );
            }
        }
        assert!(w.mesh.serving(b, project)?);
        assert_eq!(level(&w, b, LAMPS)?, LevelReading::At(1));
        assert_eq!(shows(&w, b, &lamp(), "l", "on")?, value(b"yes"));
        w.mesh.restart(b)?;
    }
    let further = w.mesh.start("further")?;
    w.join(further)?;
    w.mesh.relay(b, further, &second.header().chain(), None)?;
    assert_eq!(title(&w, further, "n")?, title(&w, a, "n")?);
    assert_eq!(members(&title(&w, a, "n")?)?.len(), 2);

    // A newer build of the same node reads what it kept.
    w.mesh.install(b, Build::storing().reading(&notes(), 2))?;
    assert_eq!(title(&w, b, "n")?, title(&w, a, "n")?);
    assert_eq!(level(&w, b, LAMPS)?, LevelReading::NotLinked { root: 1 });
    Ok(())
}

#[test]
fn a_node_writes_at_the_level_and_never_relabels_a_value() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let project = w.project;
    let draft = |major| set(&at(&note(), major), &entity("n"), "title", Some(b"x"), &[]);
    assert_eq!(
        refused(&mut w, a, draft(2)?)?,
        LevelRefused::NotAtLevel {
            ty: at(&note(), 2),
            level: 1
        }
    );
    w.mesh.raise(a, project, &[(&notes(), 2)])?;
    assert_eq!(
        refused(&mut w, a, draft(1)?)?,
        LevelRefused::NotAtLevel {
            ty: note(),
            level: 2
        }
    );
    write(&mut w, a, draft(2)?)?;
    Ok(())
}

/// Only a control type that a majority used, and that the build does not
/// read, stops a node. It passes the entry on all the same.
#[test]
fn a_node_that_cannot_read_a_control_type_stops_serving() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    let old = w.mesh.start_reading("old", &note(), 1, &["title"])?;
    assert!(!w.mesh.serving(old, project)?, "it holds no founding yet");
    w.join(old)?;
    let mut loose = set(&note(), &entity("x"), "terms", Some(b"x"), &[])?;
    loose.ty = TypeName::new(CONTROL, "loose", 1);
    let loose = forge(&w, b, loose)?;
    take(&mut w, old, &[&loose])?;
    assert!(w.mesh.serving(old, project)?);

    let required = w.mesh.require_statement(a, project, "retention-policy")?;
    take(&mut w, old, &[&required])?;
    for _ in 0..2 {
        assert!(!w.mesh.serving(old, project)?);
        assert_eq!(w.mesh.node(old)?.unread(&project), ["retention-policy@1"]);
        w.mesh.restart(old)?;
    }
    let further = w.mesh.start("further")?;
    w.join(further)?;
    w.mesh
        .relay(old, further, &required.header().chain(), None)?;
    assert_eq!(w.mesh.shelf(further, &required)?, Some(Shelf::Accepted));
    assert!(w.mesh.serving(further, project)?);

    // A later form of the level record is one more it cannot read.
    let mut later = change_of(&w.mesh.raise(a, project, &[(&notes(), 2)])?)?;
    later.ty.major = 2;
    let draft = Draft {
        ty: later.ty,
        subject: later.subject,
        edit: later.edit,
        authority: Authority::Relaxed,
    };
    let later = w.mesh.write_decided(a, project, draft, RecordVersion(1))?;
    let fresh = w.mesh.start("fresh")?;
    w.join(fresh)?;
    sync(&mut w, a, fresh)?;
    assert_eq!(w.mesh.shelf(fresh, &later)?, Some(Shelf::Accepted));
    assert!(!w.mesh.serving(fresh, project)?);
    Ok(())
}

#[test]
fn a_node_names_the_fields_it_does_not_know() -> Outcome {
    let (mut w, [a, ..]) = World::trio()?;
    let project = w.project;
    let old = w.mesh.start_reading("old", &note(), 1, &["title"])?;
    w.join(old)?;
    let title = w.mesh.write(a, project, "n", "title", b"t")?;
    let added = w.mesh.write(a, project, "n", "added", b"x")?;
    take(&mut w, old, &[&title, &added])?;
    assert_eq!(
        w.mesh
            .node(old)?
            .unknown_fields(project, &note(), &entity("n")),
        ["added"]
    );
    Ok(())
}

fn raises(all: &[(&str, u32)]) -> BTreeMap<Arc<str>, u32> {
    all.iter()
        .map(|(package, major)| ((*package).into(), *major))
        .collect()
}

#[test]
fn a_raise_that_would_hurt_is_not_drafted() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let project = w.project;
    let notes = notes();
    w.mesh.install(
        a,
        Build::storing()
            .reading(&notes, 3)
            .reading(LAMPS, 2)
            .requiring(&notes, 2, LAMPS, 2),
    )?;
    let draft = |w: &World, all: &[(&str, u32)]| -> Outcome<_> {
        Ok(w.mesh.node(a)?.draft_levels(project, &raises(all)).err())
    };
    assert_eq!(
        draft(&w, &[(&notes, 4)])?,
        Some(LevelRefused::NeedsNewer {
            package: notes.clone(),
            reads: Some(3),
            level: 4
        })
    );
    assert_eq!(
        draft(&w, &[(&notes, 1)])?,
        Some(LevelRefused::NotARaise {
            package: notes.clone(),
            level: 1
        })
    );
    assert_eq!(draft(&w, &[])?, Some(LevelRefused::NothingToRaise));
    // Notes at 2 needs lamps at 2, so they are raised in one decision.
    let broken = Some(LevelRefused::BreaksRequirement {
        package: notes.clone(),
        major: 2,
        needs: LAMPS.into(),
        at_least: 2,
    });
    assert_eq!(draft(&w, &[(&notes, 2)])?, broken);
    assert_eq!(draft(&w, &[(&notes, 2), (LAMPS, 1)])?, broken);
    assert_eq!(draft(&w, &[(&notes, 2), (LAMPS, 2)])?, None);
    Ok(())
}

/// The values are migrated first. A build that can do it does not publish
/// before, and no build publishes over a migration that is half done.
#[test]
fn a_level_is_not_drafted_before_its_values_are_migrated() -> Outcome {
    let (mut w, [a, b, _]) = upgrading_world()?;
    let project = w.project;
    for id in ["n", "m"] {
        w.mesh.write(a, project, id, "title", b"old")?;
    }
    let unmigrated = LevelRefused::Unmigrated {
        package: notes(),
        to: 2,
    };
    let to_two = raises(&[(&notes(), 2)]);
    assert_eq!(
        w.mesh.node(a)?.draft_levels(project, &to_two).err(),
        Some(unmigrated.clone())
    );
    let before = w.mesh.snapshot(a)?;
    let migration = migrate(&mut w, a, 2)?;
    assert!(w.mesh.node(a)?.draft_levels(project, &to_two).is_ok());
    // `b` has no reader, and holds one of the two values.
    let half = migration.values.first().ok_or("two values")?;
    for chain in before.chains()? {
        w.mesh.relay(a, b, &chain, half.header().number())?;
    }
    assert_eq!(
        w.mesh.node(b)?.draft_levels(project, &to_two).err(),
        Some(unmigrated)
    );
    Ok(())
}

/// What every node said it reads is the signal. The least of it is where the
/// level goes, and it goes by itself.
#[test]
fn a_level_rises_to_the_least_that_every_designated_node_reads() -> Outcome {
    let (mut w, nodes) = World::trio()?;
    let [a, b, c] = nodes;
    let project = w.project;
    let old = w.mesh.write(a, project, "n", "title", b"old")?;
    take(&mut w, b, &[&old])?;
    take(&mut w, c, &[&old])?;
    let say = |w: &mut World, who: Who, newest: u32| -> Outcome {
        w.mesh.install(who, reader_of(&notes(), newest))?;
        let said = w
            .mesh
            .node_mut(who)?
            .state_reads(project)?
            .ok_or("it has something to say")?;
        assert_eq!(w.mesh.node_mut(who)?.state_reads(project)?, None);
        for to in nodes {
            w.mesh.deliver(to, &said)?;
        }
        Ok(())
    };
    say(&mut w, a, 3)?;
    say(&mut w, b, 3)?;
    // The third has not said anything, so nothing rises.
    assert_eq!(w.mesh.raise_when_ready(a, project)?, None);
    say(&mut w, c, 1)?;
    assert_eq!(w.mesh.raise_when_ready(a, project)?, None);
    say(&mut w, c, 2)?;
    w.mesh
        .raise_when_ready(a, project)?
        .ok_or("every node reads 2")?;
    assert_eq!(level(&w, a, &notes())?, LevelReading::At(2));
    assert_eq!(title(&w, a, "n")?, value(b"OLD"));
    assert_eq!(w.mesh.raise_when_ready(a, project)?, None);
    say(&mut w, c, 3)?;
    w.mesh
        .raise_when_ready(a, project)?
        .ok_or("every node reads 3")?;
    assert_eq!(title(&w, a, "n")?, value(b"OLD!"));
    // One node goes back to an older build. The level stays and it holds.
    w.mesh.install(c, reader_of(&notes(), 1))?;
    sync(&mut w, a, c)?;
    assert_eq!(
        level(&w, c, &notes())?,
        LevelReading::Held { reads: 1, root: 3 }
    );
    Ok(())
}

/// A node cannot speak for another about what it reads.
#[test]
fn a_node_says_only_what_it_reads_itself() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (ty, subject) = Control::reads(&w.mesh.node(c)?.id());
    let edit = Majors::new(raises(&[(&notes(), 9)]))
        .and_then(|majors| majors.edit())
        .ok_or("one package")?;
    let forged = forge(
        &w,
        a,
        Draft {
            ty,
            subject,
            edit,
            authority: Authority::Relaxed,
        },
    )?;
    assert!(matches!(
        w.mesh.deliver(b, &forged)?,
        Verdict::Refused(Refusal::Malformed(_))
    ));
    Ok(())
}

/// Notes and tasks with one value, two concurrent values, a value under a
/// delete, a removed subject and a value of two fields. `a` holds them all.
fn varied(w: &mut World, [a, b, _]: [Who; 3]) -> Outcome {
    let project = w.project;
    let base = w.mesh.write(a, project, "one", "title", b"base")?;
    write(
        w,
        a,
        set(&note(), &entity("one"), "title", Some(b"next"), &[&base])?,
    )?;
    w.mesh.write(a, project, "one", "body", b"body")?;
    write(
        w,
        a,
        set(&task(), &entity("t"), "title", Some(b"job"), &[])?,
    )?;
    w.mesh.write(a, project, "two", "title", b"left")?;
    let right = w.mesh.write(b, project, "two", "title", b"right")?;
    take(w, a, &[&right])?;
    let doomed = w.mesh.write(a, project, "gone", "title", b"gone")?;
    write(
        w,
        a,
        set(&note(), &entity("gone"), "title", None, &[&doomed])?,
    )?;
    let removed = w.mesh.write(a, project, "removed", "title", b"x")?;
    write(w, a, removal("removed", &[&removed]))?;
    Ok(())
}

const SHOWN: [(&str, &str, &str); 6] = [
    ("Note", "one", "title"),
    ("Note", "one", "body"),
    ("Task", "t", "title"),
    ("Note", "two", "title"),
    ("Note", "gone", "title"),
    ("Note", "removed", "title"),
];

/// What a node shows, without entry ids, which differ between two runs.
fn plain(w: &World, who: Who) -> Outcome<Vec<String>> {
    SHOWN
        .iter()
        .map(|(name, id, field)| {
            let shown = shows(w, who, &TypeName::new(&notes(), name, 1), id, field)?;
            Ok(match shown {
                Shown::Collision(_) => format!("{:?}", members(&shown)?),
                other => format!("{other:?}"),
            })
        })
        .collect()
}

fn migrated() -> Vec<String> {
    let two = [
        (Some(b"LEFT".as_slice()), 2_u32),
        (Some(b"RIGHT".as_slice()), 2),
    ];
    vec![
        format!("{:?}", value(b"NEXT")),
        format!("{:?}", value(b"BODY")),
        format!("{:?}", value(b"JOB")),
        format!("{two:?}"),
        format!("{:?}", Shown::Absent),
        format!("{:?}", Shown::Absent),
    ]
}

/// `disk` as it was before `by`'s entries after `cut` were written.
fn cut_disk(w: &World, by: Who, disk: &MemoryJournal, cut: u64) -> Outcome<MemoryJournal> {
    let own = myko_entry::ChainId::of(&w.mesh.node(by)?.key(), &w.project);
    let mut before = MemoryJournal::new();
    before.start()?;
    for chain in disk.chains()? {
        let mut number = Some(myko_entry::Sequence::FIRST);
        while let Some(at) = number.filter(|at| chain != own || at.get() <= cut) {
            let records = disk.at(&chain, at)?;
            if records.is_empty() {
                break;
            }
            before.commit(records)?;
            number = at.next();
        }
    }
    Ok(before)
}

/// The migration is stopped after each entry it writes, and once before the
/// first. The same node finishes it, or another that holds what it wrote. It
/// is one migration each time, and gives one state.
#[test]
fn a_migration_stopped_at_any_point_ends_the_same() -> Outcome {
    let (mut w, nodes) = upgrading_world()?;
    let [a, b, reader] = nodes;
    let project = w.project;
    w.mesh.install(b, reader_of(&notes(), 2))?;
    varied(&mut w, nodes)?;
    sync(&mut w, a, b)?;
    let before = plain(&w, a)?;
    let start = w
        .mesh
        .snapshot(a)?
        .top(&myko_entry::ChainId::of(&w.mesh.node(a)?.key(), &project))?
        .ok_or("a wrote")?
        .get();
    let untouched = w.mesh.snapshot(b)?;
    let whole = migrate(&mut w, a, 2)?;
    assert_eq!(whole.id, MigrationId::of(&project, &notes(), 2));
    // One for each note and task with a value, and one more for the second
    // of two concurrent values.
    assert_eq!(whole.values.len(), 4);
    assert_eq!(migrate(&mut w, a, 2)?, whole, "a second run writes nothing");
    let disk = w.mesh.snapshot(a)?;
    let steps = u64::try_from(whole.values.len())?;
    for done in 0..=steps {
        let cut = cut_disk(&w, a, &disk, start.saturating_add(done))?;
        for other in [false, true] {
            w.mesh.roll_back(a, cut.clone())?;
            w.mesh.roll_back(b, untouched.clone())?;
            sync(&mut w, a, b)?;
            let by = if other { b } else { a };
            assert_eq!(plain(&w, by)?, before, "no reader sees a mixed state");
            assert_eq!(
                w.mesh.node(by)?.unpublished(project),
                if done == 0 {
                    Vec::new()
                } else {
                    vec![(notes(), 2)]
                }
            );
            let resumed = migrate(&mut w, by, 2)?;
            assert_eq!(resumed.id, whole.id);
            assert_eq!(resumed.values.len(), whole.values.len());
            let kept = usize::try_from(done)?;
            assert!(
                whole
                    .values
                    .iter()
                    .take(kept)
                    .all(|entry| resumed.values.contains(entry)),
                "what was written stands"
            );
            assert_eq!(plain(&w, by)?, before);
            w.mesh.publish_level(by, &resumed)?;
            assert_eq!(plain(&w, by)?, migrated(), "stopped after {done}");
            let fresh = w.mesh.start(&format!("fresh {done} {other}"))?;
            w.join(fresh)?;
            sync(&mut w, by, fresh)?;
            assert_eq!(plain(&w, fresh)?, migrated());
        }
    }
    // Two nodes that ran it apart, neither holding what the other wrote.
    w.mesh.roll_back(a, cut_disk(&w, a, &disk, start)?)?;
    w.mesh.roll_back(b, untouched)?;
    let (left, right) = (migrate(&mut w, a, 2)?, migrate(&mut w, b, 2)?);
    assert_eq!(left.id, right.id);
    w.mesh.publish_level(a, &left)?;
    sync(&mut w, a, reader)?;
    sync(&mut w, b, reader)?;
    assert_eq!(plain(&w, reader)?, migrated());
    Ok(())
}

/// The old values change while the migration runs. What it wrote before is
/// written again over, and nothing collides with a value nobody chose.
#[test]
fn a_change_made_during_a_migration_is_migrated_too() -> Outcome {
    let (mut w, [a, b, c]) = upgrading_world()?;
    let project = w.project;
    let base = w.mesh.write(a, project, "n", "title", b"base")?;
    let doomed = w.mesh.write(a, project, "d", "title", b"doomed")?;
    let first = w.mesh.write(a, project, "p", "title", b"first")?;
    take(&mut w, b, &[&base, &doomed, &first])?;
    // `b` replaced the first and then its own replacement. Only the last
    // arrives before the migration runs.
    let second = write(
        &mut w,
        b,
        set(&note(), &entity("p"), "title", Some(b"second"), &[&first])?,
    )?;
    let third = write(
        &mut w,
        c,
        set(&note(), &entity("p"), "title", Some(b"third"), &[&second])?,
    )?;
    take(&mut w, a, &[&third])?;
    let begun = migrate(&mut w, a, 2)?;
    write(
        &mut w,
        a,
        set(&note(), &entity("n"), "title", Some(b"changed"), &[&base])?,
    )?;
    write(
        &mut w,
        a,
        set(&note(), &entity("d"), "title", None, &[&doomed])?,
    )?;
    take(&mut w, a, &[&second])?;
    assert_eq!(title(&w, a, "p")?, value(b"third"));
    let level = w.mesh.publish_level(a, &begun)?;
    assert_eq!(title(&w, a, "n")?, value(b"CHANGED"));
    assert_eq!(title(&w, a, "d")?, Shown::Absent);
    assert_eq!(title(&w, a, "p")?, value(b"THIRD"));

    // Once the level is published a late change is for a person to settle.
    let late = write(
        &mut w,
        b,
        set(&note(), &entity("n"), "title", Some(b"late"), &[&base])?,
    )?;
    take(&mut w, a, &[&late])?;
    let before = w.mesh.node(a)?.head(&level.header().chain())?;
    migrate(&mut w, a, 2)?;
    assert_eq!(w.mesh.node(a)?.head(&level.header().chain())?, before);
    assert_eq!(
        members(&title(&w, a, "n")?)?,
        [(Some(b"CHANGED".as_slice()), 2), (Some(b"late"), 1)]
    );
    Ok(())
}

/// A program at level 2 wrote a value that the migrating node, still at 1,
/// received before the level. No migration writes over it.
#[test]
fn a_migration_replaces_only_what_a_migration_wrote() -> Outcome {
    let (mut w, [a, b, _]) = upgrading_world()?;
    let project = w.project;
    let base = w.mesh.write(a, project, "n", "title", b"base")?;
    take(&mut w, b, &[&base])?;
    let changed = write(
        &mut w,
        a,
        set(&note(), &entity("n"), "title", Some(b"changed"), &[&base])?,
    )?;
    let chosen = forge(
        &w,
        b,
        set(
            &at(&note(), 2),
            &entity("n"),
            "title",
            Some(b"CHOSEN"),
            &[&base],
        )?,
    )?;
    take(&mut w, a, &[&chosen])?;
    let migration = migrate(&mut w, a, 2)?;
    w.mesh.publish_level(a, &migration)?;
    assert_eq!(
        members(&title(&w, a, "n")?)?,
        [(Some(b"CHANGED".as_slice()), 2), (Some(b"CHOSEN"), 2)],
        "{changed:?}"
    );
    Ok(())
}

/// Another node migrated a value that this one holds as a header alone. It
/// cannot tell whether that value is still current, so it leaves it.
#[test]
fn a_migrated_value_of_an_entry_not_held_is_left_alone() -> Outcome {
    let (mut w, [a, b, c]) = upgrading_world()?;
    let project = w.project;
    w.mesh.install(c, reader_of(&notes(), 2))?;
    let hidden = w.mesh.write(a, project, "n", "title", b"hidden")?;
    let migration = migrate(&mut w, a, 2)?;
    let known = w.mesh.write(b, project, "n", "title", b"known")?;
    w.mesh.deliver_header(c, &hidden)?;
    let values: Vec<&Entry> = migration.values.iter().collect();
    take(&mut w, c, &values)?;
    take(&mut w, c, &[&known])?;
    let resumed = migrate(&mut w, c, 2)?;
    w.mesh.publish_level(c, &resumed)?;
    assert_eq!(
        members(&title(&w, c, "n")?)?,
        [(Some(b"HIDDEN".as_slice()), 2), (Some(b"KNOWN"), 2)]
    );
    Ok(())
}

#[test]
fn a_migration_that_cannot_finish_writes_nothing() -> Outcome {
    let (mut w, [a, b, _]) = upgrading_world()?;
    let project = w.project;
    w.mesh.write(a, project, "a", "title", b"fine")?;
    let bad = w.mesh.write(a, project, "b", "title", b"unreadable")?;
    let chain = bad.header().chain();
    let refused = |w: &mut World, who: Who, to: u32| match w.mesh.node_mut(who)?.migrate(
        project,
        &notes(),
        to,
    ) {
        Err(WriteError::Level(refused)) => Ok::<_, Box<dyn std::error::Error>>(refused),
        other => Err(format!("{other:?}").into()),
    };
    assert!(matches!(
        refused(&mut w, a, 2)?,
        LevelRefused::Unreadable { .. }
    ));
    assert!(matches!(
        refused(&mut w, a, 4)?,
        LevelRefused::NeedsNewer { .. }
    ));
    assert_eq!(
        w.mesh.node(a)?.head(&chain)?,
        myko_node::HeadReading::Current(head_of(&bad)?)
    );
    // A build with no reader from 1.
    w.mesh.write(b, project, "c", "title", b"x")?;
    assert_eq!(refused(&mut w, b, 2)?, LevelRefused::NoReader(note()));
    Ok(())
}

/// From 1 to 3 in one migration, one reader after the other. A value already
/// at 2 takes the second reader alone.
#[test]
fn a_migration_reads_each_value_from_the_major_it_was_written_at() -> Outcome {
    let (mut w, [a, ..]) = upgrading_world()?;
    let project = w.project;
    w.mesh.write(a, project, "n", "title", b"one")?;
    let two = migrate(&mut w, a, 2)?;
    // Begun at 1, for 3, and finished at 2.
    let three = migrate(&mut w, a, 3)?;
    w.mesh.publish_level(a, &two)?;
    w.mesh.write(a, project, "m", "title", b"Two")?;
    let resumed = migrate(&mut w, a, 3)?;
    assert_eq!(resumed.id, three.id);
    w.mesh.publish_level(a, &resumed)?;
    assert_eq!(title(&w, a, "n")?, value(b"ONE!"));
    assert_eq!(title(&w, a, "m")?, value(b"Two!"));

    // From 1 to 3 with nothing published between.
    let (mut w, [a, ..]) = upgrading_world()?;
    let project = w.project;
    w.mesh.write(a, project, "n", "title", b"one")?;
    let three = migrate(&mut w, a, 3)?;
    w.mesh.publish_level(a, &three)?;
    assert_eq!(title(&w, a, "n")?, value(b"ONE!"));
    Ok(())
}
