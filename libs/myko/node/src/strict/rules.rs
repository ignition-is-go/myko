//! One test for each rule of the rounds. Each fails when its rule is broken.
//!
//! Some follow a trace that split a version under an earlier wording of the
//! rules. Voters are named A to E, and changes x, y and z.

#![allow(clippy::panic, clippy::panic_in_result_fn, clippy::indexing_slicing)]

use std::error::Error;

use myko_entry::{
    CONTROL, Control, EntityRef, FieldEdit, FieldEdits, Keypair, Majors, Mark, Payload, RecordId,
    Roles, Root, Seen, Signs, StartId, Subject, ThingId, TypeName,
};

use super::*;

type Outcome<T = ()> = Result<T, Box<dyn Error>>;

const A: u8 = 1;
const B: u8 = 2;
const C: u8 = 3;
const D: u8 = 4;
const NOW: WallTime = WallTime(10);

/// A signature whose voter nobody asks what it signed.
const MARK: Mark = Mark {
    start: StartId([7; 16]),
    count: std::num::NonZeroU64::MIN,
};

fn key(voter: u8) -> Keypair {
    Keypair::from_seed(&[voter; 32])
}

fn id(voter: u8) -> NodeId {
    NodeId::of_first_key(&key(voter).public())
}

fn owner() -> PrincipalId {
    PrincipalId::parse(&format!("principal-blake3:{}", "a1".repeat(32)))
        .unwrap_or_else(|error| panic!("{error}"))
}

fn root() -> Root {
    ThingId::parse(&format!("thing-blake3:{}", "b2".repeat(32)))
        .map_or_else(|error| panic!("{error}"), Root::Thing)
}

/// A list where each of these votes, and E only signs receipts.
fn list(voters: &[u8]) -> Outcome<NodeList> {
    let member = |voter: u8, signs| Member {
        node: id(voter),
        key: key(voter).public(),
        roles: Roles {
            signs,
            hosts_proof_page: false,
        },
    };
    let mut members: Vec<_> = voters
        .iter()
        .map(|voter| member(*voter, Signs::Votes))
        .collect();
    members.push(member(5, Signs::Receipts));
    Ok(NodeList::new(members)?)
}

fn on<'a>(nodes: &'a NodeList, voter: u8, key: &'a Keypair) -> Seat<'a, Keypair> {
    Seat {
        owner: owner(),
        nodes,
        list: ListVersion::FIRST,
        node: id(voter),
        key,
        marks: Box::leak(Box::new(Marks::new(MARK.start, None))),
    }
}

fn motion_of(subject: &str, value: &str) -> Outcome<Motion> {
    let edits = FieldEdits::new(vec![FieldEdit {
        field: "holder".into(),
        value: Some(Payload::new(value.as_bytes().to_vec())),
        seen: Seen::default(),
    }])
    .ok_or("one field")?;
    Ok(Motion {
        ty: TypeName::new("strict-rules", "Note", 1),
        subject: Subject::Entity(subject.into()),
        edit: myko_entry::Edit::Fields(edits),
        ready: Vec::new(),
    })
}

fn motion(value: &str) -> Outcome<Motion> {
    motion_of("resource", value)
}

fn majors(all: &[(&str, u32)]) -> Outcome<Majors> {
    let majors = all
        .iter()
        .map(|(package, major)| ((*package).into(), *major))
        .collect();
    Ok(Majors::new(majors).ok_or("a package")?)
}

fn reads(voter: u8, all: &[(&str, u32)]) -> Outcome<SignedReads> {
    reads_for(1, voter, all)
}

/// What a voter says for the change that is version `record` of the level.
fn reads_for(record: u64, voter: u8, all: &[(&str, u32)]) -> Outcome<SignedReads> {
    Ok(SignedReads::sign(
        &Following::below(owner(), root(), RecordVersion(record)),
        id(voter),
        majors(all)?,
        MARK,
        &key(voter),
    ))
}

/// A level that nobody said it reads.
fn bare_level(raises: &[(&str, u32)]) -> Outcome<Motion> {
    let (ty, subject) = Control::levels();
    Ok(Motion {
        ty,
        subject,
        edit: majors(raises)?.edit().ok_or("a package")?,
        ready: Vec::new(),
    })
}

/// A level that A and B said they read, as the first version.
fn levels(raises: &[(&str, u32)]) -> Outcome<Motion> {
    levels_at(1, raises)
}

fn levels_at(record: u64, raises: &[(&str, u32)]) -> Outcome<Motion> {
    let mut ready = vec![reads_for(record, A, raises)?, reads_for(record, B, raises)?];
    ready.sort_by_key(|stated| stated.voter);
    Ok(Motion {
        ready,
        ..bare_level(raises)?
    })
}

fn round(number: u64, proposer: u8) -> Round {
    Round {
        number,
        proposer: id(proposer),
    }
}

fn term(record: RecordId, number: u64, proposer: u8) -> Term {
    Term {
        owner: owner(),
        record,
        list: ListVersion::FIRST,
        round: round(number, proposer),
    }
}

