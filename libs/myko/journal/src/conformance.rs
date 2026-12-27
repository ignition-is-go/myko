//! One check of the journal contract, for every journal to run in its tests.

use myko_entry::{
    ActsBy, Authority, Change, Content, Delivery, Edit, Entry, FoundPrincipal, Group, Keypair,
    Link, ListVersion, Member, Millis, NodeId, NodeList, Opens, Place, Placed, PrincipalId, Roles,
    Root, RootKind, RuleSet, Salt, Seen, Signer as _, Signs, Starts, Subject, TypeName, Unsigned,
    Unverified, WallTime,
};

use crate::{Journal, Note, NoteEdit, Ordered, Position, Record, Shelf};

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
        origin: None,
        ty: TypeName::new("journal-check", "Note", 1),
        subject: Subject::Entity("note".into()),
        edit: Edit::Remove(Seen::default()),
        authority: Authority::Relaxed,
        fresh_proof: None,
        time: WallTime(0),
    }))
}

fn record(delivery: Delivery, shelf: Shelf) -> Result<Record, String> {
    record_of(7, delivery, shelf)
}

fn record_of(seed: u8, delivery: Delivery, shelf: Shelf) -> Result<Record, String> {
    let key = Keypair::from_seed(&[seed; 32]).public();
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
    /// The entry after `second`.
    third: Entry,
}

fn fixture() -> Result<Fixture, String> {
    fixture_of(7)
}

/// The first entries of the chain that the key of `seed` founds.
fn fixture_of(seed: u8) -> Result<Fixture, String> {
    let key = Keypair::from_seed(&[seed; 32]);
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
    let second = entry(&key, Place::Next(link), &change(node, owner), 2);
    let after = second
        .header()
        .head()
        .and_then(|head| Link::after(&head))
        .ok_or("the chain has no third number")?;
    Ok(Fixture {
        third: entry(&key, Place::Next(after), &change(node, owner), 4),
        second,
        branch: entry(&key, Place::Next(link), &change(node, owner), 3),
        founding,
    })
}

fn note(name: &[u8], value: &[u8]) -> Note {
    Note {
        name: name.to_vec(),
        value: value.to_vec(),
    }
}

fn write_notes(journal: &mut impl Journal) -> Result<(), String> {
    for (name, value) in [("b", "first"), ("a", "one"), ("b", "second")] {
        journal
            .commit_noted(
                Vec::new(),
                vec![note(name.as_bytes(), value.as_bytes()).into()],
            )
            .map_err(|error| error.to_string())?;
    }
    // One commit takes the edits in their order.
    journal
        .commit_noted(
            Vec::new(),
            vec![
                note(b"c", b"gone").into(),
                NoteEdit::Remove(b"c".to_vec()),
                NoteEdit::Remove(b"never".to_vec()),
                NoteEdit::Remove(b"d".to_vec()),
                note(b"d", b"back").into(),
            ],
        )
        .map_err(|error| error.to_string())
}

fn expect_notes(journal: &impl Journal) -> Result<(), String> {
    expect(
        journal.notes().map_err(|error| error.to_string())?
            == [
                note(b"a", b"one"),
                note(b"b", b"second"),
                note(b"d", b"back"),
            ],
        "a note did not survive a reopen, or an edit did not replace or remove one",
    )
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
        ..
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

    write_notes(&mut journal)?;

    let mut journal = reopen(journal);
    expect_notes(&journal)?;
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
    )
}

/// The first `count` entries of the chain that the key of `seed` founds, each
/// as a record, and a second entry for each number above 1.
#[cfg(test)]
pub fn chain_of(seed: u8, count: usize) -> Result<Vec<(Record, Option<Record>)>, String> {
    let key = Keypair::from_seed(&[seed; 32]);
    let Fixture { founding, .. } = fixture_of(seed)?;
    let (Some(mut head), Some(Root::Principal(owner))) =
        (founding.header().head(), founding.header().founds())
    else {
        return Err("a principal founding did not found a principal".to_owned());
    };
    let node = NodeId::of_first_key(&key.public());
    let full = |entry: Entry| record_of(seed, Delivery::Full(entry), Shelf::Accepted);
    let mut chain = vec![(full(founding)?, None)];
    while chain.len() < count {
        let link = Link::after(&head).ok_or("the chain is full")?;
        let next = entry(&key, Place::Next(link), &change(node, owner), 2);
        let twin = entry(&key, Place::Next(link), &change(node, owner), 3);
        head = next.header().head().ok_or("an entry has no place")?;
        chain.push((full(next)?, Some(full(twin)?)));
    }
    Ok(chain)
}

fn position(at: u64) -> Result<Position, String> {
    Position::new(at).ok_or_else(|| "position 0".to_owned())
}

