//! One test for each rule of a voter and of a proposer. Each fails when its
//! rule is broken. The numbers are the sentences of
//! `model/federation/SEQUENCE.md`.
//!
//! Some follow a trace that decided a place two ways under an earlier wording
//! of the rules. Voters are named A to E, and decisions x, y and z.

#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::error::Error;

use myko_entry::{
    Acceptance, Act, Backing, Beside, CONTROL, ChainHead, ChainId, Control, Cut, Edit, EntryId,
    FieldEdit, FieldEdits, Following, KeyRemoval, Keypair, Leaf, ListChange, ListRefused, Majors,
    Mark, Member, NodeList, Payload, PrincipalId, ReceiptStatement, RecordChange, RecordId,
    RecordVersion, RemovalRefused, Roles, Root, Salt, Seen, Sequence, SignedReads, Signs, StartId,
    StatedReceipts, Subject, ThingId, TypeName,
};

use super::*;

type Outcome<T = ()> = Result<T, Box<dyn Error>>;

const A: u8 = 1;
const B: u8 = 2;
const C: u8 = 3;
const D: u8 = 4;
const E: u8 = 5;
const NOW: WallTime = WallTime(10);
const HERE: Admission = Admission {
    since: WallTime(1),
    id: [1; 16],
};
const PUT_BACK: Admission = Admission {
    since: WallTime(2),
    id: [2; 16],
};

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

fn founding() -> DecisionId {
    DecisionId::founding(&owner())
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
        admission: HERE,
    };
    let mut members: Vec<_> = voters
        .iter()
        .map(|voter| member(*voter, Signs::Votes))
        .collect();
    members.push(member(E, Signs::Receipts));
    Ok(NodeList::new(members)?)
}

/// A voter that holds the founding with these voters, and nothing else.
fn fresh(voters: &[u8]) -> Outcome<Voter> {
    Ok(Voter::new(Line::founded(owner(), list(voters)?)))
}

fn seat(voter: &Voter, node: u8) -> Seat<'_, Keypair> {
    Seat {
        voter,
        node: id(node),
        key: Box::leak(Box::new(key(node))),
        admission: HERE,
        marks: Box::leak(Box::new(Marks::new(MARK.start, None))),
        chains: &NoEntries,
    }
}

/// A voter that holds no entry.
struct NoEntries;

impl myko_entry::Chains for NoEntries {
    fn leads_to(&self, _: &ChainHead, _: &ChainHead) -> Option<bool> {
        None
    }

    fn holds(&self, _: &ChainHead) -> bool {
        false
    }
}

fn motion(subject: &str, value: &str) -> Outcome<myko_entry::Motion> {
    let edits = FieldEdits::new(vec![FieldEdit {
        field: "holder".into(),
        value: Some(Payload::new(value.as_bytes().to_vec())),
        seen: Seen::default(),
    }])
    .ok_or("one field")?;
    Ok(myko_entry::Motion {
        ty: TypeName::new("strict-rules", "Note", 1),
        subject: Subject::Entity(subject.into()),
        edit: Edit::Fields(edits),
        ready: Vec::new(),
    })
}

fn majors(all: &[(&str, u32)]) -> Outcome<Majors> {
    let majors = all
        .iter()
        .map(|(package, major)| ((*package).into(), *major))
        .collect();
    Ok(Majors::new(majors).ok_or("a package")?)
}

/// What a voter says it reads, for the change of the level after `last`.
fn reads(last: DecisionId, voter: u8, all: &[(&str, u32)]) -> Outcome<SignedReads> {
    let following = Following {
        owner: owner(),
        root: root(),
        last,
    };
    Ok(SignedReads::sign(&following, id(voter), majors(all)?, MARK, &key(voter)).sealed())
}

fn level(raises: &[(&str, u32)], mut ready: Vec<SignedReads>) -> Outcome<myko_entry::Motion> {
    let (ty, subject) = Control::levels();
    ready.sort_by_key(|stated| stated.voter);
    Ok(myko_entry::Motion {
        ty,
        subject,
        edit: majors(raises)?.edit().ok_or("a package")?,
        ready,
    })
}

fn record(motion: &myko_entry::Motion) -> RecordId {
    motion.record(root())
}

/// A decision above `line` that holds `acts`, each on top of what is there.
fn above(line: &Line, acts: Vec<(Root, Act)>) -> Outcome<Decision> {
    let leaves = acts
        .into_iter()
        .map(|(root, act)| Leaf {
            root,
            last_in_root: line.last_in(&root),
            act,
        })
        .collect();
    Ok(
        Decision::new(owner(), line.list().0, line.newest(), Salt([3; 32]), leaves)
            .ok_or("a decision")?,
    )
}

fn change(line: &Line, motion: myko_entry::Motion) -> Outcome<(Root, Act)> {
    let last = line.last_of(&record(&motion));
    let change = RecordChange {
        last: last.decision,
        version: last.version.next().ok_or("a version")?,
        motion,
    };
    Ok((root(), Act::Change(Box::new(change))))
}

/// A decision above `line` that sets the one record to `value`.
fn sets(line: &Line, value: &str) -> Outcome<Decision> {
    above(line, vec![change(line, motion("resource", value)?)?])
}

fn round(number: u64, proposer: u8) -> Round {
    Round {
        number,
        proposer: id(proposer),
    }
}

fn term(number: u64, proposer: u8) -> Term {
    Term {
        owner: owner(),
        list: founding(),
        round: round(number, proposer),
    }
}

