//! Levels. One test for each rule of type versions, and tests that a level is
//! the same in every order of arrival and at every step. The README lists the
//! rules with the test that holds each.

#![allow(clippy::panic_in_result_fn)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    Authority, CONTROL, Change, Content, Control, Edit, EntityRef, Entry, FieldEdit, FieldEdits,
    Majors, MigrationId, Opened, Payload, RecordVersion, Root, Seen, Subject, TypeName,
};
use myko_journal::{Journal as _, MemoryJournal, Shelf};
use myko_node::{
    Build, Draft, LevelReading, LevelRefused, Migration, Readiness, Refusal, Sources, Verdict,
    WriteError,
};
use myko_proof_slice::{Outcome, Shown, TestNode, Who, World, head_of, note, relaxed, removal};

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
    Ok(w.mesh
        .node(who)?
        .shown(w.project, ty, &entity(id), field)
        .value)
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
    let Authority::Level { decision, .. } = change_of(&four)?.authority else {
        return Err("a level is strict".into());
    };
    assert_eq!(decision.record, RecordVersion(3));
    for (major, record) in [(5, 4), (6, 5), (7, 6), (8, 7)] {
        let raised = w.mesh.raise(late, project, &[(&notes(), major)])?;
        let Authority::Level { decision, .. } = change_of(&raised)?.authority else {
            return Err("a level is strict".into());
        };
        assert_eq!(decision.record, RecordVersion(record));
    }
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
    // An entry past the fork that no majority decided is refused, and gives
    // no level. Statements judge what an entry says before its fork.
    let (mut draft, record) = w
        .mesh
        .node(b)?
        .draft_levels(project, &BTreeMap::from([(notes(), 9)]))?;
    draft.authority = w.mesh.decide(w.owner, project, &draft, record, &[a])?;
    let alone = forge(&w, a, draft)?;
    w.mesh.deliver(b, &other)?;
    assert!(matches!(
        w.mesh.deliver(b, &alone)?,
        Verdict::Refused(Refusal::NoMajority(_))
    ));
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
    take(&mut w, other, &[&ahead, &alone])?;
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
            w.mesh
                .node(a)?
                .shown(project, &link, &edge(major), "why")
                .value,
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
            w.mesh.node(node)?.shown(project, &link, &edge, "why").value,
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
            // A reader of the whole row learns no more than one of a field.
            for (field, shown) in w.mesh.node(b)?.fields(project, &ty, &entity("n"))? {
                assert!(
                    matches!(shown, Shown::NeedsNewer { .. }),
                    "{field}: {shown:?}"
                );
            }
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
    let (mut w, [a, b, c]) = World::trio()?;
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
        assert_eq!(w.mesh.node(old)?.unread(&project)?, ["retention-policy@1"]);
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
    let later = w.mesh.write_decided(a, project, &draft, RecordVersion(1))?;
    let fresh = w.mesh.start("fresh")?;
    w.join(fresh)?;
    sync(&mut w, a, fresh)?;
    assert_eq!(w.mesh.shelf(fresh, &later)?, Some(Shelf::Accepted));
    assert!(!w.mesh.serving(fresh, project)?);

    // A decision past a fork that names a package at two majors is out of
    // shape. It is refused, and stops nobody.
    let holder = w.mesh.start_reading("holder", &note(), 1, &["title"])?;
    w.join(holder)?;
    for text in [b"one", b"two"] {
        let branch = forge(&w, c, set(&note(), &entity("f"), "title", Some(text), &[])?)?;
        w.mesh.deliver(holder, &branch)?;
    }
    let end = |major| EntityRef {
        ty: at(&note(), major),
        id: "n".into(),
    };
    let edge = Subject::Edge {
        from: end(1),
        to: end(2),
    };
    let ty = TypeName::new(CONTROL, "mixed", 1);
    let mut mixed = set(&ty, &edge, "terms", Some(b"x"), &[])?;
    mixed.authority = w
        .mesh
        .decide(w.owner, project, &mixed, RecordVersion(1), &[a, b, c])?;
    let mixed = forge(&w, c, mixed)?;
    assert!(matches!(
        w.mesh.deliver(holder, &mixed)?,
        Verdict::Refused(Refusal::Malformed(_))
    ));
    assert!(w.mesh.serving(holder, project)?);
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
            .unknown_fields(project, &note(), &entity("n"))?,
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
    // Nobody has said anything yet, so all three are in the way.
    let mut silent = BTreeMap::new();
    for who in nodes {
        silent.insert(w.mesh.node(who)?.id(), None);
    }
    assert_eq!(
        w.mesh.node(a)?.ready(&project)?.value.remove(&notes()),
        Some(Readiness {
            level: 1,
            to: None,
            blocking: silent
        })
    );
    assert_eq!(w.mesh.raise_when_ready(a, project)?, None);
    say(&mut w, a, 3)?;
    say(&mut w, b, 3)?;
    // The third has not said anything, so nothing rises, and it shows.
    let ids = [a, b, c].map(|who| w.mesh.node(who).map(TestNode::id));
    let [_, _, third] = ids;
    let third = third?;
    let ready = |w: &World| -> Outcome<Readiness> {
        Ok(w.mesh
            .node(a)?
            .ready(&project)?
            .value
            .remove(&notes())
            .ok_or("notes have a level")?)
    };
    let blocked = |to, reads| Readiness {
        level: 1,
        to,
        blocking: BTreeMap::from([(third, reads)]),
    };
    assert_eq!(ready(&w)?, blocked(None, None));
    assert_eq!(w.mesh.raise_when_ready(a, project)?, None);
    say(&mut w, c, 1)?;
    assert_eq!(ready(&w)?, blocked(None, Some(1)));
    assert_eq!(w.mesh.raise_when_ready(a, project)?, None);
    say(&mut w, c, 2)?;
    // It can rise to 2, and the third keeps it from 3.
    assert_eq!(ready(&w)?, blocked(Some(2), Some(2)));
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
    assert_eq!(
        ready(&w)?,
        Readiness {
            level: 3,
            to: None,
            blocking: BTreeMap::new()
        }
    );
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
                w.mesh.node(by)?.unpublished(project)?,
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

