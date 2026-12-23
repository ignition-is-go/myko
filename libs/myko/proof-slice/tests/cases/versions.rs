use myko_entry::{ChainId, Change, Content, Delivery, Entry, Opened, TypeName};
use myko_journal::Journal as _;
use myko_node::Verdict;
use myko_proof_slice::{LevelReading, Outcome, Shown, World, note, relaxed};

use crate::every_order;

/// An old node passes on a field it does not know without losing it. It
/// holds, and says so, when the root’s level rises above what it reads. Two
/// types that change in one upgrade are never seen at different levels, by
/// any node, at any point in replay. It stops serving on a required statement
/// it cannot read
#[test]
#[ignore = "needs levels: type versions per root, and held nodes"]
fn mixed_versions() -> Outcome {
    let (mut w, [newer, reader]) = World::pair()?;
    let task = TypeName::new(&note().package, "Task", 1);
    // The old node is built to read level 1 of notes and knows only the
    // title. It is a holder of the project, not a voter.
    let old = w.mesh.start_reading("old", &note(), 1, &["title"])?;
    w.join(old)?;
    let added = w
        .mesh
        .write(newer, w.project, "note", "added-later", b"kept")?;
    let chain = added.header().chain();
    w.mesh.relay(newer, old, &chain, None)?;
    let relay_to = w.mesh.start("relay reader")?;
    w.join(relay_to)?;
    w.mesh.relay(old, relay_to, &chain, None)?;
    let passed_on = w
        .mesh
        .node(relay_to)?
        .journal()
        .entry(&added.header().id())?
        .ok_or("the old node did not pass the entry on")?;
    assert_eq!(passed_on.delivery(), &Delivery::Full(added.clone()));

    let upgrade = w
        .mesh
        .raise_level(newer, w.project, &[note(), task.clone()], 2)?;
    let mut at_two = relaxed("task", "title", b"at level two")?;
    at_two.ty = TypeName::new(&note().package, "Task", 2);
    let task_write = w.mesh.node_mut(newer)?.write(w.project, at_two)?;
    let note_write = w
        .mesh
        .write(newer, w.project, "note", "title", b"after the upgrade")?;

    // At any point in replay, in every order of these four entries, a new
    // reader sees both types at one level.
    let entries: [&Entry; 4] = [&added, &upgrade, &task_write, &note_write];
    for order in every_order(entries.len()) {
        let fresh = w.mesh.start(&format!("reader {order:?}"))?;
        w.join(fresh)?;
        for at in &order {
            w.mesh
                .deliver(fresh, entries.get(*at).ok_or("no such entry")?)?;
            assert_eq!(
                w.mesh.level(fresh, w.project, &note())?,
                w.mesh.level(fresh, w.project, &task)?,
                "two levels after {order:?}"
            );
        }
        assert_eq!(
            w.mesh.level(fresh, w.project, &note())?,
            LevelReading::At(2)
        );
    }
    // The old node too, at each step.
    for entry in [&upgrade, &task_write, &note_write] {
        w.mesh.deliver(old, entry)?;
        assert_eq!(
            w.mesh.level(old, w.project, &note())?,
            w.mesh.level(old, w.project, &task)?
        );
    }
    assert_eq!(
        w.mesh.level(old, w.project, &note())?,
        LevelReading::Held { reads: 1, root: 2 }
    );
    // The reader takes the writer's entries in order, so the upgrade and the
    // statement below never wait on an entry it lacks.
    for entry in [&added, &upgrade] {
        w.mesh.deliver(reader, entry)?;
    }
    assert_eq!(
        w.mesh.level(reader, w.project, &note())?,
        LevelReading::At(2)
    );

    assert!(w.mesh.serving(old, w.project)?);
    assert!(w.mesh.serving(reader, w.project)?);
    // NOTE(ts): a statement kind, unrelated to any field name, that the old
    // node was not built to read.
    let required = w
        .mesh
        .require_statement(newer, w.project, "retention-policy")?;
    w.mesh.deliver(old, &required)?;
    for entry in [&task_write, &note_write, &required] {
        w.mesh.deliver(reader, entry)?;
    }
    assert!(!w.mesh.serving(old, w.project)?);
    assert!(w.mesh.serving(reader, w.project)?);
    Ok(())
}

fn change_of(entry: &Entry) -> Outcome<Change> {
    let Opened::Content(Content::Change(change)) = entry.content().open()? else {
        return Err("the entry is not a change".into());
    };
    Ok(*change)
}

