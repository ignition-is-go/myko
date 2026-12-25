//! Walks that never come to their end, because the connection is cut after
//! every reply or after a few. Every reply that arrived counts: the next walk
//! goes on after it, with the same source or another one, also when the asker
//! was stopped in between. So all of it arrives in about as many replies as
//! one whole walk takes, and what is held then is the same.

#![allow(clippy::panic_in_result_fn)]

mod writers;

use std::collections::BTreeMap;

use myko_entry::{
    Access, Ask, ChainId, EntryId, Grant, Holder, Part, Reply, Scope, Signer as _, Statement,
    Subject, Unverified,
};
use myko_journal::{MemoryJournal, Note, Shelf};
use myko_node::{End, Gap, Verdict};
use myko_proof_slice::{Outcome, Who, World, note};
use writers::{Writer, guest};

const CHAINS: u16 = 1_000;
/// The bytes of one reply. An ask of this room lists some 24 chains.
const ROOM: usize = 4_000;

/// Two nodes of the owner that hold the same chains, and two that
/// hold only the foundings. All four are on the owner's list.
struct Setting {
    w: World,
    sources: [Who; 2],
    cut: Who,
    whole: Who,
    writers: Vec<Writer>,
}

fn setting(chains: u16) -> Outcome<Setting> {
    let (mut w, [one, two, cut, whole]) = World::of(["one", "two", "cut", "whole"])?;
    // An audit reads all that a node holds. The large test asks for its own.
    w.mesh.unaudited = chains >= CHAINS;
    let root = w.project;
    let mut writers = (0..chains)
        .map(|number| Writer::new(&mut w, one, number))
        .collect::<Outcome<Vec<_>>>()?;
    for (writer, id) in writers.iter_mut().zip(["a", "b", "c"].iter().cycle()) {
        writer.write(&mut w, &[one], id)?;
    }
    w.mesh.node_mut(two)?.want(root, [Part::All])?;
    uncut(&mut w, one, two)?;
    Ok(Setting {
        w,
        sources: [one, two],
        cut,
        whole,
        writers,
    })
}

impl Setting {
    /// The writer whose chain comes first in a walk.
    fn first(&mut self) -> Outcome<&mut Writer> {
        let root = self.w.project;
        let chain = |writer: &Writer| ChainId::of(&writer.key.public(), &root);
        let first = self.writers.iter_mut().min_by_key(|writer| chain(writer));
        Ok(first.ok_or("no writer")?)
    }

    /// The entry of that chain that came last.
    fn last_of_first(&mut self) -> Outcome<EntryId> {
        let last = self.first()?.last.as_ref().ok_or("nothing written")?;
        Ok(last.header().id())
    }

    /// Writes one more entry in that chain, which only `at` holds.
    fn write_first(&mut self, at: Who) -> Outcome<EntryId> {
        let root = self.w.project;
        let chain = |writer: &Writer| ChainId::of(&writer.key.public(), &root);
        self.writers.sort_by_key(chain);
        let first = self.writers.first_mut().ok_or("no writer")?;
        first.write(&mut self.w, &[at], "new")?;
        self.last_of_first()
    }

    fn holds(&self, who: Who, id: &EntryId) -> Outcome<bool> {
        let node = self.w.mesh.node(who)?;
        Ok(node
            .journal()
            .records()
            .any(|record| record.header().id() == *id))
    }

    /// One walk after another from `from`, each cut after one reply, until
    /// `to` holds so many quarters of what `from` does. `lie` changes each reply.
    fn some(
        &mut self,
        quarters: usize,
        from: Who,
        to: Who,
        mut lie: impl FnMut(&mut Reply),
    ) -> Outcome {
        let root = self.w.project;
        let source = self.w.mesh.node(from)?.key();
        let held = |s: &Self, who| -> Outcome<usize> {
            Ok(s.w.mesh.node(who)?.journal().records().count())
        };
        while held(self, to)? < (held(self, from)? / 4).saturating_mul(quarters) {
            let mut walk = self.w.mesh.node(to)?.walk(root, source)?;
            let step = |_: &Ask, reply: &mut Reply| lie(reply);
            let mesh = &mut self.w.mesh;
            let taken = mesh.step_changed(&mut walk, from, to, ROOM, |_| (), step)?;
            assert!(taken.is_some());
        }
        Ok(())
    }
}

