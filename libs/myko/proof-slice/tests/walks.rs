//! What a node copies, what it is given, and what it says of its own copy,
//! one rule at a time. `walk_histories.rs` holds the same rules together
//! over random histories.

#![allow(clippy::panic_in_result_fn)]

use std::collections::BTreeSet;

use myko_entry::{
    Access, ActsBy, Ask, Began, ChainHead, ChainId, Content, Delivery, EntityRef, Entry, EntryId,
    Finish, Grant, Group, Holder, ListVersion, Part, Placing, PrincipalId, Reply, Root, Scope,
    Sequence, Statement, Subject,
};
use myko_journal::Journal as _;
use myko_node::{Awaiting, Build, Draft, End, Fault, Gap, Limits, Refusal, Verdict};
use myko_proof_slice::{
    EVERY_ROLE, Outcome, Shown, Who, World, head_of, named, note, relaxed, removal,
};

const ROOM: usize = 16_384;
/// What a source may cost where it does nothing but lie.
const FEW: Limits = Limits {
    idle: 2,
    unproved: 2_000,
    reading: 8 << 20,
};

fn at(id: &str) -> EntityRef {
    EntityRef {
        ty: note().plain(),
        id: id.into(),
    }
}

fn one(id: &str) -> Part {
    Part::subject(&note(), &Subject::Entity(id.into()))
}

fn notes() -> Part {
    Part::Of(Scope::Type(note().plain()))
}

fn put(id: &str, inside: &str) -> Outcome<Draft> {
    relaxed(id, "in", inside.as_bytes())
}

/// Whether `who` holds `entry` whole. `None` when it holds nothing of it.
fn whole(w: &World, who: Who, entry: &Entry) -> Outcome<Option<bool>> {
    Ok(w.mesh
        .node(who)?
        .journal()
        .entry(&entry.header().id())?
        .map(|record| matches!(record.delivery(), Delivery::Full(_))))
}

fn gaps(w: &World, who: Who, part: &Part) -> Outcome<Vec<Gap>> {
    Ok(w.mesh.node(who)?.gaps(&w.project, part)?)
}

fn want(w: &mut World, who: Who, parts: &[Part]) -> Outcome {
    let root = w.project;
    w.mesh.node_mut(who)?.want(root, parts.to_vec())?;
    w.mesh.audited(who)
}

fn walk(w: &mut World, from: Who, to: Who) -> Outcome<usize> {
    let root = w.project;
    Ok(w.mesh.walk(from, to, root)?.len())
}

fn grant_to(w: &World, who: Who, access: Access, scope: Scope) -> Outcome<Statement> {
    Ok(Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(who)?.id()),
        access,
        scope,
        not_before: None,
        not_after: None,
    }))
}

/// A guest that may read the notes `ids` of a world of two servers. The
/// second one signs its grants, so the first one's chain holds writes alone.
fn guest(w: &mut World, signer: Who, name: &str, ids: &[&str]) -> Outcome<Who> {
    let who = w.mesh.start(name)?;
    for id in ids {
        let root = w.project;
        w.mesh.grant(signer, root, who, id)?;
    }
    Ok(who)
}

fn entries(root: Root, parts: &[Part]) -> Ask {
    Ask::Entries {
        root,
        bare: false,
        after: None,
        until: None,
        tips: Vec::new(),
        parts: parts.to_vec(),
    }
}

/// An ask about these entries by id.
fn about(root: Root, parts: &[Part], lacks: Vec<EntryId>, rests: Vec<EntryId>) -> Ask {
    Ask::Named {
        root,
        parts: parts.to_vec(),
        places: true,
        runs: Vec::new(),
        lacks,
        rests,
    }
}

/// A reply that ends the first part of a walk. The source says it knows the
/// parts at these places from the founding on.
fn last_page(entries: Vec<Vec<u8>>, walked: &[u64]) -> Vec<u8> {
    Reply::Entries {
        entries,
        walked: walked.to_vec(),
        heads: Vec::new(),
        more: false,
    }
    .encode()
}

/// A reply that says of the first `count` entries it was asked about that
/// they are outside the first `parts` parts.
fn all_outside(parts: u64, count: u64, by: Vec<ChainHead>) -> Vec<u8> {
    Reply::Named {
        entries: Vec::new(),
        by,
        outside: (0..parts)
            .map(|part| (part, vec![(0, count.saturating_sub(1))]))
            .collect(),
        labels: Vec::new(),
        done: count,
    }
    .encode()
}

/// The reply of `from` to `ask`, as it goes over the wire.
fn reply(w: &mut World, from: Who, to: Who, ask: &Ask, space: usize) -> Outcome<Vec<u8>> {
    let key = w.mesh.node(to)?.key();
    Ok(w.mesh.node_mut(from)?.serve(&key, &ask.encode(), space)?)
}

fn deliveries(reply: &[u8]) -> Outcome<Vec<Vec<u8>>> {
    Ok(match Reply::decode(reply)? {
        Reply::Entries { entries, .. } | Reply::Named { entries, .. } => entries,
        Reply::Nothing => Vec::new(),
    })
}

/// How many of `deliveries` carry content.
fn contents(deliveries: &[Vec<u8>], of: &[&Entry]) -> usize {
    of.iter()
        .filter(|entry| deliveries.contains(&Delivery::Full((**entry).clone()).encode()))
        .count()
}

#[test]
fn every_refusal_of_a_source_reads_the_same() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    let stranger = w.mesh.start("stranger")?;
    let member = guest(&mut w, a, "member", &["a"])?;
    let nothing = Reply::Nothing.encode();
    let unknown = Root::Principal(
        w.mesh
            .found_principal(stranger, &[(stranger, myko_proof_slice::EVERY_ROLE)])?
            .0,
    );
    let asks = |root| {
        [
            entries(root, &[Part::All]),
            about(root, &[Part::All], Vec::new(), Vec::new()),
        ]
    };
    // A stranger to a root that is there, and a member to one that is not.
    for (who, root) in [(stranger, w.project), (member, unknown), (b, unknown)] {
        for ask in asks(root) {
            assert_eq!(reply(&mut w, a, who, &ask, ROOM)?, nothing);
        }
    }
    // An ask that is no ask.
    let key = w.mesh.node(member)?.key();
    assert_eq!(w.mesh.node_mut(a)?.serve(&key, b"what", ROOM)?, nothing);
    // The member is answered, so the refusals above are of who and what.
    let ask = entries(w.project, &[one("a")]);
    assert_ne!(reply(&mut w, a, member, &ask, ROOM)?, nothing);
    Ok(())
}

#[test]
fn a_grant_that_ended_ends_what_a_source_gives() -> Outcome {
    let (mut w, [a, _]) = World::pair()?;
    let first = w.mesh.write(a, w.project, "a", "title", b"one")?;
    let who = w.mesh.start("guest")?;
    let grant = w.mesh.grant(a, w.project, who, "a")?;
    let ask = entries(w.project, &[one("a")]);
    let given = deliveries(&reply(&mut w, a, who, &ask, ROOM)?)?;
    assert_eq!(contents(&given, &[&first]), 1);
    w.mesh.remove(a, w.project, &grant, &grant)?;
    assert_eq!(
        reply(&mut w, a, who, &ask, ROOM)?,
        Reply::Nothing.encode(),
        "a source answers one whose grant was removed"
    );
    Ok(())
}

#[test]
fn a_source_gives_headers_of_what_the_asker_may_not_read_or_did_not_ask() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let open = w.mesh.write(a, w.project, "a", "title", b"open")?;
    let unasked = w.mesh.write(a, w.project, "b", "title", b"unasked")?;
    let hidden = w.mesh.write(a, w.project, "c", "title", b"hidden")?;
    let who = guest(&mut w, b, "guest", &["a", "b"])?;
    walk_servers(&mut w, a, b)?;
    let all = [&open, &unasked, &hidden];

    // It asks for more than it may read, and is given what it may.
    let parts = [one("a"), one("c"), Part::All, notes(), Part::Under(at("c"))];
    let ask = entries(w.project, &parts);
    let given = deliveries(&reply(&mut w, a, who, &ask, ROOM)?)?;
    assert_eq!(contents(&given, &all), 1);
    for entry in [&unasked, &hidden] {
        let header = Delivery::Withheld(entry.header().clone()).encode();
        assert!(given.contains(&header), "a header of the chain is missing");
    }
    // Naming the entry gets no more of it.
    let ids = all.iter().map(|entry| entry.header().id()).collect();
    let ask = about(
        w.project,
        &[one("a"), one("c")],
        ids,
        vec![hidden.header().id()],
    );
    let given = reply(&mut w, a, who, &ask, ROOM)?;
    assert_eq!(contents(&deliveries(&given)?, &all), 1);
    assert_eq!(deliveries(&given)?.len(), 1);
    // It may read one note, so it is not told which one another entry is of.
    let Reply::Named { labels, .. } = Reply::decode(&given)? else {
        return Err("it answers another ask".into());
    };
    assert_eq!(labels, []);
    Ok(())
}

/// Has the two servers copy all from each other.
fn walk_servers(w: &mut World, a: Who, b: Who) -> Outcome {
    for (from, to) in [(a, b), (b, a)] {
        want(w, to, &[Part::All])?;
        walk(w, from, to)?;
    }
    Ok(())
}

#[test]
fn a_start_that_was_not_granted_looks_like_one_that_is_not_there() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.write(a, w.project, "secret", "title", b"two")?;
    w.mesh
        .write(a, w.project, "secret/child", "title", b"three")?;
    let who = guest(&mut w, b, "guest", &["a"])?;
    walk_servers(&mut w, a, b)?;
    for ask in [
        |root, start: &str| entries(root, &[one("a"), Part::Under(at(start))]),
        |root, start: &str| entries(root, &[one("a"), one(start)]),
    ] {
        let (there, missing) = (ask(w.project, "secret"), ask(w.project, "nowhere"));
        let there = reply(&mut w, a, who, &there, ROOM)?;
        let missing = reply(&mut w, a, who, &missing, ROOM)?;
        assert_eq!(there, missing);
    }
    Ok(())
}

#[test]
fn a_node_whose_right_ended_passes_on_only_what_it_wrote() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let first = w.mesh.write(a, w.project, "a", "title", b"one")?;
    let who = w.mesh.start("guest")?;
    let grant = w.mesh.grant(b, w.project, who, "a")?;
    walk_servers(&mut w, a, b)?;
    want(&mut w, who, &[one("a")])?;
    walk(&mut w, a, who)?;
    let own = w
        .mesh
        .write_under(who, &grant, w.project, &relaxed("a", "body", b"mine")?)?;
    assert_eq!(w.mesh.deliver(who, &own)?, Verdict::Accepted);
    let ask = entries(w.project, &[Part::All]);
    let given = deliveries(&reply(&mut w, who, a, &ask, ROOM)?)?;
    assert_eq!(contents(&given, &[&first, &own]), 2);
    let part = entries(w.project, &[one("a")]);
    let holds_whole = |reply: &[u8]| -> Outcome<bool> {
        Ok(matches!(Reply::decode(reply)?, Reply::Entries { walked, .. } if walked == [0]))
    };
    assert!(holds_whole(&reply(&mut w, who, a, &part, ROOM)?)?);
    // It never had a right to know what the other entries change.
    let named = about(w.project, &[], vec![own.header().id()], Vec::new());
    let named = reply(&mut w, who, a, &named, ROOM)?;
    assert!(matches!(Reply::decode(&named)?, Reply::Named { labels, .. } if labels.is_empty()));

    let removal = w.mesh.remove(b, w.project, &grant, &own)?;
    assert_eq!(w.mesh.deliver(who, &removal)?, Verdict::Accepted);
    let given = deliveries(&reply(&mut w, who, a, &ask, ROOM)?)?;
    assert_eq!(contents(&given, &[&first]), 0);
    assert_eq!(contents(&given, &[&own]), 1);
    assert!(!holds_whole(&reply(&mut w, who, a, &part, ROOM)?)?);
    Ok(())
}

#[test]
fn a_node_that_cannot_read_a_rule_of_the_root_answers_nothing() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(b, w.project, "a", "title", b"one")?;
    let ask = entries(w.project, &[Part::All]);
    assert_ne!(reply(&mut w, b, a, &ask, ROOM)?, Reply::Nothing.encode());
    w.mesh.install(b, Build::storing())?;
    assert_ne!(reply(&mut w, b, a, &ask, ROOM)?, Reply::Nothing.encode());
    let required = w.mesh.require_statement(a, w.project, "retention-policy")?;
    w.mesh.deliver(b, &required)?;
    assert!(!w.mesh.serving(b, w.project)?);
    assert_eq!(reply(&mut w, b, a, &ask, ROOM)?, Reply::Nothing.encode());
    Ok(())
}

#[test]
fn a_copy_is_exact_or_says_what_it_lacks() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    let hidden = w.mesh.write(a, w.project, "b", "title", b"two")?;
    let who = guest(&mut w, b, "guest", &["a"])?;
    walk_servers(&mut w, a, b)?;
    want(&mut w, who, &[one("a")])?;
    assert_eq!(gaps(&w, who, &one("a"))?, [Gap::NeverWalked]);
    walk(&mut w, a, who)?;
    let node = w.mesh.node(who)?;
    let shown = |id: &str| node.shown(w.project, &note(), &Subject::Entity(id.into()), "title");
    assert!(shown("a").is_complete());
    assert_eq!(shown("a").value, Shown::Value(b"one".to_vec()));
    // It holds a header of what it may not read, and cannot say what of.
    assert!(!shown("b").is_complete());
    assert!(!shown("nowhere").is_complete());
    assert!(node.list(w.project, &one("a"))?.is_complete());
    assert!(!node.list(w.project, &notes())?.is_complete());
    assert!(gaps(&w, who, &one("b"))?.contains(&Gap::Withheld {
        chain: hidden.header().chain(),
        number: head_of(&hidden)?.number,
    }));

    // A receipt says there is more than it holds.
    let later = w.mesh.write(a, w.project, "a", "title", b"later")?;
    w.mesh.deliver(b, &later)?;
    let receipt = w.mesh.receipt(b, w.project)?;
    w.mesh.deliver(who, &receipt)?;
    assert!(gaps(&w, who, &one("a"))?.contains(&Gap::Behind(head_of(&later)?)));
    walk(&mut w, a, who)?;
    walk(&mut w, b, who)?;
    assert!(gaps(&w, who, &one("a"))?.is_empty());
    Ok(())
}

