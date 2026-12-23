//! The entry format as its users see it: ids, the one byte form, and the two
//! proofs of agreement.

#![allow(clippy::panic_in_result_fn)]

use std::error::Error;

use myko_entry::{
    Content, Delivery, Durable, Entry, FoundPrincipal, FoundThing, KeylessId, Keypair, Link,
    ListChangeRefused, ListProposal, ListVersion, MajorityRefused, Malformed, Member, Millis,
    NodeId, NodeList, Opens, Place, Placed, PrincipalId, PublicKey, Roles, Root, RootKind, RuleSet,
    Salt, Signer as _, Signs, Starts, TypeName, Unsigned, Unsound, Unverified, stored,
    stored::StoredRefused,
};

type Outcome = Result<(), Box<dyn Error>>;

const VOTER: Roles = Roles {
    signs: Signs::Votes,
    hosts_proof_page: false,
};

fn key(seed: u8) -> Keypair {
    Keypair::from_seed(&[seed; 32])
}

fn member(seed: u8) -> Member {
    Member {
        node: NodeId::of_first_key(&key(seed).public()),
        key: key(seed).public(),
        roles: VOTER,
    }
}

fn list(seeds: &[u8]) -> Result<NodeList, Box<dyn Error>> {
    Ok(NodeList::new(seeds.iter().copied().map(member).collect())?)
}

fn found(founder: u8, salt: u8) -> Result<(PrincipalId, Entry), Box<dyn Error>> {
    let content = Content::FoundPrincipal(FoundPrincipal {
        nodes: list(&[founder])?,
        recovery: Vec::new(),
        undo_window: Millis(0),
    });
    let place = Place::First {
        key: key(founder).public(),
        opens: Opens::Founding(RootKind::Principal),
    };
    let entry = Unsigned::new(
        RuleSet::CURRENT,
        Starts(1),
        place,
        &content,
        Salt([salt; 32]),
    )
    .sign(&key(founder));
    match entry.header().founds() {
        Some(Root::Principal(id)) => Ok((id, entry)),
        _ => Err("a principal founding founds a principal".into()),
    }
}

/// `bytes` with the one place that holds `from` changed to `to`, as an
/// attacker edits a delivery on the wire.
fn splice(bytes: &[u8], from: &str, to: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    let (from, to) = (from.as_bytes(), to.as_bytes());
    let at = bytes
        .windows(from.len())
        .position(|window| window == from)
        .ok_or("the bytes do not hold the text")?;
    let mut spliced = bytes.to_vec();
    spliced.splice(at..at.saturating_add(from.len()), to.iter().copied());
    Ok(spliced)
}

/// The published vectors of the id rules. The keys are the first two test
/// keys of RFC 8032.
#[test]
fn ids_reproduce_the_published_vectors() -> Outcome {
    for (key_text, node_id) in [
        (
            "ed25519:d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "node-blake3:3b5ca63dbc3da44540f46843daf9052cf6b46b02ee778ded60ed4a7df6f83bd6",
        ),
        (
            "ed25519:3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "node-blake3:967472277de4a3c1873e1f6a6f8d3c0cd870209546de8bd3dcff9dd12076ff12",
        ),
    ] {
        let key = PublicKey::parse(key_text)?;
        assert_eq!(key.to_string(), key_text);
        assert_eq!(NodeId::of_first_key(&key).to_string(), node_id);
    }

    let keyless = KeylessId::of("3f2b8c1e-5d4a-4e6b-9a7c-0d1e2f3a4b5c", "caf\u{e9}", &[])?;
    assert_eq!(
        keyless.to_string(),
        "keyless-blake3:de7b5f42d1964c71c02b325e65bf89e6349531881298793dca08206162853593"
    );
    assert_eq!(KeylessId::parse(&keyless.to_string())?, keyless);
    for (machine, service) in [("", "service"), ("machine", ""), ("machine", "ser\nvice")] {
        assert!(matches!(
            KeylessId::of(machine, service, &[]),
            Err(Malformed::Invalid(_))
        ));
    }
    Ok(())
}

