//! What the voters sign and send of one owner's sequence, and what a decision
//! holds of it.

use super::*;
use crate::{
    Acceptance, Act, Backing, Ballot, Beside, Chains, Cut, Decided, Decision, Delivery, Finished,
    Keeps, Kept, KeptVote, KeyRemoval, Leaf, ListChange, ListRefused, Marked, Message, NextList,
    OtherList, OwnRound, Promise, Proof, Proposal, ReceiptStatement, RecordChange, RemovalRefused,
    Round, Said, SignedReads, StatedReceipts, StepDown, Strict, Term, Vote, Wants, bytes::Reader,
};

fn owner() -> PrincipalId {
    PrincipalId(digest("owner"))
}

fn thing(name: &str) -> Root {
    Root::Thing(ThingId(digest(name)))
}

const fn admission(id: u8) -> Admission {
    Admission {
        since: WallTime(5),
        id: [id; 16],
    }
}

fn decision_id(name: &str) -> DecisionId {
    DecisionId(digest(name))
}

fn round(number: u64, proposer: u8) -> Round {
    Round {
        number,
        proposer: node(proposer),
    }
}

fn term() -> Term {
    Term {
        owner: owner(),
        list: first_list(),
        round: round(1, 1),
    }
}

fn ballot() -> Ballot {
    term().ballot(decision_id("decision"))
}

fn vote(ballot: &Ballot, seed: u8) -> Vote {
    ballot.vote(node(seed), MARK, &key(seed))
}

fn proof(ballot: &Ballot, seeds: &[u8]) -> Proof {
    let votes = seeds.iter().map(|seed| vote(ballot, *seed)).collect();
    Proof::new(ballot.round, votes)
}

fn changes(root: Root, motion: Motion) -> Leaf {
    Leaf {
        root,
        last_in_root: first_list(),
        act: Act::Change(Box::new(RecordChange {
            last: first_list(),
            version: RecordVersion(1),
            motion,
        })),
    }
}

fn above(below: DecisionId, leaves: Vec<Leaf>) -> Result<Decision, Box<dyn Error>> {
    Ok(
        Decision::new(owner(), first_list(), below, Salt([5; 32]), leaves)
            .ok_or("one leaf for one thing")?,
    )
}

fn decision(leaves: Vec<Leaf>) -> Result<Decision, Box<dyn Error>> {
    above(first_list(), leaves)
}

fn finished(decision: &Decision, signers: &[u8]) -> Finished {
    Finished {
        decision: decision.clone(),
        proof: proof(&term().ballot(decision.id()), signers),
    }
}

/// The one change of `motion`, with the votes of `signers`, as an entry
/// carries it.
fn backed(motion: &Motion, signers: &[u8]) -> Result<Strict, Box<dyn Error>> {
    let decision = decision(vec![changes(thing("thing"), motion.clone())])?;
    let shown = decision.shown(&finished(&decision, signers).proof);
    let (_, backing) = shown.into_iter().next().ok_or("one change")?;
    Ok(Strict {
        last_in_root: first_list(),
        last: first_list(),
        version: RecordVersion(1),
        backing,
    })
}

/// What stands in the place of a proof where nobody checks it.
pub(super) fn unproved() -> Strict {
    let mut writer = Writer::new("unproved");
    writer
        .text(&first_list().to_string())
        .text(&first_list().to_string())
        .bytes(&[0; 32])
        .list(&[], |_, (): &()| ());
    Proof::new(round(1, 1), Vec::new()).write(&mut writer);
    let bytes = writer.finish();
    let backing = Reader::new(&bytes, "unproved").and_then(|mut bytes| Backing::read(&mut bytes));
    Strict {
        last_in_root: first_list(),
        last: first_list(),
        version: RecordVersion(1),
        backing: backing.unwrap_or_else(|error| panic!("{error}")),
    }
}

/// A ballot's bytes change with each of its fields, so a vote holds only for
/// the ballot it was cast on.
#[test]
fn a_ballot_covers_every_field() {
    let base = ballot();
    let changed = [
        (
            "owner",
            Ballot {
                owner: PrincipalId(digest("other")),
                ..base
            },
        ),
        (
            "list",
            Ballot {
                list: decision_id("other"),
                ..base
            },
        ),
        (
            "round",
            Ballot {
                round: round(2, 1),
                ..base
            },
        ),
        (
            "proposer",
            Ballot {
                round: round(1, 2),
                ..base
            },
        ),
        (
            "decision",
            Ballot {
                decision: decision_id("other"),
                ..base
            },
        ),
    ];
    let cast = vote(&base, 1);
    assert!(base.is_voted(&cast, &key(1).public()));
    for (field, ballot) in &changed {
        assert_ne!(
            ballot.signing_bytes(&cast.mark),
            base.signing_bytes(&cast.mark),
            "the ballot does not cover its {field}"
        );
        assert!(
            !ballot.is_voted(&cast, &key(1).public()),
            "a vote held for a ballot with another {field}"
        );
    }
    for mark in other_marks() {
        let altered = Vote {
            mark: mark.into(),
            ..cast
        };
        assert!(!base.is_voted(&altered, &key(1).public()));
    }
    // Who may not count the voter's signatures checks the vote all the same.
    let sealed = Vote {
        mark: cast.mark.sealed(),
        ..cast
    };
    assert!(base.is_voted(&sealed, &key(1).public()));
}

/// A vote cast in one round proves nothing in another, so votes from two
/// rounds never make one majority.
#[test]
fn a_majority_votes_in_one_round() -> Outcome {
    let list = voters(&[1, 2, 3])?;
    let base = ballot();
    for round in [round(2, 1), round(1, 2)] {
        let other = Ballot { round, ..base };
        let votes = vec![vote(&base, 1), vote(&other, 2)];
        for (ballot, bad) in [(base, 2), (other, 1)] {
            assert_eq!(
                list.verify_majority(&ballot, &votes),
                Err(MajorityRefused::BadSignature(node(bad)))
            );
        }
    }
    Ok(())
}

#[test]
fn only_a_voter_on_the_list_votes_once_and_with_its_own_key() -> Outcome {
    let ballot = ballot();
    let list = NodeList::new(vec![
        member(1, VOTER),
        member(2, RECEIPTS_ONLY),
        member(3, VOTER),
    ])?;
    let check =
        |votes: Vec<Vote>| list.verify_majority(&ballot, Proof::new(ballot.round, votes).votes());
    let once = vote(&ballot, 1);
    for outsider in [2, 4] {
        assert_eq!(
            check(vec![once, vote(&ballot, outsider)]),
            Err(MajorityRefused::NotAVoter(node(outsider)))
        );
    }
    assert_eq!(
        check(vec![once, once]),
        Err(MajorityRefused::VotedTwice(node(1)))
    );
    let borrowed = Vote {
        voter: node(3),
        ..once
    };
    assert_eq!(
        check(vec![once, borrowed]),
        Err(MajorityRefused::BadSignature(node(3)))
    );
    assert_eq!(check(vec![once, vote(&ballot, 3)]), Ok(()));
    Ok(())
}