/// Two copies of one node said two things at once. The least counts.
#[test]
fn a_node_that_said_two_things_reads_the_least() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let project = w.project;
    let (ty, subject) = Control::reads(&w.mesh.node(a)?.id());
    for newest in [3, 2] {
        let edit = Majors::new(raises(&[(&notes(), newest)]))
            .and_then(|majors| majors.edit())
            .ok_or("one package")?;
        write(
            &mut w,
            a,
            Draft {
                ty: ty.clone(),
                subject: subject.clone(),
                edit,
                authority: Authority::Relaxed,
            },
        )?;
    }
    let ready = w.mesh.node(a)?.ready(&project)?.value;
    assert_eq!(ready.get(&notes()).and_then(|ready| ready.to), Some(2));
    Ok(())
}

/// A build that hands out bytes says nothing of what its caller reads until
/// it states it. A node asks for no level above what its build reads.
#[test]
fn a_node_asks_only_for_a_level_its_build_reads() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let to_two = raises(&[(&notes(), 2)]);
    let (draft, _) = w.mesh.node(a)?.draft_levels(project, &to_two)?;
    let unstated = LevelRefused::Unstated {
        package: notes(),
        level: 2,
    };
    let too_new = LevelRefused::NeedsNewer {
        package: notes(),
        reads: Some(1),
        level: 2,
    };
    let unlinked = LevelRefused::NeedsNewer {
        package: notes(),
        reads: None,
        level: 2,
    };
    for (build, refused) in [
        (Build::opaque(), unstated),
        (Build::opaque().reading(&notes(), 1), too_new.clone()),
        (Build::storing().reading(&notes(), 1), too_new.clone()),
        (Build::storing(), unlinked),
    ] {
        w.mesh.install(b, build)?;
        let node = w.mesh.node(b)?;
        assert_eq!(
            node.draft_levels(project, &to_two).err(),
            Some(refused.clone())
        );
        assert_eq!(
            node.willing(&project, &(&draft).into()).err(),
            Some(refused)
        );
        // It still asks for what is not a level.
        let other = set(&note(), &entity("n"), "title", Some(b"x"), &[])?;
        assert!(node.willing(&project, &(&other).into()).is_ok());
    }
    // One package it does not read is enough.
    let both = raises(&[(LAMPS, 1), (&notes(), 2)]);
    let (both, _) = w.mesh.node(a)?.draft_levels(project, &both)?;
    w.mesh
        .install(b, Build::storing().reading(LAMPS, 1).reading(&notes(), 1))?;
    assert_eq!(
        w.mesh.node(b)?.willing(&project, &(&both).into()).err(),
        Some(too_new.clone())
    );
    for reads in [2, 3] {
        for build in [Build::opaque(), Build::storing()] {
            w.mesh.install(b, build.reading(&notes(), reads))?;
            assert!(w.mesh.node(b)?.willing(&project, &(&draft).into()).is_ok());
        }
    }
    // Two of three do not read it, so nothing is decided and the reason is told.
    for who in [b, c] {
        w.mesh.install(who, Build::storing().reading(&notes(), 1))?;
    }
    let refused = w
        .mesh
        .raise(a, project, &[(&notes(), 2)])
        .err()
        .ok_or("two voters refuse")?;
    assert_eq!(
        refused.downcast_ref::<WriteError>(),
        Some(&WriteError::Level(too_new))
    );
    assert_eq!(level(&w, a, &notes())?, LevelReading::At(1));
    Ok(())
}