fn vote(term: &Term, decision: &Decision, voter: u8) -> Vote {
    term.ballot(decision.id())
        .vote(id(voter), MARK, &key(voter))
}

/// The proposal of `term` for `decision`, as a node that checks nothing makes
/// it.
fn forge(term: &Term, decision: &Decision, promises: Vec<Promise>) -> Outcome<Proposal> {
    let proposer = [A, B, C, D]
        .into_iter()
        .find(|voter| id(*voter) == term.round.proposer)
        .ok_or("a known proposer")?;
    Ok(Proposal {
        term: *term,
        decision: decision.clone(),
        promises,
        vote: vote(term, decision, proposer),
    })
}

fn promise(term: &Term, voter: u8, finished: DecisionId, kept: Option<Kept>) -> Promise {
    term.promise(id(voter), finished, kept, MARK, &key(voter))
}

fn free(term: &Term, voters: &[u8]) -> Vec<Promise> {
    let promises = voters.iter();
    promises
        .map(|voter| promise(term, *voter, founding(), None))
        .collect()
}

fn finished(line: &Line, decision: &Decision, signers: &[u8]) -> Finished {
    let term = Term {
        list: line.list().0,
        ..term(1, signers[0])
    };
    let votes = signers.iter().map(|by| vote(&term, decision, *by));
    Finished {
        decision: decision.clone(),
        proof: Proof::new(term.round, votes.collect()),
    }
}

/// Has `node` vote with what `voter` keeps, and keeps what it has to.
fn votes(voter: &mut Voter, node: u8, proposal: &Proposal) -> Result<(), Unsigned> {
    let (round, kept, vote) = seat(voter, node).vote(proposal, NOW)?;
    let ballot = proposal.term.ballot(proposal.decision.id());
    assert!(ballot.is_voted(&vote, &key(node).public()));
    voter.round = Some(round);
    voter.vote = Some(kept);
    Ok(())
}

/// Has `node` promise `term`, and keeps the round.
fn promises(voter: &mut Voter, node: u8, term: &Term) -> Result<Promise, Option<Round>> {
    let (round, promise) = seat(voter, node).promise(term)?;
    voter.round = Some(round);
    Ok(promise)
}

fn refused(why: ProposalRefused) -> Result<(), Unsigned> {
    Err(Unsigned::Refused(why))
}

fn own(number: u64, proposer: u8) -> OwnRound {
    OwnRound {
        list: founding(),
        round: round(number, proposer),
    }
}

fn kept(number: u64, proposer: u8, decision: &Decision) -> Kept {
    Kept {
        round: round(number, proposer),
        decision: decision.id(),
    }
}

/// Sentence 4. A voter takes the next number after its own, or its own number
/// of a later proposer, and nothing else. A vote needs no promise by this voter
/// and is under no such bound.
#[test]
fn a_voter_goes_up_by_one_number_at_most() -> Outcome {
    let mut a = fresh(&[A, B, C])?;
    let (low, high) = if id(B) < id(C) { (B, C) } else { (C, B) };
    for number in [0, 2, 3, u64::MAX] {
        assert_eq!(seat(&a, A).take_round(round(number, B)), Err(None));
        assert_eq!(promises(&mut a, A, &term(number, B)), Err(None));
    }
    assert_eq!(seat(&a, A).take_round(round(1, high)), Ok(own(1, high)));
    a.round = Some(own(4, low));
    for (number, proposer) in [
        (6, low),
        (6, high),
        (u64::MAX, high),
        (4, low),
        (3, high),
        (0, high),
    ] {
        let refused = promises(&mut a, A, &term(number, proposer));
        assert_eq!(refused, Err(Some(round(4, low))));
    }
    for (number, proposer) in [(4, high), (5, low), (5, high)] {
        let taken = seat(&a, A).take_round(round(number, proposer));
        assert_eq!(taken, Ok(own(number, proposer)));
    }
    let far = term(9, B);
    let proposal = forge(&far, &sets(&a.line, "x")?, free(&far, &[B, C]))?;
    assert_eq!(votes(&mut a, A, &proposal), Ok(()));
    assert_eq!(a.own_round(), Some(far.round));
    Ok(())
}

/// Sentence 8. AB promise round 1 for x. AC promise round 2 for z. B signs z
/// in round 2. It must not sign x in round 1 after that, and the vote it shows
/// is the one for z.
#[test]
fn signing_in_a_round_promises_it() -> Outcome {
    let mut b = fresh(&[A, B, C])?;
    let (x, z) = (sets(&b.line, "x")?, sets(&b.line, "z")?);
    let (one, two) = (term(1, A), term(2, C));
    assert!(promises(&mut b, B, &one).is_ok());
    assert_eq!(
        votes(&mut b, B, &forge(&two, &z, free(&two, &[A, C]))?),
        Ok(())
    );
    assert_eq!(b.round, Some(own(2, C)));
    assert_eq!(
        votes(&mut b, B, &forge(&one, &x, free(&one, &[A, B]))?),
        Err(Unsigned::Outranked(two.round))
    );
    let shown = promises(&mut b, B, &term(3, B)).map_err(|_| "a higher round")?;
    assert_eq!(shown.finished, founding());
    assert_eq!(shown.kept, Some(kept(2, C, &z)));
    assert_eq!(b.kept().map(|kept| &kept.decision), Some(&z));
    Ok(())
}