/// A majority is more than half of the voters. Members that do not vote are
/// not counted.
#[test]
fn a_majority_is_more_than_half_of_the_voters() -> Outcome {
    let ballot = ballot();
    let few_voters = NodeList::new(vec![
        member(1, VOTER),
        member(2, RECEIPTS_ONLY),
        member(3, RECEIPTS_ONLY),
    ])?;
    assert_eq!(few_voters.voters(), 1);
    let check = |list: &NodeList, seeds: &[u8]| {
        list.verify_majority(&ballot, proof(&ballot, seeds).votes())
    };
    assert_eq!(check(&few_voters, &[1]), Ok(()));
    let four = voters(&[1, 2, 3, 4])?;
    assert_eq!(
        check(&four, &[1, 2]),
        Err(MajorityRefused::Minority {
            signed: 2,
            voters: 4
        })
    );
    assert_eq!(check(&four, &[1, 2, 3]), Ok(()));
    Ok(())
}

/// A finished decision is checked from itself and the list it names.
#[test]
fn a_finished_decision_proves_itself_to_one_list() -> Outcome {
    let nodes = voters(&[1, 2, 3])?;
    let x = decision(vec![changes(thing("thing"), motion("note", "x")?)])?;
    let whole = finished(&x, &[1, 2]);
    assert_eq!(whole.verify(first_list(), &nodes), Ok(()));
    assert_eq!(
        whole.verify(decision_id("other"), &nodes),
        Err(MajorityRefused::OtherList(first_list()))
    );
    let minority = MajorityRefused::Minority {
        signed: 1,
        voters: 3,
    };
    assert_eq!(
        finished(&x, &[1]).verify(first_list(), &nodes),
        Err(minority)
    );
    // The votes for one decision prove no other.
    let other = Finished {
        decision: above(x.id(), Vec::new())?,
        ..whole
    };
    assert!(other.verify(first_list(), &nodes).is_err());
    Ok(())
}

/// A promise is signed over the whole term and everything it shows.
#[test]
fn a_promise_covers_every_field() -> Outcome {
    let base = term();
    let kept = Kept {
        round: round(1, 1),
        decision: decision_id("decision"),
    };
    let finished = first_list();
    let promise = base.promise(node(1), finished, Some(kept), MARK, &key(1));
    assert!(base.is_promised(&promise, &key(1).public()));
    for other in [
        Term {
            owner: PrincipalId(digest("other")),
            ..base
        },
        Term {
            list: decision_id("other"),
            ..base
        },
        Term {
            round: round(2, 1),
            ..base
        },
        Term {
            round: round(1, 2),
            ..base
        },
    ] {
        assert!(!other.is_promised(&promise, &key(1).public()), "{other:?}");
    }
    let shows = |kept| Promise { kept, ..promise };
    let mut altered = vec![
        shows(None),
        shows(Some(Kept {
            round: round(2, 1),
            ..kept
        })),
        shows(Some(Kept {
            decision: decision_id("other"),
            ..kept
        })),
        Promise {
            finished: decision_id("other"),
            ..promise
        },
        Promise {
            voter: node(2),
            ..promise
        },
    ];
    altered.extend(other_marks().map(|mark| Promise {
        mark: mark.into(),
        ..promise
    }));
    for altered in altered {
        assert!(!base.is_promised(&altered, &key(1).public()), "{altered:?}");
    }
    let nodes = voters(&[1, 2, 3])?;
    let two = base.promise(node(2), finished, None, MARK, &key(2));
    assert_eq!(base.verify_promises(&nodes, &[promise, two]), Ok(()));
    assert_eq!(
        base.verify_promises(&nodes, &[promise, promise]),
        Err(MajorityRefused::VotedTwice(node(1)))
    );
    assert_eq!(
        base.verify_promises(&nodes, &[two]),
        Err(MajorityRefused::Minority {
            signed: 1,
            voters: 3
        })
    );
    Ok(())
}

/// The name of a decision is over the one below it and everything that it
/// changes.
#[test]
fn the_name_of_a_decision_covers_every_field() -> Outcome {
    let root = thing("thing");
    let x = motion("note", "x")?;
    let leaf = changes(root, x.clone());
    let base = decision(vec![leaf.clone()])?;
    let change = RecordChange {
        last: first_list(),
        version: RecordVersion(1),
        motion: x.clone(),
    };
    let act = |change| Leaf {
        act: Act::Change(Box::new(change)),
        ..leaf.clone()
    };
    let level = reads::level(&[("one", 2)], &[1, 2])?;
    let others = [
        Decision::new(
            PrincipalId(digest("other")),
            first_list(),
            first_list(),
            Salt([5; 32]),
            vec![leaf.clone()],
        ),
        Decision::new(
            owner(),
            first_list(),
            first_list(),
            Salt([6; 32]),
            vec![leaf.clone()],
        ),
        Decision::new(
            owner(),
            decision_id("other"),
            first_list(),
            Salt([5; 32]),
            vec![leaf.clone()],
        ),
        Some(above(base.id(), vec![leaf.clone()])?),
        Some(decision(Vec::new())?),
        Some(decision(vec![changes(thing("other"), x)])?),
        Some(decision(vec![Leaf {
            last_in_root: decision_id("other"),
            ..leaf.clone()
        }])?),
        Some(decision(vec![act(RecordChange {
            last: decision_id("other"),
            ..change.clone()
        })])?),
        Some(decision(vec![act(RecordChange {
            version: RecordVersion(2),
            ..change.clone()
        })])?),
        Some(decision(vec![act(RecordChange {
            motion: motion("note", "y")?,
            ..change
        })])?),
        Some(decision(vec![changes(root, level.clone())])?),
        // The statements are a part of what was voted for.
        Some(decision(vec![changes(
            root,
            Motion {
                ready: level.ready.iter().take(1).cloned().collect(),
                ..level
            },
        )])?),
    ];
    let mut names: Vec<_> = others
        .into_iter()
        .flatten()
        .map(|other| other.id())
        .collect();
    names.push(base.id());
    let all = names.len();
    assert_eq!(all, 13);
    names.sort();
    names.dedup();
    assert_eq!(names.len(), all);
    Ok(())
}