fn plain_term(number: u64, proposer: u8) -> Outcome<Term> {
    Ok(term(motion("x")?.record(root()), number, proposer))
}

/// The proposal of `term` for `motion`, as a node that checks nothing makes
/// it.
fn forge(term: &Term, record: u64, motion: &Motion, promises: Vec<Promise>) -> Outcome<Proposal> {
    let proposer = [A, B, C, D]
        .into_iter()
        .find(|voter| id(*voter) == term.round.proposer)
        .ok_or("a known proposer")?;
    let record = RecordVersion(record);
    Ok(Proposal {
        term: term.clone(),
        record,
        motion: motion.clone(),
        below: None,
        promises,
        vote: motion
            .ballot(term.owner, term.record.root(), record, term.list)
            .vote(&term.round, id(proposer), MARK, &key(proposer)),
    })
}

fn free(term: &Term, voters: &[u8]) -> Vec<Promise> {
    voters
        .iter()
        .map(|voter| term.promise(id(*voter), None, MARK, &key(*voter)))
        .collect()
}

fn finished(motion: &Motion, version: u64, signers: &[u8]) -> Finished {
    let version = RecordVersion(version);
    let round = round(1, A);
    let ballot = motion.ballot(owner(), root(), version, ListVersion::FIRST);
    let votes = signers
        .iter()
        .map(|voter| ballot.vote(&round, id(*voter), MARK, &key(*voter)))
        .collect();
    Finished {
        motion: motion.clone(),
        decision: Decision::new(version, ListVersion::FIRST, round, votes),
    }
}

/// What a voter that kept `memory` says to `proposal`.
fn ask(
    voters: &[u8],
    voter: u8,
    memory: &Memory,
    proposal: &Proposal,
) -> Outcome<Result<Memory, Unsigned>> {
    let (nodes, key) = (list(voters)?, key(voter));
    Ok(on(&nodes, voter, &key)
        .vote(memory, proposal, NOW)
        .map(|(memory, _)| memory))
}

fn refused(why: ProposalRefused) -> Result<Memory, Unsigned> {
    Err(Unsigned::Refused(why))
}

fn own_round(number: u64, proposer: u8) -> OwnRound {
    OwnRound {
        list: ListVersion::FIRST,
        round: round(number, proposer),
    }
}

/// What `seat` answers to `term`, and what it keeps after.
fn promises(
    seat: &Seat<'_, Keypair>,
    memory: &Memory,
    term: &Term,
) -> Result<(Memory, Promised), Option<Round>> {
    let (own, promised) = seat.promise(memory.clone(), term)?;
    let kept = Memory {
        promised: Some(own),
        ..memory.clone()
    };
    Ok((kept, promised))
}

/// What a voter keeps that promised this round and signed nothing.
fn at(number: u64, proposer: u8) -> Memory {
    Memory {
        promised: Some(own_round(number, proposer)),
        ..Memory::default()
    }
}

/// Sentence 2. A voter takes the next number after its own, or its own number
/// of a later proposer, and nothing else. Numbers start at 1 under each list.
#[test]
fn a_voter_goes_up_by_one_number_at_most() -> Outcome {
    let nodes = list(&[A, B, C])?;
    let key = key(A);
    let a = on(&nodes, A, &key);
    let second = ListVersion::FIRST.next().ok_or("a second list")?;
    let later = Seat { list: second, ..a };
    let (low, high) = if id(B) < id(C) { (B, C) } else { (C, B) };
    for number in [0, 2, 3, u64::MAX] {
        assert_eq!(a.take_round(None, round(number, B)), Err(None));
    }
    assert_eq!(a.take_round(None, round(1, high)), Ok(own_round(1, high)));
    let own = Err(Some(round(4, low)));
    for (number, proposer) in [(6, low), (6, high), (u64::MAX, high), (4, low), (3, high)] {
        assert_eq!(
            a.take_round(Some(own_round(4, low)), round(number, proposer)),
            own
        );
        let term = plain_term(number, proposer)?;
        assert_eq!(
            promises(&a, &at(4, low), &term).err(),
            Some(own.err().flatten())
        );
    }
    for (number, proposer) in [(4, high), (5, low), (5, high)] {
        assert_eq!(
            a.take_round(Some(own_round(4, low)), round(number, proposer)),
            Ok(own_round(number, proposer))
        );
    }
    assert_eq!(
        later.take_round(Some(own_round(4, low)), round(2, B)),
        Err(None)
    );
    assert!(
        later
            .take_round(Some(own_round(4, low)), round(1, B))
            .is_ok()
    );
    // A vote needs no promise by this voter and is under no such bound.
    let term = plain_term(9, B)?;
    let proposal = forge(&term, 1, &motion("x")?, free(&term, &[B, C]))?;
    let (memory, _) = a
        .vote(&at(1, C), &proposal, NOW)
        .map_err(|_| "A signs in a round far above its own")?;
    assert_eq!(a.own_round(memory.promised), Some(term.round));
    Ok(())
}

