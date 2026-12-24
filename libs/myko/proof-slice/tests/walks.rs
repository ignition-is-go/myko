//! What a node copies, what it is given, and what it says of its own copy,
//! one rule at a time. `walk_histories.rs` holds the same rules together
//! over random histories.

#![allow(clippy::panic_in_result_fn)]

use std::collections::BTreeSet;

use myko_entry::{
    Access, ActsBy, Ask, ChainHead, ChainId, Content, Delivery, EntityRef, Entry, EntryId, Grant,
    Holder, ListVersion, Part, Reply, Root, Scope, Sequence, Statement, Subject, Wanted,
};
use myko_journal::Journal as _;
use myko_node::{Awaiting, Build, Draft, Gap, HeadReading, Refusal, Verdict};
use myko_proof_slice::{Outcome, Shown, Who, World, head_of, named, note, relaxed, removal};

const ROOM: usize = 16_384;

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
    Ok(w.mesh.node(who)?.gaps(&w.project, part))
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
        tips: Vec::new(),
        parts: parts
            .iter()
            .map(|part| Wanted {
                part: part.clone(),
                members: None,
                joining: false,
                rest: false,
                upto: Vec::new(),
            })
            .collect(),
    }
}

/// The reply of `from` to `ask`, as it goes over the wire.
fn reply(w: &mut World, from: Who, to: Who, ask: &Ask, space: usize) -> Outcome<Vec<u8>> {
    let key = w.mesh.node(to)?.key();
    Ok(w.mesh.node_mut(from)?.serve(&key, &ask.encode(), space)?)
}

fn deliveries(reply: &[u8]) -> Outcome<Vec<Vec<u8>>> {
    Ok(match Reply::decode(reply)? {
        Reply::Entries { entries, .. } | Reply::Named { entries, .. } => entries,
        _ => Vec::new(),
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
            Ask::Named {
                root,
                parts: vec![(Part::All, None)],
                lacks: Vec::new(),
                rests: Vec::new(),
            },
            Ask::Members {
                root,
                start: at("a"),
                after: None,
            },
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
    let ask = Ask::Named {
        root: w.project,
        parts: vec![(one("a"), None), (one("c"), None)],
        lacks: all.iter().map(|entry| entry.header().id()).collect(),
        rests: vec![hidden.header().id()],
    };
    let given = reply(&mut w, a, who, &ask, ROOM)?;
    assert_eq!(contents(&deliveries(&given)?, &all), 1);
    assert_eq!(deliveries(&given)?.len(), 1);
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
        |root, start: &str| Ask::Members {
            root,
            start: at(start),
            after: None,
        },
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
        Ok(matches!(Reply::decode(reply)?, Reply::Entries { whole, .. } if whole == [one("a")]))
    };
    assert!(holds_whole(&reply(&mut w, who, a, &part, ROOM)?)?);
    // It never had a right to what an entity contains.
    let members = Ask::Members {
        root: w.project,
        start: at("a"),
        after: None,
    };
    let nothing = Reply::Nothing.encode();
    assert_eq!(reply(&mut w, who, a, &members, ROOM)?, nothing);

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
    assert!(node.list(w.project, &one("a")).is_complete());
    assert!(!node.list(w.project, &notes()).is_complete());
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
    let mut walking = node.walk(w.project, source);
    node.ask(&mut walking, ROOM).ok_or("no ask")?;
    let given = Reply::Entries {
        entries: vec![Delivery::Withheld(first.header().clone()).encode()],
        whole: vec![one("a"), Part::Evidence],
        upto: vec![head_of(&first)?],
        moved: Vec::new(),
        heads: Vec::new(),
        more: false,
    };
    node.take_reply(&mut walking, &given.encode())?;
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
    let lie = Reply::Entries {
        entries: vec![
            Delivery::Full(first).encode(),
            Delivery::Withheld(hidden.header().clone()).encode(),
        ],
        whole: vec![one("a"), Part::Evidence],
        upto: vec![head_of(&hidden)?],
        moved: Vec::new(),
        heads: Vec::new(),
        more: false,
    };
    let said_outside = Reply::Named {
        entries: Vec::new(),
        of: vec![one("a"), Part::Evidence],
        outside: vec![hidden.header().id()],
        done: 1,
    };
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(who)?;
    let mut walk_of_it = node.walk(w.project, source);
    assert!(node.ask(&mut walk_of_it, ROOM).is_some());
    node.take_reply(&mut walk_of_it, &lie.encode())?;
    assert!(node.ask(&mut walk_of_it, ROOM).is_some());
    node.take_reply(&mut walk_of_it, &said_outside.encode())?;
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
    let mut endless = node.walk(w.project, source);
    let push = Reply::Entries {
        entries: vec![
            Delivery::Full(founding).encode(),
            Delivery::Full(elsewhere).encode(),
            b"no entry".to_vec(),
        ],
        whole: Vec::new(),
        upto: Vec::new(),
        moved: Vec::new(),
        heads: Vec::new(),
        more: true,
    };
    assert!(node.ask(&mut endless, ROOM).is_some());
    assert!(node.take_reply(&mut endless, &push.encode())?.is_empty());
    assert_eq!(node.journal().records().count(), held);
    // It gave nothing new and says there is more. The node stops asking.
    assert!(endless.is_done());
    Ok(())
}

/// A number says something only of the branch it was said of, so a node notes
/// one when it holds the entry the source names with it.
#[test]
fn a_number_is_noted_only_with_the_entry_it_names() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    want(&mut w, b, &[Part::All])?;
    walk(&mut w, a, b)?;
    let hidden = w.mesh.write(a, w.project, "a", "title", b"one")?;
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walking = node.walk(w.project, source);
    assert!(node.ask(&mut walking, ROOM).is_some());
    let early = Reply::Entries {
        entries: Vec::new(),
        whole: vec![Part::All, Part::Evidence],
        upto: vec![head_of(&hidden)?],
        moved: Vec::new(),
        heads: Vec::new(),
        more: false,
    };
    node.take_reply(&mut walking, &early.encode())?;
    w.mesh.deliver_header(b, &hidden)?;
    assert!(!gaps(&w, b, &Part::All)?.is_empty());
    walk(&mut w, a, b)?;
    assert_eq!(whole(&w, b, &hidden)?, Some(true));
    assert!(gaps(&w, b, &Part::All)?.is_empty());
    Ok(())
}

