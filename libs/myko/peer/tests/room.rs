//! A walk that ends for want of room: who hears of it, what it takes back, and
//! when it begins again. And what counts once its source is believed.

#![allow(clippy::arithmetic_side_effects, clippy::panic_in_result_fn)]

mod common;

use common::{
    Net, Outcome,
    hand::{Hand, asks, terms},
    options, seed,
};
use myko_entry::{
    Access, ActsBy, Ask, Content, Delivery, Entry, EntryId, Grant, Holder, Keypair, NodeId, Opened,
    Opens, Part, Place, PublicKey, Reply, Root, RuleSet, Salt, Scope, Signer as _, Statement,
    Unsigned, Unverified, WallTime,
};
use myko_journal::Record;
use myko_node::{Fault, Gap};
use myko_peer::{
    About, Event, Frame, Front, News, Options, Outcome as Given, Released, Setting, kind,
};
use myko_proof_slice::relaxed;

const OWNER: usize = 0;
const ASKER: usize = 1;
const WRITER: usize = 2;
/// One more node of the owner.
const OTHER: usize = 3;

/// An owner whose project a writer wrote to, and an asker that holds nothing
/// and that is played to by hand.
struct Case {
    net: Net,
    hand: Hand,
    project: Root,
    grant: EntryId,
    written: Vec<EntryId>,
    /// The asks that wait for an answer.
    waiting: Vec<(u64, String, Vec<u8>)>,
    events: Vec<Event>,
    now: u64,
}

fn case(by: &str, asker: Options, writes: usize) -> Outcome<Case> {
    case_of(by, asker, Some(writes))
}

/// The same, without any grant when the writer writes `None`.
fn case_of(by: &str, asker: Options, writes: Option<usize>) -> Outcome<Case> {
    let mut net = Net::default();
    net.add("server 0", options())?;
    net.add("server 1", asker)?;
    net.add("writer", options())?;
    net.add("server 2", options())?;
    let (_, project) = net.found(&[OWNER, ASKER, OTHER])?;
    net.write(OWNER, project, "a", b"by the owner")?;
    let (grant, written) = match writes {
        Some(writes) => write(&mut net, project, writes)?,
        None => (EntryId::LEAST, Vec::new()),
    };
    let hand = Hand::new(by);
    let hub = net.hub(ASKER)?;
    hub.name(hand.keys.public(), About::Everything);
    hand.enter(hub);
    let mut terms = terms();
    terms.kinds.retain(|kind| kind != kind::REMOVAL);
    let released = hand.give(hub, &Frame::Terms(terms));
    Ok(Case {
        net,
        hand,
        project,
        grant,
        written,
        waiting: asks(&released),
        events: released.events,
        now: 1,
    })
}

/// Has the owner let a writer write, and the writer do so.
fn write(net: &mut Net, project: Root, writes: usize) -> Outcome<(EntryId, Vec<EntryId>)> {
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(NodeId::of_first_key(&net.key(WRITER)?)),
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let grant = net.local(OWNER, |node| node.state(project, grant))??;
    let grant = grant.header().id();
    net.local(WRITER, |node| node.want(project, [Part::All]))??;
    net.name(WRITER, OWNER, About::Everything)?;
    net.name(OWNER, WRITER, About::Everything)?;
    net.dial(WRITER, OWNER)?;
    net.settle()?;
    let mut written = Vec::new();
    for note in 0..writes {
        let draft = relaxed(&format!("note {note}"), "title", b"by the writer")?;
        let entry = net.local(WRITER, |node| node.write_under(project, grant, draft))??;
        written.push(entry.header().id());
    }
    net.settle()?;
    Ok((grant, written))
}

fn id_of(entry: &[u8]) -> Outcome<EntryId> {
    Ok(Unverified::decode(entry)?.header().id())
}

impl Case {
    fn heard(&mut self, released: Released) {
        self.waiting.extend(asks(&released));
        self.events.extend(released.events);
    }

