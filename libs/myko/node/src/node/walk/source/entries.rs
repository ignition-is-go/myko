//! One reply to an ask for the entries past the newest held.
//!
//! It is of some chains at a time, by their id. The parts are gone through once
//! to find which of those the asker is told of, and once more to find which of
//! their entries it is given whole.

use std::collections::{BTreeSet, VecDeque};

use myko_entry::{ChainHead, ChainId, EntryId, Part, Reply, Scope, Sequence, Signer};
use myko_journal::{Journal, JournalError};

use super::{
    super::run::Onward,
    NAME_BYTES, Page, Rights, Slice, Work,
    parts::{Asked, Pass, Survey, Wanted, Weigh},
};
use crate::node::Node;

/// About the bytes that the least of the entries takes. How many are looked at
/// together at first follows from it.
const ENTRY_BYTES: usize = 300;
/// How many chains are looked at together at the least.
const CHAINS: usize = 16;

/// What the asker is told of a chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Told {
    /// Nothing, unless one of the parts speaks for it.
    Open,
    Nothing,
    Entries,
    /// The newest entries of it, since it listed only ones not known here.
    Heads,
}

/// The entries of one chain that an asker has.
#[derive(Debug)]
struct Known {
    /// It has every entry up to this number.
    upto: Option<Sequence>,
    /// Past a fork, the entries it has.
    past: BTreeSet<EntryId>,
    /// What it listed that was not looked at.
    listed: Vec<EntryId>,
    /// Where the way back to the fork goes on.
    at: Option<EntryId>,
}

#[derive(Debug)]
enum Phase {
    Survey(Survey),
    Chains,
    Weigh(Weigh),
    Gather,
    Find(Pass),
    Give,
}

/// A reply that is worked on.
#[derive(Debug)]
pub(super) struct Entries {
    on: Onward,
    /// What the asker and this node could read when it was begun.
    rights: Rights,
    space: usize,
    phase: Phase,
    page: Page,
    asked: Asked,
    heads: Vec<ChainHead>,
    /// The chain before the one that is given of, and the one before the chain of
    /// the last entry. Of all up to that the reply speaks for good.
    before: Option<ChainId>,
    passed: Option<ChainId>,
    /// The chains that are looked at together, and whether they are the last.
    chains: Vec<(ChainId, Told)>,
    are_last: bool,
    /// Which of them is given of, and which one entries are looked for in.
    giving: usize,
    looking: usize,
    /// Whether an entry of the one that is given of was looked at.
    is_open: bool,
    /// How far the entries of the one that is looked in were taken.
    known: Option<Known>,
    from: Option<(Sequence, EntryId)>,
    /// Entries that the asker lacks, in order, each with its chain's place.
    wanted: VecDeque<(usize, Wanted)>,
    /// How many are looked for together.
    together: usize,
}

impl Entries {
    /// How many bytes of the ask it holds.
    pub(super) const fn held(&self) -> usize {
        self.on.body.len()
    }

