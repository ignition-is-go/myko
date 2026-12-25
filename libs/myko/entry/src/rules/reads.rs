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
        last: first_list(),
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
        .map(|seed| signed(*seed, to).map(SignedReads::sealed))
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
            last: DecisionId(digest("other")),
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
            mark: mark.into(),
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
            Authority::Strict(Box::new(unproved()))
        )),
        Err(Malformed::Invalid(
            "a level is a decision with what the voters read"
        ))
    );
    Ok(())
}

/// Vector: what a voter signs of what it reads.
#[test]
fn a_statement_of_what_a_voter_reads_reproduces_its_vector() -> Outcome {
    let stated = signed(1, &[("package-one", 2), ("package-two", 0x0102_0304)])?;
    assert_eq!(
        stated.signature.to_string(),
        "ed25519:a9fb3cda92315cea015d0c564165eeaeb62649a125317f596308413d99856663f9c17227e78b0f02805b901d51ef161228a600016349f605fff0447ca4312400"
    );
    Ok(())
}