    /// Answers every ask that waits, and those that come of it, with what the
    /// owner would say after `edit` changed it. Answers how many were about the
    /// project.
    fn answer(&mut self, edit: impl Fn(&mut Reply) -> Outcome) -> Outcome<usize> {
        let key = self.net.key(ASKER)?;
        let mut walks = 0;
        while let Some((id, kind, body)) = self.waiting.pop() {
            let body = match Ask::decode(&body) {
                Ok(ask) if *ask.root() == self.project => {
                    walks += 1;
                    let owner = self.net.hub(OWNER)?;
                    let given = owner.local(|node| node.serve(&key, &body, 1 << 20))??;
                    let mut reply = Reply::decode(&given)?;
                    edit(&mut reply)?;
                    reply.encode()
                }
                Ok(_) => Reply::Nothing.encode(),
                Err(_) if kind == kind::NEWS => Vec::new(),
                Err(error) => return Err(error.into()),
            };
            assert!(walks < 200, "it begins again and again");
            let outcome = Given::Body(body);
            self.now += 1;
            let answer = Frame::Answer { id, outcome };
            let hub = self.net.hub(ASKER)?;
            let released = self.hand.give_at(hub, &answer, self.now);
            self.heard(released);
        }
        Ok(walks)
    }

    /// Says that the source is somewhere with the project.
    fn tell(&mut self, front: Option<Front>) -> Outcome {
        let news = News {
            root: self.project,
            front,
        };
        self.now += 100_000;
        let ask = Frame::Ask {
            id: self.now,
            kind: kind::NEWS.into(),
            body: News::encode_all(&[news]),
        };
        let hub = self.net.hub(ASKER)?;
        let released = self.hand.give_at(hub, &ask, self.now);
        self.heard(released);
        Ok(())
    }

    fn short(&mut self) -> Vec<(PublicKey, Root, Setting)> {
        let events = std::mem::take(&mut self.events);
        let short = events.into_iter().filter_map(|event| match event {
            Event::TooSmall {
                peer,
                root,
                setting,
                ..
            } => Some((peer, root, setting)),
            _ => None,
        });
        short.collect()
    }

    fn faults(&mut self) -> Outcome<Vec<Fault>> {
        let (source, project) = (self.hand.keys.public(), self.project);
        let peers = self.net.hub(ASKER)?.peers()?;
        let peer = peers.into_iter().find(|peer| peer.key == source);
        let faults = peer.ok_or("it is known")?.faults;
        Ok(faults.get(&project).copied().into_iter().collect())
    }

    fn gaps(&self) -> Outcome<Vec<Gap>> {
        Ok(self.net.node(ASKER)?.gaps(&self.project, &Part::All)?)
    }
}

/// Leaves these entries out of a reply.
fn without(reply: &mut Reply, left_out: &[EntryId]) -> Outcome {
    if let Reply::Entries { entries, .. } | Reply::Named { entries, .. } = reply {
        let mut kept = Vec::new();
        for entry in entries.drain(..) {
            if !left_out.contains(&id_of(&entry)?) {
                kept.push(entry);
            }
        }
        *entries = kept;
    }
    Ok(())
}

fn tight(unproved: usize) -> Options {
    Options {
        walk_unproved: unproved,
        lull_after: 0,
        ..options()
    }
}

/// A source that nothing names gives what a writer wrote, without what lets it
/// write. That comes later from elsewhere. Then there is room again, and the
/// rest is asked for though nobody said anything new.
#[test]
fn a_walk_begins_again_when_there_is_room_again() -> Outcome {
    let mut case = case("stranger", tight(1500), 12)?;
    let grant = case.grant;
    case.answer(|reply| without(reply, &[grant]))?;
    let source = case.hand.keys.public();
    let expected = (source, case.project, Setting::WalkUnproved);
    assert!(case.short().contains(&expected));
    assert!(
        case.gaps()?
            .iter()
            .any(|gap| matches!(gap, Gap::NoRoom { source: of, .. } if *of == source)),
        "{:?}",
        case.gaps()?
    );
    // It gives nothing now, and what there was no room for is lacked as before.
    let gaps = case.gaps()?;
    case.tell(None)?;
    let refused = case.answer(|reply| {
        *reply = Reply::Nothing;
        Ok(())
    })?;
    assert!(refused > 0, "nothing was asked");
    assert_eq!(case.gaps()?, gaps);
    let held = |case: &Case| -> Outcome<usize> {
        let stored = case.net.stored(ASKER)?;
        let is_held = |id: &&EntryId| stored.contains(&(**id, true));
        Ok(case.written.iter().filter(is_held).count())
    };
    let before = held(&case)?;
    assert!(before > 0 && before < 12, "{before}");
    // Some of it is held without being believed. Now the grant comes.
    let owner = case.net.seat(OWNER)?.disk.clone();
    let records: Vec<_> = owner.0.borrow().journal.records().cloned().collect();
    for record in records {
        if !case.written.contains(&record.header().id()) {
            let bytes = record.delivery().encode();
            let hub = case.net.hub(ASKER)?;
            hub.local(|node| node.receive(&bytes))??;
        }
    }
    case.now += 100_000;
    let hub = case.net.hub(ASKER)?;
    hub.tick(case.now);
    let released = hub.release(case.now);
    case.heard(released);
    assert!(case.answer(|_| Ok(()))? > 0, "nothing was asked");
    assert_eq!(held(&case)?, 12);
    // A stranger is not believed in having given all. There was room for it.
    assert_eq!(case.gaps()?, [Gap::NeverWalked]);
    Ok(())
}

