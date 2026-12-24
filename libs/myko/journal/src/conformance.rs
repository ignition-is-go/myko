//! One check of the journal contract, for every journal to run in its tests.

use myko_entry::{
    ActsBy, Authority, Change, Content, Delivery, Edit, Entry, FoundPrincipal, Group, Keypair,
    Link, ListVersion, Member, Millis, NodeId, NodeList, Opens, Place, Placed, PrincipalId, Roles,
    Root, RootKind, RuleSet, Salt, Seen, Signer as _, Signs, Starts, Subject, TypeName, Unsigned,
    Unverified, WallTime,
};

use crate::{Journal, Record, Shelf};

fn entry(key: &Keypair, place: Place, content: &Content, salt: u8) -> Entry {
    Unsigned::new(
        RuleSet::CURRENT,
        Starts(1),
        place,
        content,
        Salt([salt; 32]),
    )
    .sign(key)
}

fn change(writer: NodeId, owner: PrincipalId) -> Content {
    Content::Change(Box::new(Change {
        writer,
        made_for: owner,
        by: ActsBy::Designation(ListVersion::FIRST),
        group: Group([0; 16]),
        ty: TypeName::new("journal-check", "Note", 1),
        subject: Subject::Entity("note".into()),
        edit: Edit::Remove(Seen::default()),
        authority: Authority::Relaxed,
        fresh_proof: None,
        time: WallTime(0),
    }))
}

fn record(delivery: Delivery, shelf: Shelf) -> Result<Record, String> {
    let key = Keypair::from_seed(&[7; 32]).public();
    match Unverified::from(delivery)
        .verify(&key)
        .map_err(|unsound| unsound.to_string())?
        .placed()
    {
        Placed::Durable(durable) => Ok(Record::new(durable, shelf)),
        Placed::Transient(_) => Err("a chained entry was placed as transient".to_owned()),
    }
}

fn stored(entry: &Entry, shelf: Shelf) -> Result<Record, String> {
    record(Delivery::Full(entry.clone()), shelf)
}

fn expect(holds: bool, what: &str) -> Result<(), String> {
    if holds { Ok(()) } else { Err(what.to_owned()) }
}

struct Fixture {
    founding: Entry,
    second: Entry,
    /// A second entry with the number of `second`.
    branch: Entry,
}

fn fixture() -> Result<Fixture, String> {
    let key = Keypair::from_seed(&[7; 32]);
    let node = NodeId::of_first_key(&key.public());
    let nodes = NodeList::new(vec![Member {
        node,
        key: key.public(),
        roles: Roles {
            signs: Signs::Votes,
            hosts_proof_page: false,
        },
    }])
    .map_err(|error| error.to_string())?;
    let founding = entry(
        &key,
        Place::First {
            key: key.public(),
            opens: Opens::Founding(RootKind::Principal),
        },
        &Content::FoundPrincipal(FoundPrincipal {
            nodes,
            recovery: Vec::new(),
            undo_window: Millis(0),
        }),
        1,
    );
    let (Some(head), Some(Root::Principal(owner))) =
        (founding.header().head(), founding.header().founds())
    else {
        return Err("a principal founding did not found a principal".to_owned());
    };
    let link = Link::after(&head).ok_or("the chain has no second number")?;
    Ok(Fixture {
        second: entry(&key, Place::Next(link), &change(node, owner), 2),
        branch: entry(&key, Place::Next(link), &change(node, owner), 3),
        founding,
    })
}

