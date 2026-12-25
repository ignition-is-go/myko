//! Chains whose signer may not write, and rights that change while a node
//! walks. Such a chain costs a note and is no gap. Once its signer may write,
//! the node asks for it again.

#![allow(clippy::panic_in_result_fn)]

mod writers;

use std::collections::BTreeSet;

use myko_entry::{
    Access, ActsBy, ChainHead, Content, Delivery, Entry, EntryId, Grant, Holder, Link, ListVersion,
    Opens, Part, Place, Receipt, Removal, Removed, Reply, Roles, Root, Scope, Signer as _, Signs,
    Statement, WallTime,
};
use myko_journal::Journal as _;
use myko_node::{End, Gap, Limits, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, relaxed};
use writers::{Writer, guest};

const ROOM: usize = 16_384;

/// Changes that `who` signs with its own key, as `by` lets it.
fn signed(w: &World, who: Who, by: EntryId, count: usize) -> Outcome<Vec<Entry>> {
    let key = w.mesh.key(who)?;
    let mut last: Option<ChainHead> = None;
    (0..count)
        .map(|_| {
            let place = match last {
                None => Place::First {
                    key: key.public(),
                    opens: Opens::Under(w.project),
                },
                Some(last) => Place::Next(Link::after(&last).ok_or("the chain is full")?),
            };
            let draft = relaxed("a", "title", b"mine")?;
            let mut change = w.mesh.change(who, w.owner, draft)?;
            change.by = ActsBy::Statement(by);
            let content = Content::Change(Box::new(change));
            let entry = w.mesh.forge_with_key(&key, who, place, &content)?;
            last = Some(head_of(&entry)?);
            Ok(entry)
        })
        .collect()
}

/// One walk of `to` from `liar`, whose first reply has the headers of `all`.
fn give_headers(w: &mut World, liar: Who, to: Who, all: &[Entry]) -> Outcome {
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(to)?;
    let mut walk = node.walk_within(w.project, source, Limits::default())?;
    let _ask = node.ask(&mut walk, ROOM)?.ok_or("nothing to ask")?;
    let headers = all
        .iter()
        .map(|entry| Delivery::Withheld(entry.header().clone()).encode());
    let reply = Reply::Entries {
        entries: headers.collect(),
        walked: Vec::new(),
        heads: Vec::new(),
        more: false,
    };
    node.take_reply(&mut walk, &reply.encode())?;
    Ok(())
}

fn gaps(w: &World, who: Who) -> Outcome<BTreeSet<Gap>> {
    let missing = w.mesh.node(who)?.missing(&w.project)?;
    Ok(missing.into_iter().flat_map(|(_, gaps)| gaps).collect())
}

/// The notes of `who` of this kind, which is the byte after the root and a
/// zero.
fn notes_of(w: &World, who: Who, kind: u8) -> Outcome<usize> {
    let notes = w.mesh.node(who)?.journal().notes()?;
    let kinds = notes
        .iter()
        .filter_map(|note| note.name.split(|byte| *byte == 0).nth(1)?.first());
    Ok(kinds.filter(|of| **of == kind).count())
}