/// Sentence 8. One proposer sends x to B and y to C in one round. Neither signs
/// the other one in that round afterward. In a higher round it may.
#[test]
fn a_voter_signs_one_decision_in_a_round() -> Outcome {
    let line = fresh(&[A, B, C])?.line;
    let (x, y) = (sets(&line, "x")?, sets(&line, "y")?);
    let (one, two) = (term(1, A), term(2, A));
    let to_b = forge(&one, &x, free(&one, &[A, B, C]))?;
    let to_c = forge(&one, &y, free(&one, &[A, B, C]))?;
    for (node, first, second) in [(B, &to_b, &to_c), (C, &to_c, &to_b)] {
        let mut voter = fresh(&[A, B, C])?;
        assert_eq!(votes(&mut voter, node, first), Ok(()));
        assert_eq!(
            votes(&mut voter, node, second),
            refused(ProposalRefused::SecondInRound)
        );
        // The same proposal again gets the same answer, and keeps the same.
        let before = (voter.round, voter.vote.clone());
        assert_eq!(votes(&mut voter, node, first), Ok(()));
        assert_eq!((voter.round, voter.vote.clone()), before);
        let later = forge(&two, &second.decision, free(&two, &[A, B, C]))?;
        assert_eq!(votes(&mut voter, node, &later), Ok(()));
    }
    Ok(())
}

/// Sentence 8. A holds a majority for round 1 and then promises round 2 to C.
/// It signs nothing in round 1 any more, its own proposal included.
#[test]
fn a_proposer_obeys_its_own_promise() -> Outcome {
    let mut a = fresh(&[A, B, C])?;
    let (one, two) = (term(1, A), term(2, C));
    let of_a = promises(&mut a, A, &one).map_err(|_| "A is free")?;
    let mut attempt = Attempt::new(one, &of_a, None, NOW);
    assert!(!attempt.may_propose(&a));
    assert!(attempt.promised(&a.line, &promise(&one, B, founding(), None), None));
    assert!(attempt.may_propose(&a));
    let x = sets(&a.line, "x")?;
    let free_round = a.round;
    assert!(promises(&mut a, A, &two).is_ok());
    assert!(!attempt.may_propose(&a) && !attempt.is_live(&a));
    let outranked = attempt.propose(&seat(&a, A), x.clone(), NOW).err();
    assert_eq!(outranked, Some(Unsigned::Outranked(two.round)));
    assert!(attempt.proposal().is_none());

    // Nor does it sign a second decision in a round it signed in.
    a.round = free_round;
    let (vote, _) = attempt
        .propose(&seat(&a, A), x, NOW)
        .map_err(|_| "A is free")?;
    a.vote = Some(vote);
    let second = attempt.propose(&seat(&a, A), sets(&a.line, "y")?, NOW);
    assert_eq!(
        second.err(),
        Some(Unsigned::Refused(ProposalRefused::SecondInRound))
    );
    Ok(())
}

/// Sentences 2 and 4. The founding's list decides one change of the list. Each
/// round and each vote under it says nothing under the next one. A vote for the
/// next place is under the new list, whoever promised under the old one.
#[test]
fn a_round_belongs_to_one_list() -> Outcome {
    let mut a = fresh(&[A, B, C])?;
    a.round = Some(own(9, C));
    let nodes = list(&[A, B, D])?;
    let moves = Act::List(Box::new(ListChange::new(nodes, Vec::new(), Vec::new())));
    let new = above(&a.line, vec![(Root::Principal(owner()), moves)])?;
    a.vote = Some(KeptVote {
        round: round(9, C),
        decision: new.clone(),
        since: NOW,
    });
    assert!(a.kept().is_some());
    a.line.add(&new);
    assert_eq!((a.own_round(), a.kept().is_none()), (None, true));
    assert_eq!(a.line.list().0, new.id());
    let later = Term {
        list: new.id(),
        ..term(1, D)
    };
    let of_a = promises(&mut a, A, &later).map_err(|_| "numbers start again")?;
    assert_eq!((of_a.finished, of_a.kept), (new.id(), None));

    let x = sets(&a.line, "x")?;
    let shown = [A, D].map(|voter| promise(&later, voter, new.id(), None));
    let good = forge(&later, &x, shown.to_vec())?;
    let old_term = Proposal {
        term: term(1, D),
        ..good.clone()
    };
    assert_eq!(
        votes(&mut a, A, &old_term),
        refused(ProposalRefused::OtherList)
    );
    // C is off the list, and D came onto it.
    let by_c = [A, C].map(|voter| promise(&later, voter, new.id(), None));
    assert!(matches!(
        votes(&mut a, A, &forge(&later, &x, by_c.to_vec())?),
        Err(Unsigned::Refused(ProposalRefused::NoPromises(
            MajorityRefused::NotAVoter(_)
        )))
    ));
    let under_the_old = Proposal {
        promises: free(&term(1, D), &[A, B]),
        ..good.clone()
    };
    assert!(matches!(
        votes(&mut a, A, &under_the_old),
        Err(Unsigned::Refused(ProposalRefused::NoPromises(
            MajorityRefused::BadSignature(_)
        )))
    ));
    assert_eq!(votes(&mut a, A, &good), Ok(()));
    Ok(())
}