/// What a node shows once the level is 3, after one migration or two.
fn at_three() -> Vec<String> {
    let two = [
        (Some(b"LEFT!".as_slice()), 3_u32),
        (Some(b"RIGHT!".as_slice()), 3),
    ];
    vec![
        format!("{:?}", value(b"NEXT!")),
        format!("{:?}", value(b"BODY!")),
        format!("{:?}", value(b"JOB!")),
        format!("{two:?}"),
        format!("{:?}", Shown::Absent),
        format!("{:?}", Shown::Absent),
    ]
}

/// `a` migrates to 2 and stops after any entry, and nothing is published.
/// `b`, that holds what `a` wrote or does not, migrates to 3 and stops after
/// any entry. Any of the three nodes finishes and publishes 3. Every node
/// ends with the values of 3 alone.
#[test]
fn a_migration_replaces_an_earlier_one_never_published() -> Outcome {
    let (mut w, nodes) = upgrading_world()?;
    let [a, b, c] = nodes;
    let project = w.project;
    for who in [b, c] {
        w.mesh.install(who, reader_of(&notes(), 3))?;
    }
    varied(&mut w, nodes)?;
    sync(&mut w, a, b)?;
    sync(&mut w, a, c)?;
    let top = |w: &World, who: Who| -> Outcome<u64> {
        let own = myko_entry::ChainId::of(&w.mesh.node(who)?.key(), &project);
        Ok(w.mesh
            .snapshot(who)?
            .top(&own)?
            .map_or(0, myko_entry::Sequence::get))
    };
    let (start_a, start_b) = (top(&w, a)?, top(&w, b)?);
    let clean = [w.mesh.snapshot(b)?, w.mesh.snapshot(c)?];
    let before = plain(&w, a)?;
    assert_eq!(migrate(&mut w, a, 2)?.values.len(), 4);
    let to_two = w.mesh.snapshot(a)?;
    // Every pair of stops, each with `b` told and not, in 50 runs. The node
    // that finishes changes from run to run.
    let mut finishers = nodes.into_iter().cycle();
    for (done_two, done_three) in (0..=4).flat_map(|two| (0..=4).map(move |three| (two, three))) {
        for told in [false, true] {
            let finisher = finishers.next().ok_or("a cycle has no end")?;
            let run = format!("{done_two} at 2, {done_three} at 3, told {told}");
            let [disk_b, disk_c] = clean.clone();
            let disk_a = cut_disk(&w, a, &to_two, start_a.saturating_add(done_two))?;
            w.mesh.roll_back(a, disk_a)?;
            w.mesh.roll_back(b, disk_b)?;
            w.mesh.roll_back(c, disk_c)?;
            if told {
                sync(&mut w, a, b)?;
            }
            migrate(&mut w, b, 3)?;
            let disk = w.mesh.snapshot(b)?;
            let cut = cut_disk(&w, b, &disk, start_b.saturating_add(done_three))?;
            w.mesh.roll_back(b, cut)?;
            if finisher != b {
                sync(&mut w, b, finisher)?;
            }
            assert_eq!(plain(&w, finisher)?, before);
            let three = migrate(&mut w, finisher, 3)?;
            w.mesh.publish_level(finisher, &three)?;
            assert_eq!(plain(&w, finisher)?, at_three(), "{run}");
            for (from, to) in [(a, c), (b, c), (c, a), (c, b)] {
                sync(&mut w, from, to)?;
            }
            for who in nodes {
                assert_eq!(plain(&w, who)?, at_three(), "{run}");
                w.mesh.restart(who)?;
                assert_eq!(plain(&w, who)?, at_three(), "{run}");
                assert_eq!(w.mesh.node(who)?.unpublished(project)?, []);
            }
        }
    }
    Ok(())
}