/// Trace. AB promise round 1 for x. AC promise round 2 for z. A and B sign z
/// in round 2. B must not sign x in round 1 after that, and what it keeps
/// is its vote for z.
#[test]
fn signing_in_a_round_promises_it() -> Outcome {
    let voters = [A, B, C];
    let (x, z) = (motion("x")?, motion("z")?);
    let (one, two) = (plain_term(1, A)?, plain_term(2, C)?);
    let (nodes, key) = (list(&voters)?, key(B));
    let b = on(&nodes, B, &key);
    let (memory, _) = promises(&b, &Memory::default(), &one).map_err(|_| "B is free")?;
    let memory = ask(
        &voters,
        B,
        &memory,
        &forge(&two, 1, &z, free(&two, &[A, C]))?,
    )?
    .map_err(|_| "B signs in the higher round")?;
    assert_eq!(memory.promised, Some(own_round(2, C)));
    let late = forge(&one, 1, &x, free(&one, &[A, B]))?;
    assert_eq!(
        ask(&voters, B, &memory, &late)?,
        Err(Unsigned::Declined(Declined::At(Some(two.round))))
    );
    let three = plain_term(3, B)?;
    let (_, shown) = promises(&b, &memory, &three).map_err(|_| "a higher round")?;
    assert_eq!(shown.motion, Some(z.clone()));
    assert_eq!(
        shown.promise.latest,
        Some(LatestVote {
            record: RecordVersion(1),
            list: ListVersion::FIRST,
            round: two.round,
            change: z.hash(),
        })
    );
    Ok(())
}

/// Trace. One proposer sends x to B and y to C in one round. Neither voter
/// signs the other change in that round afterward.
#[test]
fn a_voter_signs_one_change_in_a_round() -> Outcome {
    let voters = [A, B, C];
    let (x, y) = (motion("x")?, motion("y")?);
    let term = plain_term(1, A)?;
    let to_b = forge(&term, 1, &x, free(&term, &[A, B, C]))?;
    let to_c = forge(&term, 1, &y, free(&term, &[A, B, C]))?;
    for (voter, first, second) in [(B, &to_b, &to_c), (C, &to_c, &to_b)] {
        let memory =
            ask(&voters, voter, &Memory::default(), first)?.map_err(|_| "it signs the first")?;
        assert_eq!(
            ask(&voters, voter, &memory, second)?,
            refused(ProposalRefused::SecondInRound)
        );
        // The same proposal again gets the same answer, and keeps the same.
        assert_eq!(ask(&voters, voter, &memory, first)?, Ok(memory));
    }
    Ok(())
}

/// Trace. A holds a majority for round 1 and then promises round 2 to C. It
/// signs nothing in round 1 any more, its own proposal included.
#[test]
fn a_proposer_obeys_its_own_promise() -> Outcome {
    let nodes = list(&[A, B, C])?;
    let (a_key, b_key) = (key(A), key(B));
    let (a, b) = (on(&nodes, A, &a_key), on(&nodes, B, &b_key));
    let (one, two) = (plain_term(1, A)?, plain_term(2, C)?);
    let wish = (RecordVersion(1), motion("x")?);
    let mut attempt = Attempt::new(one.clone(), Some(wish.clone()), NOW);
    let (_, promised) = promises(&b, &Memory::default(), &one).map_err(|_| "B is free")?;
    assert!(attempt.promised(&a, promised));
    assert!(attempt.is_ready(&a));
    let (memory, _) = promises(&a, &at(1, C), &two).map_err(|_| "A is free")?;
    let to_propose = || (wish.0, wish.1.clone(), None);
    let outranked = Unsigned::Declined(Declined::At(Some(two.round)));
    assert_eq!(
        attempt.propose(&a, &memory, to_propose(), NOW).err(),
        Some(outranked)
    );
    assert!(attempt.proposal().is_none());

    // Nor does it sign a second change in a round it signed in.
    let (memory, _) = attempt
        .propose(&a, &Memory::default(), to_propose(), NOW)
        .map_err(|_| "A is free")?;
    assert_eq!(
        attempt
            .propose(&a, &memory, (wish.0, motion("y")?, None), NOW)
            .err(),
        Some(Unsigned::Refused(ProposalRefused::SecondInRound))
    );
    Ok(())
}