    pub(super) const fn root(&self) -> &myko_entry::Root {
        &self.on.root
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    pub(super) fn begin_entries(
        &self,
        on: Onward,
        rights: Rights,
        space: usize,
    ) -> Result<Entries, JournalError> {
        let mut page = Page::new(space);
        if on.bare {
            // NOTE(ts): both, whatever the room. An asker that has the one
            // without the other can judge nothing, and asks the same again.
            for id in self.engine.foundings(&on.root) {
                if let Some(record) = self.journal.entry(&id)? {
                    page.add(id, record.durable().stored_bytes());
                }
            }
        }
        Ok(Entries {
            phase: Phase::Survey(self.survey(&on.parts)),
            chains: Vec::new(),
            are_last: false,
            asked: Asked::default(),
            heads: Vec::new(),
            before: None,
            passed: None,
            giving: 0,
            looking: 0,
            is_open: false,
            known: None,
            from: None,
            wanted: VecDeque::new(),
            together: space / ENTRY_BYTES,
            on,
            rights,
            space,
            page,
        })
    }

    /// Goes on with a reply to `asker`. `rights` is what may be read now, unless
    /// that is what it was begun with a moment ago.
    pub(super) fn go_on_entries(
        &self,
        asker: &myko_entry::PublicKey,
        mut reply: Entries,
        rights: Option<Rights>,
        work: &mut Work,
    ) -> Result<Slice<Entries>, JournalError> {
        if let Some(rights) = rights.filter(|rights| !rights.has_all_of(&reply.rights)) {
            // NOTE(ts): it may hold what the asker must not be given any more.
            reply = self.begin_entries(reply.on, rights, reply.space)?;
        }
        loop {
            match &mut reply.phase {
                Phase::Survey(survey) => {
                    let parts = (&*reply.on.body, &reply.on.parts);
                    let rights = &reply.rights;
                    if let Some(asked) = self.look_over(&reply.on.root, parts, rights, survey, work)
                    {
                        reply.asked = asked;
                        reply.phase = Phase::Chains;
                    }
                }
                Phase::Chains => {
                    if self.find_chains(&mut reply, work) {
                        reply.phase = Phase::Weigh(self.weighing(&reply.on.parts));
                    }
                }
                Phase::Weigh(weigh) => {
                    let mut open: Vec<_> = reply
                        .chains
                        .iter()
                        .filter(|(_, told)| *told == Told::Open)
                        .map(|(chain, _)| *chain)
                        .collect();
                    let parts = (&*reply.on.body, &reply.on.parts);
                    let root = &reply.on.root;
                    let is_known = self.weigh(root, parts, &reply.asked, weigh, &mut open, work);
                    for (chain, told) in &mut reply.chains {
                        // They are in one order, so what is left is found by it.
                        if *told == Told::Open {
                            match (open.binary_search(chain).is_ok(), is_known) {
                                (true, true) => *told = Told::Nothing,
                                (true, false) => {}
                                (false, _) => *told = Told::Entries,
                            }
                        }
                    }
                    if is_known {
                        reply.phase = Phase::Gather;
                    }
                }
                Phase::Gather => {
                    if self.gather(&mut reply, work) {
                        let is_sure = reply.asked.all || reply.wanted.is_empty();
                        reply.phase = if is_sure {
                            Phase::Give
                        } else {
                            Phase::Find(Pass::new(reply.on.parts.clone()))
                        };
                    }
                }
                Phase::Find(pass) => {
                    let wanted = reply.wanted.iter_mut().map(|(_, wanted)| wanted);
                    let (root, body) = (&reply.on.root, &*reply.on.body);
                    if self.find_asked(root, body, &reply.asked, pass, wanted, work) {
                        reply.phase = Phase::Give;
                    }
                }
                Phase::Give => {
                    if let Some(more) = self.give(asker, &mut reply, work)? {
                        return Ok(self.end_entries(reply, more, work));
                    }
                }
            }
            if work.is_over() {
                return Ok(Slice::More(reply));
            }
        }
    }

    /// Takes the next chains, and says of those of which that is known without
    /// the parts whether the asker is told of them. Answers whether it has them
    /// all.
    fn find_chains(&self, reply: &mut Entries, work: &mut Work) -> bool {
        let root = &reply.on.root;
        // NOTE(ts): each pass over the parts costs what they take, so there
        // are more chains to a pass where there are more parts.
        let most = reply.asked.count.clamp(CHAINS, work.share().max(CHAINS));
        let after = reply.chains.last().map(|(chain, _)| *chain);
        let after = after.or(reply.before).max(reply.on.after);
        let until = reply.on.until;
        let is_asked = |chain: &ChainId| until.is_none_or(|until| *chain <= until);
        for chain in self.served_after(root, after).take_while(is_asked) {
            if reply.chains.len() >= most {
                return true;
            }
            if work.is_over() {
                return false;
            }
            work.spend(1);
            let listed = reply.on.tips.get(&chain);
            let is_told = reply.asked.all
                || self.speaks_for_itself(root, &chain, reply.asked.under)
                || listed.into_iter().flatten().any(|id| {
                    work.spend(1);
                    self.holds(&chain, id)
                });
            let told = if is_told { Told::Entries } else { Told::Open };
            reply.chains.push((chain, told));
        }
        reply.are_last = true;
        true
    }

    /// Whether an asker is told of `chain` whatever it asks for, `is_under` a
    /// [`Part::Under`] among it: there is a statement or a receipt, or something
    /// that this node cannot explain itself. It learns by that that it lacks
    /// something.
    fn speaks_for_itself(&self, root: &myko_entry::Root, chain: &ChainId, is_under: bool) -> bool {
        let engine = &self.engine;
        let mut stating = self.walks.stating.get(root).into_iter();
        stating.any(|chains| chains.contains(chain))
            || self.has_place(root, &Part::Evidence, chain)
            // NOTE(ts): who may ask for what an entity contains may read
            // every entity, so it is told of every chain with one.
            || is_under
                && (self.has_place(root, &Part::Of(Scope::Root), chain)
                    || engine.withheld(chain, None).next().is_some())
            // NOTE(ts): a receipt may name an entry past a fork. A number says
            // nothing of those, so the asker gets the headers.
            || engine.fork_point(chain).is_some() && engine.reported_of(root, chain).is_some()
            || engine
                .unjudged(chain)
                .filter_map(|id| engine.kept(id))
                .any(|kept| kept.is_full() && kept.is_hidden())
    }

    /// Takes the next entries that the asker lacks. Answers whether it has as
    /// many as are looked at together, or all of these chains.
    fn gather(&self, reply: &mut Entries, work: &mut Work) -> bool {
        let most = reply.together.clamp(1, work.share());
        while let Some((chain, told)) = reply.chains.get_mut(reply.looking) {
            if *told != Told::Entries {
                reply.looking = reply.looking.saturating_add(1);
                continue;
            }
            let known = match &mut reply.known {
                Some(known) => known,
                none => {
                    let ids = reply.on.tips.get(chain);
                    // NOTE(ts): of a chain without an entry in the list only
                    // unknown ones were listed.
                    if ids.is_some_and(|ids| !ids.iter().any(|id| self.holds(chain, id))) {
                        *told = Told::Heads;
                        continue;
                    }
                    none.insert(Known {
                        upto: None,
                        past: BTreeSet::new(),
                        listed: ids.into_iter().flatten().copied().collect(),
                        at: None,
                    })
                }
            };
            if !self.find_known(chain, known, work) {
                return false;
            }
            let from = reply.from.map(|(number, _)| number);
            let before = from.map_or(known.upto, Sequence::previous);
            for (number, id) in self.engine.line(chain, before) {
                if known.past.contains(&id) || Some((number, id)) <= reply.from {
                    continue;
                }
                if reply.wanted.len() >= most {
                    return true;
                }
                if work.is_over() {
                    return false;
                }
                work.spend(1);
                reply.from = Some((number, id));
                let is_asked = reply.asked.all;
                let wanted = Wanted { id, is_asked };
                reply.wanted.push_back((reply.looking, wanted));
            }
            reply.known = None;
            reply.from = None;
            reply.looking = reply.looking.saturating_add(1);
        }
        true
    }

    /// Finds what of `chain` an asker has. Answers whether that is known.
    fn find_known(&self, chain: &ChainId, known: &mut Known, work: &mut Work) -> bool {
        let fork = self.engine.fork_point(chain);
        loop {
            let Some(id) = known.at.take().or_else(|| {
                let id = known.listed.pop();
                id.filter(|id| self.holds(chain, id))
            }) else {
                if known.listed.is_empty() {
                    return true;
                }
                continue;
            };
            if work.is_over() {
                known.at = Some(id);
                return false;
            }
            work.spend(1);
            let Some(entry) = self.engine.kept(&id) else {
                continue;
            };
            if fork.is_none_or(|fork| entry.number < fork) {
                known.upto = known.upto.max(Some(entry.number));
            } else if known.past.insert(id) {
                known.at = entry.before;
            }
        }
    }

    /// Puts what was found into the reply. Answers whether there is more behind
    /// it once it is whole.
    fn give(
        &self,
        asker: &myko_entry::PublicKey,
        reply: &mut Entries,
        work: &mut Work,
    ) -> Result<Option<bool>, JournalError> {
        let to = reply.rights.asker(asker);
        while let Some((chain, told)) = reply.chains.get(reply.giving).copied() {
            if work.is_over() {
                return Ok(None);
            }
            if told != Told::Nothing && !reply.is_open && !reply.page.has_room() {
                return Ok(Some(true));
            }
            if told == Told::Heads {
                let here = self.heads(&chain);
                work.spend(here.len());
                reply.page.spend(NAME_BYTES.saturating_mul(here.len()));
                reply.heads.extend(here);
            }
            while let Some((_, wanted)) = reply.wanted.front().filter(|(at, _)| *at == reply.giving)
            {
                if work.is_over() {
                    return Ok(None);
                }
                reply.is_open = true;
                let bytes = self.delivery(wanted, &to)?;
                work.spend(1);
                work.spend_bytes(bytes.as_ref().map_or(0, Vec::len));
                if let Some(bytes) = bytes {
                    let had = reply.page.order.len();
                    if !reply.page.push(wanted.id, bytes) {
                        return Ok(Some(true));
                    }
                    if reply.page.order.len() > had {
                        reply.passed = reply.before;
                    }
                }
                reply.wanted.pop_front();
            }
            if reply.giving >= reply.looking {
                break;
            }
            // NOTE(ts): once it is passed. A chain that costs something each time
            // it is come back to would take all of the least slice.
            work.spend(1);
            reply.is_open = false;
            reply.before = Some(chain);
            reply.giving = reply.giving.saturating_add(1);
        }
        reply.together = reply.together.saturating_mul(2);
        reply.phase = if reply.giving < reply.chains.len() {
            Phase::Gather
        } else if reply.are_last {
            return Ok(Some(false));
        } else {
            reply.chains.clear();
            (reply.giving, reply.looking) = (0, 0);
            Phase::Chains
        };
        Ok(None)
    }

    fn end_entries(&self, mut reply: Entries, more: bool, work: &mut Work) -> Slice<Entries> {
        let bytes = Reply::Entries {
            entries: std::mem::take(&mut reply.page.entries),
            walked: std::mem::take(&mut reply.asked.walked),
            heads: std::mem::take(&mut reply.heads),
            more,
        }
        .encode();
        work.spend_bytes(bytes.len());
        let next = more.then(|| {
            let (order, passed) = (&reply.page.order, reply.passed);
            self.onward(reply.on, order, passed, bytes.len())
        });
        Slice::Done(bytes, next.flatten().map(Box::new))
    }
}
