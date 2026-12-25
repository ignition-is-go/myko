//! Levels and statements together. The standing function says which entries
//! count, and the levels, the migration and the state by field follow it.

#![allow(clippy::panic_in_result_fn)]

use std::{collections::BTreeMap, sync::Arc};

use myko_entry::{
    Access, ActsBy, ActsFor, Authority, Content, Decision, Edit, Entry, EntryId, FieldEdit,
    FieldEdits, Grant, Holder, ListVersion, MigrationId, Payload, PrincipalId, Removal, Removed,
    Scope, Seen, Statement, Subject, TypeName,
};
use myko_journal::{MemoryJournal, Shelf};
use myko_node::{Build, Draft, LevelReading, LevelRefused, Missing, Refusal, Verdict, WriteError};
use myko_proof_slice::{EVERY_ROLE, Outcome, Shown, UNSEEN, Who, World, head_of, note, reference};

fn at(major: u32) -> TypeName {
    TypeName { major, ..note() }
}

fn task(major: u32) -> TypeName {
    TypeName::new(&note().package, "Task", major)
}

/// Reads notes up to `newest`. From 1 to 2 a value is in capitals.
fn reader(newest: u32) -> Build {
    Build::storing().reading(&note().package, newest).upgrading(
        &note().package,
        1,
        Arc::new(|_, _, value| Some(value.to_ascii_uppercase())),
    )
}

fn title(ty: TypeName, value: &[u8], seen: &[&Entry]) -> Outcome<Draft> {
    let edits = FieldEdits::new(vec![FieldEdit {
        field: "title".into(),
        value: Some(Payload::new(value)),
        seen: Seen::new(seen.iter().map(|entry| entry.header().id()).collect()),
    }])
    .ok_or("an edit names a field")?;
    Ok(Draft {
        ty,
        subject: Subject::Entity("n".into()),
        edit: Edit::Fields(edits),
        authority: Authority::Relaxed,
    })
}

const fn id(entry: &Entry) -> EntryId {
    entry.header().id()
}

fn value(bytes: &[u8]) -> Shown {
    Shown::Value(bytes.to_vec())
}

fn shows(w: &World, who: Who) -> Outcome<Shown> {
    w.mesh.shown(who, w.project, "n", "title")
}

fn level(w: &World, who: Who) -> Outcome<LevelReading> {
    let read = w.mesh.level(who, w.project, &note())?;
    let held = reference::held(w.mesh.node(who)?.journal())?;
    let expected = reference::level(&held, &w.project, &note().package);
    let raw = match read {
        LevelReading::At(level) | LevelReading::Held { root: level, .. } => Some(level),
        LevelReading::NotLinked { root } => Some(root),
        LevelReading::Unrecorded | LevelReading::Stopped => None,
    };
    assert_eq!(raw, expected);
    Ok(read)
}

fn state(w: &mut World, by: Who, statement: Statement) -> Outcome<Entry> {
    let root = w.project;
    Ok(w.mesh.node_mut(by)?.state(root, statement)?)
}

