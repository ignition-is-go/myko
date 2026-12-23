use std::num::NonZeroU64;

use myko_entry::{Authority, Lifetime};
use myko_node::{Refusal, Verdict};
use myko_proof_slice::{EffectRun, JobResult, Outcome, World, draft};

/// Two workers claim one retryable job. One result stands
#[test]
#[ignore = "needs work: offers, and the claim and its result as one strict record"]
fn competing_workers() -> Outcome {
    for one_first in [true, false] {
        let (mut w, [offerer, one, two]) = World::trio()?;
        let job = w.mesh.offer(offerer, w.project, "render")?;
        let claim_one = w.mesh.claim(one, &job)?;
        let claim_two = w.mesh.claim(two, &job)?;
        let runs = [
            (one, &claim_one, b"from one".as_slice()),
            (two, &claim_two, b"from two".as_slice()),
        ];
        let [early, late] = if one_first {
            runs
        } else {
            let [x, y] = runs;
            [y, x]
        };
        let verdicts = [
            (w.mesh.complete(early.0, early.1, early.2)?, early.2),
            (w.mesh.complete(late.0, late.1, late.2)?, late.2),
        ];
        let accepted: Vec<_> = verdicts
            .iter()
            .filter(|(verdict, _)| *verdict == Verdict::Accepted)
            .collect();
        let [(_, winner)] = accepted.as_slice() else {
            return Err(format!("not exactly one result was accepted: {verdicts:?}").into());
        };
        for (verdict, result) in &verdicts {
            if result != winner {
                // NOTE(ts): the claim and its result are one strict record,
                // so the loser acts on a record version that is gone.
                assert_eq!(
                    *verdict,
                    Verdict::Refused(Refusal::StaleRecordVersion),
                    "the losing result was not refused for the record"
                );
            }
        }
        let stands = JobResult::Done(winner.to_vec());
        for node in [offerer, one, two] {
            assert_eq!(w.mesh.result(node, &job)?, stands);
        }
    }
    Ok(())
}

/// A worker crashes after its effect and before reporting. The retry does not
/// repeat the effect, or the outcome reads as unknown
#[test]
#[ignore = "needs work: a claim that survives its holder's restart"]
fn crash_after_effect() -> Outcome {
    let (mut w, [offerer, worker, other]) = World::trio()?;
    let job = w.mesh.offer(offerer, w.project, "send")?;
    let claim = w.mesh.claim(worker, &job)?;
    assert_eq!(w.mesh.result(offerer, &job)?, JobResult::Open);
    assert_eq!(w.mesh.effect(worker, &claim, "mailbox")?, EffectRun::Ran);
    assert_eq!(w.mesh.effects_at("mailbox")?, 1);
    w.mesh.restart(worker)?;

    // The claim expires with its holder down, and another worker retries.
    w.mesh.advance(1_000_000);
    let retry = w.mesh.claim(other, &job)?;
    assert!(retry.generation > claim.generation);
    let again = w.mesh.effect(other, &retry, "mailbox")?;
    let reached = w.mesh.effects_at("mailbox")?;
    let result = w.mesh.result(offerer, &job)?;
    match again {
        EffectRun::AlreadyDone => assert_eq!(reached, 1),
        EffectRun::Ran => {
            assert_eq!(reached, 2);
            assert_eq!(
                result,
                JobResult::Unknown,
                "the effect ran twice and the outcome reads as known"
            );
        }
    }
    assert_ne!(
        result,
        JobResult::Open,
        "the effect ran and the job reads as open"
    );
    Ok(())
}

/// A worker whose claim expired delivers a late result. It is refused
#[test]
#[ignore = "needs work: claim generations, and a claim's expiry"]
fn stale_completion() -> Outcome {
    let (mut w, [offerer, slow, next]) = World::trio()?;
    let job = w.mesh.offer(offerer, w.project, "render")?;
    let expired = w.mesh.claim(slow, &job)?;
    w.mesh.advance(1_000_000);
    let current = w.mesh.claim(next, &job)?;
    assert!(current.generation > expired.generation);

    // A newer claim committed, so the stale holder is refused by its number.
    assert_eq!(
        w.mesh.complete(slow, &expired, b"late")?,
        Verdict::Refused(Refusal::StaleGeneration)
    );
    // The stale holder learns of the newer claim, so it proposes at the
    // record version after it. It is refused by its number all the same. A
    // build that fences by record version alone accepts this.
    w.mesh.hand_claim(next, slow, &current)?;
    assert_eq!(
        w.mesh
            .complete(slow, &expired, b"late, seen the newer claim")?,
        Verdict::Refused(Refusal::StaleGeneration)
    );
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
    // Halfway through the lifetime a relay hands the status to a new reader.
    // It lapses there at the original deadline all the same.
    let half = lifetime.get().saturating_div(2);
    w.mesh.advance(half);
    let late_reader = w.mesh.start("late reader")?;
    w.join(late_reader)?;
    w.mesh.deliver_bytes(late_reader, &status)?;
    assert_eq!(
        w.mesh.status(late_reader, w.project, "health")?,
        Some(b"well".to_vec())
    );
    w.mesh
        .advance(lifetime.get().saturating_sub(half).saturating_add(1));
    for reader in [one, two, late_reader] {
        assert_eq!(w.mesh.status(reader, w.project, "health")?, None);
        w.mesh.deliver_bytes(reader, &status)?;
        assert_eq!(w.mesh.status(reader, w.project, "health")?, None);
    }

    for node in [one, two] {
        w.mesh.restart(node)?;
        assert_eq!(w.mesh.generation(node, &job)?, held.generation);
    }
    // Well past any claim's expiry, as in the other cases.
    w.mesh.advance(1_000_000);
    let taken = w.mesh.claim(one, &job)?;
    assert_eq!(taken.generation, held.generation.saturating_add(1));
    assert_eq!(
        w.mesh.complete(dying, &held, b"from the dead")?,
        Verdict::Refused(Refusal::StaleGeneration)
    );
    assert_eq!(
        w.mesh.complete(one, &taken, b"from the living")?,
        Verdict::Accepted
    );
    Ok(())
}