#[test]
fn an_entry_that_is_not_judged_leaves_its_subject_unsure() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let first = w.mesh.write(a, w.project, "a", "title", b"one")?;
    let lost = w.mesh.write(a, w.project, "b", "title", b"two")?;
    let after = w.mesh.write(a, w.project, "c", "title", b"three")?;
    want(&mut w, b, &[Part::All])?;
    walk(&mut w, a, b)?;
    assert!(gaps(&w, b, &one("a"))?.is_empty());

    let late = w.mesh.start("late")?;
    w.mesh.grant(b, w.project, late, "a")?;
    want(&mut w, late, &[one("a")])?;
    walk(&mut w, b, late)?;
    assert_eq!(gaps(&w, late, &one("a"))?, []);
    let fourth = w.mesh.write(a, w.project, "d", "title", b"four")?;
    let fifth = w.mesh.write(a, w.project, "d", "title", b"five")?;
    w.mesh.deliver(late, &fifth)?;
    assert_eq!(
        gaps(&w, late, &one("a"))?,
        [Gap::Unjudged(fifth.header().id())]
    );
    want(&mut w, a, &[Part::All])?;
    walk(&mut w, b, a)?;
    // The header between is one more it cannot explain, until it asks.
    w.mesh.deliver_header(late, &fourth)?;
    assert!(!gaps(&w, late, &one("a"))?.is_empty());
    walk(&mut w, a, late)?;
    assert!(gaps(&w, late, &one("a"))?.is_empty());
    for entry in [&lost, &after, &fourth] {
        assert_ne!(whole(&w, late, entry)?, Some(true));
    }
    assert_eq!(whole(&w, late, &first)?, Some(true));
    Ok(())
}

#[test]
fn a_chain_that_nobody_named_leaves_every_answer_as_sure_as_it_was() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    walk_servers(&mut w, a, b)?;
    let stranger = w.mesh.start("stranger")?;
    w.join(stranger)?;
    let nothing = EntryId::parse(&format!("entry-blake3:{}", "1".repeat(64)))?;
    let mut change = w
        .mesh
        .change(stranger, w.owner, relaxed("a", "title", b"mine")?)?;
    change.by = ActsBy::Statement(nothing);
    let stray = w
        .mesh
        .forge_content(stranger, w.project, &Content::Change(Box::new(change)))?;
    w.mesh.deliver(b, &stray)?;
    assert!(gaps(&w, b, &Part::All)?.is_empty());
    Ok(())
}

/// A statement that transactions are at their end names users. One who reads a
/// part of the root is told of its header that it is no change, and no more.
#[test]
fn the_end_of_a_transaction_is_not_shown_to_one_who_reads_a_part() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let guest = guest(&mut w, a, "guest", &["a"])?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    let finish = Finish {
        transaction: "t".into(),
        user: "someone".into(),
    };
    let end = w
        .mesh
        .node_mut(a)?
        .finish_transactions(w.project, vec![finish])?;
    w.mesh.write(a, w.project, "a", "title", b"two")?;
    want(&mut w, guest, &[one("a")])?;
    walk(&mut w, a, guest)?;
    assert_eq!(whole(&w, guest, &end)?, Some(false));
    assert_eq!(gaps(&w, guest, &one("a"))?, []);
    walk_servers(&mut w, a, b)?;
    assert_eq!(whole(&w, b, &end)?, Some(true));
    Ok(())
}

/// The same of a statement that a command is stored in part.
#[test]
fn a_command_in_parts_is_not_shown_to_one_who_reads_a_part() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let guest = guest(&mut w, a, "guest", &["a"])?;
    let change = w.mesh.write(a, w.project, "a", "title", b"one")?;
    let number = change.header().number().ok_or("a numbered entry")?.get();
    let command = Group([7; 16]);
    let began = Began {
        command,
        name: "Write".into(),
        transaction: "t".into(),
        user: Some("someone".into()),
        entries: vec![(number, number)],
    };
    let node = w.mesh.node_mut(a)?;
    let in_parts = node.state_commands(w.project, vec![began], Vec::new(), Vec::new())?;
    let ended = node.state_commands(w.project, Vec::new(), vec![command], Vec::new())?;
    w.mesh.write(a, w.project, "a", "title", b"two")?;
    want(&mut w, guest, &[one("a")])?;
    walk(&mut w, a, guest)?;
    walk_servers(&mut w, a, b)?;
    for entry in [&in_parts, &ended] {
        assert_eq!(whole(&w, guest, entry)?, Some(false));
        assert_eq!(whole(&w, b, entry)?, Some(true));
    }
    assert_eq!(gaps(&w, guest, &one("a"))?, []);
    Ok(())
}

/// An entry can come out of its place before anything names its signer. The
/// walk that names the signer asks for what comes before the entry, though it
/// went past the chain already.
#[test]
fn a_chain_that_is_named_after_the_walk_passed_it_is_asked_for() -> Outcome {
    let mut early = 0_u32;
    for number in 0..8 {
        let (mut w, [a, _]) = World::pair()?;
        let guest = guest(&mut w, a, "guest", &["a"])?;
        let writer = w.mesh.start(&format!("writer {number}"))?;
        w.join(writer)?;
        let grant = w.mesh.grant(a, w.project, writer, "c")?;
        let mut all = Vec::new();
        for value in [b"1", b"2", b"3"] {
            let draft = relaxed("c", "title", value)?;
            let entry = w.mesh.write_under(writer, &grant, w.project, &draft)?;
            assert_eq!(w.mesh.deliver(a, &entry)?, Verdict::Accepted);
            all.push(entry);
        }
        let last = all.last().ok_or("written")?;
        let owner = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
        early += u32::from(last.header().chain() < owner);
        want(&mut w, guest, &[Part::All])?;
        // The first one waits for the grant, and so brings it in.
        for entry in all.iter().step_by(2) {
            w.mesh.deliver(guest, entry)?;
        }
        walk(&mut w, a, guest)?;
        let gaps = gaps(&w, guest, &Part::All)?;
        let is_apart = |gap: &Gap| matches!(gap, Gap::Unjudged(_));
        assert!(!gaps.iter().any(is_apart), "{number}: {gaps:?}");
    }
    assert!(
        early > 0,
        "no chain comes before the one that names its signer"
    );
    Ok(())
}

/// A node of the owner may give headers of a chain whose signer this node was
/// shown no name for. A later header there that nobody explained can hide a
/// change to what is copied.
#[test]
fn a_chain_given_by_the_owner_counts_though_its_signer_is_not_named() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let guest = guest(&mut w, b, "guest", &["a"])?;
    let writer = w.mesh.start("writer")?;
    w.join(writer)?;
    let grant = w.mesh.grant(b, w.project, writer, "c")?;
    walk_servers(&mut w, a, b)?;
    want(&mut w, guest, &[one("a")])?;
    walk(&mut w, a, guest)?;
    let write = |w: &mut World, value: &[u8]| -> Outcome<Entry> {
        let draft = relaxed("c", "title", value)?;
        let entry = w.mesh.write_under(writer, &grant, w.project, &draft)?;
        assert_eq!(w.mesh.deliver(a, &entry)?, Verdict::Accepted);
        Ok(entry)
    };
    let first = write(&mut w, b"one")?;
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(guest)?;
    let mut walking = node.walk(w.project, source)?;
    node.ask(&mut walking, ROOM)?.ok_or("no ask")?;
    let given = vec![Delivery::Withheld(first.header().clone()).encode()];
    node.take_reply(&mut walking, &last_page(given, &[0, 1]))?;
    let Some(Ask::Named { runs, .. }) = node
        .ask(&mut walking, ROOM)?
        .map(|ask| Ask::decode(&ask))
        .transpose()?
    else {
        return Err("it does not ask about the header".into());
    };
    let count = runs.iter().map(|(_, runs)| runs.len()).sum::<usize>();
    assert_eq!((runs.len(), count), (1, 1));
    let held = [grant.header().chain(), first.header().chain()];
    assert_eq!(runs.first().map(|(chain, _)| chain), held.last());
    node.take_reply(&mut walking, &all_outside(2, 2, vec![head_of(&first)?]))?;
    assert_eq!(whole(&w, guest, &grant)?, Some(false));
    assert_eq!(gaps(&w, guest, &one("a"))?, []);
    w.mesh.restart(guest)?;
    let second = write(&mut w, b"two")?;
    w.mesh.deliver_header(guest, &second)?;
    assert_eq!(whole(&w, guest, &second)?, Some(false));
    assert!(!gaps(&w, guest, &one("a"))?.is_empty());
    walk(&mut w, a, guest)?;
    assert_eq!(gaps(&w, guest, &one("a"))?, []);
    Ok(())
}

/// A source spoke of the branch it held. A header on another one has a number
/// that was explained, and can hide a change all the same.
#[test]
fn a_header_on_another_branch_is_not_explained_by_its_number() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    want(&mut w, b, &[one("a")])?;
    let opens = w.mesh.write(c, w.project, "a", "title", b"one")?;
    let start = w.mesh.snapshot(c)?;
    let held = w.mesh.write(c, w.project, "z", "title", b"one")?;
    for entry in [&opens, &held] {
        w.mesh.deliver(a, entry)?;
    }
    walk(&mut w, a, b)?;
    assert_eq!(whole(&w, b, &held)?, Some(false));
    assert_eq!(gaps(&w, b, &one("a"))?, []);
    w.mesh.roll_back(c, start)?;
    let twin = w.mesh.write(c, w.project, "a", "title", b"two")?;
    w.mesh.deliver_header(b, &twin)?;
    assert!(!gaps(&w, b, &one("a"))?.is_empty());
    w.mesh.deliver(a, &twin)?;
    walk(&mut w, a, b)?;
    assert_eq!(whole(&w, b, &twin)?, Some(true));
    assert_eq!(gaps(&w, b, &one("a"))?, []);
    Ok(())
}

/// What the owner's node never gave cannot be made sure by a source that is
/// not one, whatever it says.
#[test]
fn only_a_node_of_the_owner_is_believed() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let first = w.mesh.write(a, w.project, "a", "title", b"one")?;
    let hidden = w.mesh.write(a, w.project, "a", "title", b"two")?;
    let who = guest(&mut w, b, "guest", &["a"])?;
    let liar = guest(&mut w, b, "liar", &["a"])?;
    w.join(who)?;
    walk_servers(&mut w, a, b)?;
    want(&mut w, who, &[one("a")])?;
    let lie = vec![
        Delivery::Full(first).encode(),
        Delivery::Withheld(hidden.header().clone()).encode(),
    ];
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(who)?;
    let mut walk_of_it = node.walk(w.project, source)?;
    assert!(node.ask(&mut walk_of_it, ROOM)?.is_some());
    node.take_reply(&mut walk_of_it, &last_page(lie, &[0, 1]))?;
    assert!(node.ask(&mut walk_of_it, ROOM)?.is_some());
    let said_outside = all_outside(2, 5, vec![head_of(&hidden)?]);
    node.take_reply(&mut walk_of_it, &said_outside)?;
    let left = gaps(&w, who, &one("a"))?;
    assert!(left.contains(&Gap::NeverWalked));
    assert!(left.iter().any(|gap| matches!(gap, Gap::Withheld { .. })));
    walk(&mut w, a, who)?;
    assert!(gaps(&w, who, &one("a"))?.is_empty());
    Ok(())
}

#[test]
fn a_partial_source_does_not_vouch_for_more_than_it_holds() -> Outcome {
    let (mut w, [a, b, phone]) = World::trio()?;
    let first = w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.write(a, w.project, "b", "title", b"two")?;
    walk_servers(&mut w, a, b)?;
    want(&mut w, phone, &[one("a")])?;
    walk(&mut w, a, phone)?;
    let who = guest(&mut w, b, "guest", &["a", "b"])?;
    walk(&mut w, b, phone)?;
    want(&mut w, who, &[one("a"), one("b")])?;
    // A copy of a part holds no grants of others, so it answers none of their
    // holders until it is handed them.
    let signer = ChainId::of(&w.mesh.node(b)?.key(), &w.project);
    assert_eq!(walk(&mut w, phone, who)?, 0);
    w.mesh.relay(b, phone, &signer, None)?;
    // The phone is on the owner's list and is believed. It says what it has.
    walk(&mut w, phone, who)?;
    assert_eq!(whole(&w, who, &first)?, Some(true));
    assert!(gaps(&w, who, &one("a"))?.is_empty());
    assert!(!gaps(&w, who, &one("b"))?.is_empty());
    walk(&mut w, a, who)?;
    walk(&mut w, b, who)?;
    assert!(gaps(&w, who, &one("b"))?.is_empty());
    Ok(())
}

#[test]
fn a_source_can_make_a_node_store_only_what_it_asked_for() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    let (other, founding) = w.mesh.found_thing(a, w.owner, &note())?;
    let elsewhere = w
        .mesh
        .write(a, Root::Thing(other), "a", "title", b"elsewhere")?;
    want(&mut w, b, &[Part::All])?;
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let held = node.journal().records().count();
    let mut endless = node.walk_within(w.project, source, FEW)?;
    let push = Reply::Entries {
        entries: vec![
            Delivery::Full(founding).encode(),
            Delivery::Full(elsewhere).encode(),
            b"no entry".to_vec(),
        ],
        walked: Vec::new(),
        heads: Vec::new(),
        more: true,
    };
    let mut asks = 0_u32;
    while node.ask(&mut endless, ROOM)?.is_some() {
        asks = asks.saturating_add(1);
        assert!(asks < 5, "it gives nothing and is asked again");
        assert!(node.take_reply(&mut endless, &push.encode())?.is_empty());
        assert_eq!(node.journal().records().count(), held);
    }
    assert_eq!(endless.end(), Some(End::Fault(Fault::NothingBelieved)));
    Ok(())
}