/// Each change of a decision is proved alone, and nothing else is with the
/// same path. The paths of three changes and of four are of one length.
#[test]
fn one_change_is_proved_without_the_others() -> Outcome {
    let nodes = voters(&[1, 2, 3])?;
    let mut lengths = Vec::new();
    for many in 1_u8..=9 {
        let leaves = (0..many)
            .map(|at| Ok(changes(thing(&at.to_string()), motion("note", "x")?)))
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        let whole = decision(leaves)?;
        let proof = finished(&whole, &[1, 3]).proof;
        let shown = whole.shown(&proof);
        assert_eq!(shown.len(), usize::from(many));
        for (leaf, backing) in &shown {
            assert_eq!(backing.verify(owner(), leaf, &nodes), Ok(whole.id()));
            assert!(
                backing
                    .proof
                    .votes()
                    .iter()
                    .all(|vote| vote.mark.is_sealed())
            );
            for (other, _) in shown.iter().filter(|(other, _)| other != leaf) {
                assert_ne!(backing.decision(owner(), other), whole.id());
            }
            let mut elsewhere = backing.clone();
            elsewhere.below = whole.id();
            assert_ne!(elsewhere.decision(owner(), leaf), whole.id());
            // Under another list it is another decision, so the votes for this
            // one say nothing of it, and other votes nothing of this one.
            let mut under_another = backing.clone();
            under_another.under = whole.id();
            assert_ne!(under_another.decision(owner(), leaf), whole.id());
            assert!(under_another.verify(owner(), leaf, &nodes).is_err());
            assert_ne!(
                backing.decision(PrincipalId(digest("other")), leaf),
                whole.id()
            );
        }
        let (_, backing) = shown.first().ok_or("a change")?;
        lengths.push(raw(|writer| backing.write(writer)).len());
    }
    let step = |at: usize| lengths.get(at).copied().unwrap_or_default();
    assert_eq!((step(2), step(4), step(5)), (step(3), step(5), step(7)));
    assert!(step(0) < step(1) && step(1) < step(2) && step(3) < step(4) && step(7) < step(8));
    Ok(())
}

/// A message with one decision, and the bytes of it after `edit`.
fn decided_after(
    decision: &Decision,
    edit: impl FnOnce(&[u8]) -> Result<Vec<u8>, Box<dyn Error>>,
) -> Result<Result<Message, Malformed>, Box<dyn Error>> {
    let message = Message::Decisions {
        owner: owner(),
        above: vec![finished(decision, &[1, 2])],
        more: false,
    };
    let bytes = message.encode();
    assert_eq!(Message::decode(&bytes)?, message);
    Ok(Message::decode(&edit(&bytes)?))
}

#[test]
fn a_decision_changes_each_thing_once_in_order() -> Outcome {
    let root = thing("thing");
    let (one, two) = (motion("subject-one", "x")?, motion("subject-two", "x")?);
    assert!(
        Decision::new(
            owner(),
            first_list(),
            first_list(),
            Salt([5; 32]),
            vec![
                changes(root, one.clone()),
                changes(root, motion("subject-one", "y")?)
            ],
        )
        .is_none()
    );
    let both = decision(vec![changes(root, two.clone()), changes(root, one.clone())])?;
    assert_eq!(
        both,
        decision(vec![changes(root, one), changes(root, two)])?
    );
    for (from, to) in [
        (&b"subject-one"[..], &b"subject-two"[..]),
        (b"subject-one", b"subject-zzz"),
    ] {
        let read = decided_after(&both, |bytes| replace(bytes, from, to))?;
        assert_eq!(
            read,
            Err(Malformed::Invalid(
                "a decision changes each thing once, in order"
            ))
        );
    }
    Ok(())
}

/// The bytes of `leaf` with another kind, name or body.
fn leaf_bytes(leaf: &Leaf, kind: &str, name: &[u8], body: &[u8]) -> Vec<u8> {
    raw(|writer| {
        writer
            .text(&leaf.root.to_string())
            .text(&leaf.last_in_root.to_string())
            .text(kind)
            .bytes(name)
            .bytes(body);
    })
}

fn read_leaf(bytes: &[u8]) -> Result<Leaf, Malformed> {
    let mut framed = Writer::new("leaf").finish();
    framed.extend_from_slice(bytes);
    let mut reader = Reader::new(&framed, "leaf")?;
    let leaf = Leaf::read(&mut reader)?;
    reader.finish()?;
    Ok(leaf)
}

/// A kind of change from a later build is held as it was written, and is known
/// not to be read. Garbage in a known kind is refused.
#[test]
fn a_change_of_a_later_kind_is_kept_as_written() -> Outcome {
    let leaf = changes(thing("thing"), motion("note", "x")?);
    let name = leaf.record().ok_or("a record")?.to_bytes();
    let body = raw(|writer| leaf.write(writer));
    assert_eq!(read_leaf(&body)?, leaf);
    let whole = |tag: u8| {
        let mut writer = Writer::new("myko/decision-leaf-body/1");
        writer.text(&key(1).public().to_string()).tag(tag);
        writer.finish()
    };
    let later = [
        leaf_bytes(&leaf, "a later kind", b"any name", b"any body"),
        // A form of a known kind that this build does not have.
        leaf_bytes(&leaf, "removal-of-a-key", b"any name", &whole(9)),
    ];
    for bytes in later {
        let read = read_leaf(&bytes)?;
        assert!(matches!(read.act, Act::Unknown(_)), "{read:?}");
        assert_eq!(raw(|writer| read.write(writer)), bytes);
        assert!(!decision(vec![read])?.is_read());
    }
    assert!(decision(vec![leaf.clone()])?.is_read());
    let garbage = [
        leaf_bytes(&leaf, "change", &name, b"any body"),
        leaf_bytes(&leaf, "change", b"another name", &{
            let mut writer = Writer::new("myko/decision-leaf-body/1");
            writer.text(&first_list().to_string()).u64(1);
            motion("note", "x")?.write(&mut writer);
            writer.finish()
        }),
    ];
    for bytes in garbage {
        assert!(read_leaf(&bytes).is_err());
    }
    Ok(())
}

/// A change of a record is carried by a change, and what else a decision holds
/// by a content of its own.
#[test]
fn an_entry_carries_a_decided_change_in_one_way() -> Outcome {
    let root = Root::Principal(owner());
    let nodes = voters(&[1, 2])?;
    let list = Act::List(Box::new(ListChange::new(nodes, Vec::new(), Vec::new())));
    for (act, reads) in [
        (list, true),
        (Act::Beside(Beside::default()), true),
        (changes(root, motion("note", "x")?).act, false),
    ] {
        let leaf = Leaf {
            root,
            last_in_root: first_list(),
            act,
        };
        let whole = decision(vec![leaf])?;
        let shown = whole.shown(&finished(&whole, &[1]).proof);
        let (leaf, backing) = shown.into_iter().next().ok_or("one change")?;
        let content = Content::Decided(Box::new(Decided {
            owner: owner(),
            leaf,
            backing,
        }));
        let opened = Sealed::seal(&content, Salt([0; 32])).open();
        assert_eq!(opened.is_ok(), reads, "{opened:?}");
    }
    Ok(())
}