/// What a disk holds: the bytes of every entry with its shelf, and the notes.
type Disk = (BTreeMap<EntryId, (Vec<u8>, Shelf)>, Vec<Note>);

fn disk(w: &World, who: Who) -> Outcome<Disk> {
    let journal: MemoryJournal = w.mesh.snapshot(who)?;
    let records = journal
        .records()
        .map(|record| {
            let bytes = record.durable().stored_bytes();
            (record.header().id(), (bytes, record.shelf))
        })
        .collect();
    let notes = myko_journal::Journal::notes(&journal)?;
    Ok((records, notes))
}

/// The notes of one kind. The kind is the last byte before the part, after
/// the root and a zero.
fn of_kind(notes: &[Note], kind: u8) -> Vec<&Note> {
    let is_of =
        |key: &[u8]| key.split(|byte| *byte == 0).nth(1).and_then(<[u8]>::first) == Some(&kind);
    notes
        .iter()
        .filter(|Note { name: key, .. }| is_of(key))
        .collect()
}

/// One reply of a walk. Answers whether there was more to ask.
fn window(w: &mut World, walk: &mut myko_node::Walk, from: Who, to: Who) -> Outcome<bool> {
    let key = w.mesh.node(to)?.key();
    let Some(ask) = w.mesh.node(to)?.ask(walk, ROOM)? else {
        return Ok(false);
    };
    let reply = w.mesh.node_mut(from)?.serve(&key, &ask, ROOM)?;
    w.mesh.node_mut(to)?.take_reply(walk, &reply)?;
    Ok(true)
}

/// A walk to its end. Answers how many replies it took.
fn uncut(w: &mut World, from: Who, to: Who) -> Outcome<u32> {
    let source = w.mesh.node(from)?.key();
    let mut walk = w.mesh.node(to)?.walk(w.project, source)?;
    let mut windows = 0_u32;
    while window(w, &mut walk, from, to)? {
        windows = windows.saturating_add(1);
    }
    assert_eq!(walk.end(), Some(End::Through));
    Ok(windows)
}

/// How the walks of a test are cut.
#[derive(Clone, Copy)]
struct Cuts {
    /// The replies of each walk.
    each: u32,
    /// The asker is stopped after so many walks, and opened again.
    kill: u32,
    /// The other source is asked after so many walks.
    turn: u32,
}

/// Walks that are all cut, until `to` lacks nothing. Answers how many replies
/// that took.
fn cut(s: &mut Setting, to: Who, cuts: Cuts, wanted: usize, most: u32) -> Outcome<u32> {
    let root = s.w.project;
    let (mut walks, mut windows) = (0_u32, 0_u32);
    loop {
        let turn = usize::try_from(walks.checked_div(cuts.turn).unwrap_or(0) % 2)?;
        let from = *s.sources.get(turn).ok_or("no source")?;
        let source = s.w.mesh.node(from)?.key();
        let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
        for _ in 0..cuts.each {
            if !window(&mut s.w, &mut walk, from, to)? {
                break;
            }
            windows = windows.saturating_add(1);
        }
        walks = walks.saturating_add(1);
        let node = s.w.mesh.node(to)?;
        if node.journal().records().count() == wanted && node.missing(&root)?.is_empty() {
            return Ok(windows);
        }
        assert!(
            windows < most,
            "{} of {wanted} entries after {windows} replies, {most} at the most",
            node.journal().records().count()
        );
        if walks.checked_rem(cuts.kill) == Some(0) {
            s.w.mesh.restart(to)?;
        }
    }
}

const ALL_CUTS: [Cuts; 4] = [
    // One source, and the asker is never stopped.
    Cuts {
        each: 1,
        kill: u32::MAX,
        turn: u32::MAX,
    },
    // The asker is stopped after every reply.
    Cuts {
        each: 1,
        kill: 1,
        turn: u32::MAX,
    },
    Cuts {
        each: 1,
        kill: 5,
        turn: 7,
    },
    Cuts {
        each: 3,
        kill: 4,
        turn: 1,
    },
];