/// An executor with no key, behind a node that signs for it, behaves exactly
/// as it does today
#[test]
#[ignore = "needs keyless clients: a client with no key behind a node that signs for it"]
fn keyless_client() -> Outcome {
    let (mut w, [front, peer]) = World::pair()?;
    let client = w.mesh.keyless_client(front, "executor")?;
    let draft = relaxed("note", "title", b"hello")?;
    let entry = w.mesh.client_write(&client, w.project, &draft)?;
    // Today a client's command is written by the node it is connected to.
    // The same write through that path is the comparison.
    let today = w.mesh.node_mut(front)?.write(w.project, draft)?;
    assert_eq!(
        entry.header().chain(),
        ChainId::of(&w.mesh.node(front)?.key(), &w.project)
    );
    assert_eq!(entry.header().chain(), today.header().chain());
    let (ours, theirs) = (change_of(&entry)?, change_of(&today)?);
    assert_eq!(ours.writer, theirs.writer);
    assert_eq!(ours.made_for, theirs.made_for);
    assert_eq!(ours.by, theirs.by);
    assert_eq!(ours.ty, theirs.ty);
    assert_eq!(ours.subject, theirs.subject);
    assert_eq!(ours.edit, theirs.edit);
    assert_eq!(ours.authority, theirs.authority);
    for written in [&entry, &today] {
        assert_eq!(w.mesh.deliver(peer, written)?, Verdict::Accepted);
    }
    let shown = w.mesh.shown(front, w.project, "note", "title")?;
    assert_eq!(shown, Shown::Value(b"hello".to_vec()));
    assert_eq!(
        w.mesh.client_reads(&client, w.project, "note", "title")?,
        shown
    );
    assert_eq!(w.mesh.shown(peer, w.project, "note", "title")?, shown);
    Ok(())
}

fn shout(value: &[u8]) -> Vec<u8> {
    value.to_ascii_uppercase()
}

/// A holder writes offline in the old shape, values migrate and the level
/// rises, then the write arrives. It shows as a collision, and neither side
/// is lost
#[test]
#[ignore = "needs merge: writes that name what they had seen; then levels: migration"]
fn late_old_shape_write() -> Outcome {
    let (mut w, [migrator, offline]) = World::pair()?;
    let base = w
        .mesh
        .write(migrator, w.project, "note", "title", b"base")?;
    assert_eq!(w.mesh.deliver(offline, &base)?, Verdict::Accepted);
    // The offline write names the base it replaced, so it collides with
    // the migrated base for the level, not for a missing view.
    let old_shape =
        w.mesh
            .write_seen(offline, w.project, &relaxed("note", "title", b"old shape")?)?;

    let migration = w
        .mesh
        .migrate_values(migrator, w.project, &note(), 2, shout)?;
    let level = w.mesh.publish_level(migrator, &migration)?;
    assert_eq!(
        w.mesh.shown(migrator, w.project, "note", "title")?,
        Shown::Value(b"BASE".to_vec())
    );
    assert_eq!(w.mesh.deliver(migrator, &old_shape)?, Verdict::Accepted);

    let mut both = [b"BASE".to_vec(), b"old shape".to_vec()];
    both.sort();
    let Shown::Collision(mut values) = w.mesh.shown(migrator, w.project, "note", "title")? else {
        return Err("the late write did not show as a collision".into());
    };
    values.sort();
    assert_eq!(values, both);

    // The writer reaches the same collision once it has the migration and
    // the level.
    for entry in migration.values.iter().chain([&level]) {
        assert_eq!(w.mesh.deliver(offline, entry)?, Verdict::Accepted);
    }
    let Shown::Collision(mut values) = w.mesh.shown(offline, w.project, "note", "title")? else {
        return Err("the writer did not show the collision".into());
    };
    values.sort();
    assert_eq!(values, both);
    Ok(())
}

/// A node crashes after writing migrated values and before the new level is
/// published. On restart the same migration resumes, and no reader saw a
/// mixed state
#[test]
#[ignore = "needs levels: a migration that resumes"]
fn crash_mid_migration() -> Outcome {
    let (mut w, [migrator, reader]) = World::pair()?;
    let written = w.mesh.write(migrator, w.project, "note", "title", b"old")?;
    let chain = written.header().chain();
    w.mesh.relay(migrator, reader, &chain, None)?;

    let started = w
        .mesh
        .migrate_values(migrator, w.project, &note(), 2, shout)?;
    assert!(!started.values.is_empty());
    w.mesh.relay(migrator, reader, &chain, None)?;
    assert_eq!(
        w.mesh.level(reader, w.project, &note())?,
        LevelReading::At(1)
    );
    assert_eq!(
        w.mesh.shown(reader, w.project, "note", "title")?,
        Shown::Value(b"old".to_vec())
    );
    w.mesh.restart(migrator)?;

    let resumed = w.mesh.resume_migration(migrator, w.project)?;
    assert_eq!(resumed.id, started.id);
    assert_eq!(resumed, started);
    w.mesh.publish_level(migrator, &resumed)?;
    w.mesh.relay(migrator, reader, &chain, None)?;
    assert_eq!(
        w.mesh.level(reader, w.project, &note())?,
        LevelReading::At(2)
    );
    assert_eq!(
        w.mesh.shown(reader, w.project, "note", "title")?,
        Shown::Value(b"OLD".to_vec())
    );
    Ok(())
}