/// Sentence 20. A voter whose disk was put back has another admission than the
/// one that the list names. It votes for nothing and promises nothing as one of
/// that list, and a list that names the new one lets it.
#[test]
fn a_voter_counts_under_the_admission_that_the_list_names() -> Outcome {
    let voter = fresh(&[A, B, C])?;
    let as_it_is = seat(&voter, A);
    let put_back = Seat {
        admission: PUT_BACK,
        ..seat(&voter, A)
    };
    assert!(as_it_is.votes() && !put_back.votes());
    let one = term(1, B);
    let proposal = forge(&one, &sets(&voter.line, "x")?, free(&one, &[B, C]))?;
    assert_eq!(as_it_is.check(&proposal), Ok(()));
    assert_eq!(put_back.check(&proposal), Err(Unsigned::MayNot));
    // One that is only a receipt signer never votes, nor does one with a key
    // that is not the listed one.
    assert!(!seat(&voter, E).votes());
    let other = key(D);
    let with_another_key = Seat {
        key: &other,
        ..seat(&voter, A)
    };
    assert!(!with_another_key.votes());
    Ok(())
}

/// Sentence 8. A voter checks every part of a proposal, and says which one is
/// wrong.
#[test]
fn a_voter_refuses_a_proposal_that_breaks_a_rule() -> Outcome {
    let mut c = fresh(&[A, B, C])?;
    let (x, y) = (sets(&c.line, "x")?, sets(&c.line, "y")?);
    let one = term(1, A);
    let good = forge(&one, &x, free(&one, &[A, B]))?;
    let not_the_proposers = [
        Proposal {
            vote: vote(&one, &y, A),
            ..good.clone()
        },
        Proposal {
            vote: vote(&one, &x, B),
            ..good.clone()
        },
        // D is no voter of the list.
        forge(&term(1, D), &x, free(&term(1, D), &[A, B]))?,
        // The proposer promised nothing itself.
        Proposal {
            promises: free(&one, &[B, C]),
            ..good.clone()
        },
    ];
    for wrong in &not_the_proposers {
        assert_eq!(
            votes(&mut c, C, wrong),
            refused(ProposalRefused::NotTheProposers)
        );
    }
    let minority = MajorityRefused::Minority {
        signed: 1,
        voters: 3,
    };
    for (promises, why) in [
        (free(&one, &[A]), minority),
        (free(&one, &[A, A]), MajorityRefused::VotedTwice(id(A))),
        (
            free(&term(1, B), &[A, B]),
            MajorityRefused::BadSignature(id(A)),
        ),
        (free(&one, &[A, E]), MajorityRefused::NotAVoter(id(E))),
    ] {
        let wrong = Proposal {
            promises,
            ..good.clone()
        };
        assert_eq!(
            votes(&mut c, C, &wrong),
            refused(ProposalRefused::NoPromises(why))
        );
    }
    let newer = Proposal {
        promises: vec![
            promise(&one, A, founding(), None),
            promise(&one, B, y.id(), None),
        ],
        ..good.clone()
    };
    assert_eq!(
        votes(&mut c, C, &newer),
        refused(ProposalRefused::ShowsANewer(y.id()))
    );
    assert_eq!(votes(&mut c, C, &good), Ok(()));
    Ok(())
}

/// Sentence 3. A vote is for one place, right above the newest decision that
/// the voter holds.
#[test]
fn a_voter_votes_only_above_its_newest_decision() -> Outcome {
    let mut c = fresh(&[A, B, C])?;
    let one = term(1, A);
    let x = sets(&c.line, "x")?;
    let at_first = forge(&one, &x, free(&one, &[A, B]))?;
    let mut further = fresh(&[A, B, C])?;
    further.line.add(&x);
    let y = sets(&further.line, "y")?;
    let shown = [A, B].map(|voter| promise(&one, voter, x.id(), None));
    let at_second = forge(&one, &y, shown.to_vec())?;
    assert_eq!(votes(&mut c, C, &at_second), Err(Unsigned::IsBehind));
    c.line.add(&x);
    assert_eq!(votes(&mut c, C, &at_first), Err(Unsigned::IsPast));
    assert_eq!(votes(&mut c, C, &at_second), Ok(()));
    Ok(())
}

/// Sentence 7. The highest vote shown for the place is by round, and it binds.
/// A vote for a place that is finished binds nobody.
#[test]
fn a_proposal_follows_the_highest_vote_shown() -> Outcome {
    let line = fresh(&[A, B, C])?.line;
    let (x, y) = (sets(&line, "x")?, sets(&line, "y")?);
    let five = term(5, A);
    let (low, high) = if id(B) < id(C) { (B, C) } else { (C, B) };
    // y is always the higher of the two.
    for shown in [
        [kept(1, B, &x), kept(2, B, &y)],
        [kept(2, B, &y), kept(1, B, &x)],
        [kept(3, low, &x), kept(3, high, &y)],
    ] {
        let promises = vec![
            promise(&five, A, founding(), Some(shown[0])),
            promise(&five, B, founding(), Some(shown[1])),
        ];
        let mut c = fresh(&[A, B, C])?;
        assert_eq!(
            votes(&mut c, C, &forge(&five, &x, promises.clone())?),
            refused(ProposalRefused::NotTheHighestVote)
        );
        assert_eq!(votes(&mut c, C, &forge(&five, &y, promises)?), Ok(()));
    }
    let mut c = fresh(&[A, B, C])?;
    c.line.add(&x);
    let z = sets(&c.line, "z")?;
    let promises = vec![
        promise(&five, A, x.id(), None),
        // B does not know that x is finished, and shows its vote for y.
        promise(&five, B, founding(), Some(kept(4, B, &y))),
    ];
    assert_eq!(votes(&mut c, C, &forge(&five, &z, promises)?), Ok(()));
    Ok(())
}