/// Cuts walks in each way, from the same disk, and compares what the asker
/// ends with to what a node ends with whose walk was not cut.
fn each_way(s: &mut Setting, parts: &[Part]) -> Outcome {
    let root = s.w.project;
    let [one, _] = s.sources;
    for who in [s.cut, s.whole] {
        s.w.mesh.node_mut(who)?.want(root, parts.to_vec())?;
    }
    let before = s.w.mesh.snapshot(s.cut)?;
    let least = uncut(&mut s.w, one, s.whole)?;
    let wanted = disk(&s.w, s.whole)?;
    // Of the chains that one source gave, the other one is asked too, since
    // it can have more of them. That takes a walk that brings nothing.
    let idle = uncut(&mut s.w, one, s.whole)?;
    for cuts in ALL_CUTS {
        // What a reply has no room for starts the next one, and a cut one may
        // bring a little less than one that goes on.
        let mut most = least.saturating_add(least / 10).saturating_add(3);
        if cuts.turn != u32::MAX {
            most = most.saturating_add(idle);
        }
        s.w.mesh.roll_back(s.cut, before.clone())?;
        let windows = cut(s, s.cut, cuts, wanted.0.len(), most)?;
        println!(
            "{parts:?}: {windows} replies, cut after {}, stopped after {}, {least} uncut, {idle} idle",
            cuts.each, cuts.kill
        );
        assert_eq!(disk(&s.w, s.cut)?.0, wanted.0);
        // The next walk of each source that is not cut goes to its end, and
        // leaves nothing on the disk that says where a walk was. What was
        // said of headers is noted by reply, so those notes differ.
        for source in s.sources {
            uncut(&mut s.w, source, s.cut)?;
        }
        let notes = disk(&s.w, s.cut)?.1;
        assert!(of_kind(&notes, b'b').is_empty());
        for kind in *b"wge" {
            assert_eq!(of_kind(&notes, kind), of_kind(&wanted.1, kind));
        }
        assert_eq!(s.w.mesh.audit(s.cut)?, []);
    }
    Ok(())
}

#[test]
fn walks_that_are_always_cut_bring_a_thousand_chains() -> Outcome {
    let mut s = setting(CHAINS)?;
    each_way(&mut s, &[Part::All])?;
    let chains: Vec<ChainId> = myko_journal::Journal::chains(&s.w.mesh.snapshot(s.cut)?)?;
    assert!(chains.len() > usize::from(CHAINS));
    // Now nearly all is held, and what is new is one entry of every seventh
    // chain. Most replies bring nothing, and each of them counts as well.
    for writer in s.writers.iter_mut().step_by(7) {
        writer.write(&mut s.w, &s.sources, "d")?;
    }
    each_way(&mut s, &[Part::All])
}

/// A node that wants one note is given every header, and then asks about them.
/// That part of a walk is cut as well.
#[test]
fn walks_that_are_always_cut_explain_every_header() -> Outcome {
    let mut s = setting(CHAINS)?;
    let part = Part::subject(&note(), &Subject::Entity("a".into()));
    each_way(&mut s, std::slice::from_ref(&part))?;
    for writer in s.writers.iter_mut().step_by(3) {
        writer.write(&mut s.w, &s.sources, "b")?;
    }
    each_way(&mut s, &[part])
}

/// A walk that went on in the middle goes through all of it once more before
/// it says that it was through.
#[test]
fn a_walk_that_went_on_is_through_only_after_every_chain() -> Outcome {
    let mut s = setting(60)?;
    let (root, [one, two], to) = (s.w.project, s.sources, s.cut);
    s.w.mesh.node_mut(to)?.want(root, [Part::All])?;
    s.some(2, one, to, |_| ())?;
    let new = s.write_first(one)?;
    // The other source goes on from there as well.
    for from in [one, two] {
        uncut(&mut s.w, from, to)?;
        assert!(s.holds(to, &new)?);
    }
    Ok(())
}