/// A promise binds under one version of the node list, and counts under no
/// other. A round held under one list is not reused under the next.
#[test]
fn a_promise_holds_within_one_list_version() -> Outcome {
    let nodes = list(&[A, B, C])?;
    let second = ListVersion::FIRST.next().ok_or("a second list")?;
    let (a_key, b_key) = (key(A), key(B));
    let (a, b) = (on(&nodes, A, &a_key), on(&nodes, B, &b_key));
    let (a_later, b_later) = (Seat { list: second, ..a }, Seat { list: second, ..b });
    let (nine, one) = (plain_term(9, C)?, plain_term(1, A)?);
    let one_later = Term {
        list: second,
        ..one.clone()
    };
    let (memory, _) = promises(&b, &at(8, C), &nine).map_err(|_| "B is free")?;
    assert_eq!(promises(&b, &memory, &one).err(), Some(Some(nine.round)));
    let (_, promised) = promises(&b_later, &memory, &one_later)
        .map_err(|_| "the old promise binds under the old list")?;

    let x = motion("x")?;
    let old = Proposal {
        promises: free(&one, &[A, B]),
        ..forge(&one_later, 1, &x, Vec::new())?
    };
    assert!(matches!(
        b_later.vote(&Memory::default(), &old, NOW).err(),
        Some(Unsigned::Refused(ProposalRefused::NoPromises(
            MajorityRefused::BadSignature(_)
        )))
    ));

    let mut attempt = Attempt::new(one_later, Some((RecordVersion(1), x.clone())), NOW);
    assert!(attempt.promised(&a_later, promised));
    let (mut memory, _) = attempt
        .propose(
            &a_later,
            &Memory::default(),
            (RecordVersion(1), x.clone(), None),
            NOW,
        )
        .map_err(|_| "A is free")?;
    assert!(!attempt.holds_the_round(&a_later, &memory));
    memory.finished = Some(finished(&x, 1, &[A, B]));
    assert!(attempt.holds_the_round(&a_later, &memory));
    let third = Seat {
        list: second.next().ok_or("a third list")?,
        ..a
    };
    assert!(!attempt.holds_the_round(&third, &memory));
    let promised_again = Memory {
        promised: Some(OwnRound {
            list: third.list,
            round: attempt.term.round,
        }),
        ..memory
    };
    assert!(!attempt.holds_the_round(&third, &promised_again));
    // The same round number under another list is another round, in which a
    // voter may sign another change.
    let (voted, _) = b
        .vote(
            &Memory::default(),
            &forge(&one, 1, &x, free(&one, &[A, C]))?,
            NOW,
        )
        .map_err(|_| "B signs x")?;
    let later = Term {
        list: second,
        ..one
    };
    let y = forge(&later, 1, &motion("y")?, free(&later, &[A, C]))?;
    assert!(b_later.vote(&voted, &y, NOW).is_ok());
    Ok(())
}

/// Trace. ABCD decided x or half decided it, and the list shrinks to D. D
/// holds a vote for x. It decides x, and what it wanted itself comes after.
#[test]
fn a_sole_voter_is_bound_to_the_highest_vote_it_holds() -> Outcome {
    let nodes = list(&[D])?;
    let d_key = key(D);
    let second = ListVersion::FIRST.next().ok_or("a second list")?;
    let d = Seat {
        list: second,
        ..on(&nodes, D, &d_key)
    };
    let (x, y) = (motion("x")?, motion("y")?);
    let carried = Memory {
        latest: Some((
            LatestVote {
                record: RecordVersion(1),
                list: ListVersion::FIRST,
                round: round(3, B),
                change: x.hash(),
            },
            x.clone(),
            NOW,
        )),
        ..Memory::default()
    };
    let term = Term {
        list: second,
        ..plain_term(1, D)?
    };
    let wish = (RecordVersion(1), y.clone());
    for wish in [Some(&wish), None] {
        let Choice::Propose(version, decided, _) = d.decide_alone(&carried, &term, wish)? else {
            return Err("D finishes x".into());
        };
        assert_eq!((version, &decided.motion), (RecordVersion(1), &x));
        assert_eq!(d.verify(&term, &decided), Ok(()));
    }
    let Choice::Propose(_, decided, _) = d.decide_alone(&Memory::default(), &term, Some(&wish))?
    else {
        return Err("D decides y".into());
    };
    assert_eq!(decided.motion, y);
    assert_eq!(decided.decision.votes().len(), 1);
    Ok(())
}

/// A voter checks every part of a proposal, and says which one is wrong.
#[test]
fn a_voter_refuses_a_proposal_that_breaks_a_rule() -> Outcome {
    let voters = [A, B, C];
    let (x, y) = (motion("x")?, motion("y")?);
    let term = plain_term(1, A)?;
    let good = forge(&term, 1, &x, free(&term, &[A, B]))?;
    let free_voter = Memory::default();
    assert!(ask(&voters, C, &free_voter, &good)?.is_ok());

    let other_vote = forge(&term, 1, &y, Vec::new())?.vote;
    // B signs the same change in A's round.
    let bs_vote = x
        .ballot(owner(), root(), RecordVersion(1), ListVersion::FIRST)
        .vote(&term.round, id(B), MARK, &key(B));
    let not_the_proposers = [
        Proposal {
            vote: other_vote,
            ..good.clone()
        },
        Proposal {
            vote: bs_vote,
            ..good.clone()
        },
        // D is no voter of the list.
        forge(&plain_term(1, D)?, 1, &x, free(&plain_term(1, D)?, &[A, B]))?,
    ];
    for wrong in &not_the_proposers {
        assert_eq!(
            ask(&voters, C, &free_voter, wrong)?,
            refused(ProposalRefused::NotTheProposers)
        );
    }
    assert_eq!(
        ask(
            &voters,
            C,
            &free_voter,
            &forge(&term, 1, &motion_of("other", "x")?, free(&term, &[A, B]))?
        )?,
        refused(ProposalRefused::OtherRecord)
    );
    let minority = Proposal {
        promises: free(&term, &[A]),
        ..good.clone()
    };
    let twice = Proposal {
        promises: free(&term, &[A, A]),
        ..good.clone()
    };
    let lower = Proposal {
        promises: free(&plain_term(1, B)?, &[A, B]),
        ..good
    };
    for (wrong, why) in [
        (
            minority,
            MajorityRefused::Minority {
                signed: 1,
                voters: 3,
            },
        ),
        (twice, MajorityRefused::VotedTwice(id(A))),
        (lower, MajorityRefused::BadSignature(id(A))),
    ] {
        assert_eq!(
            ask(&voters, C, &free_voter, &wrong)?,
            refused(ProposalRefused::NoPromises(why))
        );
    }
    Ok(())
}

