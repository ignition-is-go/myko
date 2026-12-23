use myko_entry::{ChainId, Delivery, TypeName};
use myko_journal::Journal as _;
use myko_node::Verdict;
use myko_proof_slice::{LevelReading, Outcome, Shown, World, note, relaxed};

/// An old node passes on a field it does not know without losing it. It
/// holds, and says so, when the root’s level rises above what it reads. Two
/// types that change in one upgrade are never seen at different levels, by
/// any node, at any point in replay. It stops serving on a required statement
/// it cannot read
#[test]
#[ignore = "needs levels: type versions per root, and held nodes"]
fn mixed_versions() -> Outcome {
    let (mut w, [newer, old, reader]) = World::trio()?;
    let added = w
        .mesh
        .write(newer, w.project, "note", "added-later", b"kept")?;
    let chain = added.header().chain();
    w.mesh.relay(newer, old, &chain, None)?;
    w.mesh.relay(old, reader, &chain, None)?;
    let passed_on = w
        .mesh
        .node(reader)?
        .journal()
        .entry(&added.header().id())?
        .ok_or("the old node did not pass the entry on")?;
    assert_eq!(passed_on.delivery(), &Delivery::Full(added));

    let task = TypeName::new(&note().package, "Task", 1);
    let upgrade = w
        .mesh
        .raise_level(newer, w.project, &[note(), task.clone()], 2)?;
    for node in [old, reader] {
        assert_eq!(
            w.mesh.level(node, w.project, &note())?,
            w.mesh.level(node, w.project, &task)?
        );
        w.mesh.deliver(node, &upgrade)?;
        assert_eq!(
            w.mesh.level(node, w.project, &note())?,
            w.mesh.level(node, w.project, &task)?
        );
    }
    assert_eq!(
        w.mesh.level(old, w.project, &note())?,
        LevelReading::Held { reads: 1, root: 2 }
    );
    assert_eq!(
        w.mesh.level(reader, w.project, &note())?,
        LevelReading::At(2)
    );

    assert!(w.mesh.serving(old, w.project)?);
    let required = w.mesh.require_statement(newer, w.project, "added-later")?;
    w.mesh.deliver(old, &required)?;
    assert!(!w.mesh.serving(old, w.project)?);
    Ok(())
}

/// An executor with no key, behind a node that signs for it, behaves exactly
/// as it does today
#[test]
#[ignore = "needs keyless clients: a client with no key behind a node that signs for it"]
fn keyless_client() -> Outcome {
    let (mut w, [front, peer]) = World::pair()?;
    let client = w.mesh.keyless_client(front, "executor")?;
    let entry = w
        .mesh
        .client_write(&client, w.project, &relaxed("note", "title", b"hello")?)?;
    assert_eq!(
        entry.header().chain(),
        ChainId::of(&w.mesh.node(front)?.key(), &w.project)
    );
    assert_eq!(w.mesh.deliver(peer, &entry)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.client_reads(&client, w.project, "note", "title")?,
        Shown::Value(b"hello".to_vec())
    );
    Ok(())
}

/// A holder writes offline in the old shape, values migrate and the level
/// rises, then the write arrives. It shows as a collision, and neither side
/// is lost
#[test]
#[ignore = "needs levels: migration; then merge: collisions"]
fn late_old_shape_write() -> Outcome {
    let (mut w, [migrator, offline]) = World::pair()?;
    let base = w
        .mesh
        .write(migrator, w.project, "note", "title", b"base")?;
    assert_eq!(w.mesh.deliver(offline, &base)?, Verdict::Accepted);
    let old_shape = w
        .mesh
        .write(offline, w.project, "note", "title", b"old shape")?;

    let migration = w.mesh.migrate_values(migrator, w.project, &note(), 2)?;
    w.mesh.publish_level(migrator, &migration)?;
    let migrated = w.mesh.shown(migrator, w.project, "note", "title")?;
    assert_eq!(w.mesh.deliver(migrator, &old_shape)?, Verdict::Accepted);

    let Shown::Value(migrated) = migrated else {
        return Err(format!("the migrated value is not shown: {migrated:?}").into());
    };
    let Shown::Collision(mut values) = w.mesh.shown(migrator, w.project, "note", "title")? else {
        return Err("the late write did not show as a collision".into());
    };
    values.sort();
    let mut both = [migrated, b"old shape".to_vec()];
    both.sort();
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

    let started = w.mesh.migrate_values(migrator, w.project, &note(), 2)?;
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
    assert_eq!(resumed, started);
    w.mesh.publish_level(migrator, &resumed)?;
    w.mesh.relay(migrator, reader, &chain, None)?;
    assert_eq!(
        w.mesh.level(reader, w.project, &note())?,
        LevelReading::At(2)
    );
    Ok(())
}