/// A number says something only of the branch it was said of, so a node notes
/// one when it holds the entry the source names with it.
#[test]
fn a_number_is_noted_only_with_the_entry_it_names() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    want(&mut w, b, &[one("a")])?;
    walk(&mut w, a, b)?;
    let hidden = w.mesh.write(a, w.project, "z", "title", b"one")?;
    w.mesh.deliver_header(b, &hidden)?;
    let head = head_of(&hidden)?;
    let other = ChainHead {
        entry: w.foundings[0].header().id(),
        ..head
    };
    let source = w.mesh.node(a)?.key();
    for (by, is_noted) in [(vec![], false), (vec![other], false), (vec![head], true)] {
        let node = w.mesh.node_mut(b)?;
        let mut walking = node.walk(w.project, source)?;
        node.ask(&mut walking, ROOM)?.ok_or("no ask")?;
        node.take_reply(&mut walking, &last_page(Vec::new(), &[]))?;
        node.ask(&mut walking, ROOM)?.ok_or("no ask")?;
        node.take_reply(&mut walking, &all_outside(2, 1, by))?;
        assert_eq!(gaps(&w, b, &one("a"))?.is_empty(), is_noted);
    }
    Ok(())
}

/// The evidence says whose changes stand. A source that knows a part from the
/// founding on and not the evidence makes no answer over the part complete.
#[test]
fn a_part_is_complete_only_with_the_evidence() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    want(&mut w, b, &[one("a")])?;
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walking = node.walk(w.project, source)?;
    let ask = node.ask(&mut walking, ROOM)?.ok_or("no ask")?;
    let Ask::Entries { parts, .. } = Ask::decode(&ask)? else {
        return Err("a walk starts with the entries".into());
    };
    let place = (0..)
        .zip(&parts)
        .find(|(_, part)| **part == one("a"))
        .ok_or("the part is not asked for")?
        .0;
    node.take_reply(&mut walking, &last_page(Vec::new(), &[place, 99]))?;
    assert_eq!(gaps(&w, b, &one("a"))?, [Gap::NeverWalked]);
    walk(&mut w, a, b)?;
    assert_eq!(gaps(&w, b, &one("a"))?, []);
    Ok(())
}

/// A source says of the entries it was asked about whether they are outside.
#[test]
fn an_entry_that_was_not_named_is_not_noted_as_outside() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    want(&mut w, b, &[one("a")])?;
    walk(&mut w, a, b)?;
    let start = w.mesh.snapshot(a)?;
    let first = w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.roll_back(a, start)?;
    let twin = w.mesh.write(a, w.project, "a", "title", b"two")?;
    for entry in [&first, &twin] {
        w.mesh.deliver_header(b, entry)?;
    }
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walking = node.walk(w.project, source)?;
    node.ask(&mut walking, 1)?.ok_or("no ask")?;
    node.take_reply(&mut walking, &last_page(Vec::new(), &[]))?;
    let Ask::Named { lacks, .. } = Ask::decode(&node.ask(&mut walking, 1)?.ok_or("no ask")?)?
    else {
        return Err("the walk names nothing".into());
    };
    assert_eq!(lacks.len(), 1);
    node.take_reply(&mut walking, &all_outside(2, 9, Vec::new()))?;
    assert!(!gaps(&w, b, &one("a"))?.is_empty());
    Ok(())
}

/// A node that wants less from now on keeps what it holds. No node can tell
/// yet whether another one would still have it.
#[test]
fn a_narrowing_drops_nothing_and_asks_for_less() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    let kept = w.mesh.write(a, w.project, "a", "title", b"one")?;
    let beside = w.mesh.write(a, w.project, "b", "title", b"two")?;
    want(&mut w, phone, &[Part::All])?;
    walk(&mut w, a, phone)?;
    want(&mut w, phone, &[one("a")])?;
    let later = w.mesh.write(a, w.project, "b", "title", b"three")?;
    for restarts in [false, true] {
        if restarts {
            w.mesh.restart(phone)?;
        }
        walk(&mut w, a, phone)?;
        assert_eq!(whole(&w, phone, &kept)?, Some(true));
        assert_eq!(whole(&w, phone, &beside)?, Some(true));
        assert_eq!(whole(&w, phone, &later)?, Some(false));
        assert_eq!(gaps(&w, phone, &one("a"))?, []);
        assert!(!gaps(&w, phone, &one("b"))?.is_empty());
    }
    // Wider again, it fetches what came in between and no more.
    want(&mut w, phone, &[notes()])?;
    assert_eq!(walk(&mut w, a, phone)?, 1);
    assert_eq!(gaps(&w, phone, &notes())?, []);
    Ok(())
}

/// Anyone can sign a change for a principal of its own. That is no reason to
/// take the founding of that principal.
#[test]
fn a_change_that_waits_brings_no_founding_in() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let stranger = w.mesh.start("stranger")?;
    let other = w.mesh.start("other")?;
    let grant = w.mesh.grant(a, w.project, other, "a")?;
    walk_servers(&mut w, a, b)?;
    w.join(stranger)?;
    let every = myko_proof_slice::EVERY_ROLE;
    let (id, founding) = w.mesh.found_principal(stranger, &[(stranger, every)])?;
    let mut change = w
        .mesh
        .change(stranger, id, relaxed("a", "title", b"mine")?)?;
    change.by = ActsBy::Grant {
        grant: grant.header().id(),
        list: ListVersion::FIRST,
    };
    let stray = w
        .mesh
        .forge_content(stranger, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(b, &stray)?,
        Verdict::Refused(Refusal::NotTheStatedActor)
    );
    let founding = Delivery::Full(founding).encode();
    assert_eq!(
        w.mesh.deliver_unasked(b, &founding)?,
        Verdict::NotCopied(Root::Principal(id))
    );
    Ok(())
}

/// An offer sits under the borrower's own root, so a node that copies that
/// root is handed offers from anyone. It takes one when a person took up the
/// lender's invitation, which names the lender's root.
#[test]
fn an_offer_is_taken_only_from_a_lender_that_was_asked_for() -> Outcome {
    let (mut w, [a, b, narrow]) = World::trio()?;
    let root = Root::Principal(w.owner);
    for who in [a, b] {
        w.mesh.node_mut(who)?.want(root, [Part::All])?;
        w.mesh.walk(a, who, root)?;
    }
    let mut offers = Vec::new();
    for number in 0..4 {
        let lender = w.mesh.start(&format!("lender {number}"))?;
        let every = myko_proof_slice::EVERY_ROLE;
        let (id, founding) = w.mesh.found_principal(lender, &[(lender, every)])?;
        w.join(lender)?;
        let offer = w.mesh.lend(lender, w.owner)?;
        offers.push((lender, id, founding, offer));
    }
    let before = w.mesh.snapshot(b)?;
    for (_, id, founding, offer) in &offers {
        for entry in [founding, offer, founding] {
            assert_eq!(
                w.mesh
                    .deliver_unasked(b, &Delivery::Full(entry.clone()).encode())?,
                Verdict::NotCopied(Root::Principal(*id))
            );
        }
    }
    let after = w.mesh.snapshot(b)?;
    assert_eq!(after.records().count(), before.records().count());
    assert_eq!(after.notes()?, before.notes()?);

    // A person takes up the first one's invitation. A walk brings the offer once
    // the lender's founding is here. The lender lets nobody else read its root, so
    // a walk of that does not bring it, and the invitation has to.
    let (lender, id, founding, offer) = offers.first().ok_or("no offer")?;
    w.mesh.walk(*lender, b, root)?;
    assert_eq!(whole(&w, b, offer)?, None, "a walk brings no other offer");
    w.mesh
        .node_mut(b)?
        .want(Root::Principal(*id), [Part::All])?;
    w.mesh.walk(*lender, b, root)?;
    w.mesh.walk(*lender, b, Root::Principal(*id))?;
    w.mesh.walk(*lender, b, root)?;
    assert_eq!(whole(&w, b, offer)?, None, "nobody can tell whose it is");
    assert_eq!(whole(&w, b, founding)?, None);
    w.mesh.deliver(b, founding)?;
    w.mesh.walk(*lender, b, root)?;
    assert_eq!(whole(&w, b, offer)?, Some(true));
    assert_eq!(whole(&w, b, founding)?, Some(true));
    w.mesh.accept_lending(b, offer)?;

    // The owner's other node takes it from this one and asks nobody.
    w.mesh.walk(b, a, root)?;
    assert_eq!(whole(&w, a, offer)?, Some(true));
    let lent = w.mesh.node(*lender)?.id();
    let holders = w.mesh.node(a)?.holders(&root)?;
    assert!(holders.value.contains_key(&lent) && holders.is_complete());

    // One that copies a single note can accept an offer too.
    w.mesh.node_mut(narrow)?.want(root, [one("a")])?;
    w.mesh.walk(b, narrow, root)?;
    assert_eq!(whole(&w, narrow, offer)?, Some(true));
    Ok(())
}

/// Anyone can found a root, list any node in it and sign that node a grant.
/// None of it is a reason to store a byte.
#[test]
fn a_root_that_nobody_asked_for_costs_a_node_nothing() -> Outcome {
    let (mut w, [_, b]) = World::pair()?;
    let stranger = w.mesh.start("stranger")?;
    let every = myko_proof_slice::EVERY_ROLE;
    let (theirs, founding) = w
        .mesh
        .found_principal(stranger, &[(stranger, every), (b, every)])?;
    let (thing, named_b) = w.mesh.found_thing(stranger, theirs, &note())?;
    let thing = Root::Thing(thing);
    let grant = w.mesh.grant(stranger, thing, b, "a")?;
    let write = w.mesh.write(stranger, thing, "a", "title", b"spam")?;
    // An entry under a root b does copy, which speaks for the stranger.
    w.join(stranger)?;
    let beside = w
        .mesh
        .write_under(stranger, &grant, w.project, &put("a", "b")?)?;
    w.mesh.deliver(b, &beside)?;

    let before = w.mesh.snapshot(b)?;
    let mut all = vec![founding, named_b, grant, write];
    for _ in 0..2 {
        for entry in &all {
            for delivery in [
                Delivery::Full(entry.clone()),
                Delivery::Withheld(entry.header().clone()),
            ] {
                let verdict = w.mesh.deliver_unasked(b, &delivery.encode())?;
                assert!(
                    matches!(
                        verdict,
                        Verdict::NotCopied(_) | Verdict::Refused(Refusal::UnknownChain(_))
                    ),
                    "{verdict:?}"
                );
            }
        }
        all.reverse();
    }
    let count = |disk: &myko_journal::MemoryJournal| disk.records().count();
    let after = w.mesh.snapshot(b)?;
    assert_eq!(count(&after), count(&before));
    assert_eq!(after.notes()?, before.notes()?);

    // Told to copy it, the node does, and still does after a restart.
    w.mesh.node_mut(b)?.want(thing, [Part::All])?;
    w.mesh.restart(b)?;
    w.mesh.walk(stranger, b, thing)?;
    assert!(w.mesh.node(b)?.gaps(&thing, &Part::All)?.is_empty());
    Ok(())
}

/// Every reply of a source that lies about what it was asked, or how much
/// there is, ends the walk or gets it further.
#[test]
fn a_walk_from_a_source_that_repeats_itself_ends() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let first = w.mesh.write(a, w.project, "a", "title", b"one")?;
    want(&mut w, b, &[Part::Under(at("a"))])?;
    let chain = ChainId::of(&w.mesh.node(b)?.key(), &w.project);
    let claimed = ChainHead {
        chain,
        number: Sequence::LAST,
        entry: first.header().id(),
    };
    let everything = vec![(0, u64::MAX), (3, 1), (0, 0)];
    let placed = |entity: &str, into: &str| {
        let placing = Placing {
            entity: at(entity),
            into: Some(at(into)),
            is_known: true,
        };
        (Some(placing), everything.clone())
    };
    let source = w.mesh.node(a)?.key();
    for more in [true, false] {
        for done in [0, 1, u64::MAX] {
            let entries = Reply::Entries {
                entries: vec![Delivery::Withheld(first.header().clone()).encode()],
                walked: vec![0, 1, 9, u64::MAX],
                heads: vec![claimed, head_of(&first)?, claimed],
                more,
            };
            let named = Reply::Named {
                entries: Vec::new(),
                by: vec![claimed, head_of(&first)?],
                outside: vec![(0, everything.clone()), (7, everything.clone())],
                labels: vec![
                    placed("a", "b"),
                    placed("b", "a"),
                    (None, everything.clone()),
                ],
                done,
            };
            let node = w.mesh.node_mut(b)?;
            let mut walk = node.walk_within(w.project, source, FEW)?;
            let mut asks = 0_u32;
            while let Some(ask) = node.ask(&mut walk, ROOM)? {
                asks = asks.saturating_add(1);
                assert!(asks < 20, "the walk does not end");
                let reply = match Ask::decode(&ask)? {
                    Ask::Entries { .. } => &entries,
                    Ask::Named { .. } => &named,
                };
                node.take_reply(&mut walk, &reply.encode())?;
            }
            assert!(walk.end().is_some());
            w.mesh.audited(b)?;
            w.mesh.restart(b)?;
        }
    }
    Ok(())
}

#[test]
fn a_reply_is_no_longer_than_the_room_and_one_entry() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    for number in 0..40_u8 {
        w.mesh.write(a, w.project, "a", "title", &[number; 40])?;
    }
    // It names many parts, entries that are not there, and claims
    // numbers no chain has.
    let nobody = EntryId::parse(&format!("entry-blake3:{}", "3".repeat(64)))?;
    let chain = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    let mut parts: Vec<_> = (0..50).map(|number| one(&number.to_string())).collect();
    parts.insert(0, Part::All);
    let mut ask = entries(w.project, &parts);
    let biggest = 900;
    for tips in [Vec::new(), vec![(chain, nobody); 50]] {
        if let Ask::Entries { tips: of, .. } = &mut ask {
            of.clone_from(&tips);
        }
        let got = reply(&mut w, a, b, &ask, 2_000)?;
        let size: usize = deliveries(&got)?.iter().map(Vec::len).sum();
        assert!(size <= 2_000 + biggest, "{size} bytes");
        if tips.is_empty() {
            assert!(size > 1_000);
        }
    }
    // An ask that names a part twice is none.
    let twice = entries(w.project, &[Part::All, Part::All]);
    let got = reply(&mut w, a, b, &twice, 2_000)?;
    assert_eq!(Reply::decode(&got)?, Reply::Nothing);
    Ok(())
}