#[test]
fn a_founding_gives_an_id_that_only_its_own_bytes_give() -> Outcome {
    let (id, entry) = found(1, 1)?;
    let (same_again, _) = found(1, 1)?;
    let (other_salt, _) = found(1, 2)?;
    let (other_founder, _) = found(2, 1)?;
    assert_eq!(id, same_again);
    assert_ne!(id, other_salt);
    assert_ne!(id, other_founder);
    // NOTE(ts): the founded id leaves the signature out and the entry id
    // takes it in, so the two never have the same digits.
    let digits = |text: String| text.rsplit(':').next().map(str::to_owned);
    assert_ne!(
        digits(id.to_string()),
        digits(entry.header().id().to_string())
    );
    Ok(())
}

#[test]
fn a_delivery_reads_back_and_keeps_its_id() -> Outcome {
    let (_, entry) = found(1, 1)?;
    let key = key(1).public();
    for delivery in [
        Delivery::Full(entry.clone()),
        Delivery::Withheld(entry.header().clone()),
    ] {
        let read = Unverified::decode(&delivery.encode())?.verify(&key)?;
        assert_eq!(read.delivery(), &delivery);
        assert_eq!(read.header().id(), entry.header().id());
    }
    Ok(())
}

#[test]
fn a_delivery_is_refused_unless_it_is_the_bytes_that_were_signed() -> Outcome {
    let (_, entry) = found(1, 1)?;
    let bytes = Delivery::Full(entry.clone()).encode();

    let mut longer = bytes.clone();
    longer.push(0);
    assert!(matches!(
        Unverified::decode(&longer),
        Err(Malformed::Trailing(_))
    ));

    let other_key = key(2).public();
    assert_eq!(
        Unverified::decode(&bytes)?.verify(&other_key),
        Err(Unsound::BadSignature)
    );

    let unsigned = Unsigned::new(
        RuleSet::CURRENT,
        Starts(1),
        entry.header().fields().place,
        &Content::FoundThing(FoundThing {
            owner: found(2, 2)?.0,
            ty: TypeName::new("format-test", "Thing", 1),
        }),
        Salt([3; 32]),
    );
    // An attacker moves a real signature onto other bytes, as bytes.
    let other = unsigned.sign(&key(1));
    let swapped = splice(
        &Delivery::Full(other.clone()).encode(),
        &other.header().signature().to_string(),
        &entry.header().signature().to_string(),
    )?;
    assert_eq!(
        Unverified::decode(&swapped)?.verify(&key(1).public()),
        Err(Unsound::BadSignature)
    );
    Ok(())
}

#[test]
fn a_founding_is_the_content_of_a_founding_place_and_of_no_other() -> Outcome {
    let (owner, founding) = found(1, 1)?;
    let head = founding.header().head().ok_or("a founding is a head")?;
    let link = Link::after(&head).ok_or("the chain has a second number")?;
    let misplaced = Unsigned::new(
        RuleSet::CURRENT,
        Starts(1),
        Place::Next(link),
        &Content::FoundThing(FoundThing {
            owner,
            ty: TypeName::new("format-test", "Thing", 1),
        }),
        Salt([2; 32]),
    )
    .sign(&key(1));
    assert!(founding.open().is_ok());
    assert!(matches!(misplaced.open(), Err(Malformed::Invalid(_))));
    Ok(())
}

#[test]
fn a_node_list_changes_only_when_both_lists_agree() -> Outcome {
    let (owner, _) = found(1, 1)?;
    let old = list(&[1, 2, 3])?;
    let proposal = ListProposal {
        owner,
        from: ListVersion::FIRST,
        nodes: list(&[3, 4, 5])?,
    };
    let outgoing: Vec<_> = [1, 2]
        .map(|seed| proposal.outgoing(member(seed).node, Vec::new(), &key(seed)))
        .into();
    let incoming: Vec<_> = [4, 5]
        .map(|seed| proposal.incoming(member(seed).node, &outgoing, &key(seed)))
        .into();

    let both = proposal.clone().signed(outgoing.clone(), incoming.clone());
    assert_eq!(both.verify(&old), Ok(()));
    assert!(matches!(
        proposal
            .clone()
            .signed(outgoing.clone(), Vec::new())
            .verify(&old),
        Err(ListChangeRefused::New(MajorityRefused::Minority { .. }))
    ));
    assert!(matches!(
        proposal.clone().signed(Vec::new(), incoming).verify(&old),
        Err(ListChangeRefused::Old(MajorityRefused::Minority { .. }))
    ));

    // A new voter that signed before it held what the old signers carried
    // signed other bytes, and its vote does not count.
    let early: Vec<_> = [4, 5]
        .map(|seed| proposal.incoming(member(seed).node, &[], &key(seed)))
        .into();
    assert!(matches!(
        proposal.signed(outgoing, early).verify(&old),
        Err(ListChangeRefused::New(MajorityRefused::BadSignature(_)))
    ));
    Ok(())
}