/// A source that is always cut is asked for every chain, also when another
/// one was cut in the middle and never came back.
#[test]
fn a_source_that_never_came_back_hides_no_chain_of_another() -> Outcome {
    let mut s = setting(60)?;
    let (root, [gone, two], to) = (s.w.project, s.sources, s.cut);
    let new = s.write_first(two)?;
    s.w.mesh.node_mut(to)?.want(root, [Part::All])?;
    s.some(2, gone, to, |_| ())?;
    assert!(!s.holds(to, &new)?);
    let source = s.w.mesh.node(two)?.key();
    for _ in 0..100 {
        let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
        window(&mut s.w, &mut walk, two, to)?;
        s.w.mesh.restart(to)?;
        if s.holds(to, &new)? {
            return Ok(());
        }
    }
    Err("the other source was never asked for the first chain".into())
}

/// A source that came to its end begins at the first chain the next time, also
/// while another one has a place further on.
#[test]
fn a_source_that_came_to_its_end_begins_at_the_start_again() -> Outcome {
    let mut s = setting(60)?;
    let (root, [gone, two], to) = (s.w.project, s.sources, s.cut);
    s.w.mesh.node_mut(to)?.want(root, [Part::All])?;
    s.some(2, gone, to, |_| ())?;
    let source = s.w.mesh.node(two)?.key();
    let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
    while window(&mut s.w, &mut walk, two, to)? {}
    assert_eq!(walk.end(), Some(End::Through));
    // The end of one source takes no place from the other.
    let other = s.w.mesh.node(gone)?.key();
    let node = s.w.mesh.node(to)?;
    let mut walk = node.walk(root, other)?;
    let ask = node.ask(&mut walk, ROOM)?.ok_or("nothing to ask")?;
    assert!(matches!(
        Ask::decode(&ask)?,
        Ask::Entries { after: Some(_), .. }
    ));
    let new = s.write_first(two)?;
    s.w.mesh.restart(to)?;
    let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
    window(&mut s.w, &mut walk, two, to)?;
    assert!(s.holds(to, &new)?);
    Ok(())
}

/// A part is known from the founding on when one source that is believed says
/// so of every chain, or several of them do between them.
#[test]
fn a_part_is_not_sure_by_the_word_of_a_source_that_is_not_believed() -> Outcome {
    for is_believed in [false, true] {
        let mut s = setting(60)?;
        let (root, [one, two], to) = (s.w.project, s.sources, s.cut);
        let liar = if is_believed {
            two
        } else {
            let guest = guest(&mut s.w, one, "guest")?;
            s.w.mesh
                .node_mut(guest)?
                .want(root, [Part::Of(Scope::Root)])?;
            uncut(&mut s.w, one, guest)?;
            guest
        };
        s.w.mesh.node_mut(to)?.want(root, [Part::Of(Scope::Root)])?;
        // It leaves out the first chain. The one that is believed does not
        // say that it knows any part.
        let hidden = s.last_of_first()?;
        s.some(2, liar, to, |reply| {
            if let Reply::Entries {
                entries, walked, ..
            } = reply
            {
                entries.retain(|bytes| {
                    Unverified::decode(bytes).is_ok_and(|entry| entry.header().id() != hidden)
                });
                if is_believed {
                    walked.clear();
                }
            }
        })?;
        assert!(!s.holds(to, &hidden)?);
        let source = s.w.mesh.node(one)?.key();
        let mut windows = 0_u32;
        loop {
            let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
            window(&mut s.w, &mut walk, one, to)?;
            windows = windows.saturating_add(1);
            assert!(windows < 100);
            let node = s.w.mesh.node(to)?;
            if node.missing(&root)?.is_empty() {
                break;
            }
        }
        assert!(s.holds(to, &hidden)?, "believed: {is_believed}");
    }
    Ok(())
}

/// A walk does not go past a chain with an entry that came damaged.
#[test]
fn an_entry_that_came_damaged_is_asked_for_again() -> Outcome {
    let mut s = setting(60)?;
    let (root, [one, _], to) = (s.w.project, s.sources, s.cut);
    s.w.mesh.node_mut(to)?.want(root, [Part::All])?;
    let damaged = s.last_of_first()?;
    let source = s.w.mesh.node(one)?.key();
    let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
    let mut times = 0_u32;
    loop {
        let lie = |_: &Ask, reply: &mut Reply| {
            let Reply::Entries { entries, .. } = reply else {
                return;
            };
            for bytes in entries {
                let is_it =
                    Unverified::decode(bytes).is_ok_and(|entry| entry.header().id() == damaged);
                if is_it && times == 0 {
                    times = 1;
                    if let Some(last) = bytes.last_mut() {
                        *last ^= 1;
                    }
                }
            }
        };
        let step =
            s.w.mesh
                .step_changed(&mut walk, one, to, ROOM, |_| (), lie)?;
        if step.is_none() {
            break;
        }
    }
    assert_eq!((times, walk.end()), (1, Some(End::Through)));
    assert!(s.holds(to, &damaged)?);
    Ok(())
}