#[test]
fn a_walk_that_was_cut_goes_on_and_gives_nothing_twice() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    for number in 0..30_u8 {
        let id = if number % 2 == 0 { "a" } else { "b" };
        w.mesh.write(a, w.project, id, "title", &[number])?;
    }
    let who = w.mesh.start("phone")?;
    w.mesh.grant(b, w.project, who, "a")?;
    walk_servers(&mut w, a, b)?;
    want(&mut w, who, &[one("a")])?;
    let source = w.mesh.node(a)?.key();
    let mut seen = BTreeSet::new();
    let mut given = 0_usize;
    let mut cuts = 0_u32;
    while !gaps(&w, who, &one("a"))?.is_empty() {
        cuts = cuts.saturating_add(1);
        assert!(cuts < 100, "the walk gets no further");
        // A few replies of one entry each, and the machine stops. An ask is
        // of one chain here, so it takes a few to reach the one with more.
        let mut walk = w.mesh.node(who)?.walk(w.project, source)?;
        for _ in 0..4 {
            for taken in w
                .mesh
                .step(&mut walk, a, who, 1, |_| ())?
                .unwrap_or_default()
            {
                given = given.saturating_add(1);
                seen.insert(taken.entry);
            }
        }
        w.mesh.restart(who)?;
    }
    assert!(cuts > 8);
    assert_eq!(given, seen.len());
    let held = w.mesh.node(who)?.journal().records().count();
    assert_eq!(held, seen.len());
    Ok(())
}

#[test]
fn a_wider_part_fetches_what_is_missing_and_no_more() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    let mut of_b = Vec::new();
    for number in 0..10_u8 {
        w.mesh.write(a, w.project, "a", "title", &[number])?;
        of_b.push(w.mesh.write(a, w.project, "b", "title", &[number])?);
    }
    want(&mut w, phone, &[one("a")])?;
    walk(&mut w, a, phone)?;
    assert_eq!(whole(&w, phone, of_b.first().ok_or("none")?)?, Some(false));
    want(&mut w, phone, &[notes()])?;
    assert!(!gaps(&w, phone, &notes())?.is_empty());
    assert_eq!(walk(&mut w, a, phone)?, of_b.len());
    assert!(gaps(&w, phone, &notes())?.is_empty());
    assert_eq!(walk(&mut w, a, phone)?, 0);
    // A second part beside it costs nothing when it is a piece of the first.
    want(&mut w, phone, &[notes(), one("b")])?;
    assert!(gaps(&w, phone, &one("b"))?.is_empty());
    assert_eq!(walk(&mut w, a, phone)?, 0);
    Ok(())
}

/// What a reply has no room for is named again in the next ask. So an ask names
/// about twice as much as the last reply got through, and not all there is.
#[test]
fn an_ask_names_about_as_much_as_a_reply_has_room_for() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    for number in 0..200_u8 {
        w.mesh.write(a, w.project, "a", "title", &[number])?;
        w.mesh.write(a, w.project, "b", "title", &[number])?;
    }
    want(&mut w, phone, &[one("a")])?;
    walk(&mut w, a, phone)?;
    want(&mut w, phone, &[notes()])?;
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(phone)?.walk(w.project, source)?;
    let (mut asks, mut named) = (0_usize, 0_usize);
    let mut count = |ask: &mut Ask| {
        if let Ask::Named { runs, .. } = ask {
            asks += 1;
            named += runs.iter().map(|(_, runs)| runs.len()).sum::<usize>();
        }
    };
    while w
        .mesh
        .step(&mut walk, a, phone, 4_000, &mut count)?
        .is_some()
    {}
    assert!(gaps(&w, phone, &notes())?.is_empty());
    assert!(asks > 20, "{asks} asks");
    assert!(named < 1_000, "{asks} asks named {named} runs");
    Ok(())
}

#[test]
fn an_entity_that_moves_in_brings_its_history_and_is_followed_out() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    let write = |w: &mut World, draft: Draft| -> Outcome<Entry> {
        let root = w.project;
        w.mesh.write_seen(a, root, &draft)
    };
    write(&mut w, relaxed("x", "title", b"start")?)?;
    write(&mut w, relaxed("y", "title", b"start")?)?;
    let old = write(&mut w, relaxed("m", "title", b"old")?)?;
    let under = write(&mut w, put("n", "m")?)?;
    write(&mut w, put("m", "y")?)?;
    let part = Part::Under(at("x"));
    want(&mut w, phone, std::slice::from_ref(&part))?;
    walk(&mut w, a, phone)?;
    assert!(gaps(&w, phone, &part)?.is_empty());
    assert_eq!(whole(&w, phone, &old)?, Some(false));

    let moved = write(&mut w, put("m", "x")?)?;
    walk(&mut w, a, phone)?;
    assert!(gaps(&w, phone, &part)?.is_empty());
    for entry in [&old, &under, &moved] {
        assert_eq!(whole(&w, phone, entry)?, Some(true));
    }
    let listed = w.mesh.node(phone)?.list(w.project, &part)?;
    assert_eq!(listed.value.len(), 3);

    // One level up moves both. The copy lists neither, and goes on taking
    // what is written of them, since that can be what moves them back.
    let away = write(&mut w, put("m", "y")?)?;
    let later = write(&mut w, relaxed("n", "title", b"later")?)?;
    walk(&mut w, a, phone)?;
    assert!(gaps(&w, phone, &part)?.is_empty());
    for entry in [&old, &under, &moved, &away, &later] {
        assert_eq!(whole(&w, phone, entry)?, Some(true));
    }
    assert_eq!(w.mesh.node(phone)?.list(w.project, &part)?.value.len(), 1);
    Ok(())
}

/// A node learns what moved in before it has the history of it. Wherever the
/// walk stops in between, the node says that its answer is not complete.
#[test]
fn a_walk_that_stops_while_entities_move_in_is_not_complete() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    let part = Part::Under(at("x"));
    w.mesh.write(a, w.project, "x", "title", b"start")?;
    for id in ["m", "n"] {
        for value in [b"one", b"two"] {
            w.mesh.write(a, w.project, id, "title", value)?;
        }
    }
    want(&mut w, phone, std::slice::from_ref(&part))?;
    walk(&mut w, a, phone)?;
    for id in ["m", "n"] {
        w.mesh.write_seen(a, w.project, &put(id, "x")?)?;
    }
    let all = w.mesh.node(a)?.list(w.project, &part)?.value;
    assert_eq!(all.len(), 3);
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(phone)?.walk(w.project, source)?;
    let mut short = 0_u32;
    while w.mesh.step(&mut walk, a, phone, 1, |_| ())?.is_some() {
        let shown = w.mesh.node(phone)?.list(w.project, &part)?;
        let mut is_same = shown.value == all;
        for id in ["m", "n"] {
            is_same &= w.mesh.shown(phone, w.project, id, "title")?
                == w.mesh.shown(a, w.project, id, "title")?;
        }
        if !is_same {
            short = short.saturating_add(1);
            assert!(!shown.is_complete(), "it shows {:?}", shown.value);
        }
    }
    assert!(short > 2);
    assert!(w.mesh.node(phone)?.list(w.project, &part)?.is_complete());
    Ok(())
}

#[test]
fn an_entity_moved_here_is_shown_as_not_yet_complete() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    w.mesh.write(a, w.project, "x", "title", b"start")?;
    w.mesh.write(a, w.project, "m", "title", b"old")?;
    let part = Part::Under(at("x"));
    want(&mut w, phone, std::slice::from_ref(&part))?;
    walk(&mut w, a, phone)?;
    let own = put("m", "x")?;
    w.mesh.write_seen(phone, w.project, &own)?;
    assert!(gaps(&w, phone, &part)?.contains(&Gap::Moving(at("m"))));
    assert_eq!(w.mesh.node(phone)?.list(w.project, &part)?.value.len(), 2);
    want(&mut w, a, &[Part::All])?;
    walk(&mut w, phone, a)?;
    walk(&mut w, a, phone)?;
    assert!(gaps(&w, phone, &part)?.is_empty());
    Ok(())
}

/// Receipts of most voters keep one branch of a fork standing, and no number
/// explains what stands past a fork. A node that was handed such an entry
/// shows its entity where a later change took it away, until a walk brings
/// that change.
#[test]
fn an_entity_shown_by_an_entry_past_a_fork_is_settled_by_a_walk() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let root = w.project;
    let part = Part::Under(at("x"));
    want(&mut w, a, &[Part::All])?;
    want(&mut w, b, std::slice::from_ref(&part))?;
    walk(&mut w, a, b)?;
    let start = w.mesh.snapshot(c)?;
    let moves_in = w.mesh.node_mut(c)?.write(root, put("y", "x")?)?;
    w.mesh.deliver(a, &moves_in)?;
    w.mesh.deliver(b, &moves_in)?;
    let receipts = [w.mesh.receipt(a, root)?, w.mesh.receipt(b, root)?];
    w.mesh.roll_back(c, start)?;
    let twin = w.mesh.write(c, root, "z", "title", b"twin")?;
    for who in [a, b] {
        for entry in receipts.iter().chain([&twin]) {
            w.mesh.deliver(who, entry)?;
        }
    }
    w.mesh.node_mut(a)?.write_seen(root, put("y", "z")?)?;
    walk(&mut w, a, b)?;
    assert_eq!(gaps(&w, b, &part)?, []);
    let listed = |w: &World, who| -> Outcome<_> { Ok(w.mesh.node(who)?.list(root, &part)?.value) };
    assert_eq!(listed(&w, b)?, listed(&w, a)?);
    Ok(())
}

/// The partial copy sees the removal of a parent that has a child on the
/// full node, and has been granted that parent. It removes nothing.
#[test]
fn a_partial_copy_that_sees_a_parent_removed_sweeps_nothing() -> Outcome {
    let (mut w, [full, granter, phone]) = World::trio()?;
    let other = w.mesh.write(full, w.project, "other", "title", b"gone")?;
    let child = w
        .mesh
        .write(full, w.project, "other/child", "title", b"orphan")?;
    let partial = guest(&mut w, granter, "partial", &["other", "other/child"])?;
    walk_servers(&mut w, full, granter)?;
    want(&mut w, partial, &[one("other"), one("other/child")])?;
    want(&mut w, phone, &[one("other")])?;
    walk(&mut w, full, partial)?;
    walk(&mut w, full, phone)?;
    let removed = {
        let root = w.project;
        w.mesh
            .node_mut(full)?
            .write(root, removal("other", &[&other]))?
    };
    for who in [partial, phone] {
        assert_eq!(w.mesh.deliver(who, &removed)?, Verdict::Accepted);
        assert_eq!(
            w.mesh.shown(who, w.project, "other", "title")?,
            Shown::Absent
        );
    }
    // The guest holds both and is no node of the owner. The phone is one,
    // and does not hold the child.
    assert_eq!(whole(&w, partial, &child)?, Some(true));
    assert_eq!(whole(&w, phone, &child)?, Some(false));
    for who in [partial, phone] {
        assert_eq!(w.mesh.sweeps(who)?, 0);
    }
    assert_eq!(w.mesh.sweeps(full)?, 1);
    assert_eq!(w.mesh.sweeps(full)?, 0);
    Ok(())
}

/// A copy that is whole on one side only removes nothing, whichever side it
/// is. What it lacks of the child may have moved it, and what it lacks of the
/// container may have brought it back.
#[test]
fn a_sweep_needs_both_the_container_and_the_child_whole() -> Outcome {
    for held in ["p", "c"] {
        let (mut w, [a, b]) = World::pair()?;
        let parent = w.mesh.write(a, w.project, "p", "title", b"one")?;
        let inside = w.mesh.node_mut(a)?.write(w.project, put("c", "p")?)?;
        let gone = w
            .mesh
            .node_mut(a)?
            .write(w.project, removal("p", &[&parent]))?;
        want(&mut w, b, &[one(held)])?;
        walk(&mut w, a, b)?;
        for entry in [&parent, &inside, &gone] {
            w.mesh.deliver(b, entry)?;
            assert_eq!(whole(&w, b, entry)?, Some(true));
        }
        assert_eq!(gaps(&w, b, &one(held))?, []);
        assert_eq!(w.mesh.sweeps(b)?, 0, "only {held} is whole");
        want(&mut w, b, &[one("p"), one("c")])?;
        walk(&mut w, a, b)?;
        assert_eq!(w.mesh.sweeps(b)?, 1);
    }
    Ok(())
}

#[test]
fn a_sweep_reaches_every_depth_at_once() -> Outcome {
    let (mut w, [a, _]) = World::pair()?;
    let parent = w.mesh.write(a, w.project, "p", "title", b"one")?;
    for (child, container) in [("c", "p"), ("g", "c")] {
        w.mesh
            .node_mut(a)?
            .write(w.project, put(child, container)?)?;
    }
    w.mesh
        .node_mut(a)?
        .write(w.project, removal("p", &[&parent]))?;
    assert_eq!(w.mesh.sweeps(a)?, 2);
    assert_eq!(w.mesh.sweeps(a)?, 0);
    Ok(())
}

/// A node of the owner that holds a removed parent and only some changes of
/// its child leaves the child alone: a change it lacks may have moved it.
#[test]
fn a_sweep_waits_until_the_child_is_known_whole() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let parent = w.mesh.write(a, w.project, "p", "title", b"one")?;
    w.mesh.write(a, w.project, "c", "title", b"two")?;
    let inside = {
        let draft = put("c", "p")?;
        w.mesh.write_seen(a, w.project, &draft)?
    };
    want(&mut w, b, &[Part::All])?;
    walk(&mut w, a, b)?;
    let moved = {
        let draft = named("c", "in", Some(b"q"), &[&inside])?;
        w.mesh.node_mut(a)?.write(w.project, draft)?
    };
    w.mesh.deliver_header(b, &moved)?;
    let gone = removal("p", &[&parent]);
    w.mesh.node_mut(b)?.write(w.project, gone)?;
    assert_eq!(w.mesh.sweeps(b)?, 0);
    walk(&mut w, a, b)?;
    assert_eq!(w.mesh.sweeps(b)?, 0);
    assert_eq!(
        w.mesh.shown(b, w.project, "c", "title")?,
        Shown::Value(b"two".to_vec())
    );
    Ok(())
}