#[test]
fn votes_are_named_once_in_voter_order() -> Outcome {
    let strict = backed(&motion("note", "x")?, &[1, 2])?;
    let content = change(
        motion("note", "x")?.edit,
        Authority::Strict(Box::new(strict)),
    );
    let opened = open_edited(&content, |bytes| {
        // The proposer is the first voter, and it is named in the round too.
        replace(
            bytes,
            node(2).to_string().as_bytes(),
            node(1).to_string().as_bytes(),
        )
    })?;
    assert!(matches!(
        opened,
        Err(Malformed::Invalid("votes are ordered by voter"))
    ));
    Ok(())
}

/// A mark is under its hash, which the signature covers. A decision holds the
/// hash alone, so that no reader of it counts the voter's signatures.
#[test]
fn a_mark_is_shown_to_voters_alone() -> Outcome {
    let shown = Marked::from(MARK);
    let read = |bytes: &[u8]| {
        let mut framed = Writer::new("mark").finish();
        framed.extend_from_slice(bytes);
        Reader::new(&framed, "mark").and_then(|mut reader| Marked::read(&mut reader))
    };
    let bytes = raw(|writer| shown.write(writer));
    assert_eq!(read(&bytes)?, shown);
    let sealed = raw(|writer| shown.sealed().write(writer));
    assert_eq!(read(&sealed)?.mark(), None);
    let wrong = replace(&bytes, &MARK.start.0, &[9; 16])?;
    assert_eq!(
        read(&wrong),
        Err(Malformed::Invalid("a mark matches its hash"))
    );

    let level = reads::level(&[("one", 2)], &[1])?;
    let open = level.ready.first().cloned().ok_or("one statement")?;
    let unsealed = SignedReads {
        mark: MARK.into(),
        ..open
    };
    let with = Motion {
        ready: vec![unsealed],
        ..level
    };
    let whole = decision(vec![changes(thing("thing"), with)])?;
    let message = Message::Decisions {
        owner: owner(),
        above: vec![finished(&whole, &[1])],
        more: false,
    };
    assert_eq!(
        Message::decode(&message.encode()),
        Err(Malformed::Invalid("a decision holds the hash of a mark"))
    );
    Ok(())
}

#[test]
fn a_recovery_key_is_named_once() -> Outcome {
    let keys = |seeds: &[u8]| seeds.iter().map(|seed| key(*seed).public()).collect();
    let ranked = voters(&[1])?.recovered_by(keys(&[3, 2]))?;
    assert_eq!(ranked.recovery(), keys(&[3, 2]));
    let content = founding(ranked);
    assert!(Sealed::seal(&content, Salt([0; 32])).open().is_ok());
    assert!(voters(&[1])?.recovered_by(keys(&[2, 3, 2])).is_err());
    let opened = open_edited(&content, |bytes| {
        replace(
            bytes,
            key(3).public().to_string().as_bytes(),
            key(2).public().to_string().as_bytes(),
        )
    })?;
    assert!(matches!(opened, Err(Malformed::Invalid(_))));
    Ok(())
}

fn head(name: &str, number: u64) -> Result<ChainHead, Box<dyn Error>> {
    Ok(ChainHead {
        chain: ChainId::of(&key(9).public(), &thing("thing")),
        number: Sequence::new(number).ok_or("a number")?,
        entry: EntryId(digest(name)),
    })
}

fn receipts(root: Root, heads: Vec<ChainHead>) -> StatedReceipts {
    StatedReceipts::new(Salt([4; 32]), root, Some(EntryId(digest("receipt"))), heads)
}

fn states(seed: u8, parts: &[StatedReceipts]) -> ReceiptStatement {
    ReceiptStatement::sign(owner(), first_list(), node(seed), parts, MARK, &key(seed))
}

#[test]
fn a_statement_of_receipts_covers_every_field() -> Outcome {
    let part = receipts(thing("thing"), vec![head("one", 1)?]);
    let stated = states(1, std::slice::from_ref(&part));
    let is_signed =
        |stated: &ReceiptStatement| stated.is_signed(owner(), first_list(), &key(1).public());
    assert!(is_signed(&stated) && is_signed(&stated.clone().sealed()));
    assert!(!stated.is_signed(PrincipalId(digest("other")), first_list(), &key(1).public()));
    assert!(!stated.is_signed(owner(), decision_id("other"), &key(1).public()));
    let with = |edit: &dyn Fn(&mut ReceiptStatement)| {
        let mut altered = stated.clone();
        edit(&mut altered);
        altered
    };
    let mut of_no_receipts = states(1, &[]);
    of_no_receipts.signature = stated.signature;
    let mut altered = vec![with(&|stated| stated.voter = node(2)), of_no_receipts];
    altered.extend(other_marks().map(|mark| with(&|stated| stated.mark = mark.into())));
    for altered in altered {
        assert!(!is_signed(&altered), "{altered:?}");
    }
    assert!(stated.says(&part));
    for other in [
        receipts(thing("other"), vec![head("one", 1)?]),
        receipts(thing("thing"), vec![head("one", 2)?]),
        receipts(thing("thing"), Vec::new()),
        StatedReceipts::new(
            Salt([5; 32]),
            part.root,
            part.receipt,
            part.heads().to_vec(),
        ),
        StatedReceipts::new(Salt([4; 32]), part.root, None, part.heads().to_vec()),
    ] {
        assert!(!stated.says(&other), "{other:?}");
    }
    Ok(())
}

#[test]
fn an_acceptance_covers_every_field() -> Outcome {
    let nodes = voters(&[1, 2, 3])?;
    let member = |seed| super::member(seed, VOTER);
    let accepted = Acceptance::sign(owner(), first_list(), &nodes, &member(3), MARK, &key(3));
    assert!(accepted.is_signed(owner(), first_list(), &nodes));
    assert!(!accepted.is_signed(PrincipalId(digest("other")), first_list(), &nodes));
    assert!(!accepted.is_signed(owner(), decision_id("other"), &nodes));
    let restored = Member {
        admission: admission(9),
        ..member(3)
    };
    for list in [
        voters(&[2, 3])?,
        nodes.clone().recovered_by(vec![key(7).public()])?,
        NodeList::new(vec![member(1), member(2), restored])?,
    ] {
        assert!(
            !accepted.is_signed(owner(), first_list(), &list),
            "{list:?}"
        );
    }
    for mark in other_marks() {
        let altered = Acceptance {
            mark: mark.into(),
            ..accepted
        };
        assert!(!altered.is_signed(owner(), first_list(), &nodes));
    }
    let lent = Acceptance {
        voter: node(2),
        ..accepted
    };
    assert!(!lent.is_signed(owner(), first_list(), &nodes));
    Ok(())
}