#[test]
fn a_chain_that_was_left_out_is_asked_for_once_its_signer_may_write() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let reader = guest(&mut w, a, "reader")?;
    w.mesh.write(a, w.project, "b", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let all = signed(&w, reader, EntryId::LEAST, 5)?;
    let chain = all.first().ok_or("a chain")?.header().chain();
    give_headers(&mut w, reader, b, &all)?;

    // One note for all of them, also after a start.
    assert_eq!(notes_of(&w, b, b'o')?, 1);
    w.mesh.restart(b)?;
    let node = w.mesh.node(b)?;
    for entry in &all {
        assert_eq!(node.verdict_of(&entry.header().id())?, None);
    }
    let answer = node.list(w.project, &Part::All)?;
    assert!(answer.is_complete(), "{:?}", answer.gaps);
    assert_eq!(answer.left_out, vec![chain]);
    // Another node that saw as much of it has the same newest entries.
    let digest = node.newest_digest(&w.project)?;
    let twin = w.mesh.blank_twin(b)?;
    w.mesh.node_mut(twin)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, twin, w.project)?;
    assert_ne!(w.mesh.node(twin)?.newest_digest(&w.project)?, digest);
    give_headers(&mut w, reader, twin, &all)?;
    assert_eq!(w.mesh.node(twin)?.newest_digest(&w.project)?, digest);

    // The reader may write from now on, so this node knows that it is behind.
    let grant = w.mesh.grant(a, w.project, reader, "a")?;
    w.mesh.deliver(b, &grant)?;
    let head = head_of(all.last().ok_or("a last one")?)?;
    assert!(gaps(&w, b)?.contains(&Gap::Behind(head)));
    assert_eq!(w.mesh.node(b)?.list(w.project, &Part::All)?.left_out, []);

    for entry in &all {
        w.mesh.deliver(a, entry)?;
    }
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
    while w.mesh.step(&mut walk, a, b, ROOM, |_| ())?.is_some() {}
    assert_eq!(walk.end(), Some(End::Through));
    for entry in &all {
        assert!(w.mesh.node(b)?.verdict_of(&entry.header().id())?.is_some());
    }
    // They name a statement that is nowhere, so each waits by itself.
    let waits = |gap: &Gap| matches!(gap, Gap::Unjudged(_));
    assert!(gaps(&w, b)?.iter().all(waits));
    assert_eq!(notes_of(&w, b, b'o')?, 0);
    Ok(())
}

/// The note of a chain goes only when all that was seen of it is here.
#[test]
fn a_chain_that_came_in_part_is_still_behind() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let reader = guest(&mut w, a, "reader")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let all = signed(&w, reader, EntryId::LEAST, 5)?;
    give_headers(&mut w, reader, b, &all)?;
    // Fewer than before change nothing.
    give_headers(&mut w, reader, b, &all[..2])?;
    let grant = w.mesh.grant(a, w.project, reader, "a")?;
    w.mesh.deliver(b, &grant)?;
    let behind = Gap::Behind(head_of(&all[4])?);
    for entry in &all[..4] {
        w.mesh.deliver(b, entry)?;
        assert!(gaps(&w, b)?.contains(&behind));
    }
    w.mesh.deliver(b, &all[4])?;
    assert!(!gaps(&w, b)?.contains(&behind));
    Ok(())
}

#[test]
fn a_node_that_stops_copying_forgets_what_it_left_out() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let reader = guest(&mut w, a, "reader")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let all = signed(&w, reader, EntryId::LEAST, 1)?;
    give_headers(&mut w, reader, b, &all)?;
    assert_eq!(notes_of(&w, b, b'o')?, 1);
    w.mesh.node_mut(b)?.stop_copying(w.project)?;
    assert_eq!(notes_of(&w, b, b'o')?, 0);
    Ok(())
}

/// A removal arrives while a node walks. The entries that it leaves come and
/// count. Those past the last one say nothing any more, whether they came
/// before the removal or did not, and no walk waits for them.
#[test]
fn a_removal_that_arrives_in_the_middle_of_a_walk() -> Outcome {
    for leaves in [0, 2] {
        for before in 0..8 {
            let (mut w, [a, b]) = World::pair()?;
            w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
            let mut writer = Writer::new(&mut w, a, 1)?;
            let mut line = Vec::new();
            for _ in 0..5 {
                writer.write(&mut w, &[a], "a")?;
                line.push(writer.last.clone().ok_or("an entry")?);
            }
            let source = w.mesh.node(a)?.key();
            let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
            for _ in 0..before {
                w.mesh.step(&mut walk, a, b, 1, |_| ())?;
            }
            let last = match leaves {
                0 => Vec::new(),
                some => vec![head_of(&line[some - 1])?],
            };
            let removal = Removal::new(Removed::Statement(writer.grant), last).ok_or("one")?;
            let removal = w
                .mesh
                .node_mut(a)?
                .state(w.project, Statement::Removal(removal))?;
            w.mesh.deliver(b, &removal)?;
            while w.mesh.step(&mut walk, a, b, 1, |_| ())?.is_some() {}
            assert_eq!(walk.end(), Some(End::Through), "{leaves} {before}");
            assert_eq!(gaps(&w, b)?, BTreeSet::new(), "{leaves} {before}");
            for (number, entry) in line.iter().enumerate() {
                let id = entry.header().id();
                let (here, there) = (
                    w.mesh.node(b)?.verdict_of(&id)?,
                    w.mesh.node(a)?.verdict_of(&id)?,
                );
                let is_left = number < leaves;
                assert_eq!(there == Some(Verdict::Accepted), is_left);
                if is_left || here.is_some() {
                    assert_eq!(here, there, "{leaves} {before} {number}");
                }
            }
        }
    }
    Ok(())
}