/// The version below travels with a proposal, whole and for this record.
#[test]
fn a_version_is_proposed_over_the_finished_one_below_it() -> Outcome {
    let voters = [A, B, C];
    let (x, y) = (motion("x")?, motion("y")?);
    let term = plain_term(2, A)?;
    let over = |record, below| -> Outcome<Proposal> {
        Ok(Proposal {
            below,
            ..forge(&term, record, &y, free(&term, &[A, B]))?
        })
    };
    let none = Memory::default();
    let below = finished(&x, 1, &[A, B]);
    let kept = ask(&voters, C, &none, &over(2, Some(below.clone()))?)?.map_err(|_| "it follows")?;
    assert_eq!(kept.finished, Some(below.clone()));
    for wrong in [
        over(2, None)?,
        over(3, Some(below.clone()))?,
        over(1, Some(below.clone()))?,
        over(0, None)?,
    ] {
        assert_eq!(
            ask(&voters, C, &none, &wrong)?,
            refused(ProposalRefused::NotTheNextVersion)
        );
    }
    assert_eq!(
        ask(
            &voters,
            C,
            &none,
            &over(2, Some(finished(&motion_of("other", "x")?, 1, &[A, B])))?
        )?,
        refused(ProposalRefused::OtherRecord)
    );
    assert_eq!(
        ask(&voters, C, &none, &over(2, Some(finished(&x, 1, &[A])))?)?,
        refused(ProposalRefused::BelowUnfinished(
            MajorityRefused::Minority {
                signed: 1,
                voters: 3
            }
        ))
    );
    // A voter that knows the version to be finished says so.
    let knows = Memory {
        finished: Some(below.clone()),
        ..Memory::default()
    };
    assert_eq!(
        ask(&voters, C, &knows, &over(1, None)?)?,
        Err(Unsigned::Declined(Declined::Finished(Box::new(below))))
    );
    Ok(())
}

/// The highest vote shown is by version, then by list, then by round, and a
/// proposer is bound to it. A vote for a finished version binds nobody.
#[test]
fn a_proposal_follows_the_highest_vote_shown() -> Outcome {
    let voters = [A, B, C];
    let (x, y) = (motion("x")?, motion("y")?);
    let term = plain_term(5, A)?;
    let second = ListVersion::FIRST.next().ok_or("a second list")?;
    let voted = |motion: &Motion, record, list, number| LatestVote {
        record: RecordVersion(record),
        list,
        round: round(number, B),
        change: motion.hash(),
    };
    let first = ListVersion::FIRST;
    let shown = |votes: [LatestVote; 2]| {
        [(A, votes[0]), (B, votes[1])]
            .map(|(voter, vote)| term.promise(id(voter), Some(vote), MARK, &key(voter)))
            .to_vec()
    };
    // y is always the higher of the two.
    for votes in [
        [voted(&x, 1, first, 1), voted(&y, 1, first, 2)],
        [voted(&y, 1, first, 2), voted(&x, 1, first, 1)],
        [voted(&x, 1, first, 3), voted(&y, 1, second, 1)],
    ] {
        let promises = shown(votes);
        assert_eq!(
            ask(
                &voters,
                C,
                &Memory::default(),
                &forge(&term, 1, &x, promises.clone())?
            )?,
            refused(ProposalRefused::NotTheHighestVote)
        );
        assert!(
            ask(
                &voters,
                C,
                &Memory::default(),
                &forge(&term, 1, &y, promises)?
            )?
            .is_ok()
        );
    }
    let over = |record, below, promises| -> Outcome<Proposal> {
        Ok(Proposal {
            below,
            ..forge(&term, record, &x, promises)?
        })
    };
    let none = Memory::default();
    let ones = shown([voted(&y, 1, first, 2), voted(&y, 1, first, 2)]);
    let below = Some(finished(&y, 1, &[A, B]));
    assert!(ask(&voters, C, &none, &over(2, below, ones)?)?.is_ok());
    // A vote above the proposed version shows that the one below is stale.
    let above = shown([voted(&x, 2, first, 2), voted(&x, 1, first, 1)]);
    assert_eq!(
        ask(&voters, C, &none, &over(1, None, above)?)?,
        refused(ProposalRefused::NotTheHighestVote)
    );
    Ok(())
}