fn seen_of(entry: &Entry) -> Outcome<Vec<myko_entry::EntryId>> {
    let Edit::Fields(edits) = change_of(entry)?.edit else {
        return Err("a change of fields".into());
    };
    Ok(edits
        .edits()
        .iter()
        .flat_map(|edit| edit.seen.entries().to_vec())
        .collect())
}

/// It names its source and what an earlier migration made from that source,
/// and its id covers them. Two concurrent values keep apart: a migrated value
/// does not name what was made from the other, so publishing the earlier
/// major in between loses neither.
#[test]
fn a_migration_change_names_what_it_is_made_from() -> Outcome {
    let (mut w, [a, b, _]) = upgrading_world()?;
    let project = w.project;
    let left = w.mesh.write(a, project, "n", "title", b"left")?;
    let right = w.mesh.write(b, project, "n", "title", b"right")?;
    take(&mut w, a, &[&right])?;
    let two = migrate(&mut w, a, 2)?;
    let two_disk = w.mesh.snapshot(a)?;
    let three = migrate(&mut w, a, 3)?;
    assert_eq!((two.values.len(), three.values.len()), (2, 2));
    let mut groups = Vec::new();
    for later in &three.values {
        let names = seen_of(later)?;
        let source = [&left, &right]
            .into_iter()
            .find(|source| names.contains(&source.header().id()))
            .ok_or("it names a source")?;
        let earlier: Vec<_> = two
            .values
            .iter()
            .filter(|earlier| {
                seen_of(earlier).is_ok_and(|names| names.contains(&source.header().id()))
            })
            .collect();
        let [earlier] = earlier.as_slice() else {
            return Err("one value at 2 for each source".into());
        };
        let mut expected = vec![source.header().id(), earlier.header().id()];
        expected.sort_unstable();
        assert_eq!(names, expected);
        let change = change_of(later)?;
        assert_eq!(change.migration(&project), Some(three.id));
        assert_ne!(change.group, change_of(earlier)?.group);
        groups.push(change.group);
    }
    assert_ne!(groups.first(), groups.last());
    let last = three.values.last().ok_or("two values")?;
    let disk = w.mesh.snapshot(a)?;

    // The same run from the same disk gives the same ids.
    w.mesh.roll_back(a, two_disk)?;
    let again = migrate(&mut w, a, 3)?;
    assert_eq!(again.id, three.id);
    let ids = |of: &Migration| -> Outcome<Vec<_>> {
        of.values
            .iter()
            .map(|entry| Ok(change_of(entry)?.group))
            .collect()
    };
    assert_eq!(ids(&again)?, groups);

    // Stopped after the first value of 3. Then 2 is published, and 3 after.
    let number = last.header().number().ok_or("it has a number")?.get();
    w.mesh
        .roll_back(a, cut_disk(&w, a, &disk, number.saturating_sub(1))?)?;
    w.mesh.publish_level(a, &two)?;
    let resumed = migrate(&mut w, a, 3)?;
    w.mesh.publish_level(a, &resumed)?;
    assert_eq!(
        members(&title(&w, a, "n")?)?,
        [(Some(b"LEFT!".as_slice()), 3), (Some(b"RIGHT!"), 3)]
    );
    Ok(())
}