/// What a source gives without room for it takes back no fault that it showed.
#[test]
fn an_end_for_want_of_room_clears_no_fault() -> Outcome {
    let few = Options {
        walk_idle: 4,
        ..tight(1)
    };
    let mut case = case("stranger", few, 3)?;
    // It answers with what is no answer.
    case.answer(|reply| {
        *reply = Reply::Named {
            entries: Vec::new(),
            by: Vec::new(),
            outside: Vec::new(),
            labels: Vec::new(),
            done: 1,
        };
        Ok(())
    })?;
    assert_eq!(case.faults()?, [Fault::NoAnswer]);
    assert_eq!(case.short(), []);
    // It comes again on another connection, since it is asked no more on this.
    let hub = case.net.hub(ASKER)?;
    hub.closed(case.hand.link, case.now);
    hub.release(case.now);
    case.hand.enter(hub);
    let released = case.hand.give_at(hub, &Frame::Terms(terms()), case.now);
    case.heard(released);
    let grant = case.grant;
    case.answer(|reply| without(reply, &[grant]))?;
    assert!(!case.short().is_empty());
    assert_eq!(case.faults()?, [Fault::NoAnswer]);
    // One that comes to its end does.
    case.net.hub(ASKER)?.set_walk_limits(1000, 1 << 20, 1 << 20);
    let released = case.net.hub(ASKER)?.release(case.now);
    case.heard(released);
    case.answer(|_| Ok(()))?;
    assert_eq!(case.faults()?, []);
    Ok(())
}

/// First entries of chains whose signers nothing names, by chain.
fn junk(case: &mut Case) -> Outcome<Vec<Vec<u8>>> {
    let disk = case.net.seat(OWNER)?.disk.clone();
    let platter = disk.0.borrow();
    let mut records = platter.journal.records();
    let record = records.find(|record| case.written.contains(&record.header().id()));
    let Delivery::Full(entry) = record.ok_or("written")?.delivery() else {
        return Err("it is held whole".into());
    };
    let Opened::Content(Content::Change(mut change)) = entry.open()? else {
        return Err("it is a change".into());
    };
    change.by = ActsBy::Statement(EntryId::LEAST);
    let mut junk = Vec::new();
    for number in 0..40 {
        let key = Keypair::from_seed(&[number + 100; 32]);
        let place = Place::First {
            key: key.public(),
            opens: Opens::Under(case.project),
        };
        let starts = case.net.node(OWNER)?.starts();
        let content = Content::Change(change.clone());
        let entry = Unsigned::new(RuleSet::CURRENT, starts, place, &content, Salt([9; 32]));
        junk.push(entry.sign(&key));
    }
    junk.sort_by_key(|entry| entry.header().chain());
    let junk = junk.into_iter().map(|entry| Delivery::Full(entry).encode());
    Ok(junk.collect())
}

/// Anyone can sign entries under a root and give them. A node that lacks nothing
/// is as sure of its answers after that as before.
#[test]
fn what_nothing_speaks_for_makes_no_complete_answer_unsure() -> Outcome {
    let mut case = case("stranger", tight(1500), 3)?;
    case.answer(|_| Ok(()))?;
    let owner = case.hand.keys.public();
    assert_ne!(owner, case.net.key(OWNER)?);
    // The owner itself says the rest, which only it is believed in.
    case.net.name(ASKER, OWNER, About::Everything)?;
    case.net.name(OWNER, ASKER, About::Everything)?;
    case.net.dial(ASKER, OWNER)?;
    case.net.settle()?;
    assert_eq!(case.gaps()?, []);
    let junk = junk(&mut case)?;
    case.events.clear();
    case.tell(None)?;
    case.answer(|reply| {
        if let Reply::Entries { entries, .. } = reply {
            *entries = junk.clone();
        }
        Ok(())
    })?;
    assert!(!case.short().is_empty(), "there was room for all of it");
    assert_eq!(case.gaps()?, []);
    Ok(())
}