/// Checks that a journal keeps the contract of [`Journal`].
///
/// `open` makes an empty journal. `reopen` closes the journal it is given and
/// opens the same storage again.
///
/// # Errors
///
/// Returns the first part of the contract the journal does not keep.
pub fn conformance<J: Journal>(
    open: impl FnOnce() -> J,
    reopen: impl Fn(J) -> J,
) -> Result<(), String> {
    let fail = |error: crate::JournalError| error.to_string();
    let Fixture {
        founding,
        second,
        branch,
    } = fixture()?;
    let chain = founding.header().chain();
    let two = second
        .header()
        .number()
        .ok_or("a linked entry has no number")?;

    let mut journal = open();
    expect(
        journal.start().map_err(fail)? == Starts(1),
        "the first start is not counted as 1",
    )?;
    journal
        .commit(vec![
            stored(&founding, Shelf::Accepted)?,
            record(Delivery::Withheld(second.header().clone()), Shelf::Accepted)?,
        ])
        .map_err(fail)?;

    let mut journal = reopen(journal);
    expect(
        journal.start().map_err(fail)? == Starts(2),
        "the start count did not survive a reopen",
    )?;
    expect(
        journal.entry(&founding.header().id()).map_err(fail)?
            == Some(stored(&founding, Shelf::Accepted)?),
        "a committed entry did not survive a reopen",
    )?;
    expect(
        journal.chains().map_err(fail)? == [chain]
            && journal.top(&chain).map_err(fail)? == Some(two),
        "the chain index does not show the chain and its highest number",
    )?;
    expect(
        matches!(
            journal.at(&chain, two).map_err(fail)?.as_slice(),
            [record] if matches!(record.delivery(), Delivery::Withheld(_))
        ),
        "a withheld header is not stored as a header alone",
    )?;

    journal
        .commit(vec![stored(&second, Shelf::Held)?])
        .map_err(fail)?;
    expect(
        journal.at(&chain, two).map_err(fail)? == [stored(&second, Shelf::Held)?],
        "a second commit of one entry did not replace its content and shelf",
    )?;

    journal
        .commit(vec![record(
            Delivery::Withheld(second.header().clone()),
            Shelf::Held,
        )?])
        .map_err(fail)?;
    expect(
        journal.at(&chain, two).map_err(fail)? == [stored(&second, Shelf::Held)?],
        "a withheld header replaced content already stored",
    )?;

    journal
        .commit(vec![stored(&branch, Shelf::Held)?])
        .map_err(fail)?;
    let mut both = vec![second.header().id(), branch.header().id()];
    both.sort();
    let found: Vec<_> = journal
        .at(&chain, two)
        .map_err(fail)?
        .iter()
        .map(|record| record.header().id())
        .collect();
    expect(
        found == both,
        "two entries with one number are not both kept, ordered by id",
    )?;
    expect(
        journal.top(&chain).map_err(fail)? == Some(two),
        "a fork changed the chain's highest number",
    )?;
    expect(
        journal.forks().map_err(fail)? == [(chain, two)],
        "the place that holds two entries is not listed as a fork",
    )?;
    let aside: Vec<_> = journal
        .set_aside()
        .map_err(fail)?
        .iter()
        .map(|record| record.header().id())
        .collect();
    expect(
        aside == both,
        "the entries off the accepted shelf are not listed, ordered by id",
    )?;
    sheds_and_notes(journal, reopen, &second, &branch)
}

/// A shed entry is a header from then on, and notes are kept by key.
fn sheds_and_notes<J: Journal>(
    mut journal: J,
    reopen: impl Fn(J) -> J,
    second: &Entry,
    branch: &Entry,
) -> Result<(), String> {
    let fail = |error: crate::JournalError| error.to_string();
    journal
        .shed(vec![stored(second, Shelf::Accepted)?])
        .map_err(fail)?;
    let (first_key, second_key) = (b"one".to_vec(), b"two".to_vec());
    journal
        .note(vec![
            (second_key.clone(), Some(b"b".to_vec())),
            (first_key.clone(), Some(b"a".to_vec())),
        ])
        .map_err(fail)?;
    let mut journal = reopen(journal);
    expect(
        journal.entry(&second.header().id()).map_err(fail)?
            == Some(record(
                Delivery::Withheld(second.header().clone()),
                Shelf::Accepted,
            )?),
        "shedding an entry did not leave its header alone on the shelf given",
    )?;
    expect(
        journal.entry(&branch.header().id()).map_err(fail)? == Some(stored(branch, Shelf::Held)?),
        "shedding one entry changed another",
    )?;
    expect(
        journal.notes().map_err(fail)?
            == [
                (first_key.clone(), b"a".to_vec()),
                (second_key.clone(), b"b".to_vec()),
            ],
        "the notes did not survive a reopen, ordered by key",
    )?;
    journal
        .note(vec![
            (first_key, None),
            (second_key.clone(), Some(b"c".to_vec())),
        ])
        .map_err(fail)?;
    expect(
        journal.notes().map_err(fail)? == [(second_key, b"c".to_vec())],
        "a note was not replaced or removed",
    )
}