/// A node that stops copying a root forgets where its walks were, and an open
/// walk notes nothing more.
#[test]
fn a_node_that_stops_copying_forgets_where_a_walk_was() -> Outcome {
    let mut s = setting(60)?;
    let (root, [one, _], to) = (s.w.project, s.sources, s.cut);
    s.w.mesh.node_mut(to)?.want(root, [Part::All])?;
    s.some(2, one, to, |_| ())?;
    assert_eq!(of_kind(&disk(&s.w, to)?.1, b'b').len(), 1);
    let source = s.w.mesh.node(one)?.key();
    let mut open = s.w.mesh.node(to)?.walk(root, source)?;
    s.w.mesh.node_mut(to)?.stop_copying(root)?;
    let stopped = disk(&s.w, to)?.1;
    assert!(of_kind(&stopped, b'b').is_empty());
    window(&mut s.w, &mut open, one, to)?;
    assert_eq!(disk(&s.w, to)?.1, stopped);
    s.w.mesh.node_mut(to)?.want(root, [Part::All])?;
    uncut(&mut s.w, one, to)?;
    assert!(s.w.mesh.node(to)?.missing(&root)?.is_empty());
    Ok(())
}

/// A source that answers nothing now can answer later, so its place stays.
#[test]
fn a_source_that_refuses_keeps_its_place() -> Outcome {
    let mut s = setting(60)?;
    let (root, [one, _], to) = (s.w.project, s.sources, s.cut);
    s.w.mesh.node_mut(to)?.want(root, [Part::All])?;
    s.some(2, one, to, |_| ())?;
    let before = disk(&s.w, to)?.1;
    let source = s.w.mesh.node(one)?.key();
    let node = s.w.mesh.node_mut(to)?;
    let mut walk = node.walk(root, source)?;
    assert!(node.ask(&mut walk, ROOM)?.is_some());
    node.take_reply(&mut walk, &Reply::Nothing.encode())?;
    assert_eq!(walk.end(), Some(End::Refused));
    assert_eq!(disk(&s.w, to)?.1, before);
    Ok(())
}

/// Nothing that this node holds names the signers that a source gives, until
/// it asks what their entries rest on. Neither an ask nor the note of where a
/// walk is grows with their number, and a chain of many replies comes whole.
#[test]
fn chains_that_nothing_names_are_passed_like_any_other() -> Outcome {
    let mut s = setting(200)?;
    let (root, [one, _]) = (s.w.project, s.sources);
    for _ in 0..40 {
        s.write_first(one)?;
    }
    let newest = s.last_of_first()?;
    let part = [Part::Of(Scope::Root)];
    let relay = guest(&mut s.w, one, "relay")?;
    s.w.mesh.node_mut(relay)?.want(root, part.clone())?;
    uncut(&mut s.w, one, relay)?;
    let to = guest(&mut s.w, one, "asker")?;
    // A guest is shown no grant of another one until it is handed that.
    let signer = ChainId::of(&s.w.mesh.node(one)?.key(), &root);
    s.w.mesh.relay(one, relay, &signer, None)?;
    s.w.mesh.node_mut(to)?.want(root, part)?;
    let blank = s.w.mesh.snapshot(to)?;
    let key = s.w.mesh.node(to)?.key();
    let wanted = s.w.mesh.node(relay)?.journal().records().count();
    let mut least = 0_u32;
    // A source that is not believed gives too much that nothing names for one
    // walk, so its walks are all cut.
    for (from, is_cut) in [(one, false), (one, true), (relay, true)] {
        let source = s.w.mesh.node(from)?.key();
        s.w.mesh.roll_back(to, blank.clone())?;
        let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
        let (mut windows, mut longest, mut largest) = (0_u32, 0, 0);
        while let Some(ask) = s.w.mesh.node(to)?.ask(&mut walk, ROOM)? {
            let reply = s.w.mesh.node_mut(from)?.serve(&key, &ask, ROOM)?;
            s.w.mesh.node_mut(to)?.take_reply(&mut walk, &reply)?;
            windows = windows.saturating_add(1);
            longest = ask.len().max(longest);
            for Note { value, .. } in of_kind(&disk(&s.w, to)?.1, b'b') {
                largest = value.len().max(largest);
            }
            if is_cut {
                assert!(
                    windows <= least.saturating_add(least / 10),
                    "{windows} of {least}"
                );
                walk = s.w.mesh.node(to)?.walk(root, source)?;
                if s.w.mesh.node(to)?.journal().records().count() >= wanted {
                    break;
                }
            }
        }
        println!("{windows} replies, asks to {longest} bytes, notes to {largest}, {wanted} held");
        assert!(s.holds(to, &newest)?);
        assert!(longest < ROOM.saturating_mul(2), "{longest}");
        assert!(largest < ROOM.saturating_mul(2), "{largest}");
        least = windows.max(least);
    }
    Ok(())
}