/// An unread migration to 2 and a level raised past it by hand. The old value
/// stands, in its own shape, as if the migration had not run.
#[test]
fn a_migration_never_published_takes_no_part_above() -> Outcome {
    let (mut w, [a, b, _]) = upgrading_world()?;
    let project = w.project;
    let old = w.mesh.write(a, project, "n", "title", b"old")?;
    let two = migrate(&mut w, a, 2)?;
    let raised = w.mesh.raise(b, project, &[(&notes(), 3)])?;
    let made: Vec<&Entry> = two.values.iter().collect();
    let older = Shown::Older {
        value: b"old".to_vec(),
        major: 1,
    };
    // What a program wrote at 2 is a value all the same.
    let by_hand = forge(
        &w,
        b,
        set(
            &at(&note(), 2),
            &entity("hand"),
            "title",
            Some(b"HAND"),
            &[],
        )?,
    )?;
    let fresh = w.mesh.start("fresh")?;
    w.join(fresh)?;
    take(&mut w, fresh, &[&raised, &by_hand])?;
    assert_eq!(
        title(&w, fresh, "hand")?,
        Shown::Older {
            value: b"HAND".to_vec(),
            major: 2
        }
    );
    take(&mut w, a, &[&raised])?;
    assert_eq!(title(&w, a, "n")?, older);
    // Alone, it is as if the node held nothing of the subject.
    let only = w.mesh.start("only")?;
    w.join(only)?;
    sync(&mut w, a, only)?;
    assert_eq!(title(&w, only, "n")?, older);
    let bare = w.mesh.start("bare")?;
    w.join(bare)?;
    take(&mut w, bare, &[&raised])?;
    w.mesh.deliver_header(bare, &old)?;
    take(&mut w, bare, &made)?;
    assert_eq!(title(&w, bare, "n")?, Shown::Unknown);
    let node = w.mesh.node_mut(a)?;
    let next = node.write_seen(
        project,
        set(&at(&note(), 3), &entity("n"), "title", Some(b"NEXT!"), &[])?,
    )?;
    assert_eq!(seen_of(&next)?, [old.header().id()]);
    take(&mut w, b, &[&old])?;
    take(&mut w, b, &made)?;
    take(&mut w, b, &[&next])?;
    for who in [a, b] {
        assert_eq!(title(&w, who, "n")?, value(b"NEXT!"));
        w.mesh.restart(who)?;
        assert_eq!(title(&w, who, "n")?, value(b"NEXT!"));
    }
    Ok(())
}