/// The evidence says whose changes stand. A source that has a part whole and
/// not the evidence makes no answer over the part complete.
#[test]
fn a_part_is_complete_only_with_the_evidence() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    want(&mut w, b, &[one("a")])?;
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walking = node.walk(w.project, source);
    node.ask(&mut walking, ROOM).ok_or("no ask")?;
    let only = Reply::Entries {
        entries: Vec::new(),
        whole: vec![one("a")],
        upto: Vec::new(),
        moved: Vec::new(),
        heads: Vec::new(),
        more: false,
    };
    node.take_reply(&mut walking, &only.encode())?;
    while let Some(ask) = node.ask(&mut walking, ROOM) {
        assert!(matches!(Ask::decode(&ask)?, Ask::Named { .. }));
        let rest = Reply::Named {
            entries: Vec::new(),
            of: vec![one("a")],
            outside: Vec::new(),
            done: 1,
        };
        node.take_reply(&mut walking, &rest.encode())?;
    }
    assert!(!gaps(&w, b, &one("a"))?.is_empty());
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
    let hidden = [
        w.mesh.write(a, w.project, "a", "title", b"one")?,
        w.mesh.write(a, w.project, "a", "title", b"two")?,
    ];
    for entry in &hidden {
        w.mesh.deliver_header(b, entry)?;
    }
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walking = node.walk(w.project, source);
    let nothing = Reply::Entries {
        entries: Vec::new(),
        whole: Vec::new(),
        upto: Vec::new(),
        moved: Vec::new(),
        heads: Vec::new(),
        more: false,
    };
    node.ask(&mut walking, 1).ok_or("no ask")?;
    node.take_reply(&mut walking, &nothing.encode())?;
    let Ask::Named { lacks, .. } = Ask::decode(&node.ask(&mut walking, 1).ok_or("no ask")?)? else {
        return Err("the walk names nothing".into());
    };
    assert_eq!(lacks.len(), 1);
    let both = Reply::Named {
        entries: Vec::new(),
        of: vec![one("a"), Part::Evidence],
        outside: hidden.iter().map(|entry| entry.header().id()).collect(),
        done: 1,
    };
    node.take_reply(&mut walking, &both.encode())?;
    assert!(!gaps(&w, b, &one("a"))?.is_empty());
    Ok(())
}