/// The asker holds a long branch of a chain, and the source one entry of
/// another. The two find where they part though every walk is cut, and a walk
/// that is not cut does not go past the chain before that.
#[test]
fn the_other_branch_of_a_chain_comes_by_walks_that_are_cut() -> Outcome {
    let mut s = setting(60)?;
    let (root, [one, _], to) = (s.w.project, s.sources, s.cut);
    s.w.mesh.node_mut(to)?.want(root, [Part::All])?;
    uncut(&mut s.w, one, to)?;
    let first = s
        .first()?
        .last
        .as_ref()
        .ok_or("nothing written")?
        .header()
        .chain();
    let at = s
        .writers
        .iter()
        .position(|writer| ChainId::of(&writer.key.public(), &root) == first)
        .ok_or("no writer")?;
    let mut writer = s.writers.remove(at);
    for _ in 0..40 {
        writer.write(&mut s.w, &[one, to], "shared")?;
    }
    let parted = writer.last.clone();
    for _ in 0..40 {
        writer.write(&mut s.w, &[to], "mine")?;
    }
    writer.last = parted;
    writer.write(&mut s.w, &[one], "theirs")?;
    let theirs = writer.last.as_ref().ok_or("nothing written")?.header().id();
    for other in &mut s.writers {
        other.write(&mut s.w, &[one], "more")?;
    }
    let before = s.w.mesh.snapshot(to)?;
    let least = uncut(&mut s.w, one, to)?;
    assert!(s.holds(to, &theirs)?);
    s.w.mesh.roll_back(to, before)?;
    let source = s.w.mesh.node(one)?.key();
    let mut windows = 0_u32;
    while !s.holds(to, &theirs)? {
        let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
        window(&mut s.w, &mut walk, one, to)?;
        s.w.mesh.restart(to)?;
        windows = windows.saturating_add(1);
        assert!(windows <= least, "{windows} of {least}");
    }
    println!("{windows} replies until the other branch came, {least} for a whole walk");
    Ok(())
}

/// A source that was not asked before goes on where another one was.
#[test]
fn another_source_goes_on_where_the_first_one_was() -> Outcome {
    let mut s = setting(200)?;
    let (root, [one, two], to) = (s.w.project, s.sources, s.cut);
    s.w.mesh.node_mut(to)?.want(root, [Part::All])?;
    s.some(3, one, to, |_| ())?;
    let held = s.w.mesh.node(to)?.journal().records().count();
    let source = s.w.mesh.node(two)?.key();
    let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
    window(&mut s.w, &mut walk, two, to)?;
    assert!(s.w.mesh.node(to)?.journal().records().count() > held);
    Ok(())
}