fn grant(w: &mut World, by: Who, holder: Holder, scope: Scope) -> Outcome<Entry> {
    state(
        w,
        by,
        Statement::Grant(Grant {
            holder,
            access: Access::Write,
            scope,
            not_before: None,
            not_after: None,
        }),
    )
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

/// A node that is not designated, and holds the foundings.
fn outsider(w: &mut World, name: &str, build: Build) -> Outcome<Who> {
    let who = w.mesh.start_built(name, build)?;
    w.join(who)?;
    Ok(who)
}

/// A grant given at level 1 to a node and one given to a principal. Both hold
/// after the level rises to 2, for a build that reads 2. The build that reads
/// 1 writes nothing then, in either shape. A grant that names the type at 2
/// covers a write at 1 as well.
#[test]
fn a_type_grant_holds_on_when_the_level_rises() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let root = w.project;
    let node = outsider(&mut w, "holder", reader(1))?;
    let device = outsider(&mut w, "device", reader(1))?;
    let (person, founding) = w.mesh.found_principal(device, &[(device, EVERY_ROLE)])?;
    for who in [a, b, node] {
        take(&mut w, who, &[&founding])?;
    }
    let to_node = Holder::Node(w.mesh.node(node)?.id());
    let first = grant(&mut w, a, to_node, Scope::Type(at(1)))?;
    let second = grant(&mut w, a, Holder::Principal(person), Scope::Type(at(2)))?;
    for who in [b, node, device] {
        take(&mut w, who, &[&first, &second])?;
    }
    let write = |w: &mut World, who: Who, draft: Draft| {
        let writer = w.mesh.node_mut(who)?;
        Ok::<_, Box<dyn std::error::Error>>(if who == node {
            writer.write_under(root, id(&first), draft)
        } else {
            writer.write_for(root, person, draft)
        })
    };
    for who in [node, device] {
        let before = write(&mut w, who, title(at(1), b"before", &[])?)??;
        take(&mut w, b, &[&before])?;
    }
    let raised = w.mesh.raise(a, root, &[(&note().package, 2)])?;
    take(&mut w, b, &[&raised])?;
    for who in [node, device] {
        take(&mut w, who, &[&raised])?;
        for major in [1, 2] {
            assert!(matches!(
                write(&mut w, who, title(at(major), b"X", &[])?)?,
                Err(WriteError::Level(LevelRefused::NeedsNewer {
                    reads: Some(1),
                    level: 2,
                    ..
                }))
            ));
        }
        w.mesh.install(who, reader(2))?;
        let after = write(&mut w, who, title(at(2), b"AFTER", &[])?)??;
        take(&mut w, b, &[&after])?;
        // The grant covers the one type and no other of its package.
        assert!(matches!(
            write(&mut w, who, title(task(2), b"X", &[])?)?,
            Err(WriteError::NotAccepted(_))
        ));
    }
    assert_eq!(level(&w, b)?, LevelReading::At(2));
    Ok(())
}

/// A level decision signed by `by` under `statement`, with `votes`, as the
/// node list at `list` has them.
fn decision(
    w: &World,
    by: Who,
    statement: &Entry,
    to: u32,
    signers: &[Who],
    list: ListVersion,
) -> Outcome<Entry> {
    let (root, owner) = (w.project, w.owner);
    let raises = BTreeMap::from([(note().package, to)]);
    let (mut draft, record) = w.mesh.node(by)?.draft_levels(root, &raises)?;
    let ballot = draft
        .edit
        .ballot(owner, root, &draft.ty, &draft.subject, record, list);
    let round = myko_entry::Round {
        number: 1,
        proposer: w.mesh.node(by)?.id(),
    };
    let votes = signers
        .iter()
        .map(|who| Ok(ballot.vote(&round, w.mesh.node(*who)?.id(), UNSEEN, &w.mesh.key(*who)?)))
        .collect::<Outcome<Vec<_>>>()?;
    let ready = if signers.is_empty() {
        Vec::new()
    } else {
        let whole = w.mesh.decide(owner, root, &draft, record, signers)?;
        whole.ready().to_vec()
    };
    draft.authority = Authority::Level {
        decision: Decision::new(record, list, round, votes),
        ready,
    };
    let mut change = w.mesh.change(by, owner, draft)?;
    change.by = ActsBy::Statement(id(statement));
    w.mesh
        .forge_content(by, root, &Content::Change(Box::new(change)))
}