/// A proposer takes only promises that hold together, and proposes what they
/// oblige it to.
#[test]
fn a_proposer_checks_what_a_promise_shows() -> Outcome {
    let nodes = list(&[A, B, C])?;
    let a_key = key(A);
    let a = on(&nodes, A, &a_key);
    let term = plain_term(5, A)?;
    let (x, y) = (motion("x")?, motion("y")?);
    let latest = |record, motion: &Motion| LatestVote {
        record: RecordVersion(record),
        list: ListVersion::FIRST,
        round: round(2, B),
        change: motion.hash(),
    };
    let says = |voter: u8, latest, motion: Option<&Motion>, finished| Promised {
        promise: term.promise(id(voter), latest, MARK, &key(voter)),
        motion: motion.cloned(),
        finished,
    };
    let wish = (RecordVersion(1), y.clone());
    let attempt = || Attempt::new(term.clone(), Some(wish.clone()), NOW);
    let stray = Promised {
        promise: plain_term(4, A)?.promise(id(B), None, MARK, &key(B)),
        motion: None,
        finished: None,
    };
    let (ty, _) = Control::levels();
    let unread = Motion {
        subject: Subject::Entity("not the one record".into()),
        ty,
        ..x.clone()
    };
    let wrong = [
        stray,
        says(D, None, None, None),
        says(5, None, None, None),
        says(B, Some(latest(1, &x)), None, None),
        says(B, None, Some(&x), None),
        says(B, Some(latest(1, &x)), Some(&y), None),
        says(B, Some(latest(1, &unread)), Some(&unread), None),
        says(B, Some(latest(2, &x)), Some(&x), None),
        says(
            B,
            Some(latest(1, &motion_of("other", "x")?)),
            Some(&motion_of("other", "x")?),
            None,
        ),
        says(B, None, None, Some(finished(&x, 1, &[A]))),
        says(
            B,
            None,
            None,
            Some(finished(&motion_of("other", "x")?, 1, &[A, B])),
        ),
    ];
    for promised in wrong {
        let mut attempt = attempt();
        assert!(!attempt.promised(&a, promised.clone()), "{promised:?}");
        assert!(!attempt.is_ready(&a), "{promised:?}");
    }

    let chosen = |attempt: &Attempt, memory: &Memory| -> Outcome<_> {
        Ok(match attempt.choose(memory)? {
            Choice::Propose(version, motion, _) => Some((version.0, motion)),
            Choice::Nothing(_) | Choice::Unready(_) => None,
        })
    };
    let none = Memory::default();
    let mut obliged = attempt();
    assert!(obliged.promised(&a, says(B, Some(latest(1, &x)), Some(&x), None)));
    assert_eq!(chosen(&obliged, &none)?, Some((1, x.clone())));
    // Its own vote counts as well as the ones it was shown.
    let own = Memory {
        latest: Some((
            LatestVote {
                round: round(3, C),
                ..latest(1, &y)
            },
            y.clone(),
            NOW,
        )),
        ..Memory::default()
    };
    assert_eq!(chosen(&obliged, &own)?, Some((1, y.clone())));
    // Free, it proposes its wish, and only at the version it was made for.
    let mut free = attempt();
    assert!(free.promised(&a, says(B, None, None, None)));
    assert_eq!(chosen(&free, &none)?, Some((1, y)));
    let mut behind = attempt();
    assert!(behind.promised(&a, says(B, None, None, Some(finished(&x, 1, &[A, B])))));
    assert_eq!(chosen(&behind, &none)?, None);
    Ok(())
}

/// Votes make a finished record when a majority cast them for this proposal
/// in this round.
#[test]
fn a_proposer_counts_votes_for_its_own_proposal() -> Outcome {
    let nodes = list(&[A, B, C, D])?;
    let a_key = key(A);
    let a = on(&nodes, A, &a_key);
    let term = plain_term(1, A)?;
    let (x, y) = (motion("x")?, motion("y")?);
    let mut attempt = Attempt::new(term.clone(), Some((RecordVersion(1), x.clone())), NOW);
    let vote = |motion: &Motion, number, voter: u8| {
        motion
            .ballot(owner(), root(), RecordVersion(1), ListVersion::FIRST)
            .vote(&round(number, A), id(voter), MARK, &key(voter))
    };
    assert_eq!(attempt.voted(&a, vote(&x, 1, B)), None);
    for voter in [B, C] {
        assert!(!attempt.is_ready(&a));
        attempt.promised(
            &a,
            Promised {
                promise: term.promise(id(voter), None, MARK, &key(voter)),
                motion: None,
                finished: None,
            },
        );
    }
    assert!(attempt.is_ready(&a));
    attempt
        .propose(
            &a,
            &Memory::default(),
            (RecordVersion(1), x.clone(), None),
            NOW,
        )
        .map_err(|_| "A is free")?;
    let lent = Vote {
        voter: id(C),
        ..vote(&x, 1, B)
    };
    for stray in [
        vote(&y, 1, B),
        vote(&x, 2, B),
        lent,
        vote(&x, 1, 5),
        vote(&x, 1, B),
        vote(&x, 1, B),
        vote(&x, 1, A),
    ] {
        assert_eq!(attempt.voted(&a, stray), None);
    }
    let decided = attempt.voted(&a, vote(&x, 1, C)).ok_or("three of four")?;
    assert_eq!(a.verify(&term, &decided), Ok(()));
    assert_eq!(attempt.voted(&a, vote(&x, 1, D)), None);
    Ok(())
}