/// A receipt names a removal that this node does not hold. Until it does, no
/// part is sure.
#[test]
fn a_removal_that_a_receipt_names_is_a_gap_until_it_comes() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    let writer = Writer::new(&mut w, a, 1)?;
    w.mesh.walk(a, b, w.project)?;
    let removal = Removal::new(Removed::Statement(writer.grant), Vec::new()).ok_or("one")?;
    let node = w.mesh.node_mut(a)?;
    let removal = node.state(w.project, Statement::Removal(removal))?;
    let signer = w.mesh.node(b)?.id();
    let receipt = Receipt::new(w.owner, ListVersion::FIRST, signer, vec![], WallTime(1));
    let receipt = receipt
        .ok_or("no head twice")?
        .naming(vec![removal.header().id()]);
    let content = Content::Receipt(receipt);
    let receipt = w.mesh.forge_content(b, w.project, &content)?;
    w.mesh.deliver(b, &receipt)?;
    let gap = Gap::Removal(removal.header().id());
    assert!(gaps(&w, b)?.contains(&gap));
    w.mesh.walk(a, b, w.project)?;
    assert_eq!(gaps(&w, b)?, BTreeSet::new());
    Ok(())
}

/// What a node has of some headers that a source gave.
#[derive(Debug, PartialEq, Eq)]
struct Worth {
    kept: usize,
    noted: usize,
    charged: usize,
    is_gap: bool,
}

/// Gives the headers of `all` to `to`, and says what became of them.
fn worth(w: &mut World, liar: Who, to: Who, root: Root, all: &[Entry]) -> Outcome<Worth> {
    let before = [notes_of(w, to, b'o')?, notes_of(w, to, b'c')?];
    assert_eq!(w.mesh.node(to)?.missing(&root)?, []);
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(to)?;
    let mut walk = node.walk_within(root, source, Limits::default())?;
    let _ask = node.ask(&mut walk, ROOM)?.ok_or("nothing to ask")?;
    let headers = all
        .iter()
        .map(|entry| Delivery::Withheld(entry.header().clone()).encode());
    let reply = Reply::Entries {
        entries: headers.collect(),
        walked: Vec::new(),
        heads: Vec::new(),
        more: true,
    };
    node.take_reply(&mut walk, &reply.encode())?;
    let node = w.mesh.node(to)?;
    let mut kept = 0;
    for entry in all {
        kept += usize::from(node.verdict_of(&entry.header().id())?.is_some());
    }
    Ok(Worth {
        kept,
        noted: notes_of(w, to, b'o')? - before[0],
        charged: notes_of(w, to, b'c')? - before[1],
        is_gap: !w.mesh.node(to)?.missing(&root)?.is_empty(),
    })
}

/// A header is worth what its signer may do at that point of its chain.
#[test]
fn a_header_is_worth_what_its_signer_may_do() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let root = w.project;
    let mut signers = Vec::new();
    for name in ["liar", "writer", "ended", "cut", "helper", "reader"] {
        let who = w.mesh.start(name)?;
        w.join(who)?;
        signers.push(who);
    }
    let [liar, writer, ended, cut, helper, reader] = signers[..] else {
        return Err("six signers".into());
    };
    let far = WallTime(u64::MAX - 1);
    let statements = [
        (writer, w.mesh.grant(a, root, writer, "a")?),
        (ended, w.mesh.grant(a, root, ended, "a")?),
        (cut, w.mesh.grant(a, root, cut, "a")?),
        (helper, w.mesh.acts_for(a, root, helper, far)?),
        (reader, w.mesh.grant(a, root, liar, "a")?),
    ];
    let mut lines = Vec::new();
    for (who, statement) in &statements {
        lines.push(signed(&w, *who, statement.header().id(), 4)?);
    }
    let [by_writer, by_ended, by_cut, by_helper, by_stranger] = &lines[..] else {
        return Err("five lines".into());
    };
    for (who, line) in [(1, &by_ended[1..2]), (2, &[]), (3, &[])] {
        let (_, statement) = &statements[who];
        let last = line.iter().map(head_of).collect::<Outcome<_>>()?;
        let removal = Removal::new(Removed::Statement(statement.header().id()), last);
        let removal = Statement::Removal(removal.ok_or("one head")?);
        w.mesh.node_mut(a)?.state(root, removal)?;
    }
    let before = w.mesh.snapshot(b)?;
    for (name, line, kept, noted, charged, is_gap) in [
        ("may write", by_writer, 4, 0, 0, true),
        ("could write up to the second", by_ended, 2, 1, 0, true),
        // These removals name no last entry. So a receipt that comes later
        // can say that some of the work was finished.
        ("could write", by_cut, 4, 0, 4, false),
        ("acted for the owner", by_helper, 4, 0, 4, false),
        ("a stranger", by_stranger, 4, 0, 4, false),
    ] {
        w.mesh.roll_back(b, before.clone())?;
        w.mesh.node_mut(b)?.want(root, [Part::All])?;
        w.mesh.walk(a, b, root)?;
        let is = Worth {
            kept,
            noted,
            charged,
            is_gap,
        };
        assert_eq!(worth(&mut w, liar, b, root, line)?, is, "{name}");
    }
    Ok(())
}