/// Sentences 6 and 7. A proposer takes only promises that hold together, and
/// proposes what they oblige it to.
#[test]
fn a_proposer_checks_what_a_promise_shows() -> Outcome {
    let mut a = fresh(&[A, B, C])?;
    a.round = Some(own(5, A));
    let five = term(5, A);
    let (x, y) = (sets(&a.line, "x")?, sets(&a.line, "y")?);
    let mut later = fresh(&[A, B, C])?;
    later.line.add(&x);
    let above_x = sets(&later.line, "z")?;
    let attempt = |shown: Option<&Decision>| {
        let of_a = promise(
            &five,
            A,
            founding(),
            shown.map(|decision| kept(3, C, decision)),
        );
        Attempt::new(five, &of_a, shown.cloned(), NOW)
    };
    let shows = |vote: Option<&Decision>| {
        promise(
            &five,
            B,
            founding(),
            vote.map(|decision| kept(2, B, decision)),
        )
    };
    let wrong = [
        (promise(&term(4, A), B, founding(), None), None),
        (promise(&five, D, founding(), None), None),
        (promise(&five, E, founding(), None), None),
        (shows(Some(&x)), None),
        (shows(None), Some(&x)),
        (shows(Some(&x)), Some(&y)),
        (shows(Some(&above_x)), Some(&above_x)),
    ];
    for (promise, decision) in wrong {
        let mut attempt = attempt(None);
        assert!(!attempt.promised(&a.line, &promise, decision.cloned()));
        assert!(!attempt.may_propose(&a), "{promise:?}");
    }
    let chosen = |attempt: &Attempt| match attempt.choose(&a.line) {
        Choice::Bound(decision) => Some(decision),
        Choice::Free => None,
    };
    let mut bound = attempt(None);
    assert!(bound.promised(&a.line, &shows(Some(&x)), Some(x.clone())));
    assert_eq!(chosen(&bound), Some(x.clone()));
    // Its own vote counts as well as the ones it was shown.
    let mut by_its_own = attempt(Some(&y));
    assert!(by_its_own.promised(&a.line, &shows(Some(&x)), Some(x.clone())));
    assert_eq!(chosen(&by_its_own), Some(y));
    let mut free = attempt(None);
    assert!(free.promised(&a.line, &shows(None), None));
    assert_eq!(chosen(&free), None);
    // One that shows a decision which the proposer lacks counts once it is held.
    let mut behind = attempt(None);
    let newer = promise(&five, B, x.id(), None);
    assert!(behind.promised(&a.line, &newer, None));
    assert!(!behind.may_propose(&a));
    a.line.add(&x);
    assert!(behind.may_propose(&a));
    Ok(())
}

/// Sentence 9. A majority of the votes for this proposal in this round finishes
/// it.
#[test]
fn a_proposer_counts_votes_for_its_own_proposal() -> Outcome {
    let mut a = fresh(&[A, B, C, D])?;
    let one = term(1, A);
    let of_a = promises(&mut a, A, &one).map_err(|_| "A is free")?;
    let mut attempt = Attempt::new(one, &of_a, None, NOW);
    let x = sets(&a.line, "x")?;
    assert_eq!(attempt.voted(&a.line, vote(&one, &x, B)), None);
    for voter in [B, C] {
        assert!(attempt.promised(&a.line, &promise(&one, voter, founding(), None), None));
    }
    attempt
        .propose(&seat(&a, A), x.clone(), NOW)
        .map_err(|_| "A is free")?;
    for wrong in [
        vote(&one, &sets(&a.line, "y")?, B),
        vote(&term(2, A), &x, B),
        vote(&one, &x, E),
        vote(&one, &x, A),
        vote(&one, &x, B),
        vote(&one, &x, B),
    ] {
        assert_eq!(attempt.voted(&a.line, wrong), None);
    }
    // One more vote makes the majority, and its signature has to match.
    let of_c = vote(&one, &x, C);
    for wrong in [
        vote(&one, &sets(&a.line, "y")?, C),
        vote(&term(2, A), &x, C),
        Vote {
            signature: vote(&one, &x, D).signature,
            ..of_c
        },
    ] {
        assert_eq!(attempt.voted(&a.line, wrong), None);
    }
    let done = attempt.voted(&a.line, of_c).ok_or("three")?;
    assert_eq!(done.decision, x);
    assert_eq!(done.verify(founding(), a.line.list().1), Ok(()));
    Ok(())
}

/// Sentence 9. A line takes a decision whose votes hold, above its newest one,
/// and no other.
#[test]
fn a_line_takes_what_a_majority_of_its_list_finished() -> Outcome {
    let mut line = fresh(&[A, B, C])?.line;
    let (x, y) = (sets(&line, "x")?, sets(&line, "y")?);
    let taken = |line: &mut Line, finished: Finished| line.take(&finished);
    let by_one = finished(&line, &x, &[A]);
    let mixed = Finished {
        proof: finished(&line, &y, &[A, B]).proof,
        decision: x.clone(),
    };
    for wrong in [by_one, mixed] {
        assert!(matches!(
            taken(&mut line, wrong),
            Err(crate::line::NotTaken::Unproved(_))
        ));
    }
    let good = finished(&line, &x, &[A, B]);
    assert_eq!(taken(&mut line, good.clone()), Ok(1));
    assert_eq!(taken(&mut line, good), Err(crate::line::NotTaken::Held));
    let rival = finished(&line, &y, &[B, C]);
    assert_eq!(
        taken(&mut line, rival),
        Err(crate::line::NotTaken::OtherLine)
    );
    let mut further = fresh(&[A, B, C])?.line;
    further.add(&y);
    let above_y = finished(&further, &sets(&further, "z")?, &[A, B]);
    assert_eq!(
        taken(&mut line, above_y),
        Err(crate::line::NotTaken::AboveUnknown)
    );
    Ok(())
}

