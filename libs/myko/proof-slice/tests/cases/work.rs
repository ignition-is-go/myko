use myko_entry::{Authority, Lifetime};
use myko_node::Verdict;
use myko_proof_slice::{EffectRun, JobResult, Outcome, World, draft};
use std::num::NonZeroU64;

/// Two workers claim one retryable job. One result stands
#[test]
#[ignore = "needs work: offers, and the claim and its result as one strict record"]
fn competing_workers() -> Outcome {
    let (mut w, [offerer, one, two]) = World::trio()?;
    let job = w.mesh.offer(offerer, w.project, "render")?;
    let claim_one = w.mesh.claim(one, &job)?;
    let claim_two = w.mesh.claim(two, &job)?;
    w.mesh.complete(one, &claim_one, b"from one")?;
    w.mesh.complete(two, &claim_two, b"from two")?;

    let stands = w.mesh.result(offerer, &job)?;
    assert!(
        stands == JobResult::Done(b"from one".to_vec())
            || stands == JobResult::Done(b"from two".to_vec()),
        "no single result stands: {stands:?}"
    );
    for node in [one, two] {
        assert_eq!(w.mesh.result(node, &job)?, stands);
    }
    Ok(())
}

/// A worker crashes after its effect and before reporting. The retry does not
/// repeat the effect, or the outcome reads as unknown
#[test]
#[ignore = "needs work: a claim that survives its holder's restart"]
fn crash_after_effect() -> Outcome {
    let (mut w, [offerer, worker]) = World::pair()?;
    let job = w.mesh.offer(offerer, w.project, "send")?;
    let claim = w.mesh.claim(worker, &job)?;
    assert_eq!(w.mesh.effect(worker, &claim)?, EffectRun::Ran);
    w.mesh.restart(worker)?;

    let retry = w.mesh.claim(worker, &job)?;
    let again = w.mesh.effect(worker, &retry)?;
    assert!(
        again == EffectRun::AlreadyDone || w.mesh.result(offerer, &job)? == JobResult::Unknown,
        "the effect ran twice and the outcome reads as known"
    );
    Ok(())
}

/// A worker whose claim expired delivers a late result. It is refused
#[test]
#[ignore = "needs work: claim generations; then leases: expiry"]
fn stale_completion() -> Outcome {
    let (mut w, [offerer, slow, next]) = World::trio()?;
    let job = w.mesh.offer(offerer, w.project, "render")?;
    let expired = w.mesh.claim(slow, &job)?;
    w.mesh.advance(1_000_000);
    let current = w.mesh.claim(next, &job)?;
    assert!(current.generation > expired.generation);

    assert!(matches!(
        w.mesh.complete(slow, &expired, b"late")?,
        Verdict::Refused(_)
    ));
    assert_eq!(
        w.mesh.complete(next, &current, b"in time")?,
        Verdict::Accepted
    );
    assert_eq!(
        w.mesh.result(offerer, &job)?,
        JobResult::Done(b"in time".to_vec())
    );
    Ok(())
}

/// A node dies after writing a transient status and while holding a claim.
/// Every reader treats the status as gone once its lifetime passes, and a
/// relay that sends it again does not extend it. After a restart of the
/// remaining nodes the claim’s generation is still known, and the old holder
/// is refused
#[test]
#[ignore = "needs transient entries: lifetimes; then work: a claim's generation kept across restarts"]
fn dead_writer() -> Outcome {
    let (mut w, [one, two, dying]) = World::trio()?;
    let lifetime = NonZeroU64::new(5_000).ok_or("a lifetime is not zero")?;
    let status = w.mesh.transient(
        dying,
        w.owner,
        w.project,
        draft("health", "state", b"well", Authority::Relaxed)?,
        Lifetime::Millis(lifetime),
    )?;
    for reader in [one, two] {
        w.mesh.deliver_bytes(reader, &status)?;
        assert_eq!(
            w.mesh.status(reader, w.project, "health")?,
            Some(b"well".to_vec())
        );
    }
    let job = w.mesh.offer(one, w.project, "render")?;
    let held = w.mesh.claim(dying, &job)?;

    // The node dies here. Nothing more comes from it but what a relay holds.
    w.mesh.advance(lifetime.get().saturating_add(1));
    for reader in [one, two] {
        assert_eq!(w.mesh.status(reader, w.project, "health")?, None);
        w.mesh.deliver_bytes(reader, &status)?;
        assert_eq!(w.mesh.status(reader, w.project, "health")?, None);
    }

    for node in [one, two] {
        w.mesh.restart(node)?;
        assert_eq!(w.mesh.generation(node, &job)?, held.generation);
    }
    assert!(matches!(
        w.mesh.complete(dying, &held, b"from the dead")?,
        Verdict::Refused(_)
    ));
    Ok(())
}