/// A change of the list has the acceptance of each voter that it adds, and of
/// a majority of the new list, and the receipts of a majority of the old one.
#[test]
#[allow(clippy::too_many_lines)]
fn a_list_changes_when_the_new_voters_accept_and_the_old_ones_state() -> Outcome {
    let old = voters(&[1, 2, 3])?;
    let new = voters(&[2, 3, 4])?;
    let root = thing("thing");
    let part = receipts(root, vec![head("one", 1)?]);
    let accepts = |seed: u8| {
        Acceptance::sign(
            owner(),
            first_list(),
            &new,
            &member(seed, VOTER),
            MARK,
            &key(seed),
        )
    };
    let two = || {
        vec![
            states(1, std::slice::from_ref(&part)),
            states(2, std::slice::from_ref(&part)),
        ]
    };
    let named = || vec![(node(1), part.clone()), (node(2), part.clone())];
    let check = |nodes: &NodeList, accepted, stated, beside: Vec<(NodeId, StatedReceipts)>| {
        let beside = Beside::new(beside);
        ListChange::new(nodes.clone(), accepted, stated).verify(
            owner(),
            first_list(),
            first_list(),
            &old,
            [(root, &beside)],
        )
    };
    let good = || vec![accepts(2), accepts(4)];
    assert_eq!(check(&new, good(), two(), named()), Ok(()));
    let for_another_list = Acceptance::sign(
        owner(),
        decision_id("other"),
        &new,
        &member(4, VOTER),
        MARK,
        &key(4),
    );
    for (accepted, why) in [
        (
            vec![accepts(2), accepts(3)],
            ListRefused::NotAccepted(node(4)),
        ),
        (
            vec![accepts(4)],
            ListRefused::TooFewAccepted {
                accepted: 1,
                voters: 3,
            },
        ),
        (
            vec![accepts(4), accepts(4)],
            ListRefused::AcceptedTwice(node(4)),
        ),
        (
            vec![accepts(1), accepts(2), accepts(4)],
            ListRefused::AcceptedByAnother(node(1)),
        ),
        (
            vec![accepts(2), for_another_list],
            ListRefused::BadAcceptance(node(4)),
        ),
    ] {
        assert_eq!(check(&new, accepted, two(), named()), Err(why));
    }
    let one = two().into_iter().take(1).collect();
    assert!(matches!(
        check(&new, good(), one, named()),
        Err(ListRefused::NotStated(MajorityRefused::Minority { .. }))
    ));
    let elsewhere = ReceiptStatement::sign(
        owner(),
        decision_id("other"),
        node(2),
        std::slice::from_ref(&part),
        MARK,
        &key(2),
    );
    let mixed = two().into_iter().take(1).chain([elsewhere]).collect();
    assert!(matches!(
        check(&new, good(), mixed, named()),
        Err(ListRefused::NotStated(MajorityRefused::BadSignature(_)))
    ));
    let other_part = receipts(root, vec![head("one", 2)?]);
    for beside in [
        Vec::new(),
        named().into_iter().take(1).collect(),
        vec![(node(1), part.clone()), (node(2), other_part)],
        vec![(node(1), part.clone()), (node(3), part.clone())],
    ] {
        assert_eq!(
            check(&new, good(), two(), beside),
            Err(ListRefused::ReceiptsNotNamed)
        );
    }
    let recovered = new.clone().recovered_by(vec![key(7).public()])?;
    assert_eq!(
        check(&recovered, good(), two(), named()),
        Err(ListRefused::RecoveryKeys)
    );
    Ok(())
}

/// A voter that comes back with another key or another admission is a new one.
#[test]
fn a_restored_voter_accepts_as_a_new_one() -> Outcome {
    let old = voters(&[1, 2, 3])?;
    let restored = Member {
        admission: admission(9),
        ..member(3, VOTER)
    };
    let other_key = Member {
        key: key(8).public(),
        ..member(3, VOTER)
    };
    for changed in [restored, other_key] {
        let new = NodeList::new(vec![member(1, VOTER), member(2, VOTER), changed])?;
        let added: Vec<_> = ListChange::added(&old, &new)
            .map(|member| member.node)
            .collect();
        assert_eq!(added, vec![node(3)]);
        let by = |seeds: &[u8]| {
            ListChange::is_accepted(&old, &new, &seeds.iter().map(|seed| node(*seed)).collect())
        };
        assert!(!by(&[1, 2]) && !by(&[3]) && by(&[1, 3]));
    }
    // One that gets the right to vote is new, and one that loses it is not.
    let mut members = vec![member(1, VOTER), member(2, VOTER), member(3, RECEIPTS_ONLY)];
    let only_receipts = NodeList::new(members.clone())?;
    assert_eq!(ListChange::added(&old, &only_receipts).count(), 0);
    members.push(member(4, RECEIPTS_ONLY));
    let more = NodeList::new(members)?;
    assert_eq!(ListChange::added(&old, &more).count(), 0);
    Ok(())
}

/// `many` entries of key 9 under the thing, each after the one before. `salt`
/// tells one branch from another.
fn chain(after: Option<ChainHead>, many: usize, salt: u8) -> Result<Vec<Delivery>, Box<dyn Error>> {
    let mut last = after;
    let mut entries = Vec::new();
    for _ in 0..many {
        let place = match &last {
            None => Place::First {
                key: key(9).public(),
                opens: Opens::Under(thing("thing")),
            },
            Some(head) => Place::Next(Link::after(head).ok_or("a full chain")?),
        };
        let content = change(motion("note", "x")?.edit, Authority::Relaxed);
        let entry = crate::Unsigned::new(
            RuleSet::CURRENT,
            Starts(1),
            place,
            &content,
            Salt([salt; 32]),
        )
        .sign(&key(9));
        last = entry.header().head();
        entries.push(Delivery::Full(entry));
    }
    Ok(entries)
}

fn head_of(entries: &[Delivery], at: usize) -> Result<ChainHead, Box<dyn Error>> {
    let entry = entries.get(at).ok_or("an entry")?;
    Ok(entry.header().head().ok_or("a linked entry")?)
}

