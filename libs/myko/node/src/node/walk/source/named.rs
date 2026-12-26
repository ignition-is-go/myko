//! One reply to an ask that names entries.
//!
//! Some of the entries are looked at at a time, and the parts are gone through
//! for all of those together: once to find which of them the asker is given,
//! and once more to find which parts the others are outside of.

use std::collections::{BTreeMap, VecDeque};

use myko_entry::{
    AskCursor, AskItem, ChainHead, ChainId, Delivery, EntryId, Part, Placing, PublicKey, Reply,
    Root, Scope, Sequence, Signer,
};
use myko_journal::{Journal, JournalError};

use super::{
    super::{facts::Label, may_read},
    NAME_BYTES, Page, RUN_BYTES, Rights, Slice, Tallied, Work, is_unread,
    parts::{Asked, Hidden, Outside, Pass, Survey, Wanted},
};
use crate::{node::Node, standing::Kept};

/// How many entries are looked at together at first.
const AT_FIRST: usize = 16;

/// The numbers of one chain that are asked about.
#[derive(Debug, Clone, Copy)]
struct Line {
    chain: ChainId,
    /// The last number of it here that says something: the last one before a
    /// fork. 0 for a chain that this node does not speak of.
    last: u64,
}

/// The runs of a chain as they are gone through a first time.
#[derive(Debug)]
struct Ahead {
    line: Line,
    /// How many of them are left.
    left: u64,
    /// Where they begin in the ask.
    from: AskCursor,
    first: Option<u64>,
    end: Option<u64>,
}

/// The numbers of a run that are left.
#[derive(Debug, Clone, Copy)]
struct Run {
    next: Option<Sequence>,
    from: Sequence,
    to: Sequence,
}

/// What is said of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    /// Its content.
    Whole,
    /// Which parts it is outside of and what it changes, as far as this node
    /// knows and is asked.
    Of,
    /// Nothing but that it was looked at.
    Nothing,
}

/// One step of the answer.
#[derive(Debug)]
enum Step {
    Head(ChainHead),
    Look {
        /// `None` for one that is not held here.
        wanted: Option<Wanted>,
        /// Whether it was held whole when it was looked up.
        was_full: bool,
        said: Said,
        /// How many runs begin with it in what is outside of the parts.
        runs: usize,
    },
    Rest(Wanted),
    /// So many entries that are not held here, which costs nothing.
    Skip(u64),
}

#[derive(Debug)]
enum Phase {
    Survey(Survey),
    Gather,
    Find(Pass),
    Outside(Outside),
    /// The same has to begin again. What it found is dropped, for the parts
    /// after this one.
    Undo(Option<u64>),
    Say,
    /// The reply is full. What was found of entries from `done` on is dropped,
    /// for the parts after this one.
    Cut(Option<u64>),
}

/// A reply that is worked on.
#[derive(Debug)]
pub(super) struct Named {
    root: Root,
    /// The ask, and where its parts and its entries begin.
    body: Vec<u8>,
    parts: AskCursor,
    names: AskCursor,
    rights: Rights,
    space: usize,
    phase: Phase,
    asked: Asked,
    /// Whether the asker believes this node about what a header hides.
    is_believed: bool,
    /// Whether it is told which entity each entry changes.
    places: bool,
    page: Page,
    by: Vec<ChainHead>,
    outside: Tallied<u64>,
    labels: Tallied<Option<Placing>>,
    done: u64,
    /// Where the next entries are named.
    at: AskCursor,
    ahead: Option<Ahead>,
    line: Option<Line>,
    run: Option<Run>,
    is_over: bool,
    /// What is looked at together, each with its count in the ask.
    steps: VecDeque<(u64, Step)>,
    /// The count of the entry that comes after those.
    count: u64,
    together: usize,
}

impl Named {
    /// How many bytes of the ask it holds.
    pub(super) const fn held(&self) -> usize {
        self.body.len()
    }

    pub(super) const fn root(&self) -> &Root {
        &self.root
    }

    /// Whether what takes `bytes` still fits. The first entry always does, so
    /// every reply gets the asker further.
    const fn fits(&self, bytes: usize) -> bool {
        self.done == 0 || bytes <= self.page.space
    }

