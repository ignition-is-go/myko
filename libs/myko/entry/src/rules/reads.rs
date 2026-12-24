//! What the voters read, and what a change of a level carries of it.

use super::*;
use crate::{Following, SignedReads};

fn owner() -> PrincipalId {
    PrincipalId(digest("owner"))
}

fn thing(name: &str) -> Root {
    Root::Thing(ThingId(digest(name)))
}

/// The change that the statements here are for: the first of the level.
fn first() -> Following {
    Following {
        owner: owner(),
        root: thing("thing"),
        version: RecordVersion(0),
    }
}

fn signed(seed: u8, reads: &[(&str, u32)]) -> Result<SignedReads, Box<dyn Error>> {
    Ok(SignedReads::sign(
        &first(),
        node(seed),
        majors(reads)?,
        MARK,
        &key(seed),
    ))
}

/// A change of the level that `signers` said they read.
pub(super) fn level(to: &[(&str, u32)], signers: &[u8]) -> Result<Motion, Box<dyn Error>> {
    let (ty, subject) = Control::levels();
    let mut ready = signers
        .iter()
        .map(|seed| signed(*seed, to))
        .collect::<Result<Vec<_>, _>>()?;
    ready.sort_by_key(|stated| stated.voter);
    Ok(Motion {
        ty,
        subject,
        edit: stating(to)?,
        ready,
    })
}

fn with(ready: Vec<SignedReads>) -> Result<Motion, Box<dyn Error>> {
    Ok(Motion {
        ready,
        ..level(&[("one", 2), ("two", 3)], &[])?
    })
}

#[test]
fn a_statement_of_what_a_voter_reads_covers_every_field() -> Outcome {
    let nodes = voters(&[1, 2])?;
    let stated = signed(1, &[("one", 2)])?;
    assert!(stated.is_signed(&first(), &nodes));
    for another in [
        Following {
            owner: PrincipalId(digest("other")),
            ..first()
        },
        Following {
            root: thing("other"),
            ..first()
        },
        Following {
            version: RecordVersion(1),
            ..first()
        },
    ] {
        assert!(!stated.is_signed(&another, &nodes), "{another:?}");
    }
    assert!(!stated.is_signed(&first(), &voters(&[2])?));
    let only_receipts = NodeList::new(vec![member(1, RECEIPTS_ONLY), member(2, VOTER)])?;
    assert!(!stated.is_signed(&first(), &only_receipts));
    for reads in [&[("one", 3)][..], &[("two", 2)], &[("one", 2), ("two", 2)]] {
        let altered = SignedReads {
            reads: majors(reads)?,
            ..stated.clone()
        };
        assert!(!altered.is_signed(&first(), &nodes), "{reads:?}");
    }
    for mark in other_marks() {
        let altered = SignedReads {
            mark,
            ..stated.clone()
        };
        assert!(!altered.is_signed(&first(), &nodes), "{mark:?}");
    }
    let lent = SignedReads {
        voter: node(2),
        ..stated
    };
    assert!(!lent.is_signed(&first(), &nodes));
    Ok(())
}

/// Statements cover the packages of the change and no other, each at the
/// major it goes to or a later one, by a majority of the voters.
#[test]
fn a_level_needs_a_majority_that_says_it_reads_it() -> Outcome {
    let nodes = voters(&[1, 2, 3])?;
    let check = |ready| Ok::<_, Box<dyn Error>>(with(ready)?.verify_ready(&first(), &nodes));
    let whole = &[("one", 2), ("two", 3)][..];
    assert_eq!(check(vec![signed(1, whole)?, signed(2, whole)?])?, Ok(()));
    let later = &[("one", 9), ("two", 3)][..];
    assert_eq!(check(vec![signed(1, whole)?, signed(2, later)?])?, Ok(()));
    assert_eq!(
        check(vec![signed(1, whole)?])?,
        Err(MajorityRefused::Minority {
            signed: 1,
            voters: 3
        })
    );
    assert_eq!(
        check(vec![signed(1, whole)?, signed(1, whole)?])?,
        Err(MajorityRefused::VotedTwice(node(1)))
    );
    assert_eq!(
        check(vec![signed(1, whole)?, signed(4, whole)?])?,
        Err(MajorityRefused::NotAVoter(node(4)))
    );
    for short in [
        &[("one", 2), ("two", 2)][..],
        &[("one", 2)],
        &[("one", 2), ("three", 3)],
        &[("one", 2), ("three", 3), ("two", 3)],
    ] {
        assert_eq!(
            check(vec![signed(1, whole)?, signed(2, short)?])?,
            Err(MajorityRefused::DoesNotRead(node(2))),
            "{short:?}"
        );
    }
    let lent = SignedReads {
        voter: node(2),
        ..signed(1, whole)?
    };
    assert_eq!(
        check(vec![signed(1, whole)?, lent])?,
        Err(MajorityRefused::BadSignature(node(2)))
    );
    Ok(())
}