/// The entries that whoever judges a removal holds.
struct Holds<'a>(&'a [Delivery]);

impl Holds<'_> {
    fn at(&self, head: &ChainHead) -> Option<&crate::SignedHeader> {
        self.0
            .iter()
            .map(Delivery::header)
            .find(|header| header.head() == Some(*head))
    }
}

impl Chains for Holds<'_> {
    fn leads_to(&self, head: &ChainHead, ancestor: &ChainHead) -> Option<bool> {
        let mut at = *head;
        while at.number > ancestor.number {
            let Place::Next(link) = &self.at(&at)?.fields().place else {
                return Some(false);
            };
            at = self
                .0
                .iter()
                .find(|entry| entry.header().id() == link.previous())?
                .header()
                .head()?;
        }
        Some(at == *ancestor)
    }

    fn holds(&self, head: &ChainHead) -> bool {
        self.at(head).is_some()
    }
}

/// A removal keeps its word: it names every receipted entry that it cuts, or
/// it cuts none.
#[test]
#[allow(clippy::too_many_lines)]
fn a_removal_of_a_key_says_which_receipts_it_cuts() -> Outcome {
    let nodes = voters(&[1, 2, 3])?;
    let root = thing("thing");
    let entries = chain(None, 3, 1)?;
    let at = |index| head_of(&entries, index);
    let fork = chain(Some(at(0)?), 1, 2)?;
    let side = head_of(&fork, 0)?;
    let removes = |cut,
                   last: Vec<ChainHead>,
                   stated: &[(u8, &StatedReceipts)],
                   held: &[Delivery],
                   bound: &[ChainHead]| {
        let stated = stated
            .iter()
            .map(|(seed, part)| (states(*seed, std::slice::from_ref(*part)), (*part).clone()))
            .collect();
        KeyRemoval::new(key(9).public(), cut, last, stated).verify(
            owner(),
            root,
            first_list(),
            &nodes,
            bound,
            &Holds(held),
        )
    };
    let third = receipts(root, vec![at(2)?]);
    let second = receipts(root, vec![at(1)?]);
    let on_the_side = receipts(root, vec![side]);
    let keeps = || Cut::KeepsFinished;
    let whole = [(1, &third), (2, &second)];

    assert_eq!(
        removes(keeps(), vec![at(2)?], &whole, &entries, &[]),
        Ok(())
    );
    // A voter without the entries cannot judge it, and does not refuse it.
    assert_eq!(
        removes(keeps(), vec![at(2)?], &whole, &[], &[]),
        Err(RemovalRefused::EntriesMissing(at(2)?))
    );
    assert_eq!(
        removes(keeps(), vec![at(1)?], &whole, &entries, &[]),
        Err(RemovalRefused::CutsFinished(at(2)?))
    );
    assert_eq!(
        removes(Cut::Here(vec![at(2)?]), vec![at(1)?], &whole, &entries, &[]),
        Ok(())
    );
    for listed in [Vec::new(), vec![at(1)?, at(2)?]] {
        assert_eq!(
            removes(Cut::Here(listed), vec![at(1)?], &whole, &entries, &[]),
            Err(RemovalRefused::NotListed)
        );
    }
    // Two branches with receipts each keep a last entry. What a change of the
    // list bound counts as a receipt does.
    let both: Vec<_> = entries.iter().chain(&fork).cloned().collect();
    let two_sides = [(1, &third), (2, &on_the_side)];
    assert_eq!(
        removes(keeps(), vec![at(2)?, side], &two_sides, &both, &[]),
        Ok(())
    );
    for (stated, bound) in [(&two_sides, &[][..]), (&whole, &[side])] {
        assert_eq!(
            removes(keeps(), vec![at(2)?], stated, &both, bound),
            Err(RemovalRefused::CutsFinished(side))
        );
    }

    assert!(matches!(
        removes(keeps(), vec![at(2)?], &[(1, &third)], &entries, &[]),
        Err(RemovalRefused::NotStated(MajorityRefused::Minority { .. }))
    ));
    let of_another = receipts(thing("other"), vec![at(2)?]);
    assert_eq!(
        removes(
            keeps(),
            vec![at(2)?],
            &[(1, &third), (2, &of_another)],
            &entries,
            &[]
        ),
        Err(RemovalRefused::NotShown(node(2)))
    );
    let other_chain = ChainHead {
        chain: ChainId::of(&key(8).public(), &root),
        ..at(2)?
    };
    assert_eq!(
        removes(keeps(), vec![other_chain], &whole, &entries, &[]),
        Err(RemovalRefused::OtherChain)
    );
    Ok(())
}

/// What a change of the list and a removal hold has one order.
#[test]
fn what_a_decision_holds_is_named_once_in_order() -> Outcome {
    let nodes = voters(&[1, 2])?;
    let accepts = |seed: u8| {
        Acceptance::sign(
            owner(),
            first_list(),
            &nodes,
            &member(seed, VOTER),
            MARK,
            &key(seed),
        )
    };
    let part = receipts(thing("thing"), vec![head("one", 1)?, head("two", 2)?]);
    let parts = std::slice::from_ref(&part);
    let swap = |bytes: &[u8]| -> Result<Vec<u8>, Box<dyn Error>> {
        replace(
            bytes,
            node(2).to_string().as_bytes(),
            node(1).to_string().as_bytes(),
        )
    };
    let one = voters(&[1])?;
    let list =
        |accepted, stated| Act::List(Box::new(ListChange::new(one.clone(), accepted, stated)));
    let beside = Act::Beside(Beside::new(vec![
        (node(1), part.clone()),
        (node(2), part.clone()),
    ]));
    let removal = Act::Removal(Box::new(KeyRemoval::new(
        key(9).public(),
        Cut::KeepsFinished,
        vec![head("one", 1)?],
        vec![
            (states(1, parts), part.clone()),
            (states(2, parts), part.clone()),
        ],
    )));
    for (act, why) in [
        (
            list(vec![accepts(1), accepts(2)], Vec::new()),
            "acceptances are ordered by voter",
        ),
        (
            list(Vec::new(), vec![states(1, parts), states(2, parts)]),
            "statements are ordered by voter",
        ),
        (beside, "the receipts stated are ordered by voter"),
        (removal, "statements are ordered by voter"),
    ] {
        let whole = decision(vec![Leaf {
            root: thing("thing"),
            last_in_root: first_list(),
            act,
        }])?;
        let message = Message::Decisions {
            owner: owner(),
            above: vec![Finished {
                proof: Proof::new(round(1, 1), Vec::new()),
                decision: whole,
            }],
            more: false,
        };
        assert_eq!(Message::decode(&message.encode())?, message);
        let read = Message::decode(&swap(&message.encode())?);
        assert_eq!(read, Err(Malformed::Invalid(why)));
    }
    Ok(())
}