    fn reply(self) -> Reply {
        Reply::Named {
            entries: self.page.entries,
            by: self.by,
            outside: self.outside.0.into_iter().collect(),
            labels: self.labels.0.into_iter().collect(),
            done: self.done,
        }
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    pub(super) fn begin_named(
        &self,
        root: Root,
        body: Vec<u8>,
        (parts, names): (AskCursor, AskCursor),
        rights: Rights,
        space: usize,
    ) -> Named {
        Named {
            phase: Phase::Survey(self.survey(&parts)),
            asked: Asked::default(),
            is_believed: self.engine.lists(&root, &self.key()),
            places: false,
            page: Page::new(space),
            by: Vec::new(),
            outside: Tallied(BTreeMap::new()),
            labels: Tallied(BTreeMap::new()),
            done: 0,
            at: names.clone(),
            ahead: None,
            line: None,
            run: None,
            is_over: false,
            steps: VecDeque::new(),
            count: 0,
            together: AT_FIRST,
            root,
            body,
            parts,
            names,
            rights,
            space,
        }
    }

    /// Goes on with a reply to `asker`. `rights` is what may be read now, unless
    /// that is what it was begun with a moment ago.
    pub(super) fn go_on_named(
        &self,
        asker: &PublicKey,
        mut reply: Named,
        rights: Option<Rights>,
        work: &mut Work,
    ) -> Result<Slice<Named>, JournalError> {
        let is_line = |line: Line| self.last_told(&reply.root, &line.chain) >= line.last;
        let has_lines = reply.line.is_none_or(is_line)
            && (reply.ahead.as_ref()).is_none_or(|ahead| is_line(ahead.line));
        // NOTE(ts): a number says something of one branch. When that ends sooner
        // than it did, what was said of it holds, and nothing is said on.
        let is_cut = matches!(reply.phase, Phase::Cut(_));
        let lost = rights.filter(|rights| !rights.has_all_of(&reply.rights));
        let again = if lost.is_some() {
            lost
        } else if has_lines || is_cut {
            None
        } else if reply.done > 0 {
            reply.phase = Phase::Cut(None);
            None
        } else {
            Some(reply.rights.clone())
        };
        if let Some(rights) = again {
            let at = (reply.parts, reply.names);
            reply = self.begin_named(reply.root, reply.body, at, rights, reply.space);
        }
        loop {
            match &mut reply.phase {
                Phase::Survey(survey) => {
                    let parts = (&*reply.body, &reply.parts);
                    let found = self.look_over(&reply.root, parts, &reply.rights, survey, work);
                    if let Some(asked) = found {
                        reply.asked = asked;
                        reply.phase = Phase::Gather;
                    }
                }
                Phase::Gather => {
                    if self.name_next(&mut reply, work) {
                        reply.phase = Phase::Find(Pass::new(reply.parts.clone()));
                    }
                }
                Phase::Find(pass) => {
                    let wanted = reply.steps.iter_mut().filter_map(|(_, step)| match step {
                        Step::Look { wanted, .. } => wanted.as_mut(),
                        Step::Rest(wanted) => Some(wanted),
                        Step::Head(_) | Step::Skip(_) => None,
                    });
                    let (root, body) = (&reply.root, &*reply.body);
                    if self.find_asked(root, body, &reply.asked, pass, wanted, work) {
                        self.decide_said(asker, &mut reply, work);
                        reply.phase = if reply.is_believed {
                            Phase::Outside(self.sorting(&reply.parts))
                        } else {
                            Phase::Say
                        };
                    }
                }
                Phase::Outside(_) => {
                    if self.find_outside(&mut reply, work) {
                        reply.phase = Phase::Say;
                    }
                }
                Phase::Undo(after) => {
                    if reply.outside.cut(after, reply.done, work) {
                        for (_, step) in &mut reply.steps {
                            if let Step::Look { runs, .. } = step {
                                *runs = 0;
                            }
                        }
                        reply.phase = Phase::Outside(self.sorting(&reply.parts));
                    }
                }
                Phase::Say => {
                    if let Some(is_full) = self.say(asker, &mut reply, work)? {
                        if is_full {
                            reply.phase = Phase::Cut(None);
                        } else if reply.is_over {
                            return Ok(end(reply, work));
                        } else {
                            reply.together = reply.together.saturating_mul(2);
                            reply.phase = Phase::Gather;
                        }
                    }
                }
                Phase::Cut(after) => {
                    if reply.outside.cut(after, reply.done, work) {
                        return Ok(end(reply, work));
                    }
                }
            }
            if work.is_over() {
                return Ok(Slice::More(reply));
            }
        }
    }

    /// The last number of `chain` that this node says something of.
    fn last_told(&self, root: &Root, chain: &ChainId) -> u64 {
        // NOTE(ts): a number says something of one branch, so of a chain that
        // is forked here only what comes before.
        if self.is_served(root, chain) {
            self.last_unforked(chain).map_or(0, Sequence::get)
        } else {
            0
        }
    }

    /// Takes the next entries that are named. Answers whether it has as many as
    /// are looked at together, or all.
    fn name_next(&self, reply: &mut Named, work: &mut Work) -> bool {
        let most = reply.together.clamp(1, work.share());
        while reply.steps.len() < most {
            if work.is_over() {
                return false;
            }
            work.spend(1);
            if let Some(ahead) = &mut reply.ahead {
                if let Some(AskItem::Run(from, to)) = ahead
                    .left
                    .checked_sub(1)
                    .and_then(|_| reply.at.next(&reply.body).ok().flatten())
                {
                    ahead.left = ahead.left.saturating_sub(1);
                    let end = to.get().min(ahead.line.last);
                    ahead.end = ahead.end.max(Some(end));
                    let from = from.get();
                    ahead.first = Some(ahead.first.map_or(from, |first| first.min(from)));
                    continue;
                }
                self.name_heads(reply);
                continue;
            }
            if let (Some(line), Some(run)) = (reply.line, &mut reply.run) {
                let next = run.next;
                if let Some(number) = next.filter(|at| *at <= run.to && at.get() <= line.last) {
                    run.next = number.next();
                    let kept = self.kept_at(&line.chain, number);
                    reply.look(kept);
                } else {
                    // What of the run is not held here takes no step.
                    let looked = line.last.min(run.to.get());
                    let looked = looked.max(run.from.get().saturating_sub(1));
                    let left = run.to.get().saturating_sub(looked);
                    reply.run = None;
                    reply.steps.push_back((reply.count, Step::Skip(left)));
                    reply.count = reply.count.saturating_add(left);
                }
                continue;
            }
            match reply.at.next(&reply.body).ok().flatten() {
                Some(AskItem::Places(is_wanted)) => {
                    // NOTE(ts): which entity an entry changes is told only to
                    // who may read every entity.
                    let every = Part::Of(Scope::Root);
                    let rights = &reply.rights;
                    reply.places = is_wanted
                        && may_read(&rights.theirs, &every)
                        && may_read(&rights.own, &every);
                }
                Some(AskItem::Chain(chain, left)) => {
                    let last = self.last_told(&reply.root, &chain);
                    reply.ahead = Some(Ahead {
                        line: Line { chain, last },
                        left,
                        from: reply.at.clone(),
                        first: None,
                        end: None,
                    });
                }
                Some(AskItem::Run(from, to)) => {
                    reply.run = Some(Run {
                        next: Some(from),
                        from,
                        to,
                    });
                }
                Some(AskItem::Lack(id)) => {
                    reply.line = None;
                    let kept = self.engine.kept(&id).filter(|kept| {
                        // A chain is of one root, so this leaves out every
                        // other.
                        self.engine.is_linked(&id) && self.is_served(&reply.root, &kept.chain)
                    });
                    reply.look(kept);
                }
                Some(AskItem::Rest(id)) => {
                    reply.line = None;
                    let is_asked = false;
                    let step = Step::Rest(Wanted { id, is_asked });
                    reply.steps.push_back((reply.count, step));
                    reply.count = reply.count.saturating_add(1);
                }
                _ => {
                    reply.is_over = true;
                    return true;
                }
            }
        }
        true
    }

    /// Names the entries that tell which branch the numbers of a chain are of,
    /// and goes back to the first run of it.
    fn name_heads(&self, reply: &mut Named) {
        let Some(ahead) = reply.ahead.take() else {
            return;
        };
        let Line { chain, last } = ahead.line;
        // NOTE(ts): below a fork a chain is one line. Whoever has the same
        // entry at the last number has the same ones before it.
        //
        // The one before the first number too. An asker that lacks all of the
        // run knows by it that the run goes on from what it has.
        let before = ahead.first.and_then(|from| from.checked_sub(1));
        let before = before.filter(|before| *before <= last);
        let end = ahead.end.filter(|end| Some(*end) != before);
        let mut ends = [before, end];
        ends.sort_unstable();
        for number in ends.into_iter().flatten().filter_map(Sequence::new) {
            if let Some(kept) = self.kept_at(&chain, number) {
                reply
                    .steps
                    .push_back((reply.count, Step::Head(kept.head())));
            }
        }
        reply.at = ahead.from;
        reply.line = Some(ahead.line);
    }

    /// Decides what is said of each entry, once it is known whether it is of a
    /// part that is asked for.
    fn decide_said(&self, asker: &PublicKey, reply: &mut Named, work: &mut Work) {
        let to = reply.rights.asker(asker);
        work.spend(reply.steps.len());
        for (_, step) in &mut reply.steps {
            if let Step::Look {
                wanted: Some(wanted),
                was_full,
                said,
                ..
            } = step
                && let Some(kept) = self.engine.kept(&wanted.id)
            {
                *said = if *was_full && self.is_for(kept, &to, wanted.is_asked) {
                    Said::Whole
                } else if is_unread(kept) {
                    // NOTE(ts): it says nothing of an entry that it cannot read
                    // itself.
                    Said::Nothing
                } else {
                    Said::Of
                };
            }
        }
    }

    /// Goes on to find which parts the entries are outside of.
    fn find_outside(&self, reply: &mut Named, work: &mut Work) -> bool {
        let Phase::Outside(outside) = &mut reply.phase else {
            return true;
        };
        let (places, hidden): (Vec<_>, Vec<_>) = reply
            .steps
            .iter()
            .enumerate()
            .filter_map(|(place, (_, step))| match step {
                Step::Look {
                    wanted: Some(wanted),
                    was_full,
                    said: Said::Of,
                    ..
                } => {
                    let kept = self.engine.kept(&wanted.id)?;
                    let was_full = *was_full;
                    Some((place, Hidden { kept, was_full }))
                }
                _ => None,
            })
            .unzip();
        if hidden.is_empty() {
            return true;
        }
        work.spend(hidden.len());
        let (steps, tallied) = (&mut reply.steps, &mut reply.outside);
        let is_out = |part: u64, at: usize| {
            if let Some(step) = places.get(at).and_then(|at| steps.get_mut(*at))
                && let (count, Step::Look { runs, .. }) = step
            {
                *runs = runs.saturating_add(tallied.costs(&part, *count));
                tallied.add(part, *count);
            }
        };
        let of = (&reply.root, &*reply.body);
        let is_known = self.sort_out(of, &reply.asked, outside, &hidden, is_out, work);
        is_known.unwrap_or_else(|| {
            reply.phase = Phase::Undo(None);
            false
        })
    }

    /// Says what was found of the entries, in order. Answers whether the reply
    /// is full, once that is known or all were gone through.
    fn say(
        &self,
        asker: &PublicKey,
        reply: &mut Named,
        work: &mut Work,
    ) -> Result<Option<bool>, JournalError> {
        while let Some((count, step)) = reply.steps.front() {
            if work.is_over() {
                return Ok(None);
            }
            work.spend(1);
            let count = *count;
            match step {
                Step::Head(head) => {
                    reply.page.spend(NAME_BYTES);
                    reply.by.push(*head);
                }
                Step::Skip(left) => reply.done = count.saturating_add(*left),
                Step::Look {
                    wanted,
                    was_full,
                    said,
                    runs,
                } => {
                    let kept = wanted.as_ref().and_then(|one| self.engine.kept(&one.id));
                    let whole = match kept.filter(|_| *said == Said::Whole) {
                        Some(kept) => self.journal.entry(&kept.id)?,
                        None => None,
                    };
                    if let Some(record) = whole {
                        let id = record.header().id();
                        let bytes = record.durable().stored_bytes();
                        work.spend_bytes(bytes.len());
                        if !reply.fits(bytes.len()) {
                            return Ok(Some(true));
                        }
                        reply.page.add(id, bytes);
                    } else {
                        let kept = kept.filter(|_| *said == Said::Of && reply.places);
                        let label =
                            kept.and_then(|kept| self.label_of(&reply.root, kept, *was_full));
                        let names = label.as_ref().map_or(0, |label| {
                            let runs = reply.labels.costs(&label.0, count);
                            runs.saturating_mul(NAME_BYTES)
                        });
                        // NOTE(ts): a byte for each entry that was looked at, so
                        // that no ask has a source look at more than a reply is
                        // worth.
                        let bytes = runs
                            .saturating_mul(RUN_BYTES)
                            .saturating_add(names)
                            .saturating_add(1);
                        if !reply.fits(bytes) {
                            return Ok(Some(true));
                        }
                        reply.page.spend(bytes);
                        if let Some(label) = label {
                            reply.labels.add(label.0, count);
                        }
                    }
                    reply.done = count.saturating_add(1);
                }
                Step::Rest(wanted) => {
                    let (id, is_asked) = (wanted.id, wanted.is_asked);
                    if !self.rest(asker, reply, &id, is_asked, work)? {
                        return Ok(Some(true));
                    }
                    reply.done = count.saturating_add(1);
                }
            }
            reply.steps.pop_front();
        }
        Ok(Some(false))
    }

    /// Which entity `kept` changes, when this node knows.
    fn label_of(&self, root: &Root, kept: &Kept, was_full: bool) -> Option<Label<Placing>> {
        if was_full {
            return Some(Label(self.placing(kept)));
        }
        let fork = self.engine.fork_point(&kept.chain);
        let label = self.walks.labels.get(root)?.label(kept, fork)?;
        Some(Label(label.0.cloned()))
    }

    /// Gives what an entry rests on, all of it or none, so an asker with
    /// little room gets the whole basis of one entry with each reply.
    fn rest(
        &self,
        asker: &PublicKey,
        reply: &mut Named,
        id: &EntryId,
        is_asked: bool,
        work: &mut Work,
    ) -> Result<bool, JournalError> {
        let kept = self.engine.kept(id).filter(|kept| {
            kept.root == reply.root
                && self.engine.is_in_chain(id)
                && (is_asked || self.is_about(kept, asker))
        });
        let mut basis = Vec::new();
        for id in kept.map(|kept| self.basis(kept)).unwrap_or_default() {
            if !reply.page.listed.contains(&id)
                && let Some(record) = self.journal.entry(&id)?
                && matches!(record.delivery(), Delivery::Full(_))
            {
                basis.push((id, record.durable().stored_bytes()));
            }
        }
        let bytes = basis
            .iter()
            .map(|(_, bytes)| bytes.len())
            .sum::<usize>()
            .saturating_add(1);
        work.spend_bytes(bytes);
        if !reply.fits(bytes) {
            return Ok(false);
        }
        reply.page.spend(1);
        for (id, bytes) in basis {
            reply.page.add(id, bytes);
        }
        Ok(true)
    }
}

impl Named {
    /// Has an entry looked at.
    fn look(&mut self, kept: Option<&Kept>) {
        let step = Step::Look {
            was_full: kept.is_some_and(Kept::is_full),
            wanted: kept.map(|kept| Wanted {
                id: kept.id,
                is_asked: false,
            }),
            said: Said::Nothing,
            runs: 0,
        };
        self.steps.push_back((self.count, step));
        self.count = self.count.saturating_add(1);
    }
}

fn end(reply: Named, work: &mut Work) -> Slice<Named> {
    let bytes = reply.reply().encode();
    work.spend_bytes(bytes.len());
    Slice::Done(bytes, None)
}