/// A node that holds every right a statement can give still names no level.
/// It may carry the voters' decision. That decision stands when the
/// statement is removed, since the voters made it.
#[test]
fn only_the_voters_decide_a_level_whoever_carries_it() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let carrier = w.mesh.start("carrier")?;
    w.join(carrier)?;
    let acts = Statement::ActsFor(ActsFor {
        node: w.mesh.node(carrier)?.id(),
        principal: w.owner,
        not_before: None,
        not_after: None,
    });
    let acts = state(&mut w, a, acts)?;
    take(&mut w, carrier, &[&acts])?;
    take(&mut w, b, &[&acts])?;
    let other = outsider(&mut w, "other", Build::opaque())?;
    take(&mut w, other, &[&acts])?;
    for signers in [vec![], vec![a], vec![carrier], vec![a, carrier]] {
        let alone = decision(&w, carrier, &acts, 7, &signers, ListVersion::FIRST)?;
        w.mesh.deliver(other, &alone)?;
        assert!(matches!(
            w.mesh.deliver(b, &alone)?,
            Verdict::Refused(Refusal::NoMajority(_))
        ));
    }
    // Votes on a node list this build does not know decide nothing. A voter
    // leaves the list by such a change of it.
    let second = ListVersion::FIRST.next().ok_or("a second list")?;
    let later = decision(&w, carrier, &acts, 7, &[a, c], second)?;
    assert_eq!(
        w.mesh.deliver(other, &later)?,
        Verdict::Unjudged(Missing::ListChange)
    );
    for who in [b, other] {
        assert_eq!(level(&w, who)?, LevelReading::At(1));
    }

    // The chain goes on past every decision that was refused.
    w.mesh.deliver(b, &later)?;
    let raised = decision(&w, carrier, &acts, 2, &[a, c], ListVersion::FIRST)?;
    take(&mut w, b, &[&raised])?;
    assert_eq!(level(&w, b)?, LevelReading::At(2));
    let removal = Removal::new(Removed::Statement(id(&acts)), Vec::new()).ok_or("no heads")?;
    let removal = state(&mut w, a, Statement::Removal(removal))?;
    take(&mut w, b, &[&removal])?;
    assert_eq!(w.mesh.shelf(b, &raised)?, Some(Shelf::Held));
    assert_eq!(level(&w, b)?, LevelReading::At(2));
    w.mesh.restart(b)?;
    assert_eq!(level(&w, b)?, LevelReading::At(2));
    Ok(())
}

/// The change that a migration to 2 makes of `source`, signed by `by` under
/// `statement` without its own checks.
fn migrated(
    w: &World,
    by: Who,
    owner: PrincipalId,
    statement: &Entry,
    ty: TypeName,
    source: &Entry,
) -> Outcome<Entry> {
    let draft = title(ty, b"MADE", &[source])?;
    let Edit::Fields(edits) = &draft.edit else {
        return Err("it sets a field".into());
    };
    let group = MigrationId::of(&w.project, &note().package, 2).group(edits);
    let mut change = w.mesh.change(by, owner, draft)?;
    change.by = ActsBy::Statement(id(statement));
    change.group = group;
    assert!(change.migration(&w.project).is_some());
    w.mesh
        .forge_content(by, w.project, &Content::Change(Box::new(change)))
}