/// What a source that is not believed says of headers explains none, so they
/// all stay in question. Walks that are cut go on past them, to the grants
/// that the wanted changes wait for.
#[test]
fn headers_that_stay_in_question_do_not_hold_up_a_walk_that_is_cut() -> Outcome {
    let mut s = setting(300)?;
    let (root, [one, _]) = (s.w.project, s.sources);
    let mut wanted: Vec<EntryId> = Vec::new();
    for writer in s.writers.iter_mut().step_by(3) {
        wanted.extend(writer.last.as_ref().map(|last| last.header().id()));
        writer.write(&mut s.w, &[one], "hidden")?;
    }
    let relay = guest(&mut s.w, one, "relay")?;
    let to = guest(&mut s.w, one, "asker")?;
    s.w.mesh
        .node_mut(relay)?
        .want(root, [Part::Of(Scope::Root)])?;
    uncut(&mut s.w, one, relay)?;
    let signer = ChainId::of(&s.w.mesh.node(one)?.key(), &root);
    s.w.mesh.relay(one, relay, &signer, None)?;
    let part = Part::subject(&note(), &Subject::Entity("a".into()));
    s.w.mesh.node_mut(to)?.want(root, [part])?;
    let source = s.w.mesh.node(relay)?.key();
    for windows in 0..400_u32 {
        let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
        window(&mut s.w, &mut walk, relay, to)?;
        s.w.mesh.restart(to)?;
        let node = s.w.mesh.node(to)?;
        let mut left = 0_u32;
        for id in &wanted {
            if node.verdict_of(id)? != Some(Verdict::Accepted) {
                left = left.saturating_add(1);
            }
        }
        if left == 0 {
            println!("{windows} replies until all is judged");
            break;
        }
        assert!(windows < 399, "{left} changes still wait");
    }
    // They are among the headers after some more, come to the end, and so begin
    // again and bring what is new.
    for _ in 0..5 {
        let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
        window(&mut s.w, &mut walk, relay, to)?;
    }
    let new = s.write_first(one)?;
    uncut(&mut s.w, one, relay)?;
    for windows in 0..400_u32 {
        let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
        window(&mut s.w, &mut walk, relay, to)?;
        if s.holds(to, &new)? {
            println!("{windows} replies until the new one came");
            return Ok(());
        }
    }
    Err("the walks never came to the end".into())
}

/// A walk that takes over a place before the first chain goes through all of
/// it, and says so of each part, whoever was there before.
#[test]
fn a_place_before_the_first_chain_leaves_no_part_unsure() -> Outcome {
    let mut s = setting(60)?;
    let (root, [one, two]) = (s.w.project, s.sources);
    for _ in 0..40 {
        s.write_first(one)?;
    }
    let to = s.cut;
    s.w.mesh.node_mut(to)?.want(root, [Part::Of(Scope::Root)])?;
    // The other one gives the foundings, and then nothing at all.
    let source = s.w.mesh.node(two)?.key();
    let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
    window(&mut s.w, &mut walk, two, to)?;
    let nothing = Reply::Entries {
        entries: Vec::new(),
        walked: Vec::new(),
        heads: Vec::new(),
        more: true,
    };
    let node = s.w.mesh.node_mut(to)?;
    assert!(node.ask(&mut walk, ROOM)?.is_some());
    node.take_reply(&mut walk, &nothing.encode())?;
    assert_eq!(of_kind(&disk(&s.w, to)?.1, b'b').len(), 1);
    uncut(&mut s.w, one, to)?;
    for (part, gaps) in s.w.mesh.node(to)?.missing(&root)? {
        assert!(!gaps.contains(&Gap::NeverWalked), "{part:?}");
    }
    Ok(())
}

/// A node that holds neither founding gets both first. They come before their
/// place in the order of the chains, so they move the walk past none. The ids
/// of the chains follow from the names, so many names give every order.
#[test]
fn foundings_that_come_first_move_a_walk_past_no_chain() -> Outcome {
    for number in 0..24 {
        let names = ["one", "two", "three", "four"].map(|name| format!("{name}-{number}"));
        let (mut w, nodes) = World::of(names.each_ref().map(String::as_str))?;
        let [source, ..] = nodes;
        for (who, id) in nodes.into_iter().zip(["a", "b", "c", "d"]) {
            let entry = w.mesh.write(who, w.project, id, "title", b"1")?;
            w.mesh.deliver(source, &entry)?;
        }
        let late = w.mesh.start("late")?;
        let read = Statement::Grant(Grant {
            holder: Holder::Node(w.mesh.node(late)?.id()),
            access: Access::Read,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        });
        w.mesh.node_mut(source)?.state(w.project, read)?;
        let part = Part::Of(Scope::Root);
        w.mesh.node_mut(late)?.want(w.project, [part])?;
        w.mesh.walk_in(source, late, w.project, 1)?;
        for id in ["a", "b", "c", "d"] {
            assert_eq!(
                w.mesh.shown(late, w.project, id, "title")?,
                myko_node::Shown::Value(b"1".to_vec()),
                "{number} {id}"
            );
        }
    }
    Ok(())
}