/// A narrowing drops changes. What says who may write and read stays whole.
#[test]
fn a_narrowing_keeps_every_statement() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let who = w.mesh.start("guest")?;
    let grant = w.mesh.grant(a, w.project, who, "b")?;
    let change = w.mesh.write(a, w.project, "b", "title", b"one")?;
    walk_servers(&mut w, a, b)?;
    want(&mut w, c, &[Part::All])?;
    walk(&mut w, a, c)?;
    walk(&mut w, b, c)?;
    want(&mut w, c, &[one("a")])?;
    assert_eq!(whole(&w, c, &change)?, Some(false));
    assert_eq!(whole(&w, c, &grant)?, Some(true));
    Ok(())
}

/// A node held an entry whole and knew what it was of. It drops the content,
/// and still knows that the header hides nothing of what stays.
#[test]
fn what_a_narrowing_drops_leaves_no_gap_in_what_stays() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    want(&mut w, b, &[one("a")])?;
    want(&mut w, c, &[one("a"), one("b")])?;
    walk(&mut w, a, b)?;
    walk(&mut w, a, c)?;
    let first = w.mesh.write(a, w.project, "a", "title", b"one")?;
    // The source holds one of the two parts, and speaks of that one alone.
    walk(&mut w, a, b)?;
    walk(&mut w, b, c)?;
    assert_eq!(whole(&w, c, &first)?, Some(true));
    assert_eq!(gaps(&w, c, &one("b"))?, []);
    want(&mut w, c, &[one("b")])?;
    assert_eq!(whole(&w, c, &first)?, Some(false));
    assert_eq!(gaps(&w, c, &one("b"))?, []);
    Ok(())
}

/// Anyone can sign a change for a principal of its own. That it waits for the
/// founding of that principal is no reason to take the founding.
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
        Verdict::Pending(Awaiting::Founding(Root::Principal(id)))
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

    // A person takes up the first one's invitation, and a walk brings it.
    let (lender, id, founding, offer) = offers.first().ok_or("no offer")?;
    w.mesh.walk(*lender, b, root)?;
    assert_eq!(whole(&w, b, offer)?, None, "a walk brings no other offer");
    w.mesh.node_mut(b)?.want(Root::Principal(*id), [])?;
    w.mesh.walk(*lender, b, root)?;
    assert_eq!(whole(&w, b, offer)?, Some(true));
    assert_eq!(whole(&w, b, founding)?, Some(true));
    w.mesh.accept_lending(b, offer)?;

    // The owner's other node takes it from this one and asks nobody.
    w.mesh.walk(b, a, root)?;
    assert_eq!(whole(&w, a, offer)?, Some(true));
    let lent = w.mesh.node(*lender)?.id();
    let holders = w.mesh.node(a)?.holders(&root);
    assert!(holders.value.contains_key(&lent) && holders.is_complete());

    // One that copies a single note can accept an offer too.
    w.mesh.node_mut(narrow)?.want(root, [one("a")])?;
    w.mesh.walk(b, narrow, root)?;
    assert_eq!(whole(&w, narrow, offer)?, Some(true));
    Ok(())
}

/// Every reply of a source that lies about how far it is, or how much there
/// is, ends the walk or gets it further.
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
    assert!(w.mesh.node(b)?.gaps(&thing, &Part::All).is_empty());
    Ok(())
}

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
    let entries = Reply::Entries {
        entries: vec![Delivery::Withheld(first.header().clone()).encode()],
        whole: vec![Part::Under(at("a")), Part::Evidence],
        upto: vec![claimed],
        moved: vec![at("a"), at("b")],
        heads: vec![claimed, claimed],
        more: true,
    };
    let members = Reply::Members {
        members: vec![at("a/b"), at("a/a")],
        more: true,
    };
    let outside = Reply::Named {
        entries: Vec::new(),
        of: vec![Part::Under(at("a"))],
        outside: vec![first.header().id()],
        done: u64::MAX,
    };
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, source);
    let mut asks = 0_u32;
    while let Some(ask) = node.ask(&mut walk, ROOM) {
        asks = asks.saturating_add(1);
        assert!(asks < 20, "the walk does not end");
        let reply = match Ask::decode(&ask)? {
            Ask::Entries { .. } => &entries,
            Ask::Members { .. } => &members,
            Ask::Named { .. } => &outside,
        };
        node.take_reply(&mut walk, &reply.encode())?;
    }
    w.mesh.audited(b)
}