/// A change every node cannot read is not signed, and no level goes below
/// the version under it. Both are judged from the proposal alone.
#[test]
fn a_change_is_judged_by_itself_and_the_version_below() -> Outcome {
    let voters = [A, B, C];
    let up = levels(&[("package", 3)])?;
    let down = levels_at(2, &[("package", 2)])?;
    let term = term(up.record(root()), 2, A);
    let over = |motion: &Motion| -> Outcome<Proposal> {
        Ok(Proposal {
            below: Some(finished(&up, 1, &[A, B])),
            ..forge(&term, 2, motion, free(&term, &[A, B]))?
        })
    };
    let none = Memory::default();
    assert_eq!(
        ask(&voters, C, &none, &over(&down)?)?,
        refused(ProposalRefused::LowersALevel)
    );
    for allowed in [&[("package", 3)][..], &[("package", 4)], &[("other", 1)]] {
        let allowed = levels_at(2, allowed)?;
        assert!(ask(&voters, C, &none, &over(&allowed)?)?.is_ok());
    }
    // What was said for the version below is said for that one alone.
    for spent in [up.clone(), levels(&[("package", 4)])?] {
        assert!(matches!(
            ask(&voters, C, &none, &over(&spent)?)?,
            Err(Unsigned::Refused(ProposalRefused::NotReady(
                MajorityRefused::BadSignature(_)
            )))
        ));
    }

    // A sole voter asks nobody, so it is held to the same before it signs.
    let nodes = list(&[A])?;
    let a_key = key(A);
    let only_a = |motion: &Motion| Motion {
        ready: Vec::new(),
        ..motion.clone()
    };
    let (up, down) = (only_a(&up), only_a(&down));
    let knows = Memory {
        finished: Some(finished(&up, 1, &[A])),
        ..Memory::default()
    };
    let lower = (RecordVersion(2), down);
    assert_eq!(
        on(&nodes, A, &a_key)
            .decide_alone(&knows, &term, Some(&lower))
            .err(),
        Some(ProposalRefused::LowersALevel)
    );

    let end = |major| EntityRef {
        ty: TypeName::new("strict-rules", "Note", major),
        id: "end".into(),
    };
    let mixed = Motion {
        subject: Subject::Edge {
            from: end(1),
            to: end(2),
        },
        ..motion("x")?
    };
    let (reads, of_a) = Control::reads(&id(A));
    let of_a_node = Motion {
        ty: reads,
        subject: of_a,
        ..up
    };
    let (ty, _) = Control::levels();
    assert_eq!(&*ty.package, CONTROL);
    let elsewhere = Motion {
        ty,
        subject: Subject::Entity("elsewhere".into()),
        ..motion("x")?
    };
    for unsound in [mixed, of_a_node, elsewhere] {
        let term = super::rules::term(unsound.record(root()), 1, A);
        assert!(
            matches!(
                ask(
                    &voters,
                    C,
                    &none,
                    &forge(&term, 1, &unsound, free(&term, &[A, B]))?
                )?,
                Err(Unsigned::Refused(ProposalRefused::Unsound(_)))
            ),
            "{unsound:?}"
        );
    }
    Ok(())
}

/// A level carries what a majority of the voters reads. A voter asks for that
/// and for nothing about its own build. The version is the same with other
/// statements, since they stand outside its hash.
#[test]
fn a_voter_signs_a_level_that_a_majority_reads() -> Outcome {
    let voters = [A, B, C];
    let raises = [("package", 3)];
    let term = term(bare_level(&raises)?.record(root()), 1, A);
    let with = |mut ready: Vec<SignedReads>| -> Outcome<Proposal> {
        ready.sort_by_key(|stated| stated.voter);
        let level = Motion {
            ready,
            ..bare_level(&raises)?
        };
        forge(&term, 1, &level, free(&term, &[A, B]))
    };
    let of_another = SignedReads {
        voter: id(B),
        ..reads(A, &raises)?
    };
    let minority = |signed| MajorityRefused::Minority { signed, voters: 3 };
    for (ready, why) in [
        (vec![], minority(0)),
        (vec![reads(A, &raises)?], minority(1)),
        (
            vec![reads(A, &raises)?, reads(B, &[("package", 2)])?],
            MajorityRefused::DoesNotRead(id(B)),
        ),
        (
            vec![reads(A, &raises)?, reads(B, &[("other", 3)])?],
            MajorityRefused::DoesNotRead(id(B)),
        ),
        (
            vec![reads(A, &raises)?, of_another],
            MajorityRefused::BadSignature(id(B)),
        ),
        (
            vec![reads(A, &raises)?, reads(5, &raises)?],
            MajorityRefused::NotAVoter(id(5)),
        ),
    ] {
        assert_eq!(
            ask(&voters, C, &Memory::default(), &with(ready)?)?,
            refused(ProposalRefused::NotReady(why))
        );
    }
    let of_a_b = with(vec![reads(A, &raises)?, reads(B, &raises)?])?;
    let kept = ask(&voters, C, &Memory::default(), &of_a_b)?.map_err(|_| "a majority reads it")?;
    // The same change with what others read is the same change.
    let of_b_c = with(vec![reads(B, &[("package", 9)])?, reads(C, &raises)?])?;
    assert_eq!(of_a_b.motion.hash(), of_b_c.motion.hash());
    assert!(ask(&voters, C, &kept, &of_b_c)?.is_ok());
    Ok(())
}