fn messages() -> Result<Vec<Message>, Box<dyn Error>> {
    let term = term();
    let root = thing("thing");
    let x = decision(vec![
        changes(root, motion("note", "x")?),
        changes(
            root,
            reads::level(&[("package-one", 2), ("package-two", 3)], &[1, 2])?,
        ),
    ])?;
    let below = finished(&decision(Vec::new())?, &[1, 2]);
    let kept = Kept {
        round: round(1, 1),
        decision: x.id(),
    };
    let promise = term.promise(node(2), first_list(), Some(kept), MARK, &key(2));
    let vote = vote(&term.ballot(x.id()), 1);
    let nodes = voters(&[1, 2])?.recovered_by(vec![key(7).public()])?;
    let part = receipts(root, vec![head("one", 1)?]);
    let stated = reads::level(&[("package-one", 2)], &[1])?.ready;
    let (owner, finished) = (owner(), first_list());
    let ask = |wants| Message::Ask {
        owner,
        finished,
        wants,
    };
    let says = |said| Message::Stated {
        owner,
        finished,
        admission: admission(7),
        said,
    };
    let mut all = vec![
        Message::Prepare { term, finished },
        Message::Promised {
            term,
            promise,
            kept: Some(Box::new(x.clone())),
        },
        Message::Promised {
            term,
            promise: term.promise(node(1), first_list(), None, MARK, &key(1)),
            kept: None,
        },
        Message::Propose(Box::new(Proposal {
            term,
            promises: vec![promise],
            vote,
            decision: x.clone(),
        })),
        Message::Voted {
            term,
            decision: x.id(),
            vote,
        },
        Message::Outranked {
            term,
            own: Some(term.round),
        },
        Message::Outranked { term, own: None },
        Message::Decisions {
            owner,
            above: vec![below],
            more: true,
        },
        Message::Behind {
            owner,
            finished,
            admission: admission(7),
        },
        ask(Wants::default()),
        ask(Wants {
            receipts: Some([root].into()),
            reads: BTreeMap::from([(root, vec!["package-one".into(), "package-two".into()])]),
            accepts: Some(nodes.clone()),
        }),
        says(Said::default()),
        says(Said {
            receipts: Some((states(1, std::slice::from_ref(&part)), vec![part])),
            reads: stated.into_iter().map(|stated| (root, stated)).collect(),
            acceptance: Some(Acceptance::sign(
                owner,
                finished,
                &nodes,
                &member(1, VOTER),
                MARK,
                &key(1),
            )),
        }),
    ];
    all.extend(handed_over(x.id(), x.step(), finished)?);
    Ok(all)
}

/// The messages that hand over entries, and the way down the line.
fn handed_over(
    from: DecisionId,
    step: StepDown,
    finished: DecisionId,
) -> Result<Vec<Message>, Box<dyn Error>> {
    let owner = owner();
    Ok(vec![
        Message::Lacks {
            owner,
            head: head("one", 2)?,
            after: Some(head("one", 1)?),
        },
        Message::Entries {
            owner,
            head: head("one", 2)?,
            entries: chain(None, 2, 1)?,
        },
        Message::Leads {
            owner,
            from,
            to: finished,
        },
        Message::Way {
            owner,
            from,
            steps: vec![step],
        },
    ])
}

/// A step down gives the name of the decision that it is from, and of no other.
#[test]
fn a_step_down_names_the_decision_above() -> Outcome {
    let whole = decision(vec![changes(thing("thing"), motion("note", "x")?)])?;
    let other = decision(vec![changes(thing("thing"), motion("note", "y")?)])?;
    assert_eq!(whole.step().below, whole.below());
    assert_eq!(whole.step().from(owner()), whole.id());
    assert_ne!(other.step().from(owner()), whole.id());
    let moved = StepDown {
        below: other.id(),
        ..whole.step()
    };
    assert_ne!(moved.from(owner()), whole.id());
    Ok(())
}

/// What a node writes down of the lists that it follows is found by its name.
#[test]
fn the_next_list_is_noted_by_the_list_before() -> Outcome {
    let next = NextList {
        list: first_list(),
        next: decision_id("next"),
    };
    assert_eq!(NextList::of_name(&next.name())?, Some(next.list));
    let other = OtherList::name(&next.next);
    assert!(OtherList::is_name(&other));
    assert_eq!(NextList::of_name(&other)?, None);
    assert!(!OtherList::is_name(&next.name()));
    Ok(())
}