/// A migration covers a whole package, so only a designated node runs one. A
/// node with a grant of one type is refused before it writes anything. What
/// it signs in a migration's shape is judged as any write of it.
#[test]
fn a_grant_of_one_type_migrates_no_other() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let (root, owner) = (w.project, w.owner);
    for who in [a, b] {
        w.mesh.install(who, reader(2))?;
    }
    let holder = outsider(&mut w, "holder", reader(2))?;
    let to_holder = Holder::Node(w.mesh.node(holder)?.id());
    let granted = grant(&mut w, a, to_holder, Scope::Type(at(1)))?;
    let old_note = w
        .mesh
        .node_mut(a)?
        .write(root, title(at(1), b"note", &[])?)?;
    let old_task = w
        .mesh
        .node_mut(a)?
        .write(root, title(task(1), b"task", &[])?)?;
    for who in [b, holder] {
        take(&mut w, who, &[&granted, &old_note, &old_task])?;
    }
    let before = w.mesh.snapshot(holder)?.records().count();
    assert!(matches!(
        w.mesh.node_mut(holder)?.migrate(root, &note().package, 2),
        Err(WriteError::NotAccepted(Verdict::Refused(
            Refusal::NotDesignated
        )))
    ));
    assert_eq!(w.mesh.snapshot(holder)?.records().count(), before);

    let theirs = migrated(&w, holder, owner, &granted, task(2), &old_task)?;
    assert_eq!(
        w.mesh.deliver(b, &theirs)?,
        Verdict::Refused(Refusal::OutsideGrant)
    );
    // Only the owner's own migration made the task's new value.
    let migration = w.mesh.node_mut(a)?.migrate(root, &note().package, 2)?;
    assert_eq!(migration.values.len(), 2);
    let raised = w.mesh.publish_level(a, &migration)?;
    for entry in migration.values.iter().chain([&raised]) {
        take(&mut w, b, &[entry])?;
    }
    let subject = Subject::Entity("n".into());
    for (ty, expected) in [(at(2), b"NOTE"), (task(2), b"TASK")] {
        assert_eq!(
            w.mesh.node(b)?.shown(root, &ty, &subject, "title").value,
            value(expected)
        );
    }
    Ok(())
}

/// Sets the title of one note to `value` as `by`, a designated node.
fn write(w: &mut World, by: Who, draft: Draft) -> Outcome<Entry> {
    let root = w.project;
    Ok(w.mesh.node_mut(by)?.write(root, draft)?)
}

/// The owner's title "own", which a holder of a grant replaced by "theirs",
/// and "beside", which nothing replaced. `c` holds all of it.
struct Replaced {
    w: World,
    nodes: [Who; 3],
    holder: Who,
    granted: Entry,
    opening: Entry,
    /// The holder's disk before it wrote "theirs".
    disk: MemoryJournal,
    theirs: Entry,
    all: Vec<Entry>,
}

fn replaced() -> Outcome<Replaced> {
    let (mut w, nodes) = World::trio()?;
    let [a, b, c] = nodes;
    let root = w.project;
    for who in nodes {
        w.mesh.install(who, reader(2))?;
    }
    let holder = outsider(&mut w, "holder", reader(2))?;
    let to_holder = Holder::Node(w.mesh.node(holder)?.id());
    let granted = grant(&mut w, a, to_holder, Scope::Type(at(1)))?;
    let own = write(&mut w, a, title(at(1), b"own", &[])?)?;
    take(&mut w, holder, &[&granted, &own])?;
    let elsewhere = Draft {
        subject: Subject::Entity("other".into()),
        ..title(at(1), b"first", &[])?
    };
    let node = w.mesh.node_mut(holder)?;
    let opening = node.write_under(root, id(&granted), elsewhere)?;
    let disk = w.mesh.snapshot(holder)?;
    let theirs = title(at(1), b"theirs", &[&own])?;
    let node = w.mesh.node_mut(holder)?;
    let theirs = node.write_under(root, id(&granted), theirs)?;
    let beside = write(&mut w, b, title(at(1), b"beside", &[])?)?;
    let all = vec![
        granted.clone(),
        own,
        opening.clone(),
        theirs.clone(),
        beside,
    ];
    for entry in &all {
        take(&mut w, c, &[entry])?;
    }
    assert_eq!(
        heights(&shows(&w, c)?)?,
        [(1, b"beside".to_vec()), (2, b"theirs".to_vec())]
    );
    Ok(Replaced {
        w,
        nodes,
        holder,
        granted,
        opening,
        disk,
        theirs,
        all,
    })
}

/// Removes the holder's grant. What it wrote before "theirs" stands.
fn withdraw(set: &mut Replaced) -> Outcome<Entry> {
    let last = vec![head_of(&set.opening)?];
    let removal =
        Removal::new(Removed::Statement(id(&set.granted)), last).ok_or("one head a chain")?;
    let [a, _, _] = set.nodes;
    state(&mut set.w, a, Statement::Removal(removal))
}