/// Every walk is cut after one reply, and the asker is stopped after each. The
/// last pass is gone on with too, so one of them is through, after as many
/// replies as two whole walks take.
#[test]
fn walks_that_are_always_cut_come_to_the_end() -> Outcome {
    for (chains, parts) in [
        (20, Part::All),
        (80, Part::All),
        (80, Part::subject(&note(), &Subject::Entity("a".into()))),
    ] {
        let mut s = setting(chains)?;
        let (root, [one, two], to) = (s.w.project, s.sources, s.cut);
        for who in [to, s.whole] {
            s.w.mesh.node_mut(who)?.want(root, [parts.clone()])?;
        }
        let most = uncut(&mut s.w, one, s.whole)?;
        let idle = uncut(&mut s.w, one, s.whole)?;
        let source = s.w.mesh.node(one)?.key();
        let mut windows = 0_u32;
        let resumed = loop {
            let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
            window(&mut s.w, &mut walk, one, to)?;
            s.w.mesh.restart(to)?;
            windows = windows.saturating_add(1);
            assert!(windows < 1_000, "{chains} chains never end");
            if let Some(end) = walk.end() {
                assert_eq!(end, End::Through);
                break walk.is_resumed();
            }
        };
        println!("{chains} chains: {windows} replies, {most} uncut and {idle} idle");
        assert!(resumed);
        assert!(windows <= most.saturating_add(idle).saturating_add(4));
        assert_eq!(s.w.mesh.node(to)?.missing(&root)?, []);
        assert_eq!(disk(&s.w, to)?.0, disk(&s.w, s.whole)?.0);
        if parts != Part::All {
            continue;
        }
        // What came since that pass began needs one more.
        let new = s.write_first(one)?;
        uncut(&mut s.w, one, two)?;
        uncut(&mut s.w, one, to)?;
        assert!(s.holds(to, &new)?);
    }
    Ok(())
}

/// Walks from a source that explains nothing stay among the headers. Once
/// another source explained them, the next walk from the first one is not over
/// without a reply, wherever it was cut.
#[test]
fn a_walk_that_was_left_with_nothing_to_ask_begins_again() -> Outcome {
    for replies in (0..240).step_by(3) {
        let mut s = setting(9)?;
        s.w.mesh.unaudited = true;
        let (root, [one, _]) = (s.w.project, s.sources);
        let relay = guest(&mut s.w, one, "relay")?;
        let to = guest(&mut s.w, one, "asker")?;
        let everything = Part::Of(Scope::Root);
        s.w.mesh.node_mut(relay)?.want(root, [everything])?;
        uncut(&mut s.w, one, relay)?;
        // The grants, without which it answers the asker nothing.
        let signer = ChainId::of(&s.w.mesh.node(one)?.key(), &root);
        s.w.mesh.relay(one, relay, &signer, None)?;
        let part = Part::subject(&note(), &Subject::Entity("a".into()));
        s.w.mesh.node_mut(to)?.want(root, [part])?;
        let source = s.w.mesh.node(relay)?.key();
        for _ in 0..replies {
            let mut walk = s.w.mesh.node(to)?.walk(root, source)?;
            // So little room that one ask names a few headers.
            let mesh = &mut s.w.mesh;
            mesh.step(&mut walk, relay, to, 300, |_| ())?;
            assert_ne!(walk.end(), Some(End::Refused));
        }
        uncut(&mut s.w, one, to)?;
        let node = s.w.mesh.node(to)?;
        let mut walk = node.walk(root, source)?;
        assert!(!walk.is_done(), "after {replies} replies");
        assert!(node.ask(&mut walk, ROOM)?.is_some());
    }
    Ok(())
}