/// Written offline at 1, and arrived after the level rose to 2. A fresh
/// subject, a fresh field and two concurrent values of one are migrated when
/// the migration runs again. A value beside one of 2 is left as it is.
#[test]
fn an_offline_edit_in_the_old_shape_is_lifted() -> Outcome {
    let (mut w, [a, b, c]) = upgrading_world()?;
    let project = w.project;
    w.mesh.install(b, reader_of(&notes(), 3))?;
    let base = w.mesh.write(a, project, "n", "title", b"base")?;
    let doomed = w.mesh.write(a, project, "gone", "title", b"doomed")?;
    take(&mut w, b, &[&base, &doomed])?;
    let subject = w.mesh.write(b, project, "m", "title", b"subject")?;
    let field = w.mesh.write(b, project, "n", "body", b"field")?;
    let left = w.mesh.write(b, project, "two", "title", b"left")?;
    let right = w.mesh.write(c, project, "two", "title", b"right")?;
    let late = write(
        &mut w,
        b,
        set(&note(), &entity("n"), "title", Some(b"late"), &[&base])?,
    )?;
    let edit = write(
        &mut w,
        b,
        set(&note(), &entity("gone"), "title", Some(b"edit"), &[&doomed])?,
    )?;

    let two = migrate(&mut w, a, 2)?;
    w.mesh.publish_level(a, &two)?;
    let gone = w.mesh.node_mut(a)?.write_seen(
        project,
        set(&at(&note(), 2), &entity("gone"), "title", None, &[])?,
    )?;
    sync(&mut w, a, b)?;
    let edits = [&subject, &field, &left, &right, &late, &edit];
    for who in [a, b] {
        take(&mut w, who, &edits)?;
        assert_eq!(
            title(&w, who, "m")?,
            Shown::Older {
                value: b"subject".to_vec(),
                major: 1
            }
        );
    }
    // Each lifts apart from the other, and then they agree.
    let lifted = |w: &World, who: Who| -> Outcome {
        assert_eq!(title(w, who, "m")?, value(b"SUBJECT"));
        assert_eq!(shows(w, who, &note(), "n", "body")?, value(b"FIELD"));
        assert_eq!(
            members(&title(w, who, "two")?)?,
            [(Some(b"LEFT".as_slice()), 2), (Some(b"RIGHT"), 2)]
        );
        assert_eq!(
            members(&title(w, who, "n")?)?,
            [(Some(b"BASE".as_slice()), 2), (Some(b"late"), 1)]
        );
        assert_eq!(
            members(&title(w, who, "gone")?)?,
            [(None, 2), (Some(b"edit".as_slice()), 1)]
        );
        Ok(())
    };
    for who in [a, b] {
        migrate(&mut w, who, 2)?;
        lifted(&w, who)?;
        let head = w.mesh.node(who)?.head(&gone.header().chain())?;
        let own = migrate(&mut w, who, 2)?;
        assert_eq!(migrate(&mut w, who, 2)?, own, "a second run writes nothing");
        assert_eq!(w.mesh.node(who)?.head(&gone.header().chain())?, head);
    }
    sync(&mut w, a, b)?;
    sync(&mut w, b, a)?;
    for who in [a, b] {
        lifted(&w, who)?;
        w.mesh.restart(who)?;
        lifted(&w, who)?;
    }
    // A major below the level lifts nothing.
    let low = w.mesh.write(c, project, "low", "title", b"low")?;
    take(&mut w, a, &[&low])?;
    let head = w.mesh.node(a)?.head(&gone.header().chain())?;
    migrate(&mut w, a, 1)?;
    assert_eq!(w.mesh.node(a)?.head(&gone.header().chain())?, head);
    Ok(())
}

/// An edge between two packages. The end of the package that is not migrated
/// is named at that package's own level.
#[test]
fn a_migrated_edge_names_the_other_package_at_its_level() -> Outcome {
    let (mut w, [a, ..]) = upgrading_world()?;
    let project = w.project;
    w.mesh
        .install(a, reader_of(&notes(), 3).reading(LAMPS, 2))?;
    w.mesh.raise(a, project, &[(LAMPS, 1)])?;
    let edge = |notes, lamps| Subject::Edge {
        from: EntityRef {
            ty: at(&note(), notes),
            id: "n".into(),
        },
        to: EntityRef {
            ty: at(&lamp(), lamps),
            id: "l".into(),
        },
    };
    let link = TypeName::new(&notes(), "Link", 1);
    write(
        &mut w,
        a,
        set(&link, &edge(1, 1), "why", Some(b"old"), &[])?,
    )?;
    w.mesh.raise(a, project, &[(LAMPS, 2)])?;
    let two = migrate(&mut w, a, 2)?;
    let [value] = two.values.as_slice() else {
        return Err("one value".into());
    };
    assert_eq!(change_of(value)?.subject, edge(2, 2));
    Ok(())
}

/// A migration is unpublished until the level is its major, and not after.
#[test]
fn a_published_migration_is_not_listed_as_unpublished() -> Outcome {
    let (mut w, [a, b, _]) = upgrading_world()?;
    let project = w.project;
    w.mesh.write(a, project, "n", "title", b"old")?;
    // A value above the level that no migration wrote is none of its values.
    let by_hand = forge(
        &w,
        b,
        set(&at(&note(), 2), &entity("m"), "title", Some(b"HAND"), &[])?,
    )?;
    take(&mut w, a, &[&by_hand])?;
    assert_eq!(w.mesh.node(a)?.unpublished(project)?, []);
    let two = migrate(&mut w, a, 2)?;
    assert_eq!(two.values.len(), 1);
    assert_eq!(w.mesh.node(a)?.unpublished(project)?, [(notes(), 2)]);
    w.mesh.publish_level(a, &two)?;
    assert_eq!(w.mesh.node(a)?.unpublished(project)?, []);
    Ok(())
}