/// Sentence 10. A change names the last change of its record and the last
/// decision of its root, by their names. What it writes is not judged.
/// A root that is left out would be bound by nothing that its receipts named.
/// What they name binds the voters of the new list as their own receipts do.
#[test]
fn a_change_of_the_list_has_a_part_for_each_root() -> Outcome {
    let mut line = fresh(&[A, B, C])?.line;
    line.add(&sets(&line, "x")?);
    let own = Root::Principal(owner());
    let nodes = list(&[A, B])?;
    let gone = key(D).public();
    let head = ChainHead {
        chain: ChainId::of(&gone, &root()),
        number: Sequence::FIRST,
        entry: EntryId::parse(&format!("entry-blake3:{}", "c3".repeat(32)))?,
    };
    let empty = |root: &Root| StatedReceipts::new(Salt([6; 32]), *root, None, Vec::new());
    let states = |below: DecisionId, voter: u8, parts: &[StatedReceipts]| {
        ReceiptStatement::sign(owner(), below, id(voter), parts, MARK, &key(voter))
    };
    let changes = |roots: &[Root]| -> Outcome<_> {
        let part = |of: &Root| {
            let heads = if *of == root() {
                vec![head]
            } else {
                Vec::new()
            };
            StatedReceipts::new(Salt([6; 32]), *of, None, heads)
        };
        let parts: Vec<_> = roots.iter().map(part).collect();
        let accept = |voter: &u8| -> Outcome<_> {
            let member = nodes.member(&id(*voter)).ok_or("a member")?;
            let by = &key(*voter);
            Ok(Acceptance::sign(
                owner(),
                founding(),
                &nodes,
                member,
                MARK,
                by,
            ))
        };
        let state = |voter: &u8| states(line.newest(), *voter, &parts);
        let change = ListChange::new(
            nodes.clone(),
            [A, B].iter().map(accept).collect::<Outcome<_>>()?,
            [A, B].iter().map(state).collect(),
        );
        let mut acts = vec![(own, Act::List(Box::new(change)))];
        for part in &parts {
            let both = [A, B].map(|voter| (id(voter), part.clone()));
            acts.push((part.root, Act::Beside(Beside::new(both.to_vec()))));
        }
        above(&line, acts)
    };
    let whole = changes(&[own, root()])?;
    assert_eq!(line.admits(&whole, &NoEntries), Ok(()));
    assert_eq!(
        line.admits(&changes(&[own])?, &NoEntries),
        Err(DecisionRefused::List(ListRefused::RootLeftOut))
    );

    let mut after = fresh(&[A, B, C])?.line;
    after.add(&sets(&after, "x")?);
    let removes = |line: &Line, roots: &[Root]| -> Outcome<_> {
        let parts: Vec<_> = roots.iter().map(empty).collect();
        let acts = parts.iter().map(|part| {
            let both = [A, B].map(|voter| (states(line.newest(), voter, &parts), part.clone()));
            let removal = KeyRemoval::new(gone, Cut::KeepsFinished, Vec::new(), both.to_vec());
            (part.root, Act::Removal(Box::new(removal)))
        });
        Ok(line.admits(&above(line, acts.collect())?, &NoEntries))
    };
    assert_eq!(removes(&after, &[own, root()])?, Ok(()));
    // It holds for the owner, so the owner's own root has a part of it.
    assert_eq!(
        removes(&after, &[root()])?,
        Err(DecisionRefused::Removal(RemovalRefused::OwnRootLeftOut))
    );
    after.add(&whole);
    assert_eq!(
        removes(&after, &[own, root()])?,
        Err(DecisionRefused::Removal(RemovalRefused::CutsFinished(head)))
    );
    Ok(())
}

#[test]
fn a_change_goes_on_top_of_the_last_one() -> Outcome {
    let mut line = fresh(&[A, B, C])?.line;
    let stale = sets(&line, "stale")?.leaves()[0].clone();
    let x = sets(&line, "x")?;
    line.add(&x);
    let Act::Change(old) = &stale.act else {
        return Err("a change".into());
    };
    let with = |change: RecordChange, last_in_root| -> Outcome<_> {
        let leaf = Leaf {
            root: root(),
            last_in_root,
            act: Act::Change(Box::new(change)),
        };
        let decision = Decision::new(
            owner(),
            line.list().0,
            line.newest(),
            Salt([4; 32]),
            vec![leaf],
        );
        Ok(line.admits(&decision.ok_or("a decision")?, &NoEntries))
    };
    let next = RecordChange {
        last: x.id(),
        version: RecordVersion(2),
        ..RecordChange::clone(old)
    };
    assert_eq!(with(next.clone(), x.id())?, Ok(()));
    assert_eq!(
        with(next.clone(), founding())?,
        Err(DecisionRefused::NotTheLastOfItsRoot(root()))
    );
    let record = record(&old.motion);
    for wrong in [
        RecordChange::clone(old),
        RecordChange {
            version: RecordVersion(2),
            ..RecordChange::clone(old)
        },
        RecordChange {
            version: RecordVersion(3),
            ..next.clone()
        },
        RecordChange {
            last: founding(),
            ..next
        },
    ] {
        assert_eq!(
            with(wrong, x.id())?,
            Err(DecisionRefused::NotTheLastOfItsRecord(Box::new(
                record.clone()
            )))
        );
    }
    // Another record under the same root starts at its first version.
    let other = above(&line, vec![change(&line, motion("other", "x")?)?])?;
    assert_eq!(line.admits(&other, &NoEntries), Ok(()));
    Ok(())
}