/// The first entry of the writer's chain, by a grant that has not begun. So it is
/// open whether the writer could write it.
fn too_early(case: &mut Case) -> Outcome<Entry> {
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(NodeId::of_first_key(&case.net.key(WRITER)?)),
        access: Access::Write,
        scope: Scope::Root,
        not_before: Some(WallTime(u64::MAX / 2)),
        not_after: None,
    });
    let project = case.project;
    let grant = case.net.local(OWNER, |node| node.state(project, grant))??;
    let disk = case.net.seat(OWNER)?.disk.clone();
    let platter = disk.0.borrow();
    let changes = platter.journal.records().filter_map(|record| {
        let Delivery::Full(entry) = record.delivery() else {
            return None;
        };
        match entry.open().ok()? {
            Opened::Content(Content::Change(change)) => Some(change),
            _ => None,
        }
    });
    let mut change = changes.last().ok_or("the owner wrote")?;
    change.by = ActsBy::Statement(grant.header().id());
    change.writer = NodeId::of_first_key(&case.net.key(WRITER)?);
    let key = Keypair::from_seed(&seed("writer"));
    let place = Place::First {
        key: key.public(),
        opens: Opens::Under(project),
    };
    let starts = case.net.node(OWNER)?.starts();
    let content = Content::Change(change);
    Ok(Unsigned::new(RuleSet::CURRENT, starts, place, &content, Salt([9; 32])).sign(&key))
}

/// What a source gave counts once the source is believed. Then this node is less
/// sure than it was, and must not pass over news of the same newest entries.
#[test]
fn a_node_that_is_unsure_since_its_source_is_believed_walks_again() -> Outcome {
    let mut case = case_of("server 0", options(), None)?;
    let project = case.project;
    let early = too_early(&mut case)?;
    let id = early.header().id();
    let owners = {
        let disk = case.net.seat(OWNER)?.disk.clone();
        let platter = disk.0.borrow();
        let mut records = platter.journal.records();
        let is_owners =
            |record: &&Record| matches!(record.header().founds(), Some(Root::Principal(_)));
        records.find(is_owners).ok_or("founded")?.header().id()
    };
    // Nobody is believed while it is not known who owns the project.
    let header = Delivery::Withheld(early.header().clone()).encode();
    case.answer(|reply| {
        without(reply, &[owners])?;
        if let Reply::Entries { entries, .. } = reply {
            entries.push(header.clone());
            entries.sort_by_key(|entry| {
                let entry = Unverified::decode(entry).ok();
                entry.map(|entry| (entry.header().chain(), entry.header().number()))
            });
        }
        Ok(())
    })?;
    assert!(case.net.stored(ASKER)?.contains(&(id, false)));
    assert!(!case.net.stored(ASKER)?.contains(&(owners, true)));
    let hub = case.net.hub(ASKER)?;
    hub.closed(case.hand.link, case.now);
    hub.release(case.now);
    // Another node of the owner says who that is, and gives all that it has.
    for (one, other) in [(OTHER, OWNER), (ASKER, OTHER)] {
        case.net.name(one, other, About::Everything)?;
        case.net.name(other, one, About::Everything)?;
    }
    case.net.dial(OTHER, OWNER)?;
    case.net.settle()?;
    let link = case.net.dial(ASKER, OTHER)?;
    case.net.settle()?;
    assert_eq!(case.gaps()?, []);
    case.net.cut(link)?;
    // The first source is one of the owner's too.
    let hub = case.net.hub(ASKER)?;
    case.hand.enter(hub);
    let released = case.hand.give_at(hub, &Frame::Terms(terms()), case.now);
    case.heard(released);
    case.answer(|_| Ok(()))?;
    assert_ne!(
        case.gaps()?,
        [],
        "it does not know what is in the early one"
    );
    // It has the same newest entries, and that one whole.
    let hash = case.net.node(ASKER)?.newest_digest(&project)?;
    case.tell(Some(Front { hash, whole: true }))?;
    let walks = case.answer(|_| Ok(()))?;
    assert!(walks > 0, "it passed over the news");
    Ok(())
}