/// A founding of key 1 and the entry after it, both verified and numbered.
fn stored_pair() -> Result<[Durable; 2], Box<dyn Error>> {
    let (_, first) = found(1, 1)?;
    let head = first.header().head().ok_or("a founding heads its chain")?;
    let next = Unsigned::new(
        RuleSet::CURRENT,
        Starts(1),
        Place::Next(Link::after(&head).ok_or("the chain is full")?),
        &Content::FoundThing(FoundThing {
            owner: found(2, 2)?.0,
            ty: TypeName::new("format-test", "Thing", 1),
        }),
        Salt([5; 32]),
    )
    .sign(&key(1));
    let mut durable = Vec::new();
    for entry in [first, next] {
        let verified = Unverified::from(Delivery::Full(entry)).verify(&key(1).public())?;
        let Placed::Durable(one) = verified.placed() else {
            return Err("a linked entry is numbered".into());
        };
        durable.push(one);
    }
    durable.try_into().map_err(|_| "two entries".into())
}

/// `bytes` with the last byte of the first window equal to `within` flipped.
fn flip_in(bytes: &[u8], within: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let at = bytes
        .windows(within.len())
        .position(|window| window == within)
        .ok_or("the bytes do not hold the window")?;
    let mut flipped = bytes.to_vec();
    let last = flipped
        .get_mut(at.saturating_add(within.len()).saturating_sub(1))
        .ok_or("empty window")?;
    *last ^= 1;
    Ok(flipped)
}

#[test]
fn a_journal_reads_back_what_it_stored() -> Outcome {
    for durable in stored_pair()? {
        let id = durable.header().id();
        assert_eq!(
            stored::read_own_committed(&id, &durable.stored_bytes())?,
            durable
        );
        let withheld = Unverified::from(Delivery::Withheld(durable.header().clone()))
            .verify(&key(1).public())?;
        let Placed::Durable(withheld) = withheld.placed() else {
            return Err("a withheld entry is numbered".into());
        };
        assert_eq!(
            stored::read_own_committed(&id, &withheld.stored_bytes())?,
            withheld
        );
        let mut longer = durable.stored_bytes();
        longer.push(0);
        assert!(matches!(
            stored::read_own_committed(&id, &longer),
            Err(StoredRefused::Malformed(_))
        ));
    }
    Ok(())
}

#[test]
fn stored_bytes_are_read_back_only_as_the_entry_with_their_id() -> Outcome {
    let [first, next] = stored_pair()?;
    for (durable, salt) in [(&first, 1), (&next, 5)] {
        let id = durable.header().id();
        let bytes = durable.stored_bytes();
        let signature = durable.header().signature().to_string();
        let mut digits = signature.clone().into_bytes();
        if let Some(digit) = digits.last_mut() {
            *digit = if *digit == b'0' { b'1' } else { b'0' };
        }
        let flipped_signature = splice(&bytes, &signature, std::str::from_utf8(&digits)?)?;
        let flipped_header = flip_in(&bytes, durable.header().signed_bytes())?;
        let flipped_content = flip_in(&bytes, &[salt; 32])?;
        for damaged in [flipped_signature, flipped_header, flipped_content] {
            assert!(matches!(
                stored::read_own_committed(&id, &damaged),
                Err(StoredRefused::NotThisEntry)
            ));
        }
    }
    // Honest bytes of one entry under the id of another.
    assert_eq!(
        stored::read_own_committed(&first.header().id(), &next.stored_bytes()),
        Err(StoredRefused::NotThisEntry)
    );
    Ok(())
}