#[test]
fn a_level_waits_for_every_holder_and_not_only_the_owners_nodes() -> Outcome {
    let (mut w, [a, _]) = World::pair()?;
    let package = note().package;
    let reader = w.mesh.start("reader")?;
    let statement = grant_to(&w, reader, Access::Read, one_scope("a"))?;
    let root = w.project;
    let grant = w.mesh.node_mut(a)?.state(root, statement)?;
    let id = w.mesh.node(reader)?.id();
    let ready = |w: &World| -> Outcome<_> {
        let answer = w.mesh.node(a)?.ready(&w.project)?;
        assert!(answer.is_complete());
        answer
            .value
            .get(&package)
            .cloned()
            .ok_or_else(|| "the package has no level".into())
    };
    let before = format!("{:?}", ready(&w)?);
    assert!(before.contains(&id.to_string()) || before.contains(&format!("{id:?}")));
    let holders = w.mesh.node(a)?.holders(&w.project)?;
    assert_eq!(holders.value.get(&id), Some(&None), "a silent holder shows");

    // It may read one note alone, and says what it reads all the same.
    want(&mut w, reader, &[one("a")])?;
    walk(&mut w, a, reader)?;
    w.mesh.set_now(500);
    let said = w
        .mesh
        .node_mut(reader)?
        .state_reads(root)?
        .ok_or("the reader said nothing")?;
    assert_eq!(w.mesh.deliver(a, &said)?, Verdict::Accepted);
    let after = format!("{:?}", ready(&w)?);
    assert_ne!(before, after);
    let holders = w.mesh.node(a)?.holders(&w.project)?;
    assert_eq!(
        holders.value.get(&id).copied().flatten().map(|time| time.0),
        Some(500)
    );
    // Removing the grant takes it out of the way.
    w.mesh.remove(a, root, &grant, &said)?;
    let holders = w.mesh.node(a)?.holders(&w.project)?;
    assert!(!holders.value.contains_key(&id));
    Ok(())
}

/// A grant to a principal names its nodes only to who holds its founding. A
/// node without it cannot count them, and says so.
#[test]
fn a_holder_that_a_node_cannot_name_leaves_a_level_unsure() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let guest = w.mesh.start("guest")?;
    let (person, founding) = w
        .mesh
        .found_principal(guest, &[(guest, myko_proof_slice::EVERY_ROLE)])?;
    let id = w.mesh.node(guest)?.id();
    w.mesh.grant_type(a, w.project, person, &note())?;
    want(&mut w, b, &[Part::All])?;
    walk(&mut w, a, b)?;
    for who in [a, b] {
        let node = w.mesh.node(who)?;
        assert!(!node.holders(&w.project)?.is_complete());
        assert!(!node.ready(&w.project)?.is_complete());
        assert!(node.gaps(&w.project, &notes())?.is_empty());
    }
    // The one that has it hands it over, though nobody asked for its root.
    w.mesh
        .deliver_unasked(a, &Delivery::Full(founding).encode())?;
    walk(&mut w, a, b)?;
    for who in [a, b] {
        let holders = w.mesh.node(who)?.holders(&w.project)?;
        assert!(holders.value.contains_key(&id) && holders.is_complete());
    }
    Ok(())
}

fn one_scope(id: &str) -> Scope {
    Scope::Subject {
        ty: note(),
        subject: Subject::Entity(id.into()),
    }
}

/// A reader writes no value, whatever it may say of itself.
#[test]
fn a_grant_to_read_lets_its_holder_write_nothing_else() -> Outcome {
    let (mut w, [a, _]) = World::pair()?;
    let reader = w.mesh.start("reader")?;
    let root = w.project;
    let statement = grant_to(&w, reader, Access::Read, one_scope("a"))?;
    let grant = w.mesh.node_mut(a)?.state(root, statement)?;
    let mut change = w
        .mesh
        .change(reader, w.owner, relaxed("a", "title", b"no")?)?;
    change.by = ActsBy::Statement(grant.header().id());
    let forged = w
        .mesh
        .forge_content(reader, root, &Content::Change(Box::new(change)))?;
    assert!(!matches!(w.mesh.deliver(a, &forged)?, Verdict::Accepted));
    Ok(())
}

#[test]
fn a_partial_copy_does_not_say_that_a_level_is_ready() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.write(a, w.project, "b", "title", b"two")?;
    want(&mut w, phone, &[one("a")])?;
    walk(&mut w, a, phone)?;
    assert!(!w.mesh.node(phone)?.ready(&w.project)?.is_complete());
    assert!(!w.mesh.node(phone)?.holders(&w.project)?.is_complete());
    want(&mut w, phone, &[Part::All])?;
    walk(&mut w, a, phone)?;
    assert!(w.mesh.node(phone)?.ready(&w.project)?.is_complete());
    Ok(())
}

/// An edge is of the type of the edge, and an entity's scope has none.
#[test]
fn an_edge_is_copied_by_its_type() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    let link = myko_entry::TypeName::new(&note().package, "Link", 1);
    let mut draft = relaxed("a", "title", b"to")?;
    draft.ty = link.clone();
    let end = |id: &str| EntityRef {
        ty: note(),
        id: id.into(),
    };
    draft.subject = Subject::Edge {
        from: end("a"),
        to: end("b"),
    };
    let root = w.project;
    let edge = w.mesh.node_mut(a)?.write(root, draft)?;
    let entity = w.mesh.write(a, root, "a", "title", b"one")?;
    want(&mut w, phone, &[Part::Of(Scope::Root)])?;
    walk(&mut w, a, phone)?;
    assert_eq!(whole(&w, phone, &edge)?, Some(false));
    assert_eq!(whole(&w, phone, &entity)?, Some(true));
    want(&mut w, phone, &[Part::Of(Scope::Type(link))])?;
    walk(&mut w, a, phone)?;
    assert_eq!(whole(&w, phone, &edge)?, Some(true));
    assert_eq!(whole(&w, phone, &entity)?, Some(true));
    Ok(())
}

/// A copy restored from an older disk shares the start of a chain with its
/// source and no newest entry. Both ends give each other what they lack.
#[test]
fn two_nodes_whose_newest_entries_differ_find_where_they_part() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    for number in 0..12_u8 {
        w.mesh.write(a, w.project, "a", "title", &[number])?;
    }
    want(&mut w, b, &[Part::All])?;
    walk(&mut w, a, b)?;
    let shared = w.mesh.snapshot(a)?;
    let mut left = Vec::new();
    for number in 0..3_u8 {
        left.push(w.mesh.write(a, w.project, "a", "body", &[number])?);
    }
    walk(&mut w, a, b)?;
    w.mesh.roll_back(a, shared)?;
    let mut right = Vec::new();
    for number in 0..3_u8 {
        right.push(w.mesh.write(a, w.project, "b", "body", &[number])?);
    }
    want(&mut w, a, &[Part::All])?;
    let taken = walk(&mut w, a, b)?;
    assert!(taken < 12, "it was given {taken} entries for 3");
    walk(&mut w, b, a)?;
    for who in [a, b] {
        for entry in left.iter().chain(&right) {
            assert_eq!(whole(&w, who, entry)?, Some(true));
        }
    }
    Ok(())
}

/// Each of the two holds a branch the other does not know the end of, and
/// the branches share their first entries. Replies hold one entry each, and
/// the first ones hold nothing new.
#[test]
fn a_fork_inside_a_fork_is_copied_in_the_smallest_replies() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let start = w.mesh.snapshot(a)?;
    let lost = w.mesh.write(a, w.project, "a", "title", b"lost")?;
    w.mesh.roll_back(a, start)?;
    let mut all = vec![lost];
    for number in 0..4_u8 {
        all.push(w.mesh.write(a, w.project, "a", "body", &[number])?);
    }
    want(&mut w, b, &[Part::All])?;
    walk(&mut w, a, b)?;
    let shared = w.mesh.snapshot(a)?;
    let other = w.mesh.write(a, w.project, "b", "title", b"other end")?;
    w.mesh.deliver(b, &other)?;
    w.mesh.roll_back(a, shared)?;
    let end = w.mesh.write(a, w.project, "c", "title", b"this end")?;
    for who in [a, b] {
        for entry in &all {
            w.mesh.deliver(who, entry)?;
        }
    }
    let root = w.project;
    w.mesh.walk_in(a, b, root, 1)?;
    assert_eq!(whole(&w, b, &end)?, Some(true));
    assert_eq!(whole(&w, b, &other)?, Some(true));
    Ok(())
}

#[test]
fn a_change_that_waits_is_given_what_it_rests_on() -> Outcome {
    let (mut w, [a, b, phone]) = World::trio()?;
    let who = w.mesh.start("guest")?;
    let grant = w.mesh.grant(b, w.project, who, "a")?;
    walk_servers(&mut w, a, b)?;
    want(&mut w, who, &[one("a")])?;
    walk(&mut w, a, who)?;
    let write = w
        .mesh
        .write_under(who, &grant, w.project, &relaxed("a", "title", b"theirs")?)?;
    w.mesh.deliver(a, &write)?;
    want(&mut w, phone, &[one("a")])?;
    walk(&mut w, a, phone)?;
    assert_eq!(whole(&w, phone, &grant)?, Some(true));
    assert_eq!(
        w.mesh.node(phone)?.verdict_of(&write.header().id())?,
        Some(Verdict::Accepted)
    );
    assert!(gaps(&w, phone, &one("a"))?.is_empty());
    // Unless it waits, nobody is told whom the owner granted what.
    let other = guest(&mut w, a, "other", &["z"])?;
    want(&mut w, other, &[one("z")])?;
    walk(&mut w, a, other)?;
    assert_eq!(whole(&w, other, &grant)?, Some(false));
    assert!(gaps(&w, other, &one("z"))?.is_empty());
    let waits = Verdict::Pending(Awaiting::Statement(grant.header().id()));
    assert_ne!(
        w.mesh.node(other)?.verdict_of(&grant.header().id())?,
        Some(waits)
    );
    Ok(())
}

#[test]
fn an_ask_and_a_reply_read_back_as_they_were_written() -> Outcome {
    let (w, [a, _]) = World::pair()?;
    let chain = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    let [_, founding] = &w.foundings;
    let id = founding.header().id();
    let parts = [
        Part::All,
        Part::Evidence,
        Part::Mine,
        Part::Of(Scope::Root),
        Part::Under(at("a")),
        Part::These(BTreeSet::from([at("a"), at("b")])),
    ];
    let number = |number| Sequence::new(number).ok_or("no number");
    let runs = vec![(number(1)?, number(4)?), (number(9)?, Sequence::LAST)];
    let head = ChainHead {
        chain,
        number: number(4)?,
        entry: id,
    };
    let asks = [
        Ask::Entries {
            root: w.project,
            bare: true,
            after: Some(chain),
            until: Some(chain),
            tips: vec![(chain, id)],
            parts: parts.to_vec(),
        },
        entries(w.project, &parts),
        Ask::Named {
            root: w.project,
            parts: parts.to_vec(),
            places: true,
            runs: vec![(chain, runs)],
            lacks: vec![id],
            rests: vec![id, id],
        },
    ];
    for ask in asks {
        let mut bytes = ask.encode();
        assert_eq!(Ask::decode(&bytes)?, ask);
        bytes.push(0);
        assert!(Ask::decode(&bytes).is_err());
    }
    let label = |into: Option<&str>, is_known| {
        let placing = Placing {
            entity: at("a"),
            into: into.map(at),
            is_known,
        };
        (Some(placing), vec![(4, 9)])
    };
    let replies = [
        Reply::Nothing,
        Reply::Entries {
            entries: vec![b"one".to_vec(), Vec::new()],
            walked: vec![0, 4],
            heads: vec![head],
            more: true,
        },
        Reply::Named {
            entries: vec![b"one".to_vec()],
            by: vec![head, head],
            outside: vec![(3, vec![(0, 7), (8, u64::MAX)])],
            labels: vec![
                (None, vec![(1, 2)]),
                label(None, false),
                label(None, true),
                label(Some("b"), true),
            ],
            done: 12,
        },
    ];
    for reply in replies {
        let mut bytes = reply.encode();
        assert_eq!(Reply::decode(&bytes)?, reply);
        bytes.push(0);
        assert!(Reply::decode(&bytes).is_err());
    }
    Ok(())
}

/// The source is a node of the owner that never walked its own part to the
/// end, so it can vouch for little. What it holds reaches the asker all the
/// same, in replies of any size.
#[test]
fn a_source_that_is_not_whole_gives_all_it_has() -> Outcome {
    for room in [1, 500, 4_096, 65_536] {
        let (mut w, [a, relay, asker]) = World::trio()?;
        let unwanted = w.mesh.write(a, w.project, "b", "title", b"unwanted")?;
        let mut wanted = Vec::new();
        for number in 0..60_u8 {
            wanted.push(w.mesh.write(a, w.project, "a", "title", &[number])?);
        }
        // It was handed these one by one, and the first as a header alone.
        w.mesh.deliver_header(relay, &unwanted)?;
        for entry in &wanted {
            w.mesh.deliver(relay, entry)?;
        }
        want(&mut w, asker, &[one("a")])?;
        w.mesh.walk_in(relay, asker, w.project, room)?;
        for (number, entry) in wanted.iter().enumerate() {
            assert_eq!(
                whole(&w, asker, entry)?,
                Some(true),
                "entry {number} at room {room}"
            );
        }
        assert!(!gaps(&w, asker, &one("a"))?.is_empty());
        w.mesh.walk_in(a, asker, w.project, room)?;
        assert_eq!(gaps(&w, asker, &one("a"))?, []);
    }
    Ok(())
}

/// The second source has not seen the move that the first one gave. What it
/// lacks takes nothing away from who asks it.
#[test]
fn a_source_that_is_behind_undoes_nothing() -> Outcome {
    let (mut w, [a, b, asker]) = World::trio()?;
    let root = w.project;
    let part = Part::Under(at("x"));
    w.mesh.write_seen(a, root, &put("x", "top")?)?;
    let old = w.mesh.write_seen(a, root, &put("m", "y")?)?;
    want(&mut w, b, &[Part::All])?;
    walk(&mut w, a, b)?;
    let moved = w.mesh.write_seen(a, root, &put("m", "x")?)?;
    want(&mut w, asker, std::slice::from_ref(&part))?;
    walk(&mut w, a, asker)?;
    let all = w.mesh.node(a)?.list(root, &part)?.value;
    assert_eq!(all.len(), 2);
    walk(&mut w, b, asker)?;
    for entry in [&old, &moved] {
        assert_eq!(whole(&w, asker, entry)?, Some(true));
    }
    let shown = w.mesh.node(asker)?.list(root, &part)?;
    assert_eq!(shown.value, all);
    assert!(shown.is_complete());
    Ok(())
}