#[test]
fn only_a_level_carries_what_the_voters_read() -> Outcome {
    let nodes = voters(&[1])?;
    let other = Motion {
        ready: vec![signed(1, &[("one", 2)])?],
        ..motion("note", "x")?
    };
    assert_eq!(
        other.verify_ready(&first(), &nodes),
        Err(MajorityRefused::DoesNotRead(node(1)))
    );
    assert_eq!(motion("note", "x")?.verify_ready(&first(), &nodes), Ok(()));

    let names = (other.ty.clone(), other.subject.clone());
    assert_eq!(
        Control::of(&control(names, other.edit, a_level())),
        Err(Malformed::Invalid(
            "only a level carries what the voters read"
        ))
    );
    assert_eq!(
        Control::of(&control(
            Control::levels(),
            stating(&[("one", 2)])?,
            Authority::Strict(no_votes())
        )),
        Err(Malformed::Invalid(
            "a level is a decision with what the voters read"
        ))
    );
    Ok(())
}

/// Statements are for the one change that follows the version they name. So
/// they prove no later one, of whatever major.
#[test]
fn statements_prove_one_change() -> Outcome {
    let nodes = voters(&[1, 2, 3])?;
    let to = &[("one", 2)][..];
    let motion = level(to, &[1, 2])?;
    let root = term(&motion).record.root();
    for (version, holds) in [(1, true), (2, false), (3, false)] {
        let verified =
            finished(&motion, version, &[1, 2]).verify(owner(), root, &nodes, ListVersion::FIRST);
        assert_eq!(verified.is_ok(), holds, "version {version}: {verified:?}");
    }
    Ok(())
}

/// The votes for a level hold whichever statements travel with it.
#[test]
fn the_hash_leaves_out_what_the_voters_read() -> Outcome {
    let nodes = voters(&[1, 2, 3])?;
    let to = &[("one", 2)][..];
    let whole = finished(&level(to, &[1, 2])?, 1, &[1, 2]);
    let root = term(&whole.motion).record.root();
    let verify = |finished: &Finished| finished.verify(owner(), root, &nodes, ListVersion::FIRST);
    assert_eq!(verify(&whole), Ok(()));
    let other = Finished {
        motion: level(to, &[2, 3])?,
        ..whole.clone()
    };
    assert_eq!(other.motion.hash(), whole.motion.hash());
    assert_eq!(verify(&other), Ok(()));
    let bare = Finished {
        motion: level(to, &[])?,
        ..whole
    };
    assert_eq!(
        verify(&bare),
        Err(MajorityRefused::Minority {
            signed: 0,
            voters: 3
        })
    );
    Ok(())
}

/// Statements have one order, and so have the packages in one and in a
/// question.
#[test]
fn what_the_voters_read_is_named_once_in_order() -> Outcome {
    let ascending = level(&[("one", 2)], &[1, 2])?;
    let term = term(&ascending);
    let shown = |ready| {
        let latest = LatestVote {
            record: RecordVersion(1),
            list: term.list,
            round: term.round,
            change: ascending.hash(),
        };
        Message::Promised {
            term: term.clone(),
            promised: Box::new(Promised {
                promise: term.promise(node(1), Some(latest), MARK, &key(1)),
                motion: Some(Motion {
                    ready,
                    ..ascending.clone()
                }),
                finished: None,
            }),
        }
    };
    assert!(Message::decode(&shown(ascending.ready.clone()).encode()).is_ok());
    let mut descending = ascending.ready.clone();
    descending.reverse();
    let first = ascending.ready.iter().take(1);
    let twice = first.clone().chain(first).cloned().collect();
    for ready in [descending, twice] {
        assert_eq!(
            Message::decode(&shown(ready).encode()),
            Err(Malformed::Invalid(
                "what the voters read is ordered by voter"
            ))
        );
    }
    for packages in [vec!["two".into(), "one".into()], vec!["one".into(); 2]] {
        let ask = Message::AskReads {
            term: term.clone(),
            packages,
            below: None,
        };
        assert_eq!(
            Message::decode(&ask.encode()),
            Err(Malformed::Invalid("packages are ordered"))
        );
    }
    let stated = Message::Reads {
        term: term.clone(),
        stated: Some(signed(1, &[("bbb", 1), ("ccc", 1)])?),
    };
    let swapped = replace(&stated.encode(), b"bbb", b"ddd")?;
    assert_eq!(
        Message::decode(&swapped),
        Err(Malformed::Invalid("packages are ordered"))
    );
    Ok(())
}

/// Vector: what a voter signs of what it reads.
#[test]
fn a_statement_of_what_a_voter_reads_reproduces_its_vector() -> Outcome {
    let stated = signed(1, &[("package-one", 2), ("package-two", 0x0102_0304)])?;
    assert_eq!(
        stated.signature.to_string(),
        "ed25519:e20a52d3902c6f6fb07eac9c767e16549f395c6efbb77c48c186dac9693b6f933555ff6e11752bfb910d9fb4eeb4b3190b97b935a3954f38b6b918026b69ef06"
    );
    Ok(())
}