/// A proposer that is free waits for the statements. One that is obliged to a
/// level proposes it with those it was shown, and a promise that shows it
/// without them is no promise.
#[test]
fn a_proposer_needs_the_statements_of_a_level() -> Outcome {
    let nodes = list(&[A, B, C])?;
    let a_key = key(A);
    let a = on(&nodes, A, &a_key);
    let raises = [("package", 3)];
    let (bare, whole) = (bare_level(&raises)?, levels(&raises)?);
    let term = term(bare.record(root()), 5, A);
    let none = Memory::default();
    let shows = |motion: Option<&Motion>| {
        let latest = motion.map(|motion| LatestVote {
            record: RecordVersion(1),
            list: ListVersion::FIRST,
            round: round(2, B),
            change: motion.hash(),
        });
        Promised {
            promise: term.promise(id(B), latest, MARK, &key(B)),
            motion: motion.cloned(),
            finished: None,
        }
    };
    let wish = Some((RecordVersion(1), bare.clone()));
    let mut free = Attempt::new(term.clone(), wish.clone(), NOW);
    assert!(free.promised(&a, shows(None)));
    assert!(matches!(free.choose(&none)?, Choice::Unready(None)));
    for (stated, makes_it) in [
        (reads(A, &raises)?, false),
        (reads(A, &raises)?, false),
        (reads(B, &[("package", 2)])?, false),
        (reads(5, &raises)?, false),
        (reads_for(2, B, &raises)?, false),
        (
            SignedReads {
                voter: id(C),
                ..reads(B, &raises)?
            },
            false,
        ),
        (reads(B, &raises)?, true),
        (reads(C, &raises)?, false),
    ] {
        assert_eq!(free.stated(&a, stated), makes_it);
    }
    let Choice::Propose(_, motion, _) = free.choose(&none)? else {
        return Err("a majority reads it".into());
    };
    assert_eq!(motion, whole);

    for stripped in [
        &bare,
        &Motion {
            ready: vec![reads(A, &raises)?],
            ..bare.clone()
        },
    ] {
        let mut attempt = Attempt::new(term.clone(), wish.clone(), NOW);
        assert!(!attempt.promised(&a, shows(Some(stripped))));
        assert!(!attempt.is_ready(&a));
    }
    let mut obliged = Attempt::new(term.clone(), None, NOW);
    assert!(obliged.promised(&a, shows(Some(&whole))));
    let Choice::Propose(_, motion, _) = obliged.choose(&none)? else {
        return Err("it is obliged".into());
    };
    assert_eq!(motion, whole);
    assert!(
        obliged
            .propose(&a, &at(4, C), (RecordVersion(1), motion, None), NOW)
            .is_ok()
    );
    // Alone it is held to the same.
    let nodes = list(&[A])?;
    let alone = on(&nodes, A, &a_key);
    let wish = (RecordVersion(1), bare);
    assert!(matches!(
        alone.decide_alone(&none, &term, Some(&wish))?,
        Choice::Unready(None)
    ));
    Ok(())
}

/// How long a version has been waiting is counted from the first vote for it,
/// in whatever round.
#[test]
fn a_version_waits_since_its_first_vote() -> Outcome {
    let nodes = list(&[A, B, C])?;
    let b_key = key(B);
    let b = on(&nodes, B, &b_key);
    let x = motion("x")?;
    let mut memory = Memory::default();
    for (number, now) in [(1, 10), (2, 20)] {
        let term = plain_term(number, A)?;
        let proposal = forge(&term, 1, &x, free(&term, &[A, C]))?;
        memory = b
            .vote(&memory, &proposal, WallTime(now))
            .map_err(|_| "B signs")?
            .0;
        assert_eq!(
            memory.latest.as_ref().map(|(.., since)| *since),
            Some(WallTime(10))
        );
    }
    let term = plain_term(3, A)?;
    let next = Proposal {
        below: Some(finished(&x, 1, &[A, B])),
        ..forge(&term, 2, &x, free(&term, &[A, C]))?
    };
    let (memory, _) = b
        .vote(&memory, &next, WallTime(30))
        .map_err(|_| "B signs")?;
    assert_eq!(memory.latest.map(|(.., since)| since), Some(WallTime(30)));
    Ok(())
}