/// A reply counts what was asked about, and the source counts the numbers
/// before the ids. The asker counts in the same order, or it takes what was
/// said of one entry for another.
#[test]
fn what_a_reply_says_is_taken_for_the_entry_it_is_of() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    want(&mut w, b, &[one("a")])?;
    walk(&mut w, a, b)?;
    // Two branches on a, one of them held by b as a header alone.
    let opens = w.mesh.write(c, w.project, "a", "title", b"one")?;
    let start = w.mesh.snapshot(c)?;
    let held = w.mesh.write(c, w.project, "a", "title", b"two")?;
    w.mesh.roll_back(c, start)?;
    let twin = w.mesh.write(c, w.project, "a", "title", b"three")?;
    for entry in [&opens, &held, &twin] {
        w.mesh.deliver(a, entry)?;
        w.mesh.deliver_header(b, entry)?;
    }
    // A chain that b learns of from a receipt alone.
    let writer = w.mesh.start("writer")?;
    w.join(writer)?;
    let grant = w.mesh.grant(a, w.project, writer, "z")?;
    let elsewhere = {
        let draft = relaxed("z", "title", b"one")?;
        w.mesh.write_under(writer, &grant, w.project, &draft)?
    };
    w.mesh.deliver(a, &elsewhere)?;
    w.mesh.receipt(a, w.project)?;
    walk(&mut w, a, b)?;
    assert_eq!(whole(&w, b, &elsewhere)?, None);
    for entry in [&opens, &held, &twin] {
        assert_eq!(whole(&w, b, entry)?, Some(true));
    }
    assert_eq!(gaps(&w, b, &one("a"))?, []);
    Ok(())
}

/// The content of a receipt can come late in a walk, for a header that was
/// held. What it names is asked about in the same walk.
#[test]
fn a_receipt_that_comes_for_a_header_is_followed_up() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    want(&mut w, b, &[one("a")])?;
    let writer = w.mesh.start("writer")?;
    w.join(writer)?;
    let grant = w.mesh.grant(a, w.project, writer, "z")?;
    walk(&mut w, a, b)?;
    let elsewhere = {
        let draft = relaxed("z", "title", b"one")?;
        w.mesh.write_under(writer, &grant, w.project, &draft)?
    };
    w.mesh.deliver(a, &elsewhere)?;
    let receipt = w.mesh.receipt(a, w.project)?;
    w.mesh.deliver_header(b, &receipt)?;
    walk(&mut w, a, b)?;
    assert_eq!(whole(&w, b, &receipt)?, Some(true));
    assert_eq!(gaps(&w, b, &one("a"))?, []);
    Ok(())
}

/// A receipt that comes in a reply names more of a chain than the ask did.
/// What the reply says of the chain is still taken for what was asked.
#[test]
fn a_receipt_does_not_undo_what_its_own_reply_says() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    want(&mut w, b, &[one("a")])?;
    let writer = w.mesh.start("writer")?;
    w.join(writer)?;
    let grant = w.mesh.grant(a, w.project, writer, "z")?;
    walk(&mut w, a, b)?;
    let mut receipts = Vec::new();
    for value in [b"one", b"two"] {
        let draft = relaxed("z", "title", value)?;
        let elsewhere = w.mesh.write_under(writer, &grant, w.project, &draft)?;
        w.mesh.deliver(a, &elsewhere)?;
        receipts.push(w.mesh.receipt(a, w.project)?);
    }
    let [first, second] = &receipts[..] else {
        return Err("two receipts".into());
    };
    w.mesh.deliver(b, first)?;
    w.mesh.deliver_header(b, second)?;
    walk(&mut w, a, b)?;
    assert_eq!(whole(&w, b, second)?, Some(true));
    assert_eq!(gaps(&w, b, &one("a"))?, []);
    Ok(())
}

/// Whoever knows the id of an entry of another root learns nothing by it.
#[test]
fn an_entry_of_another_root_is_answered_as_one_that_is_not_held() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let mine = w.mesh.write(a, w.project, "a", "title", b"one")?;
    walk_servers(&mut w, a, b)?;
    let who = guest(&mut w, b, "guest", &["a"])?;
    walk_servers(&mut w, a, b)?;
    let (root, owner) = (w.project, w.owner);
    let (other, _) = w.mesh.node_mut(a)?.found_thing(owner, note())?;
    let hidden = w
        .mesh
        .write(a, Root::Thing(other), "a", "title", b"secret")?;
    let unknown = EntryId::parse(&format!("entry-blake3:{}", "1".repeat(64)))?;
    let parts = [one("a")];
    let chains = [mine.header().chain(), hidden.header().chain()];
    let mut replies = Vec::new();
    for id in [hidden.header().id(), unknown] {
        let mut of_one = Vec::new();
        for chain in chains {
            let ask = Ask::Entries {
                root,
                bare: false,
                after: None,
                until: None,
                tips: vec![(chain, id)],
                parts: parts.to_vec(),
            };
            of_one.push(reply(&mut w, a, who, &ask, ROOM)?);
        }
        of_one.push(reply(
            &mut w,
            a,
            who,
            &about(root, &parts, vec![id], vec![id]),
            ROOM,
        )?);
        let run = Numbers(chains[1]);
        of_one.push(reply(&mut w, a, who, &run.ask(root, &parts), ROOM)?);
        replies.push(of_one);
    }
    let [of_hidden, of_unknown] = replies.as_slice() else {
        return Err("two ids were asked about".into());
    };
    assert_eq!(of_hidden, of_unknown);
    let numbers = Numbers(chains[1]).ask(root, &parts);
    let Reply::Named { by, .. } = Reply::decode(&reply(&mut w, a, who, &numbers, ROOM)?)? else {
        return Err("it does not answer".into());
    };
    assert_eq!(by, []);
    Ok(())
}

/// Numbers of a chain, asked about as a run.
struct Numbers(ChainId);

impl Numbers {
    fn ask(&self, root: Root, parts: &[Part]) -> Ask {
        Ask::Named {
            root,
            parts: parts.to_vec(),
            places: true,
            runs: vec![(self.0, vec![(Sequence::FIRST, Sequence::LAST)])],
            lacks: Vec::new(),
            rests: Vec::new(),
        }
    }
}

/// Anyone can sign entries under a root. Such chains cost a walk nothing.
#[test]
fn the_chains_of_strangers_do_not_lengthen_an_ask() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    walk_servers(&mut w, a, b)?;
    let source = w.mesh.node(a)?.key();
    let first_ask = |w: &World| -> Outcome<(Vec<u8>, [u8; 32])> {
        let node = w.mesh.node(b)?;
        let mut walk = node.walk(w.project, source)?;
        Ok((
            node.ask(&mut walk, ROOM)?.ok_or("no ask")?,
            node.newest_digest(&w.project)?,
        ))
    };
    let before = first_ask(&w)?;
    for number in 0..5 {
        let stranger = w.mesh.start(&format!("stranger {number}"))?;
        let change = w
            .mesh
            .change(stranger, w.owner, relaxed("a", "title", b"mine")?)?;
        let stray =
            w.mesh
                .forge_content(stranger, w.project, &Content::Change(Box::new(change)))?;
        w.mesh.deliver(b, &stray)?;
        assert!(whole(&w, b, &stray)?.is_some());
    }
    assert_eq!(first_ask(&w)?, before);
    Ok(())
}

/// A source can name chains without end. The asker looks back only in those
/// it listed.
#[test]
fn chains_that_a_source_invents_do_not_keep_a_walk_running() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    walk_servers(&mut w, a, b)?;
    let source = w.mesh.node(a)?.key();
    let mut invented = 0_u64;
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, source)?;
    let mut asks = 0_u32;
    while let Some(ask) = node.ask(&mut walk, ROOM)? {
        asks = asks.saturating_add(1);
        assert!(asks < 10, "the walk does not end");
        let mut heads = Vec::new();
        for _ in 0..1_000 {
            invented = invented.saturating_add(1);
            heads.push(ChainHead {
                chain: ChainId::parse(&format!("chain-blake3:{invented:064x}"))?,
                number: Sequence::LAST,
                entry: EntryId::parse(&format!("entry-blake3:{invented:064x}"))?,
            });
        }
        let reply = match Ask::decode(&ask)? {
            Ask::Entries { .. } => Reply::Entries {
                entries: Vec::new(),
                walked: vec![0],
                heads,
                more: false,
            },
            Ask::Named { .. } => Reply::Named {
                entries: Vec::new(),
                by: heads,
                outside: Vec::new(),
                labels: Vec::new(),
                done: 1,
            },
        };
        node.take_reply(&mut walk, &reply.encode())?;
    }
    assert_eq!(walk.end(), Some(End::Through));
    Ok(())
}

/// A node that stops copying a root keeps what it has, answers with it, and
/// takes nothing more until it is told to copy again.
#[test]
fn a_node_that_stops_copying_keeps_what_it_has_and_takes_no_more() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let root = w.project;
    let first = w.mesh.write(a, root, "a", "title", b"one")?;
    walk_servers(&mut w, a, b)?;
    let who = guest(&mut w, b, "guest", &["a"])?;
    walk_servers(&mut w, a, b)?;
    want(&mut w, who, &[one("a"), Part::Under(at("a"))])?;
    walk(&mut w, a, who)?;
    let notes = w.mesh.node(who)?.journal().notes()?.len();
    assert!(notes > 0);
    w.mesh.node_mut(who)?.stop_copying(root)?;
    let second = w.mesh.write(a, root, "a", "title", b"two")?;
    for restarted in [false, true] {
        if restarted {
            w.mesh.restart(who)?;
        }
        assert!(w.mesh.node(who)?.journal().notes()?.is_empty());
        assert_eq!(whole(&w, who, &first)?, Some(true));
        assert_eq!(walk(&mut w, a, who)?, 0);
        let handed = Delivery::Full(second.clone()).encode();
        assert_eq!(
            w.mesh.deliver_unasked(who, &handed)?,
            Verdict::NotCopied(root)
        );
        assert_eq!(whole(&w, who, &second)?, None);
        assert!(w.mesh.node(who)?.serves(&root)?);
        assert_eq!(gaps(&w, who, &one("a"))?, [Gap::NeverWalked]);
    }
    want(&mut w, who, &[one("a")])?;
    walk(&mut w, a, who)?;
    assert_eq!(whole(&w, who, &second)?, Some(true));
    assert_eq!(gaps(&w, who, &one("a"))?, []);
    Ok(())
}

/// A walk says why it ended, and the node says what it still lacks.
#[test]
fn a_walk_that_ends_says_why_and_the_node_what_it_lacks() -> Outcome {
    let (mut w, [a, b, behind]) = World::trio()?;
    let root = w.project;
    w.mesh.write(a, root, "a", "title", b"one")?;
    walk_servers(&mut w, a, behind)?;
    let second = w.mesh.write(a, root, "a", "title", b"two")?;
    want(&mut w, b, &[one("a")])?;
    w.mesh.deliver_header(b, &second)?;
    let end = |w: &mut World, from: Who| -> Outcome<Option<End>> {
        let source = w.mesh.node(from)?.key();
        let mut walk = w.mesh.node(b)?.walk(root, source)?;
        assert_eq!(walk.end(), None);
        while w.mesh.step(&mut walk, from, b, ROOM, |_| ())?.is_some() {}
        Ok(walk.end())
    };
    let stranger = w.mesh.start("stranger")?;
    assert_eq!(end(&mut w, stranger)?, Some(End::Refused));
    assert_eq!(end(&mut w, behind)?, Some(End::Through));
    let lacks = Gap::Withheld {
        chain: second.header().chain(),
        number: second.header().number().ok_or("no number")?,
    };
    let missing = w.mesh.node(b)?.missing(&root)?;
    assert!(missing.contains(&(one("a"), vec![lacks])), "{missing:?}");
    assert_eq!(end(&mut w, a)?, Some(End::Through));
    assert_eq!(w.mesh.node(b)?.missing(&root)?, []);
    Ok(())
}

/// The hash of what a node has last changes with an entry and with what the
/// node wants, and is alike on two nodes that have the same.
#[test]
fn two_nodes_with_the_same_newest_entries_give_the_same_hash() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let root = w.project;
    for who in [a, b] {
        want(&mut w, who, &[Part::All])?;
    }
    walk_servers(&mut w, a, b)?;
    walk_servers(&mut w, b, a)?;
    let of =
        |w: &World, who: Who| -> Outcome<[u8; 32]> { Ok(w.mesh.node(who)?.newest_digest(&root)?) };
    let same = of(&w, a)?;
    assert_eq!(same, of(&w, b)?);
    let entry = w.mesh.write(a, root, "a", "title", b"one")?;
    assert_ne!(same, of(&w, a)?);
    w.mesh.deliver(b, &entry)?;
    assert_eq!(of(&w, a)?, of(&w, b)?);
    want(&mut w, b, &[one("a")])?;
    assert_ne!(of(&w, a)?, of(&w, b)?);
    Ok(())
}

/// A build that does not know what places a note in another cannot say what
/// is contained in one, and says so.
#[test]
fn a_build_that_reads_no_container_is_never_sure_of_what_one_contains() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    walk_servers(&mut w, a, b)?;
    let blind = w.mesh.start_built("blind", Build::storing())?;
    w.join(blind)?;
    let everything = grant_to(&w, blind, Access::Read, Scope::Root)?;
    w.mesh.node_mut(b)?.state(w.project, everything)?;
    walk_servers(&mut w, b, a)?;
    let part = Part::Under(at("a"));
    want(&mut w, blind, &[part.clone(), one("a")])?;
    walk(&mut w, a, blind)?;
    assert_eq!(gaps(&w, blind, &one("a"))?, []);
    assert_eq!(gaps(&w, blind, &part)?, [Gap::Moving(at("a"))]);
    Ok(())
}

/// What is known of a part holds for each part inside it, with no new walk.
#[test]
fn what_is_known_of_a_part_stays_known_when_the_parts_change() -> Outcome {
    let (mut w, [a, b, asker]) = World::trio()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    let secret = grant_to(&w, asker, Access::Read, Scope::Root)?;
    w.mesh.node_mut(b)?.state(w.project, secret)?;
    walk_servers(&mut w, b, a)?;
    w.mesh.write(a, w.project, "b", "title", b"one")?;
    want(&mut w, asker, &[one("a")])?;
    walk(&mut w, a, asker)?;
    assert_eq!(gaps(&w, asker, &one("a"))?, []);
    // Wider: the part inside is as sure as it was.
    want(&mut w, asker, &[notes()])?;
    assert_eq!(gaps(&w, asker, &one("a"))?, []);
    assert!(!gaps(&w, asker, &notes())?.is_empty());
    walk(&mut w, a, asker)?;
    assert_eq!(gaps(&w, asker, &notes())?, []);
    // Narrower: what was outside the wide part is outside the narrow one.
    want(&mut w, asker, &[one("b")])?;
    assert_eq!(gaps(&w, asker, &one("b"))?, []);
    Ok(())
}