/// The members of a collision, each with its height, in a set's order.
fn heights(shown: &Shown) -> Outcome<Vec<(u64, Vec<u8>)>> {
    let Shown::Collision(alternates) = shown else {
        return Err(format!("not a collision: {shown:?}").into());
    };
    let mut members = alternates
        .iter()
        .map(|one| Ok((one.height.get(), one.value.clone().ok_or("a value")?)))
        .collect::<Outcome<Vec<_>>>()?;
    members.sort();
    Ok(members)
}

/// The holder's entry is held, by a removal of its grant or by a fork of its
/// chain. The value it replaced is back in the collision at its own height,
/// on a node that showed the holder's value, after a restart, and on a node
/// that takes all of it afterward in the reverse order.
#[test]
fn a_replaced_value_comes_back_when_its_replacement_is_held() -> Outcome {
    for forks in [false, true] {
        let mut set = replaced()?;
        let [_, _, c] = set.nodes;
        let root = set.w.project;
        let ending = if forks {
            set.w.mesh.roll_back(set.holder, set.disk.clone())?;
            let twin = title(at(1), b"twin", &[])?;
            let node = set.w.mesh.node_mut(set.holder)?;
            node.write_under(root, id(&set.granted), twin)?
        } else {
            withdraw(&mut set)?
        };
        let Replaced {
            mut w,
            theirs,
            mut all,
            ..
        } = set;
        w.mesh.deliver(c, &ending)?;
        all.push(ending);
        assert_eq!(w.mesh.shelf(c, &theirs)?, Some(Shelf::Held));
        let back = [(1, b"beside".to_vec()), (1, b"own".to_vec())];
        assert_eq!(heights(&shows(&w, c)?)?, back);
        w.mesh.restart(c)?;
        assert_eq!(heights(&shows(&w, c)?)?, back);

        let late = outsider(&mut w, "late", reader(2))?;
        // An entry whose chain is not known yet is refused, so it is handed
        // over again.
        for entry in all.iter().rev().chain(all.iter().rev()).chain(&all) {
            w.mesh.deliver(late, entry)?;
        }
        assert_eq!(shows(&w, late)?, shows(&w, c)?);
    }
    Ok(())
}

/// The holder's value was migrated, and then its grant was removed. Before
/// the level rises a migration that runs again takes the value that came
/// back in its place. After it, the migrated value stays, since it is the
/// owner's own entry, and the value that came back collides with it in its
/// old shape. So a person settles it, and nothing is lost.
#[test]
fn a_migration_run_again_takes_the_value_that_came_back() -> Outcome {
    let package = note().package;
    for raised_first in [false, true] {
        let mut set = replaced()?;
        let [_, _, c] = set.nodes;
        let root = set.w.project;
        let migration = set.w.mesh.node_mut(c)?.migrate(root, &package, 2)?;
        if raised_first {
            set.w.mesh.publish_level(c, &migration)?;
        }
        let removal = withdraw(&mut set)?;
        let w = &mut set.w;
        take(w, c, &[&removal])?;
        if raised_first {
            w.mesh.node_mut(c)?.migrate(root, &package, 2)?;
        } else {
            w.mesh.publish_level(c, &migration)?;
        }
        let mut values: Vec<_> = heights(&shows(w, c)?)?
            .into_iter()
            .map(|(_, value)| String::from_utf8(value))
            .collect::<Result<_, _>>()?;
        values.sort();
        let expected: &[&str] = if raised_first {
            &["BESIDE", "THEIRS", "own"]
        } else {
            &["BESIDE", "OWN"]
        };
        assert_eq!(values, expected);
    }
    Ok(())
}