#[test]
fn a_reply_is_no_longer_than_the_room_and_one_entry() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    for number in 0..40_u8 {
        w.mesh.write(a, w.project, "a", "title", &[number; 40])?;
    }
    // It repeats a part, names entries that are not there, and claims
    // numbers no chain has.
    let nobody = EntryId::parse(&format!("entry-blake3:{}", "3".repeat(64)))?;
    let chain = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    let mut ask = entries(w.project, &vec![Part::All; 50]);
    let biggest = 900;
    for tips in [Vec::new(), vec![(chain, nobody); 50]] {
        if let Ask::Entries {
            parts, tips: of, ..
        } = &mut ask
        {
            of.clone_from(&tips);
            for wanted in parts {
                wanted.upto = vec![(chain, Some(Sequence::LAST)); 3];
            }
        }
        let got = reply(&mut w, a, b, &ask, 2_000)?;
        let size: usize = deliveries(&got)?.iter().map(Vec::len).sum();
        assert!(size <= 2_000 + biggest, "{size} bytes");
        if tips.is_empty() {
            assert!(size > 1_000);
        }
    }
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
        // Two replies of one entry each, and the machine stops.
        let mut walk = w.mesh.node(who)?.walk(w.project, source);
        for _ in 0..2 {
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
    assert!(cuts > 10);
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

#[test]
fn a_narrower_part_drops_content_and_keeps_every_chain() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    let kept = w.mesh.write(a, w.project, "a", "title", b"one")?;
    let before_fork = w.mesh.snapshot(a)?;
    let gone = w.mesh.write(a, w.project, "b", "title", b"two")?;
    let last = w.mesh.write(a, w.project, "b", "title", b"three")?;
    let receipt = w.mesh.receipt(a, w.project)?;
    want(&mut w, phone, &[Part::All])?;
    walk(&mut w, a, phone)?;
    let own = w.mesh.write(phone, w.project, "b", "body", b"mine")?;

    want(&mut w, phone, &[one("a")])?;
    assert_eq!(whole(&w, phone, &kept)?, Some(true));
    for entry in [&gone, &last] {
        assert_eq!(whole(&w, phone, entry)?, Some(false));
    }
    // Nobody else has its own write yet, and the evidence is everyone's.
    for entry in [&own, &receipt] {
        assert_eq!(whole(&w, phone, entry)?, Some(true));
    }
    assert!(gaps(&w, phone, &one("a"))?.is_empty());
    assert!(!gaps(&w, phone, &one("b"))?.is_empty());
    assert_eq!(
        w.mesh.node(phone)?.head(&gone.header().chain())?,
        HeadReading::Current(head_of(&receipt)?)
    );
    let held = w.mesh.node(phone)?.journal().records().count();

    // A second entry at a dropped one's number is still a fork.
    let now = w.mesh.snapshot(a)?;
    w.mesh.roll_back(a, before_fork)?;
    let stray = w.mesh.write(a, w.project, "a", "title", b"again")?;
    w.mesh.roll_back(a, now)?;
    assert_eq!(head_of(&stray)?.number, head_of(&gone)?.number);
    assert!(matches!(
        w.mesh.deliver(phone, &stray)?,
        Verdict::Forked(_) | Verdict::Held
    ));
    assert!(w.mesh.node(phone)?.is_frozen(&w.mesh.node(a)?.key()));
    assert_eq!(
        w.mesh.node(phone)?.journal().records().count(),
        held.saturating_add(1)
    );
    Ok(())
}

#[test]
fn a_part_that_widens_again_fetches_only_what_was_dropped() -> Outcome {
    let (mut w, [a, _, phone]) = World::trio()?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    let gone = w.mesh.write(a, w.project, "b", "title", b"two")?;
    want(&mut w, phone, &[notes()])?;
    walk(&mut w, a, phone)?;
    want(&mut w, phone, &[one("a")])?;
    assert_eq!(walk(&mut w, a, phone)?, 0);
    want(&mut w, phone, &[notes()])?;
    assert_eq!(walk(&mut w, a, phone)?, 1);
    assert_eq!(whole(&w, phone, &gone)?, Some(true));
    assert!(gaps(&w, phone, &notes())?.is_empty());
    Ok(())
}