/// A migrated value names its source and a value of an earlier migration that
/// this node never received. The source is out of date, and that is enough to
/// tell that the migrated value is. There are several subjects, so in some
/// the source comes first among the names and in some it does not.
#[test]
fn an_earlier_migration_not_held_does_not_keep_an_outdated_value() -> Outcome {
    const IDS: [&str; 6] = ["1", "2", "3", "4", "5", "6"];
    let (mut w, [a, b, c]) = upgrading_world()?;
    let project = w.project;
    for who in [b, c] {
        w.mesh.install(who, reader_of(&notes(), 3))?;
    }
    let mut bases = Vec::new();
    for id in IDS {
        bases.push(w.mesh.write(a, project, id, "title", b"base")?);
    }
    for base in &bases {
        take(&mut w, c, &[base])?;
    }
    let two = migrate(&mut w, a, 2)?;
    sync(&mut w, a, b)?;
    let three = migrate(&mut w, b, 3)?;
    for (id, base) in IDS.into_iter().zip(&bases) {
        write(
            &mut w,
            c,
            set(&note(), &entity(id), "title", Some(b"changed"), &[base])?,
        )?;
    }
    let made: Vec<&Entry> = three.values.iter().collect();
    take(&mut w, c, &made)?;
    let resumed = migrate(&mut w, c, 3)?;
    w.mesh.publish_level(c, &resumed)?;
    let earlier: Vec<&Entry> = two.values.iter().collect();
    for _ in 0..2 {
        for id in IDS {
            assert_eq!(title(&w, c, id)?, value(b"CHANGED!"));
        }
        take(&mut w, c, &earlier)?;
    }
    Ok(())
}

/// The source is held as a header alone, and the migrated value also names an
/// out of date one that is held. It may still be current, so it is left.
#[test]
fn a_held_name_that_is_not_the_source_does_not_make_a_value_outdated() -> Outcome {
    let (mut w, [a, b, c]) = upgrading_world()?;
    let project = w.project;
    w.mesh.install(c, reader_of(&notes(), 2))?;
    let base = w.mesh.write(a, project, "n", "title", b"base")?;
    let first = migrate(&mut w, a, 2)?;
    let hidden = write(
        &mut w,
        a,
        set(&note(), &entity("n"), "title", Some(b"hidden"), &[&base])?,
    )?;
    let both = migrate(&mut w, a, 2)?;
    assert_eq!((first.values.len(), both.values.len()), (1, 2));
    let known = w.mesh.write(b, project, "n", "title", b"known")?;
    let first: Vec<&Entry> = first.values.iter().collect();
    let both: Vec<&Entry> = both.values.iter().collect();
    take(&mut w, c, &[&base])?;
    take(&mut w, c, &first)?;
    w.mesh.deliver_header(c, &hidden)?;
    take(&mut w, c, &both)?;
    take(&mut w, c, &[&known])?;
    let gone = write(
        &mut w,
        c,
        set(
            &note(),
            &entity("n"),
            "title",
            Some(b"next"),
            &[&base, &known],
        )?,
    )?;
    let resumed = migrate(&mut w, c, 2)?;
    w.mesh.publish_level(c, &resumed)?;
    assert_eq!(
        members(&title(&w, c, "n")?)?,
        [(Some(b"HIDDEN".as_slice()), 2), (Some(b"NEXT"), 2)],
        "{gone:?}"
    );
    Ok(())
}

/// A program chose a value at 2, above the level. A migration to 3 does not
/// name it, so it does not vanish. And a migration to a lower major does not
/// claim to replace one to a higher.
#[test]
fn a_migration_supersedes_only_an_earlier_migration() -> Outcome {
    let (mut w, [a, b, _]) = upgrading_world()?;
    let project = w.project;
    let base = w.mesh.write(a, project, "n", "title", b"base")?;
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
    let three = migrate(&mut w, a, 3)?;
    let two = migrate(&mut w, a, 2)?;
    let [lower] = two.values.as_slice() else {
        return Err("one value".into());
    };
    assert_eq!(seen_of(lower)?, [base.header().id()]);
    w.mesh.publish_level(a, &three)?;
    assert_eq!(
        members(&title(&w, a, "n")?)?,
        [(Some(b"BASE!".as_slice()), 3), (Some(b"CHOSEN"), 2)]
    );
    Ok(())
}