/// Every message has one form in bytes. The vector is the hash of all of
/// them, one after another.
#[test]
fn messages_reproduce_their_vector() -> Outcome {
    let mut all = Vec::new();
    for message in messages()? {
        assert_eq!(message.owner(), owner());
        let bytes = message.encode();
        assert_eq!(Message::decode(&bytes)?, message);
        for end in 0..bytes.len() {
            let part = bytes.get(..end).ok_or("a part")?;
            assert!(Message::decode(part).is_err());
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(Message::decode(&longer).is_err());
        all.extend(bytes);
    }
    assert_eq!(
        Digest::of("vector", &all).to_string(),
        "blake3:c5ae144f71f9daf1c2f3a942f8a1b1e212bb0c9bd5f40145ce4b1ef49695a84e"
    );
    Ok(())
}

/// The packages that a proposer asks about have one order, and so have those
/// that a voter reads.
#[test]
fn packages_are_named_once_in_order() -> Outcome {
    let root = thing("thing");
    for packages in [vec!["two".into(), "one".into()], vec!["one".into(); 2]] {
        let ask = Message::Ask {
            owner: owner(),
            finished: first_list(),
            wants: Wants {
                reads: BTreeMap::from([(root, packages)]),
                ..Wants::default()
            },
        };
        assert_eq!(
            Message::decode(&ask.encode()),
            Err(Malformed::Invalid("packages are ordered"))
        );
    }
    let level = reads::level(&[("bbb", 1), ("ccc", 1)], &[1, 2])?;
    let stated = Message::Stated {
        owner: owner(),
        finished: first_list(),
        admission: admission(7),
        said: Said {
            reads: level
                .ready
                .iter()
                .map(|stated| (root, stated.clone()))
                .collect(),
            ..Said::default()
        },
    };
    assert_eq!(
        Message::decode(&replace(&stated.encode(), b"bbb", b"ddd")?),
        Err(Malformed::Invalid("packages are ordered"))
    );
    let whole = decision(vec![changes(root, level)])?;
    let read = decided_after(&whole, |bytes| {
        replace(
            bytes,
            node(2).to_string().as_bytes(),
            node(1).to_string().as_bytes(),
        )
    })?;
    assert_eq!(
        read,
        Err(Malformed::Invalid(
            "what the voters read is ordered by voter"
        ))
    );
    Ok(())
}

/// What a voter keeps is read back whole, or not at all.
fn survives<T: PartialEq + std::fmt::Debug>(
    kept: &T,
    bytes: &[u8],
    decode: impl Fn(&[u8]) -> Result<T, Malformed>,
) -> Outcome {
    assert_eq!(decode(bytes)?, *kept);
    for at in 0..bytes.len() {
        let mut damaged = bytes.to_vec();
        *damaged.get_mut(at).ok_or("a byte")? ^= 1;
        assert!(decode(&damaged).is_err(), "byte {at}");
    }
    Ok(())
}

/// Of two admissions of one disk the later is the greater, also when the clock
/// was set back or stands still. Of two copies of a disk the time decides.
#[test]
fn a_new_admission_is_the_greater_one() {
    let old = admission(9);
    for now in [0, 5, 6] {
        let new = old.next(WallTime(now), [0; 16]);
        assert!(new > old, "at {now}");
    }
    let before = old.next(WallTime(100), [9; 16]);
    assert!(old.next(WallTime(200), [0; 16]) > before);
}

#[test]
fn what_a_voter_keeps_survives_or_is_refused() -> Outcome {
    let x = decision(vec![changes(thing("thing"), motion("note", "x")?)])?;
    let own = OwnRound {
        list: first_list(),
        round: round(1, 1),
    };
    let kept = KeptVote {
        round: round(1, 1),
        decision: x.clone(),
        since: WallTime(7),
    };
    let done = finished(&x, &[1, 2]);
    let admission = admission(3);
    survives(&own, &own.encode(), OwnRound::decode)?;
    survives(&kept, &kept.encode(), KeptVote::decode)?;
    survives(&done, &done.encode(), Finished::decode)?;
    survives(&x.id(), &x.id().encode(), DecisionId::decode)?;
    survives(&MARK, &MARK.encode(), Mark::decode)?;
    survives(&admission, &admission.encode(), Admission::decode)?;
    let all = [
        own.encode(),
        kept.encode(),
        done.encode(),
        x.id().encode(),
        MARK.encode(),
        admission.encode(),
    ];
    assert_eq!(
        Digest::of("vector", &all.concat()).to_string(),
        "blake3:73a7dfe7d32f56184f052a996c9e7a49c270662607ed6573c1039eb32581d571"
    );
    // One kind is never read as another.
    for (at, bytes) in all.iter().enumerate() {
        let read = [
            OwnRound::decode(bytes).is_ok(),
            KeptVote::decode(bytes).is_ok(),
            Finished::decode(bytes).is_ok(),
            DecisionId::decode(bytes).is_ok(),
            Mark::decode(bytes).is_ok(),
            Admission::decode(bytes).is_ok(),
        ];
        let which: Vec<_> = (0..read.len())
            .filter(|kind| read.get(*kind) == Some(&true))
            .collect();
        assert_eq!(which, vec![at]);
    }
    Ok(())
}

/// Each thing that a voter keeps stands under a name of its own, for each
/// owner, and the name tells what it is.
#[test]
fn what_a_voter_keeps_has_a_name_that_tells_what_it_is() -> Outcome {
    let other = PrincipalId(digest("other"));
    let kinds = [Keeps::Round, Keeps::Vote, Keeps::Statement];
    let mut names = vec![MARK.name(), Admission::NAME.to_vec()];
    for owner in [owner(), other] {
        for kind in kinds {
            let name = kind.name(owner);
            assert_eq!(Keeps::of_name(&name)?, Some((kind, owner)));
            assert_eq!(Finished::place_of(&name)?, None);
            names.push(name);
        }
        for place in [1, 2, u64::MAX] {
            let name = Finished::name(owner, place);
            assert_eq!(Finished::place_of(&name)?, Some((owner, place)));
            assert_eq!(Keeps::of_name(&name)?, None);
            names.push(name);
        }
    }
    let of_marks: Vec<_> = names.iter().filter(|name| Mark::is_name(name)).collect();
    assert_eq!(of_marks, vec![&MARK.name()]);
    let [other_start, later] = other_marks();
    assert_ne!(MARK.name(), other_start.name());
    assert_eq!(MARK.name(), later.name());
    let all = names.len();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), all);
    Ok(())
}

/// Vectors: what each signature of a voter is over, and the name of a
/// decision.
#[test]
fn what_a_voter_signs_reproduces_its_vectors() -> Outcome {
    let x = decision(vec![changes(thing("thing"), motion("note", "x")?)])?;
    let part = receipts(thing("thing"), vec![head("one", 1)?]);
    let accepted = Acceptance::sign(
        owner(),
        first_list(),
        &voters(&[1, 2])?,
        &member(1, VOTER),
        MARK,
        &key(1),
    );
    let promise = term().promise(node(1), first_list(), None, MARK, &key(1));
    for (what, found, vector) in [
        (
            "decision",
            x.id().to_string(),
            "decision-blake3:eac2302a099a4fe19b5eac3153508d2df2d41a6dc65b2d6bd58860a0583fe638",
        ),
        (
            "vote",
            vote(&term().ballot(x.id()), 1).signature.to_string(),
            "ed25519:ec9e52ea67fb0c58ca277e6bc2c77e1b18f4cc673e74a0ac3af387421e36c2ba17a841c4c296c9c81a6badce5788da74af80139f88408da189178d9b9a504105",
        ),
        (
            "promise",
            promise.signature.to_string(),
            "ed25519:af9925d846be1a6c40b4f644736e74ada4586eb84ff8bb3bd8c83dde30e7b929f0bdb34036b54717da726fa80e174600f48caee6c37cbbb2b2e179352fd6d308",
        ),
        (
            "statement",
            states(1, &[part]).signature.to_string(),
            "ed25519:89cee9192fedfde43b6c0f6a6217ae401247122f07e4b4405540c6d575a26705a35cce891ad63b3c1dc60921a1cba2a8f32bf610c0b30ce05f065dfc928fc10f",
        ),
        (
            "acceptance",
            accepted.signature.to_string(),
            "ed25519:c7861162c18a667a8e3a085d261dc9cc0b9f49058d8c28f2142e137843398798fdf738b0c86b319b72f7bd34f1d7698b942cb28c2cd9d2e2808d897f2b62b709",
        ),
    ] {
        assert_eq!(found, vector, "{what}");
    }
    Ok(())
}