/// Anyone can sign as many entries as they like. A source that hands them on
/// one by one, and always says that there is more, is left.
#[test]
fn a_source_that_hands_on_strangers_without_end_is_left() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    walk_servers(&mut w, a, b)?;
    let liar = guest(&mut w, b, "liar", &["a"])?;
    let mut strays = Vec::new();
    for number in 0..40 {
        let stranger = w.mesh.start(&format!("stranger {number}"))?;
        let change = w
            .mesh
            .change(stranger, w.owner, relaxed("a", "title", b"mine")?)?;
        let stray =
            w.mesh
                .forge_content(stranger, w.project, &Content::Change(Box::new(change)))?;
        strays.push(Delivery::Full(stray).encode());
    }
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk_within(w.project, source, FEW)?;
    let mut asks = 0_usize;
    for stray in strays {
        if node.ask(&mut walk, ROOM)?.is_none() {
            break;
        }
        asks = asks.saturating_add(1);
        let reply = Reply::Entries {
            entries: vec![stray],
            walked: Vec::new(),
            heads: Vec::new(),
            more: true,
        };
        node.take_reply(&mut walk, &reply.encode())?;
    }
    // An honest source can hold as many. So this is the room of the asker.
    assert!(matches!(walk.end(), Some(End::RoomTooSmall { .. })));
    assert!(asks < 10, "{asks} replies were taken");
    Ok(())
}

/// A source that has more, and whose entries this node does not take, does
/// not count as walked. The node cannot tell what it left out.
#[test]
fn a_walk_that_passed_over_a_chain_makes_no_part_sure() -> Outcome {
    let (mut w, [a, b, asker]) = World::trio()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    walk_servers(&mut w, a, b)?;
    let owner = w.owner;
    let (other, _) = w.mesh.node_mut(a)?.found_thing(owner, note())?;
    let elsewhere = w.mesh.write(a, Root::Thing(other), "a", "title", b"one")?;
    want(&mut w, asker, &[one("a")])?;
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(asker)?.walk(w.project, source)?;
    let foreign = Delivery::Full(elsewhere).encode();
    let passed = |_: &Ask, reply: &mut Reply| {
        *reply = Reply::Entries {
            entries: vec![foreign.clone()],
            walked: vec![0, 1],
            heads: Vec::new(),
            more: true,
        };
    };
    // The first time it ends the chain that was listed before it, and is asked
    // for again. The second time it is passed.
    for _ in 0..2 {
        w.mesh
            .step_changed(&mut walk, a, asker, ROOM, |_| (), passed)?;
    }
    while w
        .mesh
        .step_changed(
            &mut walk,
            a,
            asker,
            ROOM,
            |_| (),
            |ask, reply| {
                if let (Ask::Entries { .. }, Reply::Entries { walked, .. }) = (ask, reply) {
                    *walked = vec![0, 1];
                }
            },
        )?
        .is_some()
    {}
    assert_eq!(walk.end(), Some(End::BrokenOff));
    assert!(gaps(&w, asker, &one("a"))?.contains(&Gap::NeverWalked));
    Ok(())
}

/// With more chains than an ask has room for, the asks go through them a few
/// at a time, and each is about as long as the room.
#[test]
fn an_ask_lists_as_many_chains_as_there_is_room_for() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    for number in 0..12 {
        let writer = w.mesh.start(&format!("writer {number}"))?;
        w.join(writer)?;
        let grant = w.mesh.grant(a, w.project, writer, "a")?;
        let draft = relaxed("a", "title", b"one")?;
        let entry = w.mesh.write_under(writer, &grant, w.project, &draft)?;
        w.mesh.deliver(a, &entry)?;
    }
    walk_servers(&mut w, a, b)?;
    let last = w.mesh.write(a, w.project, "a", "title", b"two")?;
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
    let mut lengths = Vec::new();
    while w
        .mesh
        .step(&mut walk, a, b, 700, |ask| lengths.push(ask.encode().len()))?
        .is_some()
    {}
    assert!(lengths.len() >= 4, "{lengths:?}");
    assert!(lengths.iter().all(|length| *length < 1_400), "{lengths:?}");
    assert_eq!(whole(&w, b, &last)?, Some(true));
    assert_eq!(gaps(&w, b, &Part::All)?, []);
    Ok(())
}

/// An asker with two headers of one chain, and a node of the owner that says
/// something of both by number. `answer` is what it says, given the head of
/// each. Answers the gaps in `part` after it.
fn told_of_two(part: &Part, answer: impl Fn([ChainHead; 2]) -> Reply) -> Outcome<Vec<Gap>> {
    let (mut w, [a, _, asker]) = World::trio()?;
    let (first, second) = (
        w.mesh.write(a, w.project, "b", "title", b"one")?,
        w.mesh.write(a, w.project, "b", "title", b"two")?,
    );
    want(&mut w, asker, std::slice::from_ref(part))?;
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(asker)?.walk(w.project, source)?;
    let said = answer([head_of(&first)?, head_of(&second)?]);
    let from_first = first.header().number().ok_or("no number")?;
    let mut is_told = false;
    while w
        .mesh
        .step_changed(
            &mut walk,
            a,
            asker,
            ROOM,
            |_| (),
            |ask, reply| {
                if let Ask::Named { runs, .. } = ask {
                    // The two are all that is asked about in their chain.
                    is_told |= runs.iter().any(|(chain, runs)| {
                        *chain == first.header().chain()
                            && runs.first().is_some_and(|(from, _)| *from == from_first)
                    });
                    *reply = said.clone();
                }
            },
        )?
        .is_some()
    {}
    assert!(is_told);
    assert_eq!(whole(&w, asker, &second)?, Some(false));
    gaps(&w, asker, part)
}

/// A source speaks by number up to the entry that it names, and no further.
/// Past it the chain that it holds may be another branch.
#[test]
fn what_a_source_says_past_the_entry_it_names_is_not_taken() -> Outcome {
    let left = told_of_two(&one("a"), |[first, _]| {
        Reply::decode(&all_outside(2, 2, vec![first])).unwrap_or(Reply::Nothing)
    })?;
    assert!(
        left.iter()
            .any(|gap| matches!(gap, Gap::Withheld { number, .. } if number.get() > 1)),
        "{left:?}"
    );
    Ok(())
}

/// What an entity contains changes, so nobody can say for good that an entry
/// is outside of it. Only which entity the entry changes settles that.
#[test]
fn no_entry_is_outside_of_what_an_entity_contains() -> Outcome {
    let left = told_of_two(&Part::Under(at("a")), |[_, second]| Reply::Named {
        entries: Vec::new(),
        by: vec![second],
        outside: vec![(0, vec![(0, 9)]), (1, vec![(0, 9)])],
        labels: Vec::new(),
        done: 9,
    })?;
    assert!(!left.is_empty());
    Ok(())
}

/// A walk asks in several windows, and the source can lose in between what
/// it knew. A part is walked only when it was known in each.
#[test]
fn a_part_is_walked_only_when_every_window_says_so() -> Outcome {
    for lost in [false, true] {
        let (mut w, [a, b, asker]) = World::trio()?;
        for who in [a, b] {
            w.mesh.write(who, w.project, "a", "title", b"one")?;
        }
        walk_servers(&mut w, a, b)?;
        walk_servers(&mut w, b, a)?;
        want(&mut w, asker, &[one("a")])?;
        walk(&mut w, a, asker)?;
        // It keeps both chains and forgets that it walked, so it lists them
        // in two windows.
        w.mesh.node_mut(asker)?.stop_copying(w.project)?;
        want(&mut w, asker, &[one("a")])?;
        let source = w.mesh.node(a)?.key();
        let mut walk = w.mesh.node(asker)?.walk(w.project, source)?;
        let mut windows = 0_u32;
        while w
            .mesh
            .step_changed(
                &mut walk,
                a,
                asker,
                1,
                |_| (),
                |_, reply| {
                    if let Reply::Entries { walked, more, .. } = reply
                        && !*more
                    {
                        windows = windows.saturating_add(1);
                        if lost && windows > 1 {
                            walked.clear();
                        }
                    }
                },
            )?
            .is_some()
        {}
        assert!(windows > 1);
        let left = gaps(&w, asker, &one("a"))?;
        assert_eq!(left.contains(&Gap::NeverWalked), lost, "{left:?}");
    }
    Ok(())
}

/// A source whose word is not noted still says what moved through an entity,
/// and the asker fetches the history of it in the same walk.
#[test]
fn what_moved_through_is_fetched_from_a_source_that_is_not_believed() -> Outcome {
    let (mut w, [a, b, asker]) = World::trio()?;
    let relay = w.mesh.start("relay")?;
    w.join(relay)?;
    let everything = grant_to(&w, relay, Access::Read, Scope::Root)?;
    w.mesh.node_mut(b)?.state(w.project, everything)?;
    walk_servers(&mut w, b, a)?;
    let mut moved = Vec::new();
    for (id, inside) in [("m", "x"), ("k", "m"), ("k", "y"), ("m", "y")] {
        moved.push(w.mesh.write_seen(a, w.project, &put(id, inside)?)?);
    }
    want(&mut w, relay, &[Part::Of(Scope::Root)])?;
    walk(&mut w, a, relay)?;
    want(&mut w, asker, &[Part::Under(at("x"))])?;
    walk(&mut w, relay, asker)?;
    for entry in &moved {
        assert_eq!(whole(&w, asker, entry)?, Some(true));
    }
    Ok(())
}

/// A source of a build that does not know what places a note says too little
/// of a change of one. The asker fetches the change and reads it itself.
#[test]
fn a_change_that_the_source_cannot_place_is_fetched() -> Outcome {
    let (mut w, [a, asker]) = World::pair()?;
    let part = Part::Under(at("x"));
    want(&mut w, asker, std::slice::from_ref(&part))?;
    // It is told what this changes, and has no reason yet to fetch it.
    let title = w
        .mesh
        .write_seen(a, w.project, &relaxed("m", "title", b"one")?)?;
    walk(&mut w, a, asker)?;
    assert_eq!(whole(&w, asker, &title)?, Some(false));
    let inside = w.mesh.write_seen(a, w.project, &put("m", "x")?)?;
    let blind = Build::storing().reading(&note().package, note().major);
    w.mesh.install(a, blind)?;
    walk(&mut w, a, asker)?;
    for entry in [&title, &inside] {
        assert_eq!(whole(&w, asker, entry)?, Some(true));
    }
    assert_eq!(gaps(&w, asker, &part)?, []);
    assert_eq!(w.mesh.node(asker)?.list(w.project, &part)?.value.len(), 1);
    Ok(())
}

/// The parts of a reply that speak of entries by count.
fn said(reply: &[u8]) -> Outcome<(Vec<ChainHead>, usize, usize, u64)> {
    match Reply::decode(reply)? {
        Reply::Named {
            by,
            outside,
            labels,
            done,
            ..
        } => Ok((by, outside.len(), labels.len(), done)),
        _ => Err("it says nothing of entries".into()),
    }
}

/// Past a fork a number is of more than one entry, so a source stops there.
#[test]
fn a_source_speaks_by_number_only_before_a_fork() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let opens = w.mesh.write(c, w.project, "a", "title", b"one")?;
    let start = w.mesh.snapshot(c)?;
    let mut entries = vec![opens.clone()];
    for value in [b"two", b"six"] {
        w.mesh.roll_back(c, start.clone())?;
        for _ in 0..2 {
            entries.push(w.mesh.write(c, w.project, "a", "title", value)?);
        }
    }
    for entry in &entries {
        w.mesh.deliver(a, entry)?;
    }
    let ask = Numbers(opens.header().chain()).ask(w.project, &[one("b")]);
    let (by, ..) = said(&reply(&mut w, a, b, &ask, ROOM)?)?;
    assert_eq!(by, [head_of(&opens)?]);
    Ok(())
}

/// A source does not say that a grant is not the asker's while it does not
/// know whose it is, and calls no entry outside of what an entity contains.
#[test]
fn a_source_leaves_open_what_it_cannot_say() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let grant = Statement::Grant(Grant {
        holder: Holder::Principal(PrincipalId::parse(&format!(
            "principal-blake3:{}",
            "1".repeat(64)
        ))?),
        access: Access::Read,
        scope: one_scope("b"),
        not_before: None,
        not_after: None,
    });
    let grant = w.mesh.node_mut(a)?.state(w.project, grant)?;
    let other = w.mesh.write(a, w.project, "b", "title", b"one")?;
    let root = w.project;
    let cases = [
        (&grant, Part::Mine, (0, 1)),
        (&grant, one("a"), (1, 1)),
        (&grant, Part::Under(at("a")), (0, 1)),
        (&other, Part::Mine, (1, 1)),
        (&other, one("a"), (1, 1)),
        (&other, Part::Under(at("a")), (0, 1)),
    ];
    for (entry, part, wanted) in cases {
        let ask = about(root, &[part], vec![entry.header().id()], Vec::new());
        let (_, outside, labels, _) = said(&reply(&mut w, a, b, &ask, ROOM)?)?;
        assert_eq!((outside, labels), wanted);
    }
    Ok(())
}

/// What a source cannot explain, and what it was told, goes on to who asks.
#[test]
fn a_partial_source_passes_on_its_doubt_and_what_it_was_told() -> Outcome {
    let (mut w, [a, b, asker]) = World::trio()?;
    let part = Part::Under(at("x"));
    w.mesh.write_seen(a, w.project, &put("m", "x")?)?;
    let other = w.mesh.write(a, w.project, "z", "title", b"one")?;
    want(&mut w, b, std::slice::from_ref(&part))?;
    walk(&mut w, a, b)?;
    assert_eq!(whole(&w, b, &other)?, Some(false));
    want(&mut w, asker, std::slice::from_ref(&part))?;
    walk(&mut w, b, asker)?;
    assert_eq!(whole(&w, asker, &other)?, Some(false));
    assert_eq!(gaps(&w, asker, &part)?, []);

    let (mut w, [_, b, c]) = World::trio()?;
    let hidden = w.mesh.write(c, w.project, "a", "title", b"one")?;
    w.mesh.deliver_header(b, &hidden)?;
    let asker = guest(&mut w, b, "guest", &["a"])?;
    want(&mut w, asker, &[one("a")])?;
    walk(&mut w, b, asker)?;
    assert_eq!(whole(&w, asker, &hidden)?, Some(false));
    assert!(!gaps(&w, asker, &one("a"))?.is_empty());
    Ok(())
}