/// Two concurrent changes set the title, and one of them the body too. The
/// migration stops after its first change, which holds one title and the
/// body. What it names for the body does not count as migrated for the title.
#[test]
fn a_value_migrated_in_one_field_is_still_left_in_another() -> Outcome {
    let (mut w, [a, b, _]) = upgrading_world()?;
    let project = w.project;
    let own = myko_entry::ChainId::of(&w.mesh.node(a)?.key(), &project);
    for id in ["1", "2", "3", "4", "5", "6"] {
        w.mesh.write(a, project, id, "title", b"one")?;
        let mut both = set(&note(), &entity(id), "title", Some(b"two"), &[])?;
        both.edit = FieldEdits::new(
            [("title", b"two"), ("body", b"all")]
                .into_iter()
                .map(|(field, text)| FieldEdit {
                    field: field.into(),
                    value: Some(Payload::new(text.as_slice())),
                    seen: Seen::default(),
                })
                .collect(),
        )
        .map(Edit::Fields)
        .ok_or("two fields")?;
        let both = write(&mut w, b, both)?;
        take(&mut w, a, &[&both])?;
        let start = w.mesh.snapshot(a)?.top(&own)?.ok_or("a wrote")?.get();
        migrate(&mut w, a, 2)?;
        let disk = w.mesh.snapshot(a)?;
        w.mesh
            .roll_back(a, cut_disk(&w, a, &disk, start.saturating_add(1))?)?;
        migrate(&mut w, a, 2)?;
    }
    let two = migrate(&mut w, a, 2)?;
    w.mesh.publish_level(a, &two)?;
    for id in ["1", "2", "3", "4", "5", "6"] {
        assert_eq!(shows(&w, a, &note(), id, "body")?, value(b"ALL"));
        assert_eq!(
            members(&title(&w, a, id)?)?,
            [(Some(b"ONE".as_slice()), 2), (Some(b"TWO"), 2)]
        );
    }
    Ok(())
}

/// A browser signs with a key of its own, so what it wrote is from somebody
/// else than the node it signed in at. A holder that asks whose changes a value
/// is from is told so, also of a value that the node migrated since.
#[test]
fn what_a_browser_wrote_is_not_from_the_node_it_signed_in_at() -> Outcome {
    let (mut w, [a, _]) = World::pair()?;
    w.mesh.state_quietly();
    let home = Root::Principal(w.owner);
    let ty = note();
    let package = &*ty.package;
    w.mesh.raise(a, home, &[(package, 1)])?;
    let own = w.mesh.write(a, home, "own", "title", b"1")?;
    let session = w.mesh.session(a, w.owner, &[(home, note())])?;
    let draft = relaxed("other", "title", b"1")?;
    let other = w.mesh.session_write(&session, home, &draft)?;
    assert_eq!(w.mesh.deliver(a, &other)?, Verdict::Accepted);

    let from_node = Sources {
        own: own.header().number(),
        others: BTreeSet::new(),
    };
    let from_browser = Sources {
        own: None,
        others: BTreeSet::from([1]),
    };
    for level in [1, 2] {
        if level == 2 {
            let grow = |value: &[u8]| [value, b"+"].concat();
            let migration = w.mesh.migrate_values(a, home, &ty, level, grow)?;
            w.mesh.publish_level(a, &migration)?;
        }
        let node = w.mesh.node(a)?;
        assert_eq!(node.level(&home, package), LevelReading::At(level));
        let ty = at(&ty, level);
        assert_eq!(node.sources(home, &ty, &entity("own"))?, from_node);
        assert_eq!(node.sources(home, &ty, &entity("other"))?, from_browser);
        let changed = node.changed(home, &ty, &entity("other"))?;
        assert!(changed.has_others);
        assert_eq!(changed.own.is_some(), level == 2);
    }
    Ok(())
}