#[test]
fn an_entity_that_moves_in_brings_its_history_and_one_that_moves_out_takes_it() -> Outcome {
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
    let listed = w.mesh.node(phone)?.list(w.project, &part);
    assert_eq!(listed.value.len(), 3);

    // One level up moves both, and the copy lets both go.
    let away = write(&mut w, put("m", "y")?)?;
    walk(&mut w, a, phone)?;
    assert!(gaps(&w, phone, &part)?.is_empty());
    for entry in [&old, &under, &moved, &away] {
        assert_eq!(whole(&w, phone, entry)?, Some(false));
    }
    assert_eq!(w.mesh.node(phone)?.list(w.project, &part).value.len(), 1);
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
    let all = w.mesh.node(a)?.list(w.project, &part).value;
    assert_eq!(all.len(), 3);
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(phone)?.walk(w.project, source);
    let mut short = 0_u32;
    while w.mesh.step(&mut walk, a, phone, 1, |_| ())?.is_some() {
        let shown = w.mesh.node(phone)?.list(w.project, &part);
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
    assert!(w.mesh.node(phone)?.list(w.project, &part).is_complete());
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
    assert!(gaps(&w, phone, &part)?.contains(&Gap::Moving(at("x"))));
    assert_eq!(w.mesh.node(phone)?.list(w.project, &part).value.len(), 2);
    want(&mut w, a, &[Part::All])?;
    walk(&mut w, phone, a)?;
    walk(&mut w, a, phone)?;
    assert!(gaps(&w, phone, &part)?.is_empty());
    Ok(())
}

/// Receipts of most voters keep one branch of a fork standing, and no number
/// explains what stands past a fork. A node that was handed such an entry shows its entity
/// where a later change took it away, until a source says so.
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
    let shown = w.mesh.node(b)?.list(root, &part);
    assert!(!shown.is_complete());
    walk(&mut w, a, b)?;
    assert_eq!(gaps(&w, b, &part)?, []);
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
    let holders = w.mesh.node(a)?.holders(&w.project);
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
    let holders = w.mesh.node(a)?.holders(&w.project);
    assert_eq!(
        holders.value.get(&id).copied().flatten().map(|time| time.0),
        Some(500)
    );
    // Removing the grant takes it out of the way.
    w.mesh.remove(a, root, &grant, &said)?;
    let holders = w.mesh.node(a)?.holders(&w.project);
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
        assert!(!node.holders(&w.project).is_complete());
        assert!(!node.ready(&w.project)?.is_complete());
        assert!(node.gaps(&w.project, &notes()).is_empty());
    }
    // The one that has it hands it over, though nobody asked for its root.
    w.mesh
        .deliver_unasked(a, &Delivery::Full(founding).encode())?;
    walk(&mut w, a, b)?;
    for who in [a, b] {
        let holders = w.mesh.node(who)?.holders(&w.project);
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
    assert!(!w.mesh.node(phone)?.holders(&w.project).is_complete());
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
    assert_eq!(whole(&w, phone, &entity)?, Some(false));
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
        Part::Of(Scope::Root),
        Part::Under(at("a")),
        Part::These(BTreeSet::from([at("a"), at("b")])),
    ];
    let mut ask = entries(w.project, &parts);
    if let Ask::Entries {
        bare, tips, parts, ..
    } = &mut ask
    {
        *bare = true;
        *tips = vec![(chain, id)];
        for (number, wanted) in parts.iter_mut().enumerate() {
            wanted.joining = number % 2 == 0;
            wanted.rest = number % 3 == 0;
            wanted.upto = vec![(chain, None), (chain, Some(Sequence::LAST))];
        }
    }
    assert_eq!(Ask::decode(&ask.encode())?, ask);
    let mut longer = ask.encode();
    longer.push(0);
    assert!(Ask::decode(&longer).is_err());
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
    let all = w.mesh.node(a)?.list(root, &part).value;
    assert_eq!(all.len(), 2);
    walk(&mut w, b, asker)?;
    for entry in [&old, &moved] {
        assert_eq!(whole(&w, asker, entry)?, Some(true));
    }
    let shown = w.mesh.node(asker)?.list(root, &part);
    assert_eq!(shown.value, all);
    assert!(shown.is_complete());
    Ok(())
}