/// Each entry that is named takes room in a reply, also one that the source
/// does not hold. What an entry rests on is given whole or in the next one.
#[test]
fn a_source_does_no_more_for_an_ask_than_the_room_is_worth() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let first = w.mesh.write(a, w.project, "a", "title", b"one")?;
    let second = w.mesh.write(a, w.project, "a", "title", b"two")?;
    let root = w.project;
    let unknown = (0..9)
        .map(|number| EntryId::parse(&format!("entry-blake3:{number:064x}")))
        .collect::<Result<Vec<_>, _>>()?;
    let ask = about(root, &[one("a")], unknown, Vec::new());
    let (.., done) = said(&reply(&mut w, a, b, &ask, 3)?)?;
    assert_eq!(done, 3);
    let rests = vec![first.header().id(), second.header().id()];
    let ask = about(root, &[one("a")], Vec::new(), rests);
    let (.., done) = said(&reply(&mut w, a, b, &ask, 1)?)?;
    assert_eq!(done, 1);
    Ok(())
}

/// A node that copied what an entity contains knows each entity it follows
/// by that. It says nothing for one that it does not follow.
#[test]
fn what_an_entity_contains_makes_sure_only_what_is_followed() -> Outcome {
    let (mut w, [a, asker]) = World::pair()?;
    w.mesh.write_seen(a, w.project, &put("m", "x")?)?;
    want(&mut w, asker, &[Part::Under(at("x"))])?;
    walk(&mut w, a, asker)?;
    for id in ["x", "m"] {
        assert_eq!(gaps(&w, asker, &one(id))?, []);
    }
    assert_eq!(gaps(&w, asker, &one("z"))?, [Gap::NeverWalked]);
    Ok(())
}

/// Two walks from two sources that run at once. What one brings, the other
/// gets again while its reply was on the way. Both go on to their end.
#[test]
fn a_walk_goes_on_when_another_source_brought_its_page_first() -> Outcome {
    let (mut w, [a, b, asker]) = World::trio()?;
    for who in [a, b] {
        w.mesh.node_mut(who)?.want(w.project, [Part::All])?;
    }
    for number in 0..30_u8 {
        w.mesh.write(a, w.project, "a", "title", &[number])?;
    }
    walk_servers(&mut w, a, b)?;
    want(&mut w, asker, &[one("a")])?;
    let sources = [a, b];
    let key = w.mesh.node(asker)?.key();
    let mut walks = Vec::new();
    for source in sources {
        let of = w.mesh.node(source)?.key();
        walks.push(w.mesh.node(asker)?.walk(w.project, of)?);
    }
    loop {
        // Both are asked before either reply is taken.
        let mut replies = Vec::new();
        for (source, walk) in sources.iter().zip(&mut walks) {
            let ask = w.mesh.node(asker)?.ask(walk, 1)?;
            replies.push(match ask {
                Some(ask) => Some(w.mesh.node_mut(*source)?.serve(&key, &ask, 1)?),
                None => None,
            });
        }
        if replies.iter().all(Option::is_none) {
            break;
        }
        for (reply, walk) in replies.iter().zip(&mut walks) {
            if let Some(reply) = reply {
                w.mesh.node_mut(asker)?.take_reply(walk, reply)?;
            }
        }
    }
    for walk in &walks {
        assert_eq!(walk.end(), Some(End::Through));
    }
    assert_eq!(gaps(&w, asker, &one("a"))?, []);
    Ok(())
}

/// The owner grants something to a principal that no node of the owner knows
/// yet. A reader is sure of its parts all the same, and the node that the
/// grant is for gets it once the owner knows whose node it is.
#[test]
fn a_grant_to_a_principal_nobody_knows_yet_leaves_no_part_unsure() -> Outcome {
    let (mut w, [a, holder]) = World::pair()?;
    let reader = guest(&mut w, a, "reader", &["b"])?;
    let (principal, founding) = w.mesh.found_principal(holder, &[(holder, EVERY_ROLE)])?;
    let early = grant_to(&w, holder, Access::Read, one_scope("b"))?;
    w.mesh.node_mut(a)?.state(w.project, early)?;
    let late = Statement::Grant(Grant {
        holder: Holder::Principal(principal),
        access: Access::Read,
        scope: one_scope("c"),
        not_before: None,
        not_after: None,
    });
    let late = w.mesh.node_mut(a)?.state(w.project, late)?;
    for who in [reader, holder] {
        want(&mut w, who, &[one("b"), Part::Under(at("b"))])?;
        walk(&mut w, a, who)?;
        assert_eq!(whole(&w, who, &late)?, Some(false));
        assert_eq!(gaps(&w, who, &one("b"))?, []);
        assert!(!gaps(&w, who, &Part::Mine)?.is_empty());
        // Neither may ask what the note contains.
        let missing = w.mesh.node(who)?.missing(&w.project)?;
        assert!(
            missing
                .iter()
                .all(|(part, _)| *part == Part::Under(at("b")))
        );
    }
    w.mesh
        .node_mut(a)?
        .want(Root::Principal(principal), [Part::All])?;
    w.mesh.deliver(a, &founding)?;
    for (who, is_its) in [(reader, false), (holder, true)] {
        walk(&mut w, a, who)?;
        assert_eq!(whole(&w, who, &late)?, Some(is_its));
        assert_eq!(gaps(&w, who, &Part::Mine)?, []);
    }
    Ok(())
}

/// A reply is on its way while another source shows that more is contained in
/// what is wanted. It was made for the smaller set, and it is not taken as
/// the answer for the larger one.
#[test]
fn a_reply_made_before_a_move_was_known_makes_nothing_sure() -> Outcome {
    let part = Part::Under(at("y"));
    for next in [vec![part.clone()], vec![Part::Of(Scope::Root)]] {
        let (mut w, [a, b, asker]) = World::trio()?;
        want(&mut w, b, &[Part::All])?;
        walk(&mut w, a, b)?;
        w.mesh.write_seen(a, w.project, &put("m", "y")?)?;
        // This source has not seen the move.
        let title = w.mesh.write(b, w.project, "m", "title", b"one")?;
        want(&mut w, asker, std::slice::from_ref(&part))?;
        let (key, source) = (w.mesh.node(asker)?.key(), w.mesh.node(b)?.key());
        let mut walking = w.mesh.node(asker)?.walk(w.project, source)?;
        while let Some(ask) = w.mesh.node(asker)?.ask(&mut walking, ROOM)? {
            let reply = w.mesh.node_mut(b)?.serve(&key, &ask, ROOM)?;
            walk(&mut w, a, asker)?;
            w.mesh.node_mut(asker)?.take_reply(&mut walking, &reply)?;
        }
        let is_held = whole(&w, asker, &title)? == Some(true);
        assert!(is_held || !gaps(&w, asker, &part)?.is_empty());
        w.mesh.node_mut(asker)?.want(w.project, next.clone())?;
        walk_servers(&mut w, a, b)?;
        walk_servers(&mut w, b, a)?;
        for wanted in &next {
            let is_held = whole(&w, asker, &title)? == Some(true);
            assert!(is_held || !gaps(&w, asker, wanted)?.is_empty());
            walk(&mut w, a, asker)?;
            assert_eq!(whole(&w, asker, &title)?, Some(true));
            assert_eq!(gaps(&w, asker, wanted)?, []);
        }
    }
    Ok(())
}

/// A node of the owner that holds a grant as a header alone cannot tell whose
/// it is. The holder gets it from the next one.
#[test]
fn a_header_may_be_a_grant_to_who_asks() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let holder = guest(&mut w, b, "holder", &["a"])?;
    let other = w.mesh.write(a, w.project, "b", "title", b"one")?;
    let grant = grant_to(&w, holder, Access::Read, one_scope("b"))?;
    let grant = w.mesh.node_mut(a)?.state(w.project, grant)?;
    want(&mut w, b, &[one("a")])?;
    walk(&mut w, a, b)?;
    for entry in [&other, &grant] {
        assert_eq!(whole(&w, b, entry)?, Some(false));
    }
    want(&mut w, holder, &[one("a")])?;
    walk(&mut w, b, holder)?;
    assert_eq!(whole(&w, holder, &grant)?, Some(false));
    assert_eq!(gaps(&w, holder, &one("a"))?, []);
    assert!(!gaps(&w, holder, &Part::Mine)?.is_empty());
    w.mesh.walk(b, a, w.project)?;
    walk(&mut w, a, holder)?;
    assert_eq!(whole(&w, holder, &grant)?, Some(true));
    Ok(())
}

/// An asker can name any entry for any chain. One that is in another chain,
/// or under another root, tells the source nothing of what the asker has.
#[test]
fn an_entry_of_another_chain_says_nothing_of_the_one_it_is_listed_for() -> Outcome {
    let (mut w, [a, b, asker]) = World::trio()?;
    for id in ["a", "b"] {
        w.mesh.write(b, w.project, id, "title", b"one")?;
    }
    walk_servers(&mut w, a, b)?;
    let of_a = w.mesh.write(a, w.project, "a", "title", b"two")?;
    let (other, _) = w.mesh.found_thing(a, w.owner, &note())?;
    for id in ["a", "b", "c"] {
        w.mesh.write(a, Root::Thing(other), id, "title", b"other")?;
    }
    let of_other = w.mesh.write(a, Root::Thing(other), "a", "title", b"last")?;
    let chain = ChainId::of(&w.mesh.node(b)?.key(), &w.project);
    let listing = |chain: ChainId, id: EntryId| {
        let mut ask = entries(w.project, &[Part::All]);
        if let Ask::Entries { tips, .. } = &mut ask {
            tips.push((chain, id));
        }
        ask
    };
    let unknown = listing(chain, EntryId::LEAST);
    let elsewhere = listing(of_other.header().chain(), of_other.header().id());
    let wrong = [&of_a, &of_other].map(|entry| listing(chain, entry.header().id()));
    let nothing = entries(w.project, &[Part::All]);
    let nothing = reply(&mut w, a, asker, &nothing, ROOM)?;
    assert_eq!(reply(&mut w, a, asker, &elsewhere, ROOM)?, nothing);
    // The source names its own newest entry, as for one that it never saw.
    let unknown = reply(&mut w, a, asker, &unknown, ROOM)?;
    assert_ne!(unknown, nothing);
    for wrong in wrong {
        assert_eq!(reply(&mut w, a, asker, &wrong, ROOM)?, unknown);
    }
    Ok(())
}

/// What a source that is not believed says of a header serves to ask that
/// source for more. It is not noted, and changes no answer.
#[test]
fn a_header_is_not_placed_by_the_word_of_a_source_that_is_not_believed() -> Outcome {
    let (mut w, [a, b, asker]) = World::trio()?;
    for (id, inside) in [("m", "x"), ("n", "y"), ("o", "y")] {
        w.mesh.write_seen(a, w.project, &put(id, inside)?)?;
    }
    walk_servers(&mut w, a, b)?;
    let liar = guest(&mut w, b, "liar", &["m"])?;
    let part = Part::Under(at("x"));
    want(&mut w, asker, std::slice::from_ref(&part))?;
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(asker)?.walk(w.project, source)?;
    // The headers come from a node of the owner, and nothing about them.
    while !w
        .mesh
        .node(asker)?
        .ask(&mut walk, ROOM)?
        .is_some_and(|ask| matches!(Ask::decode(&ask), Ok(Ask::Named { .. })))
    {
        w.mesh.step(&mut walk, a, asker, ROOM, |_| ())?;
    }
    let before = gaps(&w, asker, &part)?;
    assert!(!before.is_empty());
    let noted = |w: &World| -> Outcome<usize> {
        let notes = w.mesh.node(asker)?.journal().notes()?;
        let kinds = notes
            .iter()
            .filter_map(|note| note.name.split(|byte| *byte == 0).nth(1)?.first().copied());
        Ok(kinds.filter(|kind| *kind == b'l').count())
    };
    assert_eq!(noted(&w)?, 0);
    let source = w.mesh.node(liar)?.key();
    // It takes up room while the walk is open, though all of it is dropped then.
    for (unproved, is_full) in [(0, true), (1 << 20, false)] {
        let limits = Limits {
            idle: 100,
            unproved,
            reading: 8 << 20,
        };
        let node = w.mesh.node_mut(asker)?;
        let mut walk = node.walk_within(w.project, source, limits)?;
        let mut said = 0_u32;
        while let Some(ask) = node.ask(&mut walk, ROOM)? {
            let answer = match Ask::decode(&ask)? {
                Ask::Entries { .. } => last_page(Vec::new(), &[0, 1, 2]),
                Ask::Named { runs, .. } => {
                    said = said.saturating_add(1);
                    let by = runs
                        .iter()
                        .filter_map(|(chain, _)| match node.head(chain) {
                            Ok(myko_node::HeadReading::Current(head)) => Some(head),
                            _ => None,
                        })
                        .collect();
                    Reply::Named {
                        entries: Vec::new(),
                        by,
                        outside: (0..3).map(|part| (part, vec![(0, 99)])).collect(),
                        labels: vec![(None, vec![(0, 99)])],
                        done: 100,
                    }
                    .encode()
                }
            };
            node.take_reply(&mut walk, &answer)?;
        }
        assert!(said > 0);
        assert_eq!(
            matches!(walk.end(), Some(End::RoomTooSmall { .. })),
            is_full,
            "{:?}",
            walk.end()
        );
    }
    assert_eq!(noted(&w)?, 0);
    assert_eq!(gaps(&w, asker, &part)?, before);
    walk_to_end(&mut w, a, asker)?;
    assert!(noted(&w)? > 0);
    assert_eq!(gaps(&w, asker, &part)?, []);
    Ok(())
}

/// Walks until one began and ended by itself.
fn walk_to_end(w: &mut World, from: Who, to: Who) -> Outcome {
    let source = w.mesh.node(from)?.key();
    loop {
        let mut one = w.mesh.node(to)?.walk(w.project, source)?;
        while w.mesh.step(&mut one, from, to, ROOM, |_| ())?.is_some() {}
        if !one.is_resumed() {
            assert_eq!(one.end(), Some(End::Through));
            return Ok(());
        }
    }
}