/// Sentence 10. A change that no node reads is not signed.
#[test]
fn a_change_that_nobody_reads_is_not_decided() -> Outcome {
    let line = fresh(&[A, B, C])?.line;
    let (ty, _) = Control::levels();
    let unread = myko_entry::Motion {
        ty,
        subject: Subject::Entity("not the one record".into()),
        ..motion("x", "x")?
    };
    let other_control = myko_entry::Motion {
        ty: TypeName::new(CONTROL, "nobody reads it", 1),
        ..motion("x", "x")?
    };
    let decision = above(&line, vec![change(&line, unread)?])?;
    assert!(matches!(
        line.admits(&decision, &NoEntries),
        Err(DecisionRefused::Unsound(_))
    ));
    // A control type that this build does not know is for later builds.
    let later = above(&line, vec![change(&line, other_control)?])?;
    assert_eq!(line.admits(&later, &NoEntries), Ok(()));
    Ok(())
}

/// Other voters may read it and go on. This one signs nothing above it, since
/// it cannot judge what comes after.
#[test]
fn a_voter_signs_nothing_above_a_change_that_it_does_not_read() -> Outcome {
    let mut voter = fresh(&[A, B, C])?;
    let x = finished(&voter.line, &sets(&voter.line, "x")?, &[B, C]);
    let mut bytes = Message::Decisions {
        owner: owner(),
        above: vec![x],
        more: false,
    }
    .encode();
    let kind = b"change";
    let mut at = (0..bytes.len()).filter(|at| bytes[*at..].starts_with(kind));
    let (Some(at), None) = (at.next(), at.next()) else {
        return Err("the kind is there once".into());
    };
    bytes[at..at + kind.len()].copy_from_slice(b"modern");
    let Message::Decisions { above, .. } = Message::decode(&bytes)? else {
        return Err("decisions".into());
    };
    let later = above[0].decision.clone();
    assert!(!later.is_read());
    assert!(seat(&voter, A).votes());

    let term = term(1, B);
    let proposal = forge(&term, &later, free(&term, &[B, C]))?;
    assert_eq!(seat(&voter, A).check(&proposal), Err(Unsigned::MayNot));

    let later = finished(&voter.line, &later, &[B, C]);
    assert_eq!(voter.line.take(&later), Ok(1));
    assert!(!seat(&voter, A).votes());
    Ok(())
}

/// Sentence 16. A level carries what a majority of the list in force reads, for
/// the change after the last one of the level, and it is never lowered.
#[test]
fn a_level_carries_what_a_majority_reads() -> Outcome {
    let mut line = fresh(&[A, B, C])?.line;
    let two = [("app", 2)];
    let of = |line: &Line, raises: &[(&str, u32)], ready| -> Outcome<_> {
        let decision = above(line, vec![change(line, level(raises, ready)?)?])?;
        Ok((line.admits(&decision, &NoEntries), decision))
    };
    let first = founding();
    for (ready, voters) in [
        (Vec::new(), "nobody"),
        (vec![reads(first, A, &two)?], "a minority"),
        (
            vec![reads(first, A, &two)?, reads(first, B, &[("app", 1)])?],
            "one reads less",
        ),
        (
            vec![reads(first, A, &two)?, reads(first, E, &two)?],
            "one does not vote",
        ),
        (
            vec![
                reads(first, A, &two)?,
                reads(DecisionId::founding(&other_owner()?), B, &two)?,
            ],
            "one is for another change",
        ),
    ] {
        let (admitted, _) = of(&line, &two, ready)?;
        assert!(
            matches!(admitted, Err(DecisionRefused::NotReady(_))),
            "{voters}: {admitted:?}"
        );
    }
    let ready = vec![reads(first, A, &[("app", 7)])?, reads(first, C, &two)?];
    let (admitted, raised) = of(&line, &two, ready)?;
    assert_eq!(admitted, Ok(()));
    line.add(&raised);
    // Statements for the first change say nothing for the next.
    let old = vec![reads(first, A, &two)?, reads(first, C, &two)?];
    let (admitted, _) = of(&line, &two, old)?;
    assert!(matches!(admitted, Err(DecisionRefused::NotReady(_))));
    let last = raised.id();
    let now = |raises: &[(&str, u32)]| -> Outcome<Vec<SignedReads>> {
        Ok(vec![reads(last, A, raises)?, reads(last, B, raises)?])
    };
    let one = [("app", 1)];
    assert_eq!(
        of(&line, &one, now(&one)?)?.0,
        Err(DecisionRefused::LowersALevel)
    );
    let three = [("app", 3)];
    assert_eq!(of(&line, &three, now(&three)?)?.0, Ok(()));
    Ok(())
}

fn other_owner() -> Outcome<PrincipalId> {
    Ok(PrincipalId::parse(&format!(
        "principal-blake3:{}",
        "c3".repeat(32)
    ))?)
}