/// A grant of an ordinary type carries no decision, not even the voters'.
#[test]
fn a_type_grant_covers_no_level_decision() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let holder = w.mesh.start("holder")?;
    w.join(holder)?;
    let to_holder = Holder::Node(w.mesh.node(holder)?.id());
    let granted = grant(&mut w, a, to_holder, Scope::Type(at(1)))?;
    take(&mut w, holder, &[&granted])?;
    let raise = decision(&w, holder, &granted, 2, &[a, b], ListVersion::FIRST)?;
    assert_eq!(
        w.mesh.deliver(a, &raise)?,
        Verdict::Refused(Refusal::OutsideGrant)
    );
    assert_eq!(level(&w, a)?, LevelReading::At(1));
    Ok(())
}

/// The one value of a field was migrated, and then its writer's grant was
/// removed. Nothing takes its place, so the migration takes the migrated
/// value back too.
#[test]
fn a_migrated_value_goes_when_its_source_is_held() -> Outcome {
    let (mut w, [a, _, _]) = World::trio()?;
    let (root, package) = (w.project, note().package);
    w.mesh.install(a, reader(2))?;
    let holder = outsider(&mut w, "holder", reader(2))?;
    let to_holder = Holder::Node(w.mesh.node(holder)?.id());
    let granted = grant(&mut w, a, to_holder, Scope::Type(at(1)))?;
    take(&mut w, holder, &[&granted])?;
    let node = w.mesh.node_mut(holder)?;
    let theirs = node.write_under(root, id(&granted), title(at(1), b"theirs", &[])?)?;
    take(&mut w, a, &[&theirs])?;
    w.mesh.node_mut(a)?.migrate(root, &package, 2)?;
    let removal = Removal::new(Removed::Statement(id(&granted)), Vec::new()).ok_or("no heads")?;
    state(&mut w, a, Statement::Removal(removal))?;
    assert_eq!(shows(&w, a)?, Shown::Unknown);
    // Run twice, it writes nothing the second time.
    let first = w.mesh.node_mut(a)?.migrate(root, &package, 2)?;
    let again = w.mesh.node_mut(a)?.migrate(root, &package, 2)?;
    assert_eq!(first, again);
    w.mesh.raise(a, root, &[(&package, 2)])?;
    assert_eq!(shows(&w, a)?, Shown::Absent);
    Ok(())
}

/// A refused change is held, and it is no source that was set aside. What
/// another node made of it is left alone, as beside its header.
#[test]
fn a_migrated_value_of_a_refused_change_is_left_alone() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (root, owner) = (w.project, w.owner);
    for who in [b, c] {
        w.mesh.install(who, reader(2))?;
    }
    let holder = outsider(&mut w, "holder", reader(2))?;
    let to_holder = Holder::Node(w.mesh.node(holder)?.id());
    let granted = grant(&mut w, a, to_holder, Scope::Type(task(1)))?;
    let mut outside = w
        .mesh
        .change(holder, owner, title(at(1), b"theirs", &[])?)?;
    outside.by = ActsBy::Statement(id(&granted));
    let refused = w
        .mesh
        .forge_content(holder, root, &Content::Change(Box::new(outside)))?;
    let mut made = w
        .mesh
        .change(b, owner, title(at(2), b"MADE", &[&refused])?)?;
    let Edit::Fields(edits) = &made.edit else {
        return Err("it sets a field".into());
    };
    made.group = MigrationId::of(&root, &note().package, 2).group(edits);
    let made = w
        .mesh
        .forge_content(b, root, &Content::Change(Box::new(made)))?;
    take(&mut w, c, &[&granted])?;
    assert_eq!(
        w.mesh.deliver(c, &refused)?,
        Verdict::Refused(Refusal::OutsideGrant)
    );
    take(&mut w, c, &[&made])?;
    let migration = w.mesh.node_mut(c)?.migrate(root, &note().package, 2)?;
    // It names the value that was there, and writes nothing over it.
    assert_eq!(migration.values, [made]);
    Ok(())
}