/// A voter of a lender may take back what it lent. So its header can hide a
/// removal. One of another node of the lender is of a stranger here.
#[test]
fn a_header_of_a_voter_that_lent_a_node_is_a_gap() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let root = Root::Principal(w.owner);
    let (lender, voter, host) = (
        w.mesh.start("lender")?,
        w.mesh.start("voter")?,
        w.mesh.start("host")?,
    );
    let hosts = Roles {
        signs: Signs::Nothing,
        hosts_proof_page: true,
    };
    let members = [(lender, EVERY_ROLE), (voter, EVERY_ROLE), (host, hosts)];
    let (id, founding) = w.mesh.found_principal(lender, &members)?;
    w.join(lender)?;
    let offer = w.mesh.lend(lender, w.owner)?;
    w.mesh.node_mut(a)?.want(Root::Principal(id), [])?;
    w.mesh.node_mut(b)?.want(root, [Part::All])?;
    w.mesh.walk(lender, a, root)?;
    w.mesh.deliver(a, &founding)?;
    w.mesh.deliver(a, &offer)?;
    w.mesh.accept_lending(a, &offer)?;
    w.mesh.walk(a, b, root)?;
    let removal = Removal::new(Removed::Statement(offer.header().id()), Vec::new());
    let removal = Statement::Removal(removal.ok_or("no head")?);
    let removal = Content::Statement(Box::new(removal));
    for (who, is_gap) in [(host, false), (voter, true)] {
        let first = Place::First {
            key: w.mesh.node(who)?.key(),
            opens: Opens::Under(root),
        };
        let key = w.mesh.key(who)?;
        let entry = w.mesh.forge_with_key(&key, who, first, &removal)?;
        let is = Worth {
            kept: 1,
            noted: 0,
            charged: usize::from(!is_gap),
            is_gap,
        };
        assert_eq!(worth(&mut w, lender, b, root, &[entry])?, is);
    }
    Ok(())
}

/// The two entries that say who owns a root are taken with no room at all.
/// Without them nothing else could be judged.
#[test]
fn the_foundings_need_no_room() -> Outcome {
    let (mut w, [a, _]) = World::pair()?;
    let source = guest(&mut w, a, "source")?;
    let every = Part::Of(Scope::Root);
    w.mesh.node_mut(source)?.want(w.project, [every.clone()])?;
    w.mesh.walk(a, source, w.project)?;
    let asker = w.mesh.start("asker")?;
    w.mesh.node_mut(asker)?.want(w.project, [every])?;
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(asker)?.id()),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let grant = w.mesh.node_mut(a)?.state(w.project, grant)?;
    let chain = grant.header().chain();
    w.mesh.relay(a, source, &chain, None)?;
    let key = w.mesh.node(source)?.key();
    let none = Limits {
        idle: 10,
        unproved: 0,
    };
    let mut walk = w.mesh.node(asker)?.walk_within(w.project, key, none)?;
    while w
        .mesh
        .step(&mut walk, source, asker, ROOM, |_| ())?
        .is_some()
    {}
    assert!(w.mesh.node(asker)?.serves(&w.project)?);
    Ok(())
}