/// Sentences 1 and 3. A decision that names another list than the one in force is
/// voted for by nobody, and none that is finished under that list is taken.
#[test]
fn a_decision_of_another_list_is_refused() -> Outcome {
    for voters in [&[A, B, C][..], &[B]] {
        let mut b = fresh(voters)?;
        let x = sets(&b.line, "x")?;
        let elsewhere = |under| {
            Decision::new(owner(), under, x.below(), x.seed(), x.leaves().to_vec())
                .ok_or("a decision")
        };
        let again = elsewhere(x.id())?;
        assert_ne!(again.id(), x.id());
        assert_eq!(
            b.line.admits(&again, &NoEntries),
            Err(DecisionRefused::OtherList)
        );
        let term = term(1, B);
        let refused = seat(&b, B).vote(&forge(&term, &again, free(&term, voters))?, NOW);
        assert!(refused.is_err());
        let votes = finished(&b.line, &again, voters);
        assert!(b.line.take(&votes).is_err());
        assert_eq!(b.line.newest(), founding());
        assert_eq!(b.line.take(&finished(&b.line, &x, voters)), Ok(1));
    }
    Ok(())
}

/// Sentence 7. A voter alone decides with its own vote, under every check of a
/// change. It keeps the round it has, and takes a first one if it has none.
#[test]
fn a_sole_voter_obeys_the_same_checks() -> Outcome {
    let mut d = fresh(&[D])?;
    assert!(seat(&d, D).is_alone() && !seat(&fresh(&[C, D])?, D).is_alone());
    let x = sets(&d.line, "x")?;
    let (done, taken) = seat(&d, D).decide_alone(x.clone())?;
    assert_eq!(taken, Some(own(1, D)));
    d.round = taken;
    assert_eq!(d.line.take(&done), Ok(1));
    let stale = Decision::new(
        owner(),
        x.under(),
        x.id(),
        Salt([5; 32]),
        x.leaves().to_vec(),
    );
    assert!(matches!(
        seat(&d, D).decide_alone(stale.ok_or("a decision")?),
        Err(ProposalRefused::Decision(_))
    ));
    let (_, taken) = seat(&d, D).decide_alone(sets(&d.line, "y")?)?;
    assert_eq!(taken, None);
    Ok(())
}

/// How long a place has been waiting is counted from the first vote for it, in
/// whatever round.
#[test]
fn a_place_waits_since_its_first_vote() -> Outcome {
    let mut b = fresh(&[A, B, C])?;
    let x = sets(&b.line, "x")?;
    for (number, now) in [(1, WallTime(10)), (2, WallTime(20))] {
        let term = term(number, A);
        let proposal = forge(&term, &x, free(&term, &[A, C]))?;
        let (_, kept, _) = seat(&b, B).vote(&proposal, now).map_err(|_| "B is free")?;
        assert_eq!(kept.since, WallTime(10));
        b.vote = Some(kept);
    }
    b.line.add(&x);
    let later = Term {
        round: round(3, A),
        ..term(3, A)
    };
    let shown = [A, C].map(|voter| promise(&later, voter, x.id(), None));
    let y = forge(&later, &sets(&b.line, "y")?, shown.to_vec())?;
    let (_, kept, _) = seat(&b, B)
        .vote(&y, WallTime(30))
        .map_err(|_| "B is free")?;
    assert_eq!(kept.since, WallTime(30));
    Ok(())
}

/// Sentence 20. A signature of its own that the journal does not count tells a
/// voter that its disk is an older copy. A forged one tells nothing, nor does
/// one under an admission that it had before.
#[test]
fn a_voter_knows_a_signature_that_its_journal_lost() -> Outcome {
    let voter = fresh(&[A, B, C])?;
    let b = seat(&voter, B);
    let one = term(1, A);
    let x = sets(&voter.line, "x")?;
    let lost = Marked::from(MARK);
    let shown = forge(&one, &x, free(&one, &[A, B]))?;
    assert_eq!(b.forgotten_in(&shown), Some(lost));
    assert_eq!(b.forgotten_in(&forge(&one, &x, free(&one, &[A, C]))?), None);
    let by_b = finished(&voter.line, &x, &[B, C]);
    assert_eq!(b.forgotten_by(&by_b), Some(lost));
    let by_another = vote(&one, &sets(&voter.line, "y")?, B).signature;
    let signed = by_b.proof.votes().iter();
    let forged = Finished {
        proof: Proof::new(
            by_b.proof.round,
            signed
                .map(|vote| Vote {
                    signature: by_another,
                    ..*vote
                })
                .collect(),
        ),
        decision: x.clone(),
    };
    assert_eq!(b.forgotten_by(&forged), None);
    let put_back = Seat {
        admission: PUT_BACK,
        ..b
    };
    assert_eq!(put_back.forgotten_by(&by_b), None);
    // The entry holds only the hash of the mark, so the round tells.
    let (leaf, backing) = x.shown(&by_b.proof).pop().ok_or("one change")?;
    let decided = |backing: Backing| Decided {
        owner: owner(),
        leaf: leaf.clone(),
        backing,
    };
    assert!(b.forgotten_behind(&decided(backing.clone())).is_some());
    let mut holds = fresh(&[A, B, C])?;
    holds.round = Some(own(1, B));
    assert!(
        seat(&holds, B)
            .forgotten_behind(&decided(backing))
            .is_none()
    );
    Ok(())
}