/// What `journal` gives for the positions from 1 on, as entry ids.
fn stored_order<J: Journal>(journal: &Ordered<J>) -> Result<Vec<String>, String> {
    let fail = |error: crate::JournalError| error.to_string();
    let mut found = Vec::new();
    for at in 1_u64.. {
        let Some(record) = journal.at_position(position(at)?).map_err(fail)? else {
            break;
        };
        let header = record.header();
        let back = journal
            .position_of(&header.chain(), record.number(), &header.id())
            .map_err(fail)?;
        expect(
            back == Some(position(at)?),
            "an entry does not have the position that gives it",
        )?;
        found.push(header.id().to_string());
    }
    let end = journal.end().map_err(fail)?.map_or(0, Position::get);
    expect(
        usize::try_from(end) == Ok(found.len()),
        "the end is not the last position that gives an entry",
    )?;
    Ok(found)
}

/// Checks that [`Ordered`] over a journal keeps the order in which entries
/// were stored, for every journal to run in its tests.
///
/// `open` makes an empty journal. `reopen` closes the journal it is given and
/// opens the same storage again.
///
/// # Errors
///
/// Returns the first part of the contract that does not hold.
#[allow(clippy::too_many_lines, reason = "one journal goes through all of it")]
pub fn order_conformance<J: Journal>(
    open: impl FnOnce() -> J,
    reopen: impl Fn(J) -> J,
) -> Result<(), String> {
    let fail = |error: crate::JournalError| error.to_string();
    let one = fixture_of(7)?;
    let two = fixture_of(8)?;
    let ids = |entries: &[&Entry]| -> Vec<String> {
        entries
            .iter()
            .map(|entry| entry.header().id().to_string())
            .collect()
    };

    // Stored before the order was kept: the chains by their ids.
    let mut plain = open();
    plain.start().map_err(fail)?;
    plain
        .commit(vec![
            record_of(8, Delivery::Full(two.founding.clone()), Shelf::Accepted)?,
            record_of(7, Delivery::Full(one.founding.clone()), Shelf::Accepted)?,
        ])
        .map_err(fail)?;
    let mut before = [&one.founding, &two.founding];
    before.sort_by_key(|entry| entry.header().chain());
    let mut expected = ids(&before);

    let mut journal = Ordered::new(reopen(plain));
    journal.start().map_err(fail)?;
    expect(
        stored_order(&journal)? == expected,
        "entries from before the order was kept are not in the order of their chains",
    )?;

    // A position is told before the commit, and holds after it.
    let second = record_of(7, Delivery::Full(one.second.clone()), Shelf::Accepted)?;
    let staged = journal.stage(std::slice::from_ref(&second)).map_err(fail)?;
    expect(
        staged == [position(3)?] && journal.end().map_err(fail)? == Position::new(2),
        "a waiting entry is not told the next position, or has it before its commit",
    )?;
    journal.commit(vec![second]).map_err(fail)?;
    expected.extend(ids(&[&one.second]));
    expect(
        stored_order(&journal)? == expected,
        "a committed entry does not have the position it was told",
    )?;

    // Two chains in one commit, in the order of the batch.
    journal
        .commit_noted(
            vec![
                record_of(
                    8,
                    Delivery::Withheld(two.second.header().clone()),
                    Shelf::Quarantined,
                )?,
                record_of(7, Delivery::Full(one.third.clone()), Shelf::Accepted)?,
            ],
            vec![note(b"kept", b"beside").into()],
        )
        .map_err(fail)?;
    expected.extend(ids(&[&two.second, &one.third]));
    expect(
        stored_order(&journal)? == expected,
        "the entries of one commit are not in the order of its batch",
    )?;

    // Content for a header, and another shelf, keep the position.
    journal
        .commit(vec![
            record_of(8, Delivery::Full(two.second.clone()), Shelf::Accepted)?,
            record_of(7, Delivery::Full(one.founding.clone()), Shelf::Held)?,
        ])
        .map_err(fail)?;
    expect(
        stored_order(&journal)? == expected,
        "a second commit of an entry gave it another position",
    )?;

    // A second entry at one place has a position of its own.
    journal
        .commit(vec![record_of(
            7,
            Delivery::Full(one.branch.clone()),
            Shelf::Held,
        )?])
        .map_err(fail)?;
    expected.extend(ids(&[&one.branch]));
    expect(
        stored_order(&journal)? == expected,
        "the second entry of a fork has no position of its own",
    )?;

    if let Some(reader) = journal.reader() {
        expect(
            stored_order(&reader)? == expected,
            "a handle that reads does not see the order that is stored",
        )?;
    }

    let mut journal = Ordered::new(reopen(journal.into_inner()));
    journal.start().map_err(fail)?;
    expect(
        stored_order(&journal)? == expected,
        "the order did not survive a reopen",
    )?;
    expect(
        journal
            .notes()
            .map_err(fail)?
            .contains(&note(b"kept", b"beside")),
        "a note that was committed with entries is gone",
    )?;

    // A commit of notes alone changes nothing of it.
    journal
        .commit_noted(Vec::new(), vec![note(b"more", b"notes").into()])
        .map_err(fail)?;
    let journal = Ordered::new(reopen(journal.into_inner()));
    expect(
        journal.end().is_err(),
        "an order that was not read gives an answer",
    )?;
    let mut journal = journal;
    journal.start().map_err(fail)?;
    expect(
        stored_order(&journal)? == expected,
        "a commit of notes changed the order",
    )
}
